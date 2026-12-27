//! `opensda-server` — pure-Rust GDB server for Power Architecture (e200)
//! MCUs, modelled on P&E's `pegdbserver_power_console`.
//!
//! Console output, exit codes and the GDB protocol follow P&E's v6.51 server
//! line for line; `docs/parity.md` lists what was compared and how.

mod cli;
mod devices;
mod gdb;
mod jtag;
mod script;
mod target;
mod usb;

use cli::Args;
use gdb::packet::TcpConn;
use gdb::server::{Session, SessionConfig};
use gdb::target::{SharedTarget, Target};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::process::ExitCode;
use std::time::Duration;

/// Interfaces P&E accepts on `-interface=` (plus our in-memory `SIM`).
const INTERFACES: &[&str] = &["USBMULTILINK", "CYCLONE", "TRACELINK", "OPENSDA", "SIM"];
/// P&E opens this many GDB servers, on every other port from `-serverport`.
const SERVERS: u16 = 10;

fn flush() {
    let _ = std::io::stdout().flush();
}

/// `PEmicro GDB Launch Failure : ...` framed by blank lines, as P&E prints it.
fn launch_failure(msg: &str) {
    println!();
    println!("PEmicro GDB Launch Failure : {msg}");
    println!();
}

/// Directory of this executable, the base of the paths P&E prints.
fn exe_dir() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.display().to_string()))
        .unwrap_or_else(|| ".".into())
}

