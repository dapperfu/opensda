//! `opensda` — command-line client for the OpenSDA GDB server.
//!
//! `opensda flash app.hex`, `opensda verify app.hex`, `opensda erase` and
//! `opensda reset` program, check, erase and reset a target through
//! `opensda-server`, so no GDB is needed. It uses a server already listening
//! on the port, or starts one and stops it afterwards.

mod erase;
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
const SERVER_BIN: &str = if cfg!(windows) { "opensda-server.exe" } else { "opensda-server" };
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(20);
const SERVER_LOG_LINES: usize = 40;

const USAGE: &str = "\
Usage: opensda <COMMAND> [OPTIONS]

Commands:
  flash <FILE>       Program an Intel HEX or ELF image into the target
  verify <FILE>      Compare target memory with an Intel HEX or ELF image
  erase [RANGE...]   Erase flash (default: the largest flash region)
  reset              Reset the target and let it run (or --halt)
  help [COMMAND]     Show help for a command

Run 'opensda help <COMMAND>' for its options.";

const FLASH_HELP: &str = "\
Usage: opensda flash [OPTIONS] <FILE>

FILE is Intel HEX, or ELF, which is converted to HEX in memory with
llvm-objcopy (override the tool with OPENSDA_OBJCOPY).

Programs FILE through the GDB server. Bytes in the server's flash
regions are sent with vFlashErase/vFlashWrite and committed with
vFlashDone; RAM gets plain writes. Afterwards the target is reset and
left running.

opensda-server erases the whole flash module at vFlashDone, not only the
blocks the image touches, so anything else in that flash is lost.

Options:
      --verify              Compare target memory with the image after writing";

const VERIFY_HELP: &str = "\
Usage: opensda verify [OPTIONS] <FILE>

Compares target memory with FILE (Intel HEX or ELF) without writing
anything, using the server's qCRC checksums when it has them and reading
memory back otherwise.
Afterwards the target is reset and left running. Exits 1 at the first
difference.";

const ERASE_HELP: &str = "\
Usage: opensda erase [OPTIONS] [RANGE...]

Erases flash and checks that it reads back blank. RANGE is START+LEN or
START..END (hex with 0x, or decimal), widened to whole erase blocks. With no
RANGE, the largest flash region in the server's memory map is erased (the
code flash on MPC57xx; UTEST and data flash are left alone). Afterwards the
target is reset.

Besides the erase request, the range is written with 0xFF: opensda-server
defers erasing otherwise and would erase nothing. It erases the whole flash
module whenever any of the range is not blank, which can take about 5 min
for the MPC5744P code flash.

Options:
      --full-check          Without qCRC, read back every byte instead of
                            64 sampled pages (slow for large flash)";

const RESET_HELP: &str = "\
Usage: opensda reset [OPTIONS]

Resets the target with the monitor command from --reset-cmd (default:
reset) and detaches, so the application starts running. Fails if the
server rejects the command or has no monitor commands.

Options:
      --halt                Leave the target halted at the reset vector: reset,
                            then close the connection without detaching";

const SERVER_HELP: &str = "\
If no server address is given, a server already listening on --port is used;
otherwise one is started (opensda-server -startserver -singlesession
-serverport=PORT -interface=OPENSDA -device=NAME) and stopped when done.

Server options:
  -s, --server <HOST:PORT>  Connect to this running GDB server; never start one
  -p, --port <PORT>         Port of the local server [default: 7224]
  -d, --device <NAME>       -device= for a started server [env: OPENSDA_DEVICE;
                            default: MPC5744P]
      --server-bin <PATH>   Server to start [env: OPENSDA_SERVER; default:
                            opensda-server next to opensda, or on PATH]
      --server-arg <ARG>    Extra argument for a started server (repeatable)
      --no-reset            Do not reset; leave the target halted
      --reset-cmd <CMD>     Monitor command that resets the target [default: reset]
      --timeout <SECS>      Longest wait for one server reply [default: 120];
                            erasing and programming get 1 s more per 4 KiB
  -v, --verbose             Show protocol packets and server output
  -h, --help                Show this help";

fn help(cmd: &str) -> Option<String> {
    let text = match cmd {
        "flash" => FLASH_HELP,
        "verify" => VERIFY_HELP,
        "erase" => ERASE_HELP,
        "reset" => RESET_HELP,
        _ => return None,
    };
    Some(format!("{text}\n\n{SERVER_HELP}"))
}

#[derive(Debug, PartialEq)]
enum Cmd {
    Flash { file: PathBuf, verify: bool },
    Verify { file: PathBuf },
    Erase { ranges: Vec<erase::Range>, full_check: bool },
    Reset { halt: bool },
}

