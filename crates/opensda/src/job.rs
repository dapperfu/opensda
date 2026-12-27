//! One flash, verify, erase or reset job from start to finish: read the image,
//! use or start a server, do the work, reset the target, stop the server.

use std::collections::VecDeque;
use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::report::{self, say, Event};
use crate::{elf, erase, flash, ihex, rsp};

pub const DEFAULT_PORT: u16 = 7224;
/// The only part the server lists as verified; override with --device.
pub const DEFAULT_DEVICE: &str = "MPC5744P";
pub const SERVER_BIN: &str = if cfg!(windows) { "opensda-server.exe" } else { "opensda-server" };
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(20);
const SERVER_LOG_LINES: usize = 40;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Flash { file: PathBuf, verify: bool },
    Verify { file: PathBuf },
    Erase { ranges: Vec<erase::Range>, full_check: bool },
    Reset { halt: bool },
}

impl Cmd {
    pub fn name(&self) -> &'static str {
        match self {
            Cmd::Flash { .. } => "flash",
            Cmd::Verify { .. } => "verify",
            Cmd::Erase { .. } => "erase",
            Cmd::Reset { .. } => "reset",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub cmd: Cmd,
    pub server: Option<String>,
    pub port: u16,
    pub device: String,
    pub server_bin: Option<PathBuf>,
    pub server_args: Vec<String>,
    /// Monitor command that resets the target; `None` leaves it halted.
    pub reset_cmd: Option<String>,
    pub timeout: Duration,
    pub verbose: bool,
}

/// Read an Intel HEX or ELF file, chosen by its contents.
pub fn load_image(path: &Path) -> Result<ihex::Image, Box<dyn Error>> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let is_elf = bytes.starts_with(b"\x7fELF");
    let hex = if is_elf {
        elf_to_ihex(&bytes).map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        Some(bytes.clone())
    };
    let text = String::from_utf8_lossy(hex.as_deref().unwrap_or_default());
    let image = if hex.is_none() {
        say!("Reading the ELF file's loadable sections (llvm-objcopy is not installed)");
        elf::parse(&bytes)
    } else {
        ihex::parse(&text).map_err(|e| e.to_string())
    }
    .map_err(|e| {
        let hint = if is_elf || text.trim_start().starts_with(':') {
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
    say!(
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
/// `None` when there is no such tool on `PATH`.
fn elf_to_ihex(elf: &[u8]) -> Result<Option<Vec<u8>>, String> {
    use std::io::Write;

    let mut candidates: Vec<String> = Vec::new();
    if let Some(tool) = std::env::var_os("OPENSDA_OBJCOPY").filter(|s| !s.is_empty()) {
        candidates.push(tool.to_string_lossy().into_owned());
    } else {
        candidates.push("llvm-objcopy".into());
        candidates.extend((14..=30).rev().map(|v| format!("llvm-objcopy-{v}")));
    }
    for tool in &candidates {
        let mut command = Command::new(tool);
        hide_console(&mut command);
        let child = command
            .args(["-O", "ihex", "-", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && candidates.len() > 1 => continue,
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
        say!("Converted ELF to Intel HEX in memory with {tool}");
        return Ok(Some(out.stdout));
    }
    Ok(None)
}

/// Keep a console program from opening a window of its own when it is started
/// by a program without a console. The command line shares its console, so
/// Ctrl-C still reaches the server.
pub fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    if report::current().is_some() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub fn run(a: &Args) -> Result<(), Box<dyn Error>> {
    // Read and check the image before touching the target.
    let image = match &a.cmd {
        Cmd::Flash { file, .. } | Cmd::Verify { file } => Some(load_image(file)?),
        Cmd::Erase { .. } | Cmd::Reset { .. } => None,
    };
    run_image(a, image.as_ref())
}

/// [`run`] with the image already loaded; `flash` and `verify` need one.
pub fn run_image(a: &Args, image: Option<&ihex::Image>) -> Result<(), Box<dyn Error>> {
    report::check()?;
    let (mut client, mut server) = match &a.server {
        Some(addr) => {
            let c = rsp::Client::connect(addr, a.timeout, a.verbose)
                .map_err(|e| format!("cannot use the GDB server at {addr}: {e}"))?;
            (c, None)
        }
        None => connect_or_start(a)?,
    };

    let mut session = || -> Result<(), Box<dyn Error>> {
        match (&a.cmd, image) {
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
                    say!("Target left halted");
                } else {
                    client.detach()?;
                }
                return Ok(());
            }
            _ => return Err("no image was loaded".into()),
        }
        flash::finish(&mut client, a.reset_cmd.as_deref())
            .map_err(|e| format!("{} succeeded, but {e}", a.cmd.name()).into())
    };
    let mut result = session();
    if result.is_err() && report::check().is_err() {
        // Cancelled before anything was written: let the application run on.
        if let Err(e) = flash::finish(&mut client, a.reset_cmd.as_deref()) {
            say!("warning: {e}");
        }
        result = Err(report::Cancelled.into());
    }
    drop(client);
    let tail = if result.is_err() && report::check().is_ok() {
        server.as_ref().map(|s| s.error_context()).unwrap_or_default()
    } else {
        String::new()
    };
    if let Some(s) = server.as_mut() {
        s.stop();
    }
    result.map_err(|e| format!("{e}{tail}"))?;
    say!("Done.");
    Ok(())
}

fn connect_or_start(a: &Args) -> Result<(rsp::Client, Option<Server>), Box<dyn Error>> {
    let addr = format!("127.0.0.1:{}", a.port);
    match rsp::Client::connect(&addr, a.timeout, a.verbose) {
        Ok(c) => {
            say!("Using the GDB server already on {addr}");
            return Ok((c, None));
        }
        Err(rsp::Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
        Err(e) => return Err(format!("cannot use the GDB server at {addr}: {e}").into()),
    }

    let mut server = Server::start(a)?;
    let deadline = Instant::now() + SERVER_START_TIMEOUT;
    loop {
        if let Err(e) = report::check() {
            server.stop();
            return Err(e.into());
        }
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
        say!("Starting {} {}", bin.display(), args.join(" "));

        let mut command = Command::new(&bin);
        hide_console(&mut command);
        if report::current().is_some() {
            command.env("OPENSDA_PROGRESS", "1");
        }
        let mut child = command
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
            let reporter = report::current();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if let Some(r) = &reporter {
                        if let Some(event) = progress_event(&line) {
                            r.emit(event);
                            continue;
                        }
                        r.emit(Event::Server(line.clone()));
                    } else if echo {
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

/// The server's `@progress <phase> <done> <total>` line as an event.
fn progress_event(line: &str) -> Option<Event> {
    let mut words = line.strip_prefix("@progress ")?.split_whitespace();
    let phase = match words.next()? {
        "check" => "Checking flash",
        "erase" => "Erasing",
        "program" => "Programming",
        "verify" => "Checking result",
        other => other,
    };
    let (done, total) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    Some(Event::Progress { phase: phase.to_string(), done, total })
}

/// The server next to this program, or its bare name to search `PATH`.
pub fn default_server_bin() -> PathBuf {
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

    #[test]
    fn server_progress_lines() {
        assert_eq!(
            progress_event("@progress program 16 210"),
            Some(Event::Progress { phase: "Programming".into(), done: 16, total: 210 })
        );
        assert_eq!(progress_event("Programming."), None);
        assert_eq!(progress_event("@progress erase"), None);
    }
}
