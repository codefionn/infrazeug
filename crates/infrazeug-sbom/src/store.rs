//! Snapshot store: `<root>/<machine>/<utc-stamp>.cdx.json` plus
//! `latest.cdx.json`, with retention. Also the deterministic repo copy.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::time::{file_stamp, is_file_stamp, unix_secs};
use crate::{Error, Result, SbomFormat};

const SUFFIX: &str = ".cdx.json";
/// Suffix of the VEX side file written by `sbom audit` next to a snapshot.
pub const VEX_SUFFIX: &str = ".vex.json";
const LATEST: &str = "latest.cdx.json";

fn io<T>(path: &Path, r: std::io::Result<T>) -> Result<T> {
    r.map_err(|source| Error::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Make a machine or config name safe as one path segment.
///
/// When any character had to change, a short hash of the raw name is
/// appended so `a/b` and `a_b` do not collide. Already-safe names are
/// returned unchanged, so `sanitize` is idempotent.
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
    if s == name && !s.is_empty() && !s.chars().all(|c| c == '.') {
        return s;
    }
    let base = if s.is_empty() || s.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        s
    };
    let h = Sha256::digest(name.as_bytes());
    format!("{base}-{}", hex::encode(&h[..4]))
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
        let snaps = self.snapshots(machine)?;
        for old in snaps.iter().skip(self.keep) {
            io(&old.path, std::fs::remove_file(&old.path))?;
            remove_if_exists(&vex_path(&old.path))?;
        }
        // VEX files whose snapshot is gone (pruned by older code) go too.
        let dir = self.machine_dir(machine);
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name();
                let Some(stamp) = name.to_str().and_then(|n| n.strip_suffix(VEX_SUFFIX)) else {
                    continue;
                };
                if is_file_stamp(stamp) && !dir.join(format!("{stamp}{SUFFIX}")).exists() {
                    remove_if_exists(&e.path())?;
                }
            }
        }
        Ok(())
    }

    /// Where the VEX side file of `snap` lives.
    pub fn vex_path(&self, snap: &Snapshot) -> PathBuf {
        vex_path(&snap.path)
    }

    /// Write the VEX side file of `snap`. The snapshot itself is untouched.
    pub fn save_vex(&self, snap: &Snapshot, body: &str) -> Result<PathBuf> {
        let p = self.vex_path(snap);
        write_atomic(&p, body)?;
        Ok(p)
    }

    /// Store names (as returned by [`sanitize`]) of machines that have a
    /// `latest.cdx.json`, sorted. Every returned name is a valid argument to
    /// the other methods.
    pub fn machines(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return io(&self.root, Err(e)),
        };
        for e in rd {
            let e = io(&self.root, e)?;
            if io(&e.path(), e.file_type())?.is_dir() && e.path().join(LATEST).is_file() {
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

    /// The snapshot of `machine` stamped `timestamp`, or `None`.
    pub fn get(&self, machine: &str, timestamp: &str) -> Result<Option<Snapshot>> {
        if !is_file_stamp(timestamp) {
            return Ok(None);
        }
        Ok(self
            .snapshots(machine)?
            .into_iter()
            .find(|s| s.timestamp == timestamp))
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

fn vex_path(snapshot: &Path) -> PathBuf {
    let name = snapshot.file_name().and_then(OsStr::to_str).unwrap_or("");
    let stem = name.strip_suffix(SUFFIX).unwrap_or(name);
    snapshot.with_file_name(format!("{stem}{VEX_SUFFIX}"))
}

fn remove_if_exists(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => io(p, r),
    }
}

/// Write via a temp file and rename, so readers never see a partial file.
pub(crate) fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    io(&tmp, std::fs::write(&tmp, body))?;
    io(path, std::fs::rename(&tmp, path))
}

/// Write `<dir>/<machine>.cdx.json` for committing next to the playbook.
/// Skips the write when the bytes are unchanged, so mtimes stay quiet. The
/// caller passes a deterministic rendering; this never runs git.
pub fn write_repo_copy(dir: &Path, machine: &str, body: &str) -> Result<PathBuf> {
    write_repo_copy_as(dir, machine, SbomFormat::CycloneDx, body)
}

/// Like [`write_repo_copy`], with the file name suffix chosen by `format`
/// (`<machine>.cdx.json` or `<machine>.spdx.json`).
pub fn write_repo_copy_as(
    dir: &Path,
    machine: &str,
    format: SbomFormat,
    body: &str,
) -> Result<PathBuf> {
    io(dir, std::fs::create_dir_all(dir))?;
    let path = dir.join(format!("{}{}", sanitize(machine), format.repo_suffix()));
    remove_stale_repo_copy(dir, machine, format);
    if std::fs::read_to_string(&path).is_ok_and(|cur| cur == body) {
        return Ok(path);
    }
    write_atomic(&path, body)?;
    Ok(path)
}

/// Delete the copy in the other format so a format switch leaves one file.
fn remove_stale_repo_copy(dir: &Path, machine: &str, format: SbomFormat) {
    let other = match format {
        SbomFormat::CycloneDx => SbomFormat::Spdx,
        SbomFormat::Spdx => SbomFormat::CycloneDx,
    };
    let stale = dir.join(format!("{}{}", sanitize(machine), other.repo_suffix()));
    // Best effort: a stale extra file must not fail the write.
    let _ = std::fs::remove_file(stale);
}

#[cfg(test)]
mod tests {
    #[test]
    fn format_switch_removes_stale_copy() {
        let d = tempfile::tempdir().unwrap();
        let cdx = d.path().join("m1.cdx.json");
        let spdx = d.path().join("m1.spdx.json");
        super::write_repo_copy(d.path(), "m1", "{}\n").unwrap();
        assert!(cdx.exists());
        super::write_repo_copy_as(d.path(), "m1", crate::SbomFormat::Spdx, "{}\n").unwrap();
        assert!(spdx.exists() && !cdx.exists());
        super::write_repo_copy(d.path(), "m1", "{}\n").unwrap();
        assert!(cdx.exists() && !spdx.exists());
        // Other machines are untouched.
        super::write_repo_copy(d.path(), "m2", "{}\n").unwrap();
        super::write_repo_copy_as(d.path(), "m1", crate::SbomFormat::Spdx, "{}\n").unwrap();
        assert!(d.path().join("m2.cdx.json").exists());
    }

    #[test]
    fn stale_copy_is_removed_even_when_current_copy_is_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let cdx = d.path().join("m1.cdx.json");
        let spdx = d.path().join("m1.spdx.json");
        super::write_repo_copy_as(d.path(), "m1", crate::SbomFormat::Spdx, "{}\n").unwrap();
        // A leftover from an earlier format, with the current copy already in place.
        std::fs::write(&cdx, "{}\n").unwrap();
        super::write_repo_copy_as(d.path(), "m1", crate::SbomFormat::Spdx, "{}\n").unwrap();
        assert!(spdx.exists() && !cdx.exists());
    }

    #[test]
    fn spdx_repo_copy_has_own_suffix() {
        let d = tempfile::tempdir().unwrap();
        let p = super::write_repo_copy_as(d.path(), "m1", crate::SbomFormat::Spdx, "{}\n").unwrap();
        assert_eq!(p.file_name().unwrap(), "m1.spdx.json");
        assert!(!d.path().join("m1.cdx.json").exists());
    }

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
    fn get_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        let snap = s.save_at("m", "one", at(0)).unwrap();
        s.save_at("m", "two", at(60)).unwrap();
        let got = s.get("m", &snap.timestamp).unwrap().unwrap();
        assert_eq!(s.load(&got).unwrap(), "one");
        assert!(s.get("m", "20000101T000000Z").unwrap().is_none());
        assert!(s.get("m", "garbage").unwrap().is_none());
        assert!(s.get("other", &snap.timestamp).unwrap().is_none());
    }

    #[test]
    fn machines_lists_only_dirs_with_latest() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        s.save_at("web", "x", at(0)).unwrap();
        std::fs::create_dir(t.path().join("stray")).unwrap();
        assert_eq!(s.machines().unwrap(), vec!["web".to_string()]);
    }

    #[test]
    fn sanitize_collisions_get_distinct_dirs() {
        assert_eq!(sanitize("web-1"), "web-1");
        let (a, b) = (sanitize("a/b"), sanitize("a_b"));
        assert_ne!(a, b);
        assert!(a.starts_with("a_b-"));
        assert_eq!(sanitize(&a), a);
        let t = tempfile::tempdir().unwrap();
        let s = Store::new(t.path());
        s.save_at("a/b", "1", at(0)).unwrap();
        s.save_at("a_b", "2", at(0)).unwrap();
        assert_eq!(s.machines().unwrap().len(), 2);
        assert_eq!(s.load_latest("a/b").unwrap().as_deref(), Some("1"));
        assert_eq!(s.load_latest("a_b").unwrap().as_deref(), Some("2"));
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
        assert!(sanitize("../etc").starts_with(".._etc-"));
        assert!(sanitize("..").starts_with("_-"));
        assert!(sanitize("a/b c").starts_with("a_b_c-"));
        assert!(!sanitize("../etc").contains('/'));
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
