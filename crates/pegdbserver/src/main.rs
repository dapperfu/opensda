//! `pegdbserver_power_console` — pure-Rust drop-in for P&E's GDB server
//! for Power Architecture (e200) MCUs.

mod cli;
mod devices;
mod gdb;
mod jtag;
mod target;
mod usb;

use cli::Args;
use gdb::packet::TcpConn;
use gdb::server::{Session, SessionEnd};
use gdb::target::Target;
use std::io::Write;
use std::net::TcpListener;
use std::process::ExitCode;

const BANNER: &str = "P&E GDB Server for Power devices, Version 7.34.00.00 (opensda pure-Rust)\n\
Copyright 2018, P&E Microcomputer Systems Inc, All rights reserved\n";

/// Open the debug target for the selected interface.
///
/// `-interface=SIM` gives an in-memory fake (no hardware) for testing GDB
/// front ends. The real OpenSDA/e200 backend plugs in here.
fn open_target(a: &Args, dev: &devices::Device) -> Result<Box<dyn Target>, String> {
    let iface = a.interface.as_deref().unwrap_or("OPENSDA").to_ascii_uppercase();
    match iface.as_str() {
        "SIM" => {
            let mut t = gdb::fake::FakeTarget::new();
            for r in dev.regions {
                if let devices::RegionKind::Flash { .. } = r.kind {
                    t.flash.push((r.start, r.len));
                }
            }
            Ok(Box::new(t))
        }
        other => Err(format!(
            "Interface {other} on port {}: hardware backend not available in this build",
            a.port
        )),
    }
}

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    print!("{BANNER}\n");
    if args.help {
        print!("{}", cli::HELP);
        return ExitCode::SUCCESS;
    }
    gdb::VERBOSE.store(args.verbose, std::sync::atomic::Ordering::Relaxed);
    for u in &args.unknown {
        eprintln!("Warning: ignoring unknown parameter {u}");
    }
    if args.device_list {
        println!("Valid device names:");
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
    let Some(dev_name) = args.device.as_deref() else {
        eprintln!("Error: -device=n must be specified");
        return ExitCode::from(1);
    };
    let Some(dev) = devices::find(dev_name) else {
        eprintln!("Error: Unknown device {dev_name}. Use -devicelist for valid names.");
        return ExitCode::from(1);
    };
    if dev.verified {
        println!("Device: {}", dev.name);
    } else {
        println!("Device: {} (untested memory map)", dev.name);
    }
    if args.core_num >= dev.cores {
        eprintln!("Error: invalid -corenum={} for {}", args.core_num, dev.name);
        return ExitCode::from(1);
    }

    let mut target = match open_target(&args, dev) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = target.select_core(args.core_num) {
        eprintln!("Error selecting core {}: {e}", args.core_num);
        return ExitCode::from(1);
    }

    let addr = args.bind_addr();
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: cannot listen on {addr}: {e}");
            return ExitCode::from(1);
        }
    };
    println!("Starting reset server on {addr}");
    println!("All Servers Running");
    let _ = std::io::stdout().flush();

    loop {
        let (sock, peer) = match listener.accept() {
            Ok(x) => x,
            Err(e) => {
                eprintln!("accept failed: {e}");
                continue;
            }
        };
        println!("Connection from {peer}");
        let _ = std::io::stdout().flush();
        // Bring the core into debug mode before GDB talks to it.
        let r = if args.attach_only {
            target.halt()
        } else {
            let r = target.reset(true);
            if args.reset_delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(args.reset_delay_ms as u64));
            }
            r
        };
        if let Err(e) = r {
            eprintln!("Error: could not halt target: {e}");
        }
        let _ = target.poll_stop();
        let end = Session::new(TcpConn::new(sock), target.as_mut(), dev).run();
        match end {
            Ok(SessionEnd::Killed) | Ok(SessionEnd::Detached) | Ok(SessionEnd::Disconnected) => {
                println!("Disconnected from \"{peer}\" by remote GDB.");
            }
            Err(e) => eprintln!("Session error: {e}"),
        }
        let _ = std::io::stdout().flush();
        if args.single_session {
            println!("Closing server (single session).");
            return ExitCode::SUCCESS;
        }
    }
}
