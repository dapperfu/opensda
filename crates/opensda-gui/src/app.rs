//! The window.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use opensda::flash::human;
use opensda::job::{default_server_bin, Args, Cmd};
use opensda::report::{Event, Reporter};

use crate::store::{Entry, Outcome, Settings, Store};
use crate::worker::{self, ImageInfo, Link, Msg, Probe, Stamp};

const LOG_LINES: usize = 5000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Normal,
    Server,
    Good,
    Bad,
}

struct Phase {
    name: String,
    done: u64,
    total: u64,
    start: Instant,
    /// Set when the next phase starts or the job ends.
    took: Option<Duration>,
}

struct Job {
    action: &'static str,
    reporter: Reporter,
    start: Instant,
    /// The history entry, completed when the job ends.
    entry: Entry,
    phases: Vec<Phase>,
    /// Past the point where it can be cancelled.
    committed: bool,
}

struct Finished {
    outcome: Outcome,
    text: String,
    phases: Vec<Phase>,
}

enum FileState {
    None,
    Loading,
    Ready(Option<Stamp>, ImageInfo),
    Bad(Option<Stamp>, String),
}

#[derive(PartialEq, Eq)]
enum Tab {
    Log,
    History,
}

#[derive(PartialEq, Eq)]
enum Dialog {
    None,
    ConfirmErase,
    Closing,
}

pub struct App {
    store: Store,
    settings: Settings,
    saved: Settings,
    path_text: String,
    file: FileState,
    last_stat: Instant,
    probes: Option<Result<Vec<Probe>, String>>,
    job: Option<Job>,
    finished: Option<Finished>,
    log: Vec<(Tone, String)>,
    history: Vec<Entry>,
    selected: Option<usize>,
    tab: Tab,
    dialog: Dialog,
    close_when_done: bool,
    picking: bool,
    link: Link,
    rx: Receiver<Msg>,
}

impl App {
    pub fn new(ctx: &egui::Context, store: Store, file: Option<PathBuf>) -> Self {
        let (tx, rx) = channel();
        let mut problems = Vec::new();
        let settings = store.load_settings().unwrap_or_else(|e| {
            problems.push(format!("{e}; using the default settings"));
            Settings::default()
        });
        let history = match store.load_history() {
            Ok((h, bad)) => {
                if bad > 0 {
                    problems.push(format!("{bad} damaged line(s) in the flash history were skipped"));
                }
                h
            }
            Err(e) => {
                problems.push(e);
                Vec::new()
            }
        };
        ctx.set_theme(theme(settings.dark));
        let mut app = App {
            store,
            saved: settings.clone(),
            settings,
            path_text: String::new(),
            file: FileState::None,
            last_stat: Instant::now(),
            probes: None,
            job: None,
            finished: None,
            log: problems.into_iter().map(|p| (Tone::Bad, p)).collect(),
            history,
            selected: None,
            tab: Tab::Log,
            dialog: Dialog::None,
            close_when_done: false,
            picking: false,
            link: Link { tx, ctx: ctx.clone() },
            rx,
        };
        if let Some(f) = file.map(|f| std::path::absolute(&f).unwrap_or(f)).or(app.settings.file.clone()) {
            app.select(f);
        }
        app.find_probes();
        app
    }

    fn server_bin(&self) -> PathBuf {
        match self.settings.server_bin.trim() {
            "" => default_server_bin(),
            path => PathBuf::from(path),
        }
    }

    fn find_probes(&mut self) {
        self.probes = None;
        worker::find_probes(self.server_bin(), self.link.clone());
    }

    fn select(&mut self, file: PathBuf) {
        self.path_text = file.display().to_string();
        self.settings.select(file);
        self.finished = None;
        self.reload();
    }

    fn reload(&mut self) {
        if let Some(f) = &self.settings.file {
            self.file = FileState::Loading;
            worker::load_image(f.clone(), self.link.clone());
        }
    }

    fn say(&mut self, tone: Tone, text: String) {
        if let Some(job) = &mut self.job {
            job.entry.log.extend(text.lines().map(str::to_owned));
        }
        self.log.extend(text.lines().map(|l| (tone, l.to_owned())));
        if self.log.len() > LOG_LINES {
            self.log.drain(..self.log.len() - LOG_LINES);
        }
    }

