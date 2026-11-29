//! Per-user settings, stored as JSON in `%APPDATA%\SnapshotManager\settings.json`.
//!
//! Only the vCenter host names and the snapshot table's column widths are kept. Credentials and the
//! "accept untrusted certificates" choice are deliberately never stored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use miniserde::{Deserialize, Serialize, json};

const DIR_NAME: &str = "SnapshotManager";
const FILE_NAME: &str = "settings.json";
const FORMAT_VERSION: u32 = 1;

/// Column widths outside this range (logical pixels) are ignored when loading.
pub const COLUMN_WIDTH_RANGE: std::ops::RangeInclusive<u32> = 30..=2000;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Normalized vCenter host names, in the order the user gave them.
    pub vcenters: Vec<String>,
    /// Snapshot table column widths in logical pixels, keyed by column name.
    pub columns: BTreeMap<String, u32>,
}

/// On-disk shape. Fields are optional so older/newer files still load.
#[derive(Serialize, Deserialize)]
struct FileFormat {
    version: Option<u32>,
    vcenters: Option<Vec<String>>,
    columns: Option<BTreeMap<String, u32>>,
}

/// `%APPDATA%\SnapshotManager\settings.json`, or `None` if `%APPDATA%` isn't set.
pub fn path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(appdata).join(DIR_NAME).join(FILE_NAME))
}

impl Settings {
    /// Load the user's settings. A missing or unreadable file gives defaults (logged).
    pub fn load() -> Self {
        match path() {
            Some(p) => Self::load_from(&p),
            None => {
                log::warn!("APPDATA is not set; settings won't be remembered");
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let p = path().ok_or("APPDATA is not set")?;
        self.save_to(&p)
    }

    fn load_from(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                log::warn!("could not read {}: {e}", path.display());
                return Self::default();
            }
        };
        match json::from_str::<FileFormat>(&text) {
            Ok(f) => {
                let mut s = Self::default();
                s.remember(&f.vcenters.unwrap_or_default(), false);
                s.columns = f.columns.unwrap_or_default();
                s.columns.retain(|_, w| COLUMN_WIDTH_RANGE.contains(w));
                s
            }
            Err(_) => {
                log::warn!("{} is not valid settings JSON; ignoring it", path.display());
                Self::default()
            }
        }
    }

    /// Write via a temporary file and rename, so a crash mid-write can't leave a truncated file.
    fn save_to(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().ok_or("invalid settings path")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        let body = json::to_string(&FileFormat {
            version: Some(FORMAT_VERSION),
            vcenters: Some(self.vcenters.clone()),
            columns: Some(self.columns.clone()),
        });
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("could not replace {}: {e}", path.display()))
    }

    /// Update the remembered hosts. `replace` = the user typed the complete list (login page);
    /// otherwise the hosts are added to the end (the "Add vCenter" dialog). Hosts are normalized
    /// and de-duplicated. Returns true if anything changed.
    pub fn remember(&mut self, hosts: &[String], replace: bool) -> bool {
        let mut list = if replace { Vec::new() } else { self.vcenters.clone() };
        for h in hosts {
            let h = crate::vcenter::normalize_host(h);
            if !h.is_empty() && !list.contains(&h) {
                list.push(h);
            }
        }
        let changed = list != self.vcenters;
        self.vcenters = list;
        changed
    }

    /// The remembered hosts as the login field shows them.
    pub fn hosts_field(&self) -> String {
        self.vcenters.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("snapshot-manager-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(DIR_NAME).join(FILE_NAME)
    }

    fn hosts(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn round_trips_and_creates_folder() {
        let p = scratch("roundtrip");
        let mut s = Settings::default();
        s.remember(&hosts(&["vc1.example.com", "VC2.example.com"]), true);
        s.columns.insert("vm".into(), 300);
        s.columns.insert("tags".into(), 5); // out of range: dropped on load
        s.save_to(&p).unwrap();
        assert!(p.exists());
        assert!(!p.with_extension("json.tmp").exists());
        let loaded = Settings::load_from(&p);
        assert_eq!(loaded.vcenters, ["vc1.example.com", "vc2.example.com"]);
        assert_eq!(loaded.columns.into_iter().collect::<Vec<_>>(), [("vm".to_string(), 300)]);
        let _ = std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn missing_or_corrupt_file_gives_defaults() {
        let p = scratch("corrupt");
        assert_eq!(Settings::load_from(&p), Settings::default());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "{not json").unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
        // Unknown fields and a missing list are tolerated.
        std::fs::write(&p, r#"{"version":9,"future":true}"#).unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
        let _ = std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn remember_replaces_or_appends() {
        let mut s = Settings::default();
        assert!(s.remember(&hosts(&["vc1", "https://VC2/ui", "vc1"]), true));
        assert_eq!(s.vcenters, ["vc1", "vc2"]);
        // Add dialog: appended, existing ones not duplicated.
        assert!(s.remember(&hosts(&["vc3", "vc2"]), false));
        assert_eq!(s.vcenters, ["vc1", "vc2", "vc3"]);
        assert!(!s.remember(&hosts(&["vc3"]), false), "no change");
        // Login page: the typed list replaces what was remembered.
        assert!(s.remember(&hosts(&["vc2"]), true));
        assert_eq!(s.vcenters, ["vc2"]);
        assert_eq!(s.hosts_field(), "vc2");
    }
}