/// Open the debug target. Prints P&E's connection messages.
fn open_target(iface: &str, a: &Args, dev: &'static devices::Device) -> Result<Box<dyn Target + Send>, ()> {
    if iface == "SIM" {
        let mut t = gdb::fake::FakeTarget::new();
        for r in dev.regions {
            if let devices::RegionKind::Flash { .. } = r.kind {
                t.flash.push((r.start, r.len));
            }
        }
        return Ok(Box::new(t));
    }
    let port = a.port.as_deref().unwrap_or("USB1");
    let link = if iface == "OPENSDA" { usb::pemicro::open_port(port, a.verbose) } else {
        Err(jtag::JtagError::Io("Port not found".into()))
    };
    match link {
        Ok(link) => {
            println!("OpenSDA detected - Flash Version {} ", link.firmware);
            match target::pe::PeTarget::new(link, dev) {
                Ok(mut t) => {
                    t.alg_dir = format!("{}/gdi/P&E", exe_dir());
                    t.reset_delay_ms = a.reset_delay_ms;
                    Ok(Box::new(t))
                }
                Err(e) => {
                    println!("{e}");
                    println!("Unable to initialize PEDebug. ");
                    Err(())
                }
            }
        }
        Err(e) => {
            // On Windows this is usually the missing driver; say so without -v.
            if cfg!(windows) {
                eprintln!("{e}");
            } else {
                gdb::vlog!("{e}");
            }
            println!("Error opening selected communication interface ");
            println!("Error - Port not found. ");
            println!(" ");
            println!("Unable to initialize PEDebug. ");
            Err(())
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse(std::env::args().skip(1));
    let dir = exe_dir();
    println!();
    println!("P&E GDB Server for Power devices, Version 6.51.00.00");
    println!("Copyright 2014, P&E Microcomputer Systems Inc, All rights reserved");
    println!();
    println!("Loading library {dir}/gdi/unit_ngs_ppcnexus_internal.so ... Done.");
    println!();
    println!("{}", args.echo());
    gdb::VERBOSE.store(args.verbose, std::sync::atomic::Ordering::Relaxed);

    if args.config_error {
        println!("PE-ERROR: ERROR: Invalid config file parameter \"{}\"", args.config_file.as_deref().unwrap_or(""));
        return ExitCode::SUCCESS;
    }
    if args.device_list {
        for d in devices::DEVICES {
            println!("{}", d.name);
        }
        return ExitCode::SUCCESS;
    }
    if args.show_hardware {
        for port in usb::pemicro::list_ports() {
            for line in port.lines() {
                println!("{line}");
            }
        }
        return ExitCode::SUCCESS;
    }
    if !args.start_server {
        print!("{}", cli::HELP);
        return ExitCode::SUCCESS;
    }
    let server_port = match args.port_number() {
        Ok(p) => p,
        Err(p) => {
            println!("PE-ERROR: Illegal Port Number ({p}). Halting.");
            return ExitCode::from(99);
        }
    };
    let dev = match args.device.as_deref() {
        Some(name) => match devices::find(name) {
            Some(d) => Some(d),
            None => {
                launch_failure(&format!(
                    "Illegal Device Type ({name}). See -devicelist commandline parameter. If run from Eclipse, check the device settings in the launch Debug Configuration. Halting."
                ));
                return ExitCode::from(99);
            }
        },
        None => None,
    };
    // P&E checks these after the device and before announcing it.
    if args.kernel.is_some() {
        println!("PE-ERROR: ERROR: Kernel awareness unsupported");
        return ExitCode::from(1);
    }
    if let Some(pw) = args.uncensor_password.as_deref() {
        if pw.is_empty() || !pw.chars().all(|c| c.is_ascii_hexdigit()) {
            launch_failure(&format!(
                "Illegal characters found in censorship password : {pw}. It must all be in hexadecimal."
            ));
            return ExitCode::from(1);
        }
    }
    let gdbmi_port = match args.gdbmi_port.as_deref().map(|p| p.trim().parse::<u16>()) {
        Some(Ok(p)) => Some(p),
        Some(Err(_)) => {
            println!("PE-ERROR: ERROR Setting GDBMI Port");
            None
        }
        None => None,
    };
    debug_files(&args, &dir);
    match dev {
        Some(d) => println!("Device selected is {}", d.name.to_lowercase()),
        None => println!("Device selected is DEFAULT. (warning - you must choose a device to enable flash programming)"),
    }
    let iface = match args.interface.as_deref() {
        Some(i) => {
            println!(
                "User Specified Hardware Selection : Interface={i} and Port={}",
                args.port.as_deref().unwrap_or("USB1")
            );
            let up = i.to_ascii_uppercase();
            if !INTERFACES.contains(&up.as_str()) {
                launch_failure(&format!(
                    "Illegal Interface Type ({i}). If running from Eclipse, check the launch Debug Configuration settings. Halting."
                ));
                return ExitCode::from(99);
            }
            up
        }
        None => match usb::pemicro::list_ports().into_iter().next() {
            Some(p) => {
                println!("HW Auto-Selected : Interface={} Port={}   ; {}", p.interface, p.serial, p.label());
                p.interface
            }
            None => {
                launch_failure(
                    "Unable to auto-detect debug hardware. Please specify on the command-line. If running from Eclipse, check the launch Debug Configuration settings. Halting.",
                );
                return ExitCode::from(99);
            }
        },
    };
    println!("Connecting to target.");
    flush();
    let Some(dev) = dev else {
        launch_failure(
            "No Device Selected. The appropriate device name must be specified on the commandline of GDB Server or in the launch Debug Configuration if run from Eclipse.",
        );
        println!("Target Disconnected.");
        return ExitCode::SUCCESS;
    };
    let Ok(mut target) = open_target(&iface, &args, dev) else {
        launch_failure(
            "The GDB Server was not able to establish a connection to the target processor. Please check your connections and power. Verify that the launch settings in the Debug Configuration are accurate.",
        );
        println!("Target Disconnected.");
        return ExitCode::SUCCESS;
    };
    let core = if args.core_num < dev.num_cores() { args.core_num } else { 0 };
    let _ = target.select_core(core);
    let script_dir = format!("{dir}/gdi/P&E");
    // P&E v6.51 resets at startup even with -attachonly (seen on hardware).
    if let Err(e) = script::reset_with_script(target.as_mut(), dev, &script_dir) {
        println!("PE-ERROR: {e}");
    }
    println!("Device is {}. ", dev.name.to_lowercase());
    println!("Mode is In-Circuit Debug. ");
    println!();
    println!("(C)opyright 2012, P&E Microcomputer Systems, Inc. (www.pemicro.com)");
    println!("API version is 101");
    println!();

    let ip = args.bind_ip();
    let mut listeners = Vec::new();
    for n in 0..SERVERS {
        let Some(port) = server_port.checked_add(2 * n) else { break };
        match TcpListener::bind((ip.as_str(), port)) {
            Ok(l) => {
                let _ = l.set_nonblocking(true);
                println!("Server {} running on {ip}:{port}", n + 1);
                listeners.push(l);
            }
            Err(e) if n == 0 => {
                gdb::vlog!("bind {ip}:{port}: {e}");
                println!("PE-ERROR: Another GDB Server debug session may be using the same Server Port number. To run simultaneous debug sessions, please specify a unique Server Port and GDBMI Port in the Debug Configuration for each project. If another session is not running simultaneously, make sure that the chosen port is available and that pegdbserver_console and the arm-none-eabi-gdb processes have terminated.");
                println!("PE-ERROR: Unable to start server with the settings provided. Halting.");
                return ExitCode::from(99);
            }
            Err(_) => {}
        }
    }
    if let Some(port) = gdbmi_port {
        match TcpListener::bind((ip.as_str(), port)) {
            Ok(l) => {
                println!("Server {} running on {ip}:{port}", listeners.len() + 1);
                std::thread::spawn(move || gdbmi_server(l));
            }
            Err(_) => println!("PE-ERROR: ERROR Setting GDBMI Port"),
        }
    }
    println!("All Servers Running");
    flush();

    let cfg = SessionConfig { device: Some(dev), core, script_dir };
    // Like P&E, every server port takes connections at any time, all driving
    // the same core; each GDB session runs on its own thread.
    let shared = SharedTarget::new(target);
    let single_session = args.single_session;
    loop {
        let Some((sock, peer)) = accept_any(&listeners) else { continue };
        let local: Option<SocketAddr> = sock.local_addr().ok();
        let peer_ip = peer.ip().to_string();
        let local_ip = local.map(|l| l.ip().to_string()).unwrap_or_else(|| ip.clone());
        let _ = sock.set_nonblocking(false);
        println!("Connection from \"{peer_ip}\" via {local_ip}");
        flush();
        let mut target = shared.clone();
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            if let Err(e) = Session::new(TcpConn::new(sock), &mut target, cfg).run() {
                println!("PE-ERROR: Exception Occured : {e}");
            }
            println!("Disconnected from \"{peer_ip}\" via {local_ip}");
            if single_session {
                println!("Target Disconnected.");
                flush();
                std::process::exit(0);
            }
            flush();
        });
    }
}

