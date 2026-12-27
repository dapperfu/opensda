//! Everything slow, on threads of its own: jobs, image loading, probe search
//! and the file dialog. Results come back to the window as [`Msg`]s.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::SystemTime;

use eframe::egui;
use opensda::ihex::Image;
use opensda::job::{self, Args, Cmd};
use opensda::report::{Event, Reporter};
use opensda::rsp::gdb_crc32;

use crate::store::Outcome;

/// Changes when a file is rebuilt: its modification time and size.
pub type Stamp = (SystemTime, u64);

pub fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageInfo {
    pub bytes: u64,
    /// Address ranges `[start, end)`.
    pub ranges: Vec<(u64, u64)>,
    pub crc: u32,
}

impl ImageInfo {
    fn new(image: &Image) -> Self {
        let mut crc = 0xffff_ffff;
        for s in &image.segments {
            crc = gdb_crc32(&s.addr.to_be_bytes(), crc);
            crc = gdb_crc32(&s.data, crc);
        }
        ImageInfo {
            bytes: image.total_bytes() as u64,
            ranges: image.segments.iter().map(|s| (s.addr as u64, s.end())).collect(),
            crc,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub serial: String,
    pub name: String,
}

pub enum Msg {
    Job(Event),
    /// The image the running job uses.
    JobImage(ImageInfo),
    JobDone(Outcome, Option<String>),
    Image { path: PathBuf, stamp: Option<Stamp>, info: Result<ImageInfo, String> },
    Probes(Result<Vec<Probe>, String>),
    Picked(Option<PathBuf>),
}

/// Sends messages to the window and wakes it up.
#[derive(Clone)]
pub struct Link {
    pub tx: Sender<Msg>,
    pub ctx: egui::Context,
}

impl Link {
    fn send(&self, msg: Msg) {
        // Fails only when the window is gone.
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

fn quiet() -> Reporter {
    Reporter::new(|_| {})
}

/// Run `f`, turning a panic into an error so the window never waits forever.
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| {
        let text = p
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| p.downcast_ref::<&str>().copied())
            .unwrap_or("unknown");
        Err(format!("internal error: {text}"))
    })
}

/// Start a job. The returned reporter cancels it.
pub fn start(args: Args, link: Link) -> Reporter {
    let to = link.clone();
    let reporter = Reporter::new(move |e| to.send(Msg::Job(e)));
    let handle = reporter.clone();
    std::thread::spawn(move || {
        let result = guarded(|| {
            reporter.run(|| {
                let image = match &args.cmd {
                    Cmd::Flash { file, .. } | Cmd::Verify { file } => {
                        let image = job::load_image(file).map_err(|e| e.to_string())?;
                        link.send(Msg::JobImage(ImageInfo::new(&image)));
                        Some(image)
                    }
                    _ => None,
                };
                job::run_image(&args, image.as_ref()).map_err(|e| e.to_string())
            })
        });
        link.send(match result {
            Ok(()) => Msg::JobDone(Outcome::Ok, None),
            Err(_) if reporter.is_cancelled() => Msg::JobDone(Outcome::Cancelled, None),
            Err(e) => Msg::JobDone(Outcome::Failed, Some(e)),
        });
    });
    handle
}

pub fn load_image(path: PathBuf, link: Link) {
    std::thread::spawn(move || {
        let stamp = stamp(&path);
        let info = guarded(|| {
            quiet().run(|| job::load_image(&path)).map(|i| ImageInfo::new(&i)).map_err(|e| e.to_string())
        });
        link.send(Msg::Image { path, stamp, info });
    });
}

pub fn find_probes(server: PathBuf, link: Link) {
    std::thread::spawn(move || {
        let result = guarded(|| {
            let mut command = Command::new(&server);
            command.arg("-showhardware").stdin(Stdio::null());
            quiet().run(|| job::hide_console(&mut command));
            let out = command.output().map_err(|e| format!("cannot start {}: {e}", server.display()))?;
            let probes = parse_probes(&String::from_utf8_lossy(&out.stdout));
            // With no probe, the server explains itself on stderr.
            let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if probes.is_empty() && !why.is_empty() { Err(why) } else { Ok(probes) }
        });
        link.send(Msg::Probes(result));
    });
}

/// Lines such as
/// `-INTERFACE=OPENSDA  -PORT=51746E56  ; USB1 : OpenSDA (51746E56)[PortNum=181]`.
/// Each probe is listed again by its USB number, marked `[DUPLICATE]`.
fn parse_probes(text: &str) -> Vec<Probe> {
    text.lines()
        .filter(|l| !l.contains("[DUPLICATE]"))
        .filter_map(|l| {
            let (args, name) = l.split_once(';')?;
            let serial = args.split_whitespace().find_map(|w| w.strip_prefix("-PORT="))?;
            let name = name.split('[').next()?.trim();
            Some(Probe { serial: serial.to_string(), name: name.to_string() })
        })
        .collect()
}

pub fn pick_file(start: Option<PathBuf>, link: Link) {
    std::thread::spawn(move || {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Choose a build file")
            .add_filter("Build files (HEX, ELF)", &["hex", "ihex", "ihx", "elf", "axf", "out"])
            .add_filter("All files", &["*"]);
        if let Some(dir) = start.as_deref().and_then(Path::parent).filter(|d| d.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        link.send(Msg::Picked(dialog.pick_file()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_from_the_server_listing() {
        let text = "Command line arguments: -showhardware \n\
            -INTERFACE=OPENSDA        -PORT=51746E56                 ; USB1 : OpenSDA (51746E56)[PortNum=181]\n\
            -INTERFACE=OPENSDA        -PORT=USB1                     ; USB1 : OpenSDA (51746E56)[PortNum=181][DUPLICATE]\n";
        assert_eq!(
            parse_probes(text),
            [Probe { serial: "51746E56".into(), name: "USB1 : OpenSDA (51746E56)".into() }]
        );
        assert!(parse_probes("No hardware").is_empty());
    }

    #[test]
    fn a_panic_becomes_an_error() {
        let e = guarded::<()>(|| panic!("boom {}", 1)).unwrap_err();
        assert_eq!(e, "internal error: boom 1");
    }
}
