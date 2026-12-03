//! `opensda` — command-line client for the OpenSDA GDB server.
//!
//! `opensda flash app.hex` programs an Intel HEX image through a GDB server
//! (`pegdbserver_power_console`, ours or P&E's). It uses a server already
//! listening on the port, or starts one and stops it afterwards.

mod flash;
mod ihex;
mod rsp;

use std::collections::VecDeque;
use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 7224;
/// The only part the server lists as verified; override with --device.
const DEFAULT_DEVICE: &str = "MPC5744P";
const SERVER_BIN: &str = "pegdbserver_power_console";
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(20);
const SERVER_LOG_LINES: usize = 40;

const USAGE: &str = "\
Usage: opensda <COMMAND> [OPTIONS]

Commands:
  flash <FILE.hex>   Program an Intel HEX image into the target
  help [COMMAND]     Show help

Run 'opensda help flash' for the flash options.";

const FLASH_USAGE: &str = "\
Usage: opensda flash [OPTIONS] <FILE.hex>

Programs FILE.hex through the GDB server. Flash regions from the server's
memory map are erased and written with vFlash packets; RAM gets plain writes.
Afterwards the target is reset and left running.

If no server address is given, a server already listening on --port is used;
otherwise one is started (pegdbserver_power_console -startserver -singlesession
-serverport=PORT -interface=OPENSDA -device=NAME) and stopped when done.

Options:
  -s, --server <HOST:PORT>  Connect to this running GDB server; never start one
  -p, --port <PORT>         Port of the local server [default: 7224]
  -d, --device <NAME>       -device= for a started server [env: OPENSDA_DEVICE;
                            default: MPC5744P]
      --server-bin <PATH>   Server to start [env: OPENSDA_SERVER; default:
                            pegdbserver_power_console next to opensda, or on PATH]
      --server-arg <ARG>    Extra argument for a started server (repeatable)
      --verify              Compare target memory with the image after writing
      --no-reset            Do not reset; leave the target halted
      --reset-cmd <CMD>     Monitor command that resets the target [default: reset]
      --timeout <SECS>      Longest wait for one server reply [default: 120]
  -v, --verbose             Show protocol packets and server output
  -h, --help                Show this help";

#[derive(Debug, PartialEq)]
struct FlashArgs {
    file: PathBuf,
    server: Option<String>,
    port: u16,
    device: String,
    server_bin: Option<PathBuf>,
    server_args: Vec<String>,
    verify: bool,
    reset_cmd: Option<String>,
    timeout: Duration,
    verbose: bool,
}