    fn start(&mut self, cmd: Cmd) {
        if self.job.is_some() {
            return;
        }
        let (action, file) = match &cmd {
            Cmd::Flash { file, .. } => ("Flash", Some(file.clone())),
            Cmd::Verify { file } => ("Verify", Some(file.clone())),
            Cmd::Erase { .. } => ("Erase", None),
            Cmd::Reset { .. } => ("Reset", None),
        };
        // Name a probe only when there is a choice: the server then needs it.
        let probe = match &self.probes {
            Some(Ok(p)) if p.len() > 1 => self.chosen(p),
            Some(Ok(p)) => p.first(),
            _ => None,
        };
        let several = matches!(&self.probes, Some(Ok(p)) if p.len() > 1);
        let args = Args {
            cmd,
            server: None,
            port: self.settings.port,
            device: self.settings.device.trim().to_string(),
            server_bin: Some(self.server_bin()),
            server_args: probe.filter(|_| several).map(|p| format!("-port={}", p.serial)).into_iter().collect(),
            reset_cmd: (self.settings.reset || action == "Reset").then(|| "reset".to_string()),
            timeout: Duration::from_secs(120),
            verbose: false,
        };
        let entry = Entry {
            time: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            action: action.to_string(),
            file,
            bytes: None,
            crc: None,
            device: args.device.clone(),
            probe: probe.map(|p| p.serial.clone()),
            seconds: 0.0,
            outcome: Outcome::Failed,
            error: None,
            log: Vec::new(),
        };
        self.log.clear();
        self.finished = None;
        self.tab = Tab::Log;
        self.job = Some(Job {
            action,
            reporter: worker::start(args, self.link.clone()),
            start: Instant::now(),
            entry,
            phases: Vec::new(),
            committed: false,
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Job(Event::Log(l)) => self.say(Tone::Normal, l),
                Msg::Job(Event::Server(l)) => {
                    let l = l.trim_end();
                    if !l.is_empty() {
                        let tone = if l.contains("PE-ERROR") { Tone::Bad } else { Tone::Server };
                        self.say(tone, l.to_string());
                    }
                }
                Msg::Job(Event::Committed) => {
                    if let Some(j) = &mut self.job {
                        j.committed = true;
                    }
                }
                Msg::Job(Event::Progress { phase, done, total }) => {
                    if let Some(j) = &mut self.job {
                        advance(&mut j.phases, phase, done, total);
                    }
                }
                Msg::JobImage(info) => {
                    if let Some(j) = &mut self.job {
                        j.entry.bytes = Some(info.bytes);
                        j.entry.crc = Some(info.crc);
                    }
                }
                Msg::JobDone(outcome, error) => self.finish(ctx, outcome, error),
                Msg::Image { path, stamp, info } => {
                    if self.settings.file.as_ref() == Some(&path) {
                        self.file = match info {
                            Ok(i) => FileState::Ready(stamp, i),
                            Err(e) => FileState::Bad(stamp, e),
                        };
                    }
                }
                Msg::Probes(p) => self.probes = Some(p),
                Msg::Picked(file) => {
                    self.picking = false;
                    if let Some(f) = file {
                        self.select(f);
                    }
                }
            }
        }
    }

