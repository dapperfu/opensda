//! Settings and the flash history, kept in the user's data directory.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use opensda::job::{DEFAULT_DEVICE, DEFAULT_PORT};
use serde::{Deserialize, Serialize};

const RECENT_FILES: usize = 10;

/// `$OPENSDA_GUI_DATA`, else `%APPDATA%\opensda` on Windows and
/// `$XDG_DATA_HOME/opensda` or `~/.local/share/opensda` elsewhere.
pub fn data_dir() -> PathBuf {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("OPENSDA_GUI_DATA") {
        return dir;
    }
    let base = if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_DATA_HOME").or_else(|| var("HOME").map(|h| h.join(".local/share")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("opensda")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub file: Option<PathBuf>,
    pub recent: Vec<PathBuf>,
    pub verify: bool,
    pub reset: bool,
    pub device: String,
    pub port: u16,
    /// Serial number of the probe to use when several are connected.
    pub probe: Option<String>,
    /// Server program; empty means the one next to this program.
    pub server_bin: String,
    /// `None` follows the system.
    pub dark: Option<bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            file: None,
            recent: Vec::new(),
            verify: true,
            reset: true,
            device: DEFAULT_DEVICE.to_string(),
            port: DEFAULT_PORT,
            probe: None,
            server_bin: String::new(),
            dark: None,
        }
    }
}

impl Settings {
    /// Select `file` and put it first in the recent list.
    pub fn select(&mut self, file: PathBuf) {
        self.recent.retain(|f| *f != file);
        self.recent.insert(0, file.clone());
        self.recent.truncate(RECENT_FILES);
        self.file = Some(file);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Failed,
    Cancelled,
}

/// One finished job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Local start time, RFC 3339.
    pub time: String,
    pub action: String,
    pub file: Option<PathBuf>,
    /// Bytes in the image and its CRC-32, when one was loaded.
    pub bytes: Option<u64>,
    pub crc: Option<u32>,
    pub device: String,
    pub probe: Option<String>,
    pub seconds: f64,
    pub outcome: Outcome,
    pub error: Option<String>,
    pub log: Vec<String>,
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Store { dir }
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("flash-history.jsonl")
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("gui-settings.json")
    }

    /// The saved settings, or defaults when there are none.
    pub fn load_settings(&self) -> Result<Settings, String> {
        let path = self.settings_path();
        match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("cannot read {}: {e}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        let path = self.settings_path();
        // Replace the file in one step, so a crash cannot leave half of it.
        let tmp = path.with_extension("json.tmp");
        fs::create_dir_all(&self.dir)
            .and_then(|()| fs::write(&tmp, serde_json::to_vec_pretty(settings).unwrap_or_default()))
            .and_then(|()| fs::rename(&tmp, &path))
            .map_err(|e| format!("cannot save {}: {e}", path.display()))
    }

    /// Every readable entry, oldest first, and how many lines were not.
    pub fn load_history(&self) -> Result<(Vec<Entry>, usize), String> {
        let path = self.history_path();
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let mut bad = 0;
        let entries = bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.trim_ascii().is_empty())
            .filter_map(|l| serde_json::from_slice(l).map_err(|_| bad += 1).ok())
            .collect();
        Ok((entries, bad))
    }

    pub fn append(&self, entry: &Entry) -> Result<(), String> {
        let path = self.history_path();
        append_line(&path, &serde_json::to_string(entry).unwrap_or_default())
            .map_err(|e| format!("cannot save the flash history {}: {e}", path.display()))
    }
}

fn append_line(path: &Path, line: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let mut text = format!("{line}\n");
    if f.metadata()?.len() > 0 {
        // Do not continue a line that a crash cut short.
        let mut last = [0];
        f.seek(SeekFrom::End(-1))?;
        f.read_exact(&mut last)?;
        if last != *b"\n" {
            text.insert(0, '\n');
        }
    }
    f.write_all(text.as_bytes())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A new empty directory for one test.
    pub fn temp_store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("opensda-gui-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Store::new(dir)
    }

    pub fn entry(action: &str, outcome: Outcome) -> Entry {
        Entry {
            time: "2026-12-27T10:20:30+01:00".into(),
            action: action.into(),
            file: Some("C:/build/app.hex".into()),
            bytes: Some(27840),
            crc: Some(0x1234_ABCD),
            device: "MPC5744P".into(),
            probe: Some("51746E56".into()),
            seconds: 16.2,
            outcome,
            error: (outcome == Outcome::Failed).then(|| "no probe".into()),
            log: vec!["line one".into(), "line two".into()],
        }
    }

    #[test]
    fn history_survives_a_line_cut_short() {
        let s = temp_store("history");
        assert_eq!(s.load_history().unwrap(), (vec![], 0));
        let (a, b) = (entry("Flash", Outcome::Ok), entry("Erase", Outcome::Failed));
        s.append(&a).unwrap();
        let mut f = fs::OpenOptions::new().append(true).open(s.history_path()).unwrap();
        f.write_all(b"{\"time\":\"2026").unwrap();
        drop(f);
        s.append(&b).unwrap();
        assert_eq!(s.load_history().unwrap(), (vec![a, b], 1));
        fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn settings_round_trip_and_default() {
        let s = temp_store("settings");
        assert_eq!(s.load_settings().unwrap(), Settings::default());
        let mut set = Settings { verify: false, ..Default::default() };
        for i in 0..12 {
            set.select(format!("{i}.hex").into());
        }
        set.select("5.hex".into());
        assert_eq!(set.recent.len(), RECENT_FILES);
        assert_eq!(set.recent[0], Path::new("5.hex"));
        s.save_settings(&set).unwrap();
        s.save_settings(&set).unwrap();
        assert_eq!(s.load_settings().unwrap(), set);
        // A file from an older version may lack newer fields.
        fs::write(s.settings_path(), b"{\"port\": 7300}").unwrap();
        assert_eq!(s.load_settings().unwrap().port, 7300);
        fs::write(s.settings_path(), b"{").unwrap();
        assert!(s.load_settings().is_err());
        fs::remove_dir_all(&s.dir).unwrap();
    }
}