impl Cmd {
    fn name(&self) -> &'static str {
        match self {
            Cmd::Flash { .. } => "flash",
            Cmd::Verify { .. } => "verify",
            Cmd::Erase { .. } => "erase",
            Cmd::Reset { .. } => "reset",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Args {
    cmd: Cmd,
    server: Option<String>,
    port: u16,
    device: String,
    server_bin: Option<PathBuf>,
    server_args: Vec<String>,
    /// Monitor command that resets the target; `None` leaves it halted.
    reset_cmd: Option<String>,
    timeout: Duration,
    verbose: bool,
}

/// Parse the arguments after the command name. `Ok(None)` means help was
/// requested.
fn parse_args(
    cmd: &str,
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Args>, String> {
    let mut positional = Vec::new();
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
    let mut full_check = false;
    let mut halt = false;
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
            positional.push(arg.clone());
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
            "--verify" if cmd == "flash" => verify = true,
            "--full-check" if cmd == "erase" => full_check = true,
            "--halt" if cmd == "reset" => halt = true,
            "--no-reset" if cmd == "reset" => {
                return Err("--no-reset does not apply to reset; use --halt to stay halted".into())
            }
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
        if inline.is_some()
            && matches!(
                name,
                "--verify" | "--full-check" | "--halt" | "--no-reset" | "--verbose" | "--help"
            )
        {
            return Err(format!("{name} takes no value"));
        }
    }

    let one_file = |positional: Vec<String>| -> Result<PathBuf, String> {
        let mut it = positional.into_iter();
        let file = it.next().ok_or("missing the HEX or ELF file")?;
        match it.next() {
            Some(extra) => Err(format!("unexpected extra argument '{extra}'")),
            None => Ok(PathBuf::from(file)),
        }
    };
    let cmd = match cmd {
        "flash" => Cmd::Flash {
            file: one_file(positional)?,
            verify,
        },
        "verify" => Cmd::Verify {
            file: one_file(positional)?,
        },
        "erase" => Cmd::Erase {
            ranges: positional
                .iter()
                .map(|r| erase::parse_range(r))
                .collect::<Result<_, _>>()?,
            full_check,
        },
        "reset" => {
            if let Some(extra) = positional.first() {
                return Err(format!("unexpected argument '{extra}'"));
            }
            Cmd::Reset { halt }
        }
        other => return Err(format!("unknown command '{other}'")),
    };
    if server.is_some() && start_opts_given {
        return Err("--server connects to a running server; --server-bin/--server-arg only apply when starting one".into());
    }
    if server.is_some() && port_given {
        return Err("use either --server or --port, not both".into());
    }
    Ok(Some(Args {
        cmd,
        server,
        port,
        device,
        server_bin,
        server_args,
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
                None => println!("{USAGE}"),
                Some(c) => match help(c) {
                    Some(h) => println!("{h}"),
                    None => {
                        eprintln!("opensda: no help for unknown command '{c}'");
                        return ExitCode::from(2);
                    }
                },
            }
            ExitCode::SUCCESS
        }
        Some(cmd @ ("flash" | "verify" | "erase" | "reset")) => {
            let help = help(cmd).unwrap_or_default();
            match parse_args(cmd, &args[1..], &|k| std::env::var(k).ok()) {
                Ok(None) => {
                    println!("{help}");
                    ExitCode::SUCCESS
                }
                Ok(Some(a)) => match run(&a) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("opensda: error: {e}");
                        ExitCode::FAILURE
                    }
                },
                Err(e) => {
                    eprintln!("opensda {cmd}: {e}\n\n{help}");
                    ExitCode::from(2)
                }
            }
        }
        Some(other) => {
            eprintln!("opensda: unknown command '{other}'\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn load_image(path: &Path) -> Result<ihex::Image, Box<dyn Error>> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let bytes = if bytes.starts_with(b"\x7fELF") {
        elf_to_ihex(&bytes).map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        bytes
    };
    let text = String::from_utf8_lossy(&bytes);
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
    let lo = image.segments.first().map(|s| s.addr as u64).unwrap_or(0);
    let hi = image.segments.last().map(|s| s.end()).unwrap_or(0);
    eprintln!(
        "Image {}: {} bytes in {} segment(s), 0x{lo:08X}..0x{hi:08X}",
        path.display(),
        image.total_bytes(),
        image.segments.len()
    );
    Ok(image)
}

/// Converts an ELF image to Intel HEX in memory with `llvm-objcopy -O ihex`,
/// streaming the ELF on stdin and reading the HEX from stdout. The tool is
/// `$OPENSDA_OBJCOPY` if set, else the first `llvm-objcopy[-N]` on `PATH`.
fn elf_to_ihex(elf: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut candidates: Vec<String> = Vec::new();
    if let Some(tool) = std::env::var_os("OPENSDA_OBJCOPY").filter(|s| !s.is_empty()) {
        candidates.push(tool.to_string_lossy().into_owned());
    } else {
        candidates.push("llvm-objcopy".into());
        candidates.extend((14..=30).rev().map(|v| format!("llvm-objcopy-{v}")));
    }
    for tool in &candidates {
        let child = Command::new(tool)
            .args(["-O", "ihex", "-", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot run {tool}: {e}")),
        };
        // Feed stdin from a thread so a full stdout pipe cannot deadlock us.
        let mut stdin = child.stdin.take().expect("piped stdin");
        let data = elf.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&data));
        let out = child
            .wait_with_output()
            .map_err(|e| format!("cannot run {tool}: {e}"))?;
        let _ = writer.join();
        if !out.status.success() {
            return Err(format!(
                "{tool} could not convert the ELF: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        eprintln!("Converted ELF to Intel HEX in memory with {tool}");
        return Ok(out.stdout);
    }
    Err("this is an ELF file, but llvm-objcopy was not found; install LLVM \
         or set OPENSDA_OBJCOPY to its path"
        .into())
}

fn run(a: &Args) -> Result<(), Box<dyn Error>> {
    // Read and check the image before touching the target.
    let image = match &a.cmd {
        Cmd::Flash { file, .. } | Cmd::Verify { file } => Some(load_image(file)?),
        Cmd::Erase { .. } | Cmd::Reset { .. } => None,
    };

    let (mut client, mut server) = match &a.server {
        Some(addr) => {
            let c = rsp::Client::connect(addr, a.timeout, a.verbose)
                .map_err(|e| format!("cannot use the GDB server at {addr}: {e}"))?;
            (c, None)
        }
        None => connect_or_start(a)?,
    };

    let mut session = || -> Result<(), Box<dyn Error>> {
        match (&a.cmd, &image) {
            (Cmd::Flash { verify, .. }, Some(image)) => flash::run(
                &mut client,
                image,
                &flash::Options {
                    verify: *verify,
                    verbose: a.verbose,
                },
            )?,
            (Cmd::Verify { .. }, Some(image)) => flash::verify(&mut client, image, a.verbose)?,
            (Cmd::Erase { ranges, full_check }, _) => erase::run(
                &mut client,
                ranges,
                &erase::Options {
                    full_check: *full_check,
                    verbose: a.verbose,
                },
            )?,
            (Cmd::Reset { halt }, _) => {
                // parse_args never leaves reset without a command.
                let cmd = a.reset_cmd.as_deref().unwrap_or("reset");
                if !flash::reset(&mut client, cmd)? {
                    return Err("the server does not support monitor commands; target not reset".into());
                }
                if *halt {
                    eprintln!("Target left halted");
                } else {
                    client.detach()?;
                }
                return Ok(());
            }
            _ => unreachable!("the image is loaded for flash and verify"),
        }
        flash::finish(&mut client, a.reset_cmd.as_deref())
            .map_err(|e| format!("{} succeeded, but {e}", a.cmd.name()).into())
    };
    let result = session();
    drop(client);
    let tail = if result.is_err() {
        server.as_ref().map(|s| s.error_context()).unwrap_or_default()
    } else {
        String::new()
    };
    if let Some(s) = server.as_mut() {
        s.stop();
    }
    result.map_err(|e| format!("{e}{tail}"))?;
    eprintln!("Done.");
    Ok(())
}

fn connect_or_start(a: &Args) -> Result<(rsp::Client, Option<Server>), Box<dyn Error>> {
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
    fn start(a: &Args) -> Result<Server, Box<dyn Error>> {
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

    /// Lines that explain a failed flash or reset. Prefers `PE-ERROR` over the
    /// rest of the console, which is mostly progress text.
    fn error_context(&self) -> String {
        std::thread::sleep(Duration::from_millis(100));
        let lines = self.log.lock().unwrap();
        let errors: Vec<&String> = lines.iter().filter(|l| l.contains("PE-ERROR") || l.contains("not in debug")).collect();
        let show: Vec<&String> = if errors.is_empty() { lines.iter().collect() } else { errors };
        if show.is_empty() {
            return String::new();
        }
        let mut s = String::from("\nserver output:");
        for l in show {
            s.push_str("\n  ");
            s.push_str(l);
        }
        s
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
        // Only point at -device when the server complained about the device.
        if lines.is_empty() || lines.iter().any(|l| l.to_ascii_lowercase().contains("device")) {
            s.push_str(&format!(
                "\nhint: the server was started with -device={device}; \
                 for another part pass --device or set OPENSDA_DEVICE"
            ));
        }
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

    fn parse(cmd: &str, args: &[&str]) -> Result<Option<Args>, String> {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse_args(cmd, &v, &|_| None)
    }

    #[test]
    fn minimal_invocation() {
        let a = parse("flash", &["app.hex"]).unwrap().unwrap();
        assert_eq!(
            a.cmd,
            Cmd::Flash {
                file: PathBuf::from("app.hex"),
                verify: false
            }
        );
        assert_eq!(a.port, DEFAULT_PORT);
        assert_eq!(a.server, None);
        assert_eq!(a.device, DEFAULT_DEVICE);
        assert_eq!(a.reset_cmd.as_deref(), Some("reset"));
    }

    #[test]
    fn options_in_both_forms() {
        let a = parse(
            "flash",
            &[
                "--port=3333",
                "-d",
                "MPC5748G",
                "app.hex",
                "--verify",
                "--no-reset",
                "--server-arg",
                "-speed=5000",
            ],
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.port, 3333);
        assert_eq!(a.device, "MPC5748G");
        assert_eq!(a.server_args, vec!["-speed=5000"]);
        assert!(matches!(a.cmd, Cmd::Flash { verify: true, .. }));
        assert_eq!(a.reset_cmd, None);
    }

    #[test]
    fn env_supplies_device() {
        let v = vec!["x.hex".to_string()];
        let a = parse_args("verify", &v, &|k| {
            (k == "OPENSDA_DEVICE").then(|| "DEV".to_string())
        })
        .unwrap()
        .unwrap();
        assert_eq!(a.device, "DEV");
    }

    #[test]
    fn verify_and_erase_commands() {
        let a = parse("verify", &["-s", "h:1", "app.hex"]).unwrap().unwrap();
        assert_eq!(
            a.cmd,
            Cmd::Verify {
                file: PathBuf::from("app.hex")
            }
        );
        let a = parse("erase", &[]).unwrap().unwrap();
        assert_eq!(
            a.cmd,
            Cmd::Erase {
                ranges: vec![],
                full_check: false
            }
        );
        let a = parse("erase", &["0x1000+0x800", "--full-check", "0x4000..0x5000"])
            .unwrap()
            .unwrap();
        assert_eq!(
            a.cmd,
            Cmd::Erase {
                ranges: vec![
                    erase::Range {
                        start: 0x1000,
                        end: 0x1800
                    },
                    erase::Range {
                        start: 0x4000,
                        end: 0x5000
                    }
                ],
                full_check: true
            }
        );
    }

    #[test]
    fn reset_command() {
        let a = parse("reset", &[]).unwrap().unwrap();
        assert_eq!(a.cmd, Cmd::Reset { halt: false });
        assert_eq!(a.reset_cmd.as_deref(), Some("reset"));
        let a = parse("reset", &["--halt", "--reset-cmd", "reset run", "-s", "h:1"])
            .unwrap()
            .unwrap();
        assert_eq!(a.cmd, Cmd::Reset { halt: true });
        assert_eq!(a.reset_cmd.as_deref(), Some("reset run"));
        assert_eq!(a.server.as_deref(), Some("h:1"));
        assert!(parse("reset", &["-h"]).unwrap().is_none());
        assert!(parse("reset", &["app.hex"]).unwrap_err().contains("unexpected"));
        assert!(parse("reset", &["--no-reset"]).unwrap_err().contains("--halt"));
        assert!(parse("reset", &["--halt=1"]).unwrap_err().contains("no value"));
        assert!(parse("reset", &["--verify"]).unwrap_err().contains("unknown"));
        assert!(parse("flash", &["--halt", "a.hex"]).unwrap_err().contains("unknown"));
        assert!(help("reset").unwrap().contains("opensda reset [OPTIONS]"));
    }

    #[test]
    fn rejects_bad_usage() {
        assert!(parse("flash", &[]).unwrap_err().contains("missing"));
        assert!(parse("verify", &[]).unwrap_err().contains("missing"));
        assert!(parse("flash", &["a.hex", "b.hex"])
            .unwrap_err()
            .contains("extra"));
        assert!(parse("flash", &["--bogus", "a.hex"])
            .unwrap_err()
            .contains("unknown"));
        assert!(parse("flash", &["a.hex", "--port"])
            .unwrap_err()
            .contains("needs"));
        assert!(parse("flash", &["-s", "h:1", "-p", "2", "a.hex"])
            .unwrap_err()
            .contains("either"));
        assert!(parse("flash", &["--verify=yes", "a.hex"])
            .unwrap_err()
            .contains("no value"));
        // Options of one command are unknown to the others.
        assert!(parse("verify", &["--verify", "a.hex"])
            .unwrap_err()
            .contains("unknown"));
        assert!(parse("flash", &["--full-check", "a.hex"])
            .unwrap_err()
            .contains("unknown"));
        assert!(parse("erase", &["0x1000"]).unwrap_err().contains("START+LEN"));
        assert!(parse("flash", &["-h"]).unwrap().is_none());
    }
}