/// `Ok(None)` means help was requested.
fn parse_flash_args(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<FlashArgs>, String> {
    let mut file = None;
    let mut server = None;
    let mut port = DEFAULT_PORT;
    let mut device = env("OPENSDA_DEVICE")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_DEVICE.to_string());
    let mut server_bin = env("OPENSDA_SERVER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut server_args = Vec::new();
    let mut verify = false;
    let mut no_reset = false;
    let mut reset_cmd = "reset".to_string();
    let mut timeout = Duration::from_secs(120);
    let mut verbose = false;
    let mut port_given = false;
    let mut start_opts_given = false;

    let mut it = args.iter();
    let mut only_positional = false;
    while let Some(arg) = it.next() {
        if only_positional || !arg.starts_with('-') || arg == "-" {
            if file.replace(PathBuf::from(arg)).is_some() {
                return Err(format!("unexpected extra argument '{arg}'"));
            }
            continue;
        }
        if arg == "--" {
            only_positional = true;
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs {what}")),
            }
        };
        match name {
            "-h" | "--help" => return Ok(None),
            "-s" | "--server" => server = Some(value("an address")?),
            "-p" | "--port" => {
                let v = value("a port number")?;
                port = v.parse().map_err(|_| format!("invalid port '{v}'"))?;
                port_given = true;
            }
            "-d" | "--device" => device = value("a device name")?,
            "--server-bin" => {
                server_bin = Some(PathBuf::from(value("a path")?));
                start_opts_given = true;
            }
            "--server-arg" => {
                server_args.push(value("an argument")?);
                start_opts_given = true;
            }
            "--verify" => verify = true,
            "--no-reset" => no_reset = true,
            "--reset-cmd" => reset_cmd = value("a command")?,
            "--timeout" => {
                let v = value("a number of seconds")?;
                let secs: f64 = v
                    .parse()
                    .ok()
                    .filter(|s: &f64| *s > 0.0 && s.is_finite())
                    .ok_or_else(|| format!("invalid timeout '{v}'"))?;
                timeout = Duration::from_secs_f64(secs);
            }
            "-v" | "--verbose" => verbose = true,
            _ => return Err(format!("unknown option '{arg}'")),
        }
        if inline.is_some() && matches!(name, "--verify" | "--no-reset" | "--verbose" | "--help") {
            return Err(format!("{name} takes no value"));
        }
    }

    let file = file.ok_or("missing the HEX file to flash")?;
    if server.is_some() && start_opts_given {
        return Err("--server connects to a running server; --server-bin/--server-arg only apply when starting one".into());
    }
    if server.is_some() && port_given {
        return Err("use either --server or --port, not both".into());
    }
    Ok(Some(FlashArgs {
        file,
        server,
        port,
        device,
        server_bin,
        server_args,
        verify,
        reset_cmd: (!no_reset).then_some(reset_cmd),
        timeout,
        verbose,
    }))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("-V" | "--version") => {
            println!("opensda {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("help") => {
            match args.get(1).map(String::as_str) {
                Some("flash") => println!("{FLASH_USAGE}"),
                None => println!("{USAGE}"),
                Some(other) => {
                    eprintln!("opensda: no help for unknown command '{other}'");
                    return ExitCode::from(2);
                }
            }
            ExitCode::SUCCESS
        }
        Some("flash") => match parse_flash_args(&args[1..], &|k| std::env::var(k).ok()) {
            Ok(None) => {
                println!("{FLASH_USAGE}");
                ExitCode::SUCCESS
            }
            Ok(Some(a)) => match run_flash(&a) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("opensda: error: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("opensda flash: {e}\n\n{FLASH_USAGE}");
                ExitCode::from(2)
            }
        },
        Some(other) => {
            eprintln!("opensda: unknown command '{other}'\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn load_image(path: &Path) -> Result<ihex::Image, Box<dyn Error>> {
    let text = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&text);
    let image = ihex::parse(&text).map_err(|e| {
        let hint = if text.trim_start().starts_with(':') {
            ""
        } else {
            " (is this an Intel HEX file?)"
        };
        format!("{}: {e}{hint}", path.display())
    })?;
    if image.segments.is_empty() {
        return Err(format!("{}: the file contains no data", path.display()).into());
    }
    Ok(image)
}

fn run_flash(a: &FlashArgs) -> Result<(), Box<dyn Error>> {
    let image = load_image(&a.file)?;
    let lo = image.segments.first().map(|s| s.addr as u64).unwrap_or(0);
    let hi = image.segments.last().map(|s| s.end()).unwrap_or(0);
    eprintln!(
        "Image {}: {} bytes in {} segment(s), 0x{lo:08X}..0x{hi:08X}",
        a.file.display(),
        image.total_bytes(),
        image.segments.len()
    );

    let (mut client, mut server) = match &a.server {
        Some(addr) => {
            let c = rsp::Client::connect(addr, a.timeout, a.verbose)
                .map_err(|e| format!("cannot use the GDB server at {addr}: {e}"))?;
            (c, None)
        }
        None => connect_or_start(a)?,
    };

    let result = flash::run(
        &mut client,
        &image,
        &flash::Options {
            verify: a.verify,
            reset_cmd: a.reset_cmd.clone(),
            verbose: a.verbose,
        },
    );
    drop(client);
    if let Some(s) = server.as_mut() {
        s.stop();
    }
    result?;
    eprintln!("Done.");
    Ok(())
}

fn connect_or_start(a: &FlashArgs) -> Result<(rsp::Client, Option<Server>), Box<dyn Error>> {
    let addr = format!("127.0.0.1:{}", a.port);
    match rsp::Client::connect(&addr, a.timeout, a.verbose) {
        Ok(c) => {
            eprintln!("Using the GDB server already on {addr}");
            return Ok((c, None));
        }
        Err(rsp::Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
        Err(e) => return Err(format!("cannot use the GDB server at {addr}: {e}").into()),
    }

    let mut server = Server::start(a)?;
    let deadline = Instant::now() + SERVER_START_TIMEOUT;
    loop {
        if let Some(status) = server.child.try_wait()? {
            return Err(format!(
                "the GDB server exited before accepting a connection ({status}){}",
                server.log_tail(&a.device)
            )
            .into());
        }
        match rsp::Client::connect(&addr, a.timeout, a.verbose) {
            Ok(c) => return Ok((c, Some(server))),
            Err(rsp::Error::Io(e))
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let tail = server.log_tail(&a.device);
                server.stop();
                return Err(
                    format!("cannot use the GDB server it started on {addr}: {e}{tail}").into(),
                );
            }
        }
    }
}

/// A GDB server this process started, with its recent output kept for errors.
struct Server {
    child: Child,
    log: Arc<Mutex<VecDeque<String>>>,
}

impl Server {
    fn start(a: &FlashArgs) -> Result<Server, Box<dyn Error>> {
        let bin = a.server_bin.clone().unwrap_or_else(default_server_bin);
        let mut args = vec![
            "-startserver".to_string(),
            "-singlesession".to_string(),
            format!("-serverport={}", a.port),
            "-interface=OPENSDA".to_string(),
        ];
        args.push(format!("-device={}", a.device));
        args.extend(a.server_args.iter().cloned());
        eprintln!("Starting {} {}", bin.display(), args.join(" "));

        let mut child = Command::new(&bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start the GDB server {}: {e}\n\
                     hint: start a server yourself and pass --server HOST:PORT, \
                     or point --server-bin / OPENSDA_SERVER at one",
                    bin.display()
                )
            })?;

        let log = Arc::new(Mutex::new(VecDeque::new()));
        let pipes: [Option<Box<dyn Read + Send>>; 2] = [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ];
        for pipe in pipes.into_iter().flatten() {
            let log = Arc::clone(&log);
            let echo = a.verbose;
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if echo {
                        eprintln!("[server] {line}");
                    }
                    let mut l = log.lock().unwrap();
                    if l.len() == SERVER_LOG_LINES {
                        l.pop_front();
                    }
                    l.push_back(line);
                }
            });
        }
        Ok(Server { child, log })
    }

    fn log_tail(&self, device: &str) -> String {
        // Give the reader threads a moment to collect the last lines.
        std::thread::sleep(Duration::from_millis(100));
        let lines = self.log.lock().unwrap();
        let mut s = String::new();
        if !lines.is_empty() {
            s.push_str("\nserver output:");
            for l in lines.iter() {
                s.push_str("\n  ");
                s.push_str(l);
            }
        }
        s.push_str(&format!(
            "\nhint: the server was started with -device={device}; \
             for another part pass --device or set OPENSDA_DEVICE"
        ));
        s
    }

    /// Let a single-session server exit on its own, then make sure it is gone.
    fn stop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn default_server_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(SERVER_BIN);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(SERVER_BIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<FlashArgs>, String> {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse_flash_args(&v, &|_| None)
    }

    #[test]
    fn minimal_invocation() {
        let a = parse(&["app.hex"]).unwrap().unwrap();
        assert_eq!(a.file, PathBuf::from("app.hex"));
        assert_eq!(a.port, DEFAULT_PORT);
        assert_eq!(a.server, None);
        assert_eq!(a.device, DEFAULT_DEVICE);
        assert_eq!(a.reset_cmd.as_deref(), Some("reset"));
        assert!(!a.verify);
    }

    #[test]
    fn options_in_both_forms() {
        let a = parse(&[
            "--port=3333",
            "-d",
            "MPC5748G",
            "app.hex",
            "--verify",
            "--no-reset",
            "--server-arg",
            "-speed=5000",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(a.port, 3333);
        assert_eq!(a.device, "MPC5748G");
        assert_eq!(a.server_args, vec!["-speed=5000"]);
        assert!(a.verify);
        assert_eq!(a.reset_cmd, None);
    }

    #[test]
    fn env_supplies_device() {
        let v = vec!["x.hex".to_string()];
        let a = parse_flash_args(&v, &|k| (k == "OPENSDA_DEVICE").then(|| "DEV".to_string()))
            .unwrap()
            .unwrap();
        assert_eq!(a.device, "DEV");
    }

    #[test]
    fn rejects_bad_usage() {
        assert!(parse(&[]).unwrap_err().contains("missing"));
        assert!(parse(&["a.hex", "b.hex"]).unwrap_err().contains("extra"));
        assert!(parse(&["--bogus", "a.hex"])
            .unwrap_err()
            .contains("unknown"));
        assert!(parse(&["a.hex", "--port"]).unwrap_err().contains("needs"));
        assert!(parse(&["-s", "h:1", "-p", "2", "a.hex"])
            .unwrap_err()
            .contains("either"));
        assert!(parse(&["--verify=yes", "a.hex"])
            .unwrap_err()
            .contains("no value"));
        assert!(parse(&["-h"]).unwrap().is_none());
    }
}