/// `-outputdebugfile` / `-outputdebugfiletimed`: P&E creates an (empty, in
/// every run seen) log file next to the executable.
fn debug_files(args: &Args, dir: &str) {
    if args.output_debug_file {
        let _ = std::fs::File::create(format!("{dir}/gdbserverdebug.out"));
    }
    if args.output_debug_file_timed {
        // gdbserverdebug-D-M-YY-HH-MM-SS.out, local time (e.g. 4-12-26-08-45-45).
        let t = unsafe { libc::time(std::ptr::null_mut()) };
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        #[cfg(unix)]
        unsafe { libc::localtime_r(&t, &mut tm) };
        #[cfg(windows)]
        unsafe { libc::localtime_s(&mut tm, &t) };
        let name = format!(
            "{dir}/gdbserverdebug-{}-{}-{:02}-{:02}-{:02}-{:02}.out",
            tm.tm_mday,
            tm.tm_mon + 1,
            tm.tm_year % 100,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        );
        let _ = std::fs::File::create(name);
    }
}

/// `-gdbmiport`: P&E's GDB/MI port. Every line it is sent, in every test so
/// far, gets `^error,msg="Invalid operation specified: <line>"` and a prompt.
fn gdbmi_server(l: TcpListener) {
    use std::io::Read;
    for sock in l.incoming().flatten() {
        std::thread::spawn(move || {
            let peer = sock.peer_addr().map(|p| p.ip().to_string()).unwrap_or_default();
            let local = sock.local_addr().map(|p| p.ip().to_string()).unwrap_or_default();
            println!("Connection from \"{peer}\" via {local}");
            flush();
            let (Ok(mut r), Ok(mut w)) = (sock.try_clone(), sock.try_clone()) else { return };
            let mut buf = [0u8; 4096];
            // P&E answers each received chunk, newline or not.
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..n]);
                for cmd in text.split('\n').map(|c| c.trim_end_matches('\r')).filter(|c| !c.is_empty()) {
                    let msg = format!("^error,msg=\"Invalid operation specified: {cmd}\"\n(gdb)\n");
                    if w.write_all(msg.as_bytes()).is_err() {
                        return;
                    }
                }
            }
            println!("Disconnected from \"{peer}\" via {local}");
            flush();
        });
    }
}

/// Wait for a connection on any of the servers.
fn accept_any(listeners: &[TcpListener]) -> Option<(std::net::TcpStream, SocketAddr)> {
    loop {
        for l in listeners {
            match l.accept() {
                Ok(x) => return Some(x),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
