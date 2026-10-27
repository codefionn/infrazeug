//! Snapshot store: `<root>/<machine>/<utc-stamp>.cdx.json` plus
//! `latest.cdx.json`, with retention. Also the deterministic repo copy.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::time::{file_stamp, is_file_stamp, unix_secs};
use crate::{Error, Result};

const SUFFIX: &str = ".cdx.json";
const LATEST: &str = "latest.cdx.json";

fn io<T>(path: &Path, r: std::io::Result<T>) -> Result<T> {
    r.map_err(|source| Error::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Make a machine or config name safe as one path segment.
pub fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        "_".into()
    } else {
        s
    }
}

/// `$XDG_DATA_HOME` if absolute, else `$HOME/.local/share`. Pure for testing.
pub fn data_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf> {
    let abs = |v: Option<&OsStr>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    abs(xdg)
        .or_else(|| abs(home).map(|h| h.join(".local/share")))
        .ok_or(Error::NoDataHome)
}

/// One stored snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub machine: String,
    /// `YYYYMMDDTHHMMSSZ`.
    pub timestamp: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    keep: usize,
}

impl Store {
    pub const DEFAULT_KEEP: usize = 10;

    /// Store rooted at `root` (holds one directory per machine).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            keep: Self::DEFAULT_KEEP,
        }
    }

    /// `$XDG_DATA_HOME/infrazeug/sbom/<config_name>`.
    pub fn home(config_name: &str) -> Result<Self> {
        let base = data_home_from(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        Ok(Self::new(
            base.join("infrazeug/sbom").join(sanitize(config_name)),
        ))
    }

    /// Snapshots kept per machine; at least 1.
    pub fn with_keep(mut self, keep: usize) -> Self {
        self.keep = keep.max(1);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn machine_dir(&self, machine: &str) -> PathBuf {
        self.root.join(sanitize(machine))
    }

    /// Save `body` as a new snapshot stamped now.
    pub fn save(&self, machine: &str, body: &str) -> Result<Snapshot> {
        self.save_at(machine, body, SystemTime::now())
    }

    /// Save with an explicit time. On a same-second collision the stamp moves
    /// forward, so a save never overwrites an older snapshot.
    pub fn save_at(&self, machine: &str, body: &str, at: SystemTime) -> Result<Snapshot> {
        let dir = self.machine_dir(machine);
        io(&dir, std::fs::create_dir_all(&dir))?;
        let mut secs = unix_secs(at);
        let (stamp, path) = loop {
            let stamp = file_stamp(secs);
            let path = dir.join(format!("{stamp}{SUFFIX}"));
            if !path.exists() {
                break (stamp, path);
            }
            secs += 1;
        };
        write_atomic(&path, body)?;
        write_atomic(&dir.join(LATEST), body)?;
        self.prune(machine)?;
        Ok(Snapshot {
            machine: sanitize(machine),
            timestamp: stamp,
            path,
        })
    }

    fn prune(&self, machine: &str) -> Result<()> {
        for old in self.snapshots(machine)?.into_iter().skip(self.keep) {
            io(&old.path, std::fs::remove_file(&old.path))?;
        }
        Ok(())
    }

    /// Machine names that have a directory in the store, sorted.
    pub fn machines(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return io(&self.root, Err(e)),
        };
        for e in rd {
            let e = io(&self.root, e)?;
            if io(&e.path(), e.file_type())?.is_dir() {
                if let Some(n) = e.file_name().to_str() {
                    out.push(n.to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Snapshots of one machine, newest first. `latest.cdx.json` is not one.
    pub fn snapshots(&self, machine: &str) -> Result<Vec<Snapshot>> {
        let dir = self.machine_dir(machine);
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return io(&dir, Err(e)),
        };
        let mut out = Vec::new();
        for e in rd {
            let e = io(&dir, e)?;
            let name = e.file_name();
            let Some(stamp) = name.to_str().and_then(|n| n.strip_suffix(SUFFIX)) else {
                continue;
            };
            if is_file_stamp(stamp) {
                out.push(Snapshot {
                    machine: sanitize(machine),
                    timestamp: stamp.to_string(),
                    path: e.path(),
                });
            }
        }
        out.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        Ok(out)
    }

    pub fn load(&self, snap: &Snapshot) -> Result<String> {
        io(&snap.path, std::fs::read_to_string(&snap.path))
    }

    /// Contents of `latest.cdx.json`, or `None` if the machine has none.
    pub fn load_latest(&self, machine: &str) -> Result<Option<String>> {
        let p = self.machine_dir(machine).join(LATEST);
        match std::fs::read_to_string(&p) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => io(&p, Err(e)),
        }
    }
}

fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    io(&tmp, std::fs::write(&tmp, body))?;
    io(path, std::fs::rename(&tmp, path))
}

/// Write `<dir>/<machine>.cdx.json` for committing next to the playbook.
/// Skips the write when the bytes are unchanged, so mtimes stay quiet. The
/// caller passes a deterministic rendering; this never runs git.
pub fn write_repo_copy(dir: &Path, machine: &str, body: &str) -> Result<PathBuf> {
    io(dir, std::fs::create_dir_all(dir))?;
    let path = dir.join(format!("{}{SUFFIX}", sanitize(machine)));
    if std::fs::read_to_string(&path).is_ok_and(|cur| cur == body) {
        return Ok(path);
    }
    write_atomic(&path, body)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_793_000_000 + secs)
    }

    #[test]
    fn retention_keeps_newest_and_latest_matches() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path()).with_keep(3);
        for i in 0..6u64 {
            s.save_at("web-1", &format!("body{i}"), at(i * 60)).unwrap();
        }
        let snaps = s.snapshots("web-1").unwrap();
        assert_eq!(snaps.len(), 3);
        let bodies: Vec<_> = snaps.iter().map(|x| s.load(x).unwrap()).collect();
        assert_eq!(bodies, ["body5", "body4", "body3"]);
        assert_eq!(s.load_latest("web-1").unwrap().as_deref(), Some("body5"));
    }

    #[test]
    fn list_and_load_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        assert!(s.machines().unwrap().is_empty());
        assert_eq!(s.load_latest("a").unwrap(), None);
        let snap = s.save_at("b", "{}", at(0)).unwrap();
        s.save_at("a", "[]", at(0)).unwrap();
        assert_eq!(s.machines().unwrap(), ["a", "b"]);
        assert_eq!(s.snapshots("b").unwrap(), vec![snap.clone()]);
        assert_eq!(s.load(&snap).unwrap(), "{}");
    }

    #[test]
    fn same_second_does_not_overwrite() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        let a = s.save_at("m", "one", at(0)).unwrap();
        let b = s.save_at("m", "two", at(0)).unwrap();
        assert_ne!(a.timestamp, b.timestamp);
        assert_eq!(s.load(&a).unwrap(), "one");
        assert_eq!(s.load_latest("m").unwrap().as_deref(), Some("two"));
    }

    #[test]
    fn names_cannot_escape_the_root() {
        assert_eq!(sanitize("../etc"), ".._etc");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize("a/b c"), "a_b_c");
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        let snap = s.save_at("../x", "b", at(0)).unwrap();
        assert!(snap.path.starts_with(t.path()));
    }

    #[test]
    fn data_home_resolution() {
        fn o(s: &str) -> Option<&OsStr> {
            Some(OsStr::new(s))
        }
        assert_eq!(
            data_home_from(o("/x"), o("/h")).unwrap(),
            PathBuf::from("/x")
        );
        assert_eq!(
            data_home_from(o(""), o("/h")).unwrap(),
            PathBuf::from("/h/.local/share")
        );
        assert_eq!(
            data_home_from(o("rel"), o("/h")).unwrap(),
            PathBuf::from("/h/.local/share")
        );
        assert!(data_home_from(None, None).is_err());
    }

    #[test]
    fn repo_copy_is_stable() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("sbom");
        let p = write_repo_copy(&dir, "web-1", "x\n").unwrap();
        assert_eq!(p, dir.join("web-1.cdx.json"));
        let m1 = std::fs::metadata(&p).unwrap().modified().unwrap();
        write_repo_copy(&dir, "web-1", "x\n").unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), m1);
        write_repo_copy(&dir, "web-1", "y\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "y\n");
    }
}