    fn finish(&mut self, ctx: &egui::Context, outcome: Outcome, error: Option<String>) {
        let Some(job) = &self.job else { return };
        let (action, took) = (job.action, job.start.elapsed());
        let (tone, text) = match outcome {
            Outcome::Ok => (Tone::Good, format!("{action} finished in {}", secs(took))),
            Outcome::Cancelled => (Tone::Normal, format!("{action} cancelled; the flash was not changed")),
            Outcome::Failed => (Tone::Bad, format!("{action} failed: {}", error.as_deref().unwrap_or("unknown error"))),
        };
        self.say(tone, text.clone());
        let Some(mut job) = self.job.take() else { return };
        close_last(&mut job.phases);
        job.entry.outcome = outcome;
        job.entry.error = error;
        job.entry.seconds = (took.as_secs_f64() * 10.0).round() / 10.0;
        if let Err(e) = self.store.append(&job.entry) {
            self.say(Tone::Bad, e);
        }
        self.history.push(job.entry);
        // The log repeats the server's output; the headline is its first line.
        let text = text.lines().next().unwrap_or_default().to_string();
        self.finished = Some(Finished { outcome, text, phases: job.phases });
        if self.close_when_done {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if self.dialog == Dialog::Closing {
            self.dialog = Dialog::None;
        }
        // Failures are often a probe that was unplugged.
        if outcome == Outcome::Failed {
            self.find_probes();
        }
    }

    fn chosen<'a>(&self, probes: &'a [Probe]) -> Option<&'a Probe> {
        probes.iter().find(|p| Some(&p.serial) == self.settings.probe.as_ref()).or(probes.first())
    }

    /// Reload the image when the file was rebuilt.
    fn watch_file(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_secs(1));
        if self.last_stat.elapsed() < Duration::from_secs(1) || self.job.is_some() {
            return;
        }
        self.last_stat = Instant::now();
        let known = match &self.file {
            FileState::Ready(s, _) | FileState::Bad(s, _) => *s,
            _ => return,
        };
        if self.settings.file.as_deref().is_some_and(|f| worker::stamp(f) != known) {
            self.reload();
        }
    }

    // -----------------------------------------------------------------
    // Drawing
    // -----------------------------------------------------------------

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("OpenSDA Flasher");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let before = self.settings.dark;
                for (dark, name) in [(Some(true), "Dark"), (Some(false), "Light"), (None, "System")] {
                    ui.selectable_value(&mut self.settings.dark, dark, name);
                }
                if self.settings.dark != before {
                    ui.ctx().set_theme(theme(self.settings.dark));
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label("Probe");
            match &self.probes {
                None => {
                    ui.weak("searching…");
                }
                Some(Ok(p)) if p.is_empty() => {
                    ui.colored_label(bad(ui), "none found — is the board plugged in?");
                }
                Some(Ok(p)) if p.len() == 1 => {
                    ui.colored_label(good(ui), &p[0].name);
                }
                Some(Ok(p)) => {
                    let chosen = self.chosen(p);
                    let mut serial = chosen.map(|c| c.serial.clone());
                    egui::ComboBox::from_id_salt("probe")
                        .selected_text(chosen.map(|c| c.name.clone()).unwrap_or_default())
                        .show_ui(ui, |ui| {
                            for probe in p {
                                ui.selectable_value(&mut serial, Some(probe.serial.clone()), &probe.name);
                            }
                        });
                    self.settings.probe = serial;
                }
                Some(Err(e)) => {
                    let first = e.lines().next().unwrap_or_default().to_string();
                    ui.add(egui::Label::new(RichText::new(first).color(bad(ui))).truncate()).on_hover_text(e);
                }
            }
            let idle = self.job.is_none() && self.probes.is_some();
            if ui.add_enabled(idle, egui::Button::new("Refresh")).clicked() {
                self.find_probes();
            }
        });
    }

    fn file_box(&mut self, ui: &mut egui::Ui) {
        let mut chosen = None;
        ui.horizontal(|ui| {
            ui.label("Build file");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!self.picking, egui::Button::new("Browse…")).clicked() {
                    self.picking = true;
                    worker::pick_file(self.settings.file.clone(), self.link.clone());
                }
                ui.add_enabled_ui(!self.settings.recent.is_empty(), |ui| {
                    ui.menu_button("Recent", |ui| {
                        for f in &self.settings.recent {
                            if ui.button(f.display().to_string()).clicked() {
                                chosen = Some(f.clone());
                                ui.close();
                            }
                        }
                    });
                });
                let edit = egui::TextEdit::singleline(&mut self.path_text)
                    .hint_text("Choose a .hex or .elf file, or drop one here")
                    .desired_width(f32::INFINITY);
                if ui.add(edit).lost_focus() {
                    let typed = self.path_text.trim().trim_matches('"');
                    if !typed.is_empty() && self.settings.file.as_deref() != Some(Path::new(typed)) {
                        chosen = Some(PathBuf::from(typed));
                    }
                }
            });
        });
        match &self.file {
            FileState::None => {
                ui.weak("No file chosen");
            }
            FileState::Loading => {
                ui.weak("Reading…");
            }
            FileState::Bad(_, e) => {
                ui.colored_label(bad(ui), e);
            }
            FileState::Ready(stamp, i) => {
                let (lo, hi) = (i.ranges.first().map_or(0, |r| r.0), i.ranges.last().map_or(0, |r| r.1));
                let built = stamp.map(|(t, _)| {
                    format!("  •  built {}", chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M:%S"))
                });
                ui.label(format!(
                    "{}  •  0x{lo:08X}–0x{hi:08X}  •  CRC-32 {:08X}{}",
                    human(i.bytes),
                    i.crc,
                    built.unwrap_or_default()
                ))
                .on_hover_text(
                    i.ranges
                        .iter()
                        .take(30)
                        .map(|(a, b)| format!("0x{a:08X}–0x{b:08X}  {}", human(b - a)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
        if let Some(f) = chosen {
            self.select(f);
        }
    }

    fn options(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.settings.verify, "Read back and compare after flashing");
            ui.checkbox(&mut self.settings.reset, "Reset and run afterwards");
        });
        ui.collapsing("Advanced", |ui| {
            egui::Grid::new("advanced").num_columns(2).show(ui, |ui| {
                let l = ui.label("Device");
                ui.text_edit_singleline(&mut self.settings.device).labelled_by(l.id);
                ui.end_row();
                let l = ui.label("Server port");
                ui.add(egui::DragValue::new(&mut self.settings.port).range(1..=u16::MAX)).labelled_by(l.id);
                ui.end_row();
                let l = ui.label("Server program");
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings.server_bin)
                        .hint_text(default_server_bin().display().to_string())
                        .desired_width(420.0),
                )
                .labelled_by(l.id);
                ui.end_row();
            });
            ui.weak("Only the MPC5744P can be flashed. A server already listening on the port is used instead of starting one.");
        });
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        let ready = matches!(self.file, FileState::Ready(..));
        let file = self.settings.file.clone().filter(|_| ready);
        ui.horizontal(|ui| {
            if let Some(job) = &self.job {
                let label = if job.reporter.is_cancelled() { "Cancelling…" } else { "Cancel" };
                let can = !job.committed && !job.reporter.is_cancelled();
                let r = ui
                    .add_enabled(can, egui::Button::new(label).min_size([110.0, 32.0].into()))
                    .on_disabled_hover_text("The flash is being changed; stopping now would leave the board without a working application.");
                if r.clicked() {
                    job.reporter.cancel();
                }
                if job.committed {
                    ui.label("Do not unplug the board.");
                }
                return;
            }
            let flash = egui::Button::new(RichText::new("Flash").strong().size(16.0).color(Color32::WHITE))
                .fill(Color32::from_rgb(0x1F, 0x6F, 0xC4))
                .min_size([110.0, 32.0].into());
            if ui
                .add_enabled(file.is_some(), flash)
                .on_hover_text("Erases the whole code flash, then programs this file")
                .on_disabled_hover_text("Choose a build file first")
                .clicked()
            {
                if let Some(file) = file.clone() {
                    self.start(Cmd::Flash { file, verify: self.settings.verify });
                }
            }
            let button = |text: &str| egui::Button::new(text.to_string()).min_size([80.0, 32.0].into());
            if ui
                .add_enabled(file.is_some(), button("Verify"))
                .on_hover_text("Compares the board with this file; writes nothing")
                .clicked()
            {
                if let Some(file) = file {
                    self.start(Cmd::Verify { file });
                }
            }
            if ui.add(button("Reset")).on_hover_text("Resets the board and lets it run").clicked() {
                self.start(Cmd::Reset { halt: false });
            }
            if ui.add(button("Erase…")).clicked() {
                self.dialog = Dialog::ConfirmErase;
            }
            ui.weak("Flashing replaces everything in code flash.");
        });
    }

    fn progress(&mut self, ui: &mut egui::Ui) {
        let (phases, headline, color, fraction) = if let Some(job) = &self.job {
            // Keeps the clock and the moving bar going.
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            let (text, fraction) = match job.phases.last() {
                None => ("Connecting".to_string(), None),
                Some(p) if p.total == 0 => (p.name.clone(), None),
                Some(p) => {
                    let f = p.done as f32 / p.total as f32;
                    (format!("{} {:.0}%", p.name, f * 100.0), Some(f))
                }
            };
            let text = format!("{}: {text}  •  {}", job.action, secs(job.start.elapsed()));
            (&job.phases, text, ui.visuals().text_color(), fraction)
        } else if let Some(f) = &self.finished {
            let (color, fraction) = match f.outcome {
                Outcome::Ok => (good(ui), 1.0),
                Outcome::Failed => (bad(ui), 0.0),
                Outcome::Cancelled => (ui.visuals().text_color(), 0.0),
            };
            (&f.phases, f.text.clone(), color, Some(fraction))
        } else {
            (const { &Vec::new() }, "Ready".to_string(), ui.visuals().weak_text_color(), Some(0.0))
        };
        ui.add(egui::Label::new(RichText::new(headline).color(color).strong()).truncate());
        bar(ui, fraction, if self.finished.is_some() { color } else { Color32::from_rgb(0x1F, 0x6F, 0xC4) });
        ui.horizontal_wrapped(|ui| {
            if phases.is_empty() {
                ui.weak(" ");
            }
            for p in phases {
                let took = p.took.unwrap_or_else(|| p.start.elapsed());
                let text = format!("{} {}", p.name, secs(took));
                if p.took.is_some() {
                    ui.weak(format!("{text}  ›"));
                } else {
                    ui.strong(text);
                }
            }
        });
    }

    fn log_tab(&mut self, ui: &mut egui::Ui) {
        if self.log.is_empty() {
            ui.weak("Messages from the flash tool and the server appear here.");
            return;
        }
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both().auto_shrink(false).stick_to_bottom(true).show_rows(ui, row, self.log.len(), |ui, rows| {
            for (tone, line) in &self.log[rows] {
                let color = match tone {
                    Tone::Normal => ui.visuals().text_color(),
                    Tone::Server => ui.visuals().weak_text_color(),
                    Tone::Good => good(ui),
                    Tone::Bad => bad(ui),
                };
                ui.add(egui::Label::new(RichText::new(line).monospace().color(color)).extend());
            }
        });
    }

    fn history_tab(&mut self, ui: &mut egui::Ui) {
        if self.history.is_empty() {
            ui.weak("Every flash, verify, erase and reset is recorded here.");
            return;
        }
        let mut reuse = None;
        if let Some(e) = self.selected.and_then(|i| self.history.get(i)) {
            egui::Panel::bottom("entry").resizable(true).default_size(170.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("{} on {}", e.action, e.device));
                    if let Some(p) = &e.probe {
                        ui.weak(format!("probe {p}"));
                    }
                    if ui.button("Copy log").clicked() {
                        ui.ctx().copy_text(e.log.join("\n"));
                    }
                    if let Some(f) = &e.file {
                        if ui.add_enabled(self.job.is_none(), egui::Button::new("Use this file")).clicked() {
                            reuse = Some(f.clone());
                        }
                    }
                });
                if let Some(f) = &e.file {
                    ui.weak(f.display().to_string());
                }
                egui::ScrollArea::both().auto_shrink(false).id_salt("entry log").show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(e.log.join("\n")).monospace()).extend());
                });
            });
        }
        egui::ScrollArea::both().auto_shrink(false).id_salt("history").show(ui, |ui| {
            egui::Grid::new("history").num_columns(7).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in ["Time", "Result", "Action", "File", "Size", "CRC-32", "Took"] {
                    ui.strong(h);
                }
                ui.end_row();
                for (i, e) in self.history.iter().enumerate().rev() {
                    let time = e.time.get(..19).unwrap_or(&e.time).replace('T', " ");
                    if ui.selectable_label(self.selected == Some(i), time).clicked() {
                        self.selected = if self.selected == Some(i) { None } else { Some(i) };
                    }
                    match e.outcome {
                        Outcome::Ok => ui.colored_label(good(ui), "OK"),
                        Outcome::Failed => ui.colored_label(bad(ui), "Failed").on_hover_text(e.error.as_deref().unwrap_or("")),
                        Outcome::Cancelled => ui.weak("Cancelled"),
                    };
                    ui.label(&e.action);
                    match &e.file {
                        Some(f) => {
                            let name = f.file_name().unwrap_or(f.as_os_str()).to_string_lossy();
                            ui.label(name).on_hover_text(f.display().to_string())
                        }
                        None => ui.weak("–"),
                    };
                    ui.label(e.bytes.map(human).unwrap_or_default());
                    ui.monospace(e.crc.map(|c| format!("{c:08X}")).unwrap_or_default());
                    ui.label(format!("{:.1} s", e.seconds));
                    ui.end_row();
                }
            });
        });
        if let Some(f) = reuse {
            self.select(f);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && self.job.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dialog = Dialog::Closing;
        }
        match self.dialog {
            Dialog::None => {}
            Dialog::ConfirmErase => {
                let mut go = false;
                let r = egui::Modal::new(egui::Id::unique("erase")).show(ctx, |ui| {
                    ui.set_max_width(380.0);
                    ui.heading("Erase all code flash?");
                    ui.label("The board will have no application until you flash one again. This takes about 5 minutes and cannot be stopped once it starts.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        go = ui.button("Erase code flash").clicked();
                        go || ui.button("Keep it").clicked()
                    })
                    .inner
                });
                if r.inner || r.should_close() {
                    self.dialog = Dialog::None;
                }
                if go {
                    self.start(Cmd::Erase { ranges: Vec::new(), full_check: false });
                }
            }
            Dialog::Closing => {
                let r = egui::Modal::new(egui::Id::unique("closing")).show(ctx, |ui| {
                    ui.set_max_width(380.0);
                    ui.heading("Still working on the board");
                    ui.label("Closing now could leave the board without a working application.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Close when finished").clicked() {
                            self.close_when_done = true;
                            return true;
                        }
                        if ui.button("Stay open").clicked() {
                            self.close_when_done = false;
                            return true;
                        }
                        false
                    })
                    .inner
                });
                if r.inner || r.should_close() {
                    self.dialog = Dialog::None;
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Also runs while the window is minimised.
        self.receive(ctx);
        self.watch_file(ctx);
        if self.settings != self.saved {
            self.saved = self.settings.clone();
            if let Err(e) = self.store.save_settings(&self.settings) {
                self.say(Tone::Bad, e);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(f) = dropped.filter(|_| self.job.is_none()) {
            self.select(f);
        }
        egui::Panel::top("controls").show(ui, |ui| {
            ui.add_space(6.0);
            self.header(ui);
            ui.separator();
            ui.add_enabled_ui(self.job.is_none(), |ui| {
                self.file_box(ui);
                ui.add_space(4.0);
                self.options(ui);
            });
            ui.add_space(6.0);
            self.actions(ui);
            ui.add_space(6.0);
            self.progress(ui);
            ui.add_space(6.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Log, "Log");
                ui.selectable_value(&mut self.tab, Tab::History, format!("History ({})", self.history.len()));
                if self.tab == Tab::Log && !self.log.is_empty() && ui.button("Copy log").clicked() {
                    let text: Vec<&str> = self.log.iter().map(|(_, l)| l.as_str()).collect();
                    ctx.copy_text(text.join("\n"));
                }
            });
            ui.separator();
            match self.tab {
                Tab::Log => self.log_tab(ui),
                Tab::History => self.history_tab(ui),
            }
        });
        self.dialogs(&ctx);
    }
}

fn theme(dark: Option<bool>) -> egui::ThemePreference {
    match dark {
        None => egui::ThemePreference::System,
        Some(true) => egui::ThemePreference::Dark,
        Some(false) => egui::ThemePreference::Light,
    }
}

fn close_last(phases: &mut [Phase]) {
    if let Some(p) = phases.last_mut() {
        p.took.get_or_insert(p.start.elapsed());
    }
}

/// Apply a progress report, starting a new phase when its name changes.
fn advance(phases: &mut Vec<Phase>, name: String, done: u64, total: u64) {
    match phases.last_mut() {
        Some(p) if p.name == name => (p.done, p.total) = (done.min(total), total),
        _ => {
            close_last(phases);
            phases.push(Phase { name, done: done.min(total), total, start: Instant::now(), took: None });
        }
    }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 {
        format!("{s:.1} s")
    } else {
        format!("{}:{:02} min", d.as_secs() / 60, d.as_secs() % 60)
    }
}

fn good(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(0x5F, 0xCB, 0x7A) } else { Color32::from_rgb(0x1B, 0x7A, 0x35) }
}

fn bad(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(0xFF, 0x7B, 0x72) } else { Color32::from_rgb(0xB3, 0x26, 0x1E) }
}

/// A progress bar; `None` slides a block to show work of unknown length.
fn bar(ui: &mut egui::Ui, fraction: Option<f32>, color: Color32) {
    let (rect, response) = ui.allocate_exact_size([ui.available_width(), 14.0].into(), egui::Sense::hover());
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, "Progress");
        info.value = fraction.map(|f| (f * 100.0) as f64);
        info
    });
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    let (from, to) = match fraction {
        Some(f) => (0.0, f),
        None => {
            let t = (ui.input(|i| i.time) * 0.5).fract() as f32 * 1.25;
            (t - 0.25, t)
        }
    };
    if to > from {
        let x = |f: f32| rect.left() + rect.width() * f.clamp(0.0, 1.0);
        painter.rect_filled(egui::Rect::from_x_y_ranges(x(from)..=x(to), rect.y_range()), 4.0, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{entry, temp_store};
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;

    const HEX: &str = ":0200000400FA00\n:0400000001020304F2\n:00000001FF\n";

    fn harness(name: &str, file: Option<PathBuf>, entries: &[Entry]) -> Harness<'static, App> {
        let store = temp_store(name);
        // A server that does not exist: tests never reach a real board.
        store.save_settings(&Settings { server_bin: "no-such-server".into(), port: 1, ..Default::default() }).unwrap();
        for e in entries {
            store.append(e).unwrap();
        }
        let mut builder = Harness::builder().with_size([900.0, 720.0]).with_theme(egui::Theme::Dark);
        if std::env::var_os("OPENSDA_GUI_SHOTS").is_some() {
            builder = builder.wgpu();
        }
        builder.build_eframe(move |cc| App::new(&cc.egui_ctx, store, file))
    }

    /// Step until `done`, for results that come from other threads.
    fn wait(h: &mut Harness<'static, App>, done: impl Fn(&App) -> bool) {
        let limit = Instant::now() + Duration::from_secs(20);
        while !done(h.state()) {
            assert!(Instant::now() < limit, "timed out");
            std::thread::sleep(Duration::from_millis(10));
            h.step();
        }
        // Clicks go to where things are; let the layout settle first.
        h.run_steps(3);
    }

    /// Save a picture when `OPENSDA_GUI_SHOTS` names a directory.
    fn shot(h: &mut Harness<'static, App>, name: &str) {
        if let Some(dir) = std::env::var_os("OPENSDA_GUI_SHOTS") {
            h.render().unwrap().save(Path::new(&dir).join(format!("{name}.png"))).unwrap();
        }
    }

    fn hex_file(name: &str) -> PathBuf {
        let f = std::env::temp_dir().join(format!("opensda-gui-{}-{name}.hex", std::process::id()));
        std::fs::write(&f, HEX).unwrap();
        f
    }

    #[test]
    fn phases_follow_the_reports() {
        let mut p = Vec::new();
        advance(&mut p, "Sending".into(), 0, 10);
        advance(&mut p, "Sending".into(), 12, 10);
        advance(&mut p, "Erasing".into(), 0, 0);
        assert_eq!((p.len(), p[0].done), (2, 10));
        assert!(p[0].took.is_some() && p[1].took.is_none());
    }

    #[test]
    fn a_failed_flash_is_shown_and_recorded() {
        let file = hex_file("failed");
        let mut h = harness("failed", Some(file.clone()), &[]);
        wait(&mut h, |a| matches!(a.file, FileState::Ready(..)) && a.probes.is_some());
        shot(&mut h, "ready");
        h.get_by_label("Flash").click();
        h.step();
        h.step();
        wait(&mut h, |a| a.finished.is_some());
        let e = h.state().history.last().unwrap().clone();
        assert_eq!((e.outcome, e.action.as_str(), e.bytes), (Outcome::Failed, "Flash", Some(4)));
        assert!(e.error.unwrap().contains("no-such-server"));
        assert_eq!(h.state().store.load_history().unwrap().0.len(), 1);
        shot(&mut h, "failed");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn a_rebuilt_file_is_read_again() {
        let file = hex_file("rebuilt");
        let mut h = harness("rebuilt", Some(file.clone()), &[]);
        wait(&mut h, |a| matches!(a.file, FileState::Ready(..)));
        std::fs::write(&file, "not hex at all").unwrap();
        wait(&mut h, |a| matches!(a.file, FileState::Bad(..)));
        std::fs::write(&file, HEX).unwrap();
        wait(&mut h, |a| matches!(a.file, FileState::Ready(..)));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn erase_asks_first() {
        let mut h = harness("erase", None, &[]);
        wait(&mut h, |a| a.probes.is_some());
        h.get_by_label("Erase…").click();
        h.run_steps(3);
        shot(&mut h, "erase");
        assert!(h.state().job.is_none());
        h.get_by_label("Keep it").click();
        h.run_steps(3);
        assert!(h.state().job.is_none() && h.state().dialog == Dialog::None);
    }

    #[test]
    fn a_running_job_shows_progress_and_locks_cancel_once_committed() {
        let mut h = harness("running", None, &[]);
        wait(&mut h, |a| a.probes.is_some());
        let app = h.state_mut();
        app.job = Some(Job {
            action: "Flash",
            reporter: Reporter::new(|_| {}),
            start: Instant::now(),
            entry: entry("Flash", Outcome::Failed),
            phases: Vec::new(),
            committed: false,
        });
        let send = |a: &App, e: Event| a.link.tx.send(Msg::Job(e)).unwrap();
        let progress = |p: &str, done, total| Event::Progress { phase: p.into(), done, total };
        send(app, progress("Sending", 10, 10));
        send(app, progress("Erasing", 0, 0));
        send(app, progress("Programming", 42, 100));
        send(app, Event::Server("PE-ERROR: example".into()));
        h.run_steps(3);
        assert!(h.query_by_label_contains("Programming 42%").is_some());
        assert!(h.query_by_label("Do not unplug the board.").is_none());
        send(h.state(), Event::Committed);
        h.run_steps(3);
        assert!(h.query_by_label("Do not unplug the board.").is_some());
        shot(&mut h, "running");
        h.get_by_label("Cancel").click();
        h.run_steps(3);
        assert!(!h.state().job.as_ref().unwrap().reporter.is_cancelled());
    }

    #[test]
    fn history_lists_entries_and_shows_a_log() {
        let entries = [entry("Flash", Outcome::Ok), entry("Verify", Outcome::Cancelled), entry("Erase", Outcome::Failed)];
        let mut h = harness("history-tab", None, &entries);
        wait(&mut h, |a| a.probes.is_some());
        h.get_by_label("History (3)").click();
        h.run_steps(3);
        h.state_mut().selected = Some(0);
        h.run_steps(3);
        assert!(h.query_by_label_contains("line two").is_some());
        shot(&mut h, "history");
        h.get_by_label("Use this file").click();
        h.run_steps(3);
        assert_eq!(h.state().settings.file.as_deref(), Some(Path::new("C:/build/app.hex")));
    }

    /// Clicks through reset, verify and flash on a connected board. Set
    /// `OPENSDA_GUI_BOARD_IMAGE` to the image the board already holds and
    /// `OPENSDA_SERVER` to the server: the flash is only tried once verify has
    /// passed, so the server finds nothing to change and erases nothing.
    /// With `OPENSDA_GUI_BOARD_ERASE` set, it then erases all code flash (about
    /// 5 minutes) and programs the image again.
    #[test]
    #[ignore = "needs a board"]
    fn on_a_board() {
        let image = PathBuf::from(std::env::var_os("OPENSDA_GUI_BOARD_IMAGE").expect("OPENSDA_GUI_BOARD_IMAGE"));
        let server = std::env::var("OPENSDA_SERVER").expect("OPENSDA_SERVER");
        let mut h = harness("board", Some(image), &[]);
        h.state_mut().settings.server_bin = server;
        h.state_mut().settings.port = opensda::job::DEFAULT_PORT;
        h.state_mut().find_probes();
        wait(&mut h, |a| matches!(a.file, FileState::Ready(..)) && matches!(&a.probes, Some(Ok(p)) if !p.is_empty()));
        let mut buttons = vec!["Reset", "Verify", "Flash"];
        let erase = std::env::var_os("OPENSDA_GUI_BOARD_ERASE").is_some();
        if erase {
            buttons.extend(["Erase…", "Flash", "Verify"]);
        }
        for (i, button) in buttons.into_iter().enumerate() {
            h.get_by_label(button).click();
            h.run_steps(3);
            if button == "Erase…" {
                h.get_by_label("Erase code flash").click();
                h.run_steps(3);
            }
            assert!(h.state().job.is_some());
            let limit = Instant::now() + Duration::from_secs(900);
            let mut percents = std::collections::BTreeMap::<String, Vec<u64>>::new();
            while let Some(job) = &h.state().job {
                assert!(Instant::now() < limit, "{button} timed out");
                if let Some(p) = job.phases.last().filter(|p| p.total > 0) {
                    let seen = percents.entry(p.name.clone()).or_default();
                    let now = p.done * 100 / p.total;
                    if seen.last() != Some(&now) {
                        seen.push(now);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
                h.step();
            }
            println!("== step {i}, percentages shown: {percents:?}");
            h.run_steps(3);
            shot(&mut h, &format!("board-{button}"));
            let e = h.state().history.last().unwrap();
            println!("== {button}: {:?} in {} s", e.outcome, e.seconds);
            for p in &h.state().finished.as_ref().unwrap().phases {
                println!("   {} {}/{} {}", p.name, p.done, p.total, secs(p.took.unwrap()));
            }
            println!("{}", e.log.join("\n"));
            assert_eq!(e.outcome, Outcome::Ok);
        }
    }
}
