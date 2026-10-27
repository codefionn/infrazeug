//! On-disk cache of OSV answers under `$XDG_CACHE_HOME/infrazeug/osv/`.
//!
//! Query results are keyed by (ecosystem, name, version) and expire after 24
//! hours online. Vulnerability details are keyed by id and `modified`, so a
//! changed advisory is a different entry and old ones never go stale.
//! `--offline` reads both and ignores the age.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::osv::{Query, VulnRef};
use crate::store::{sanitize, write_atomic};
use crate::{Error, Result};

/// How long a cached query answer counts as fresh.
pub const QUERY_TTL_SECS: i64 = 24 * 60 * 60;

/// `$XDG_CACHE_HOME` if absolute, else `$HOME/.cache`. Pure for testing.
pub fn cache_home_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf> {
    let abs = |v: Option<&OsStr>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    abs(xdg)
        .or_else(|| abs(home).map(|h| h.join(".cache")))
        .ok_or_else(|| {
            Error::Config("neither XDG_CACHE_HOME nor HOME is set to an absolute path".into())
        })
}

#[derive(Clone, Debug)]
pub struct Cache {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct QueryEntry {
    fetched: i64,
    vulns: Vec<VulnRef>,
}

impl Cache {
    /// Cache rooted at `dir` (used as is).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$XDG_CACHE_HOME/infrazeug/osv`.
    pub fn home() -> Result<Self> {
        let base = cache_home_from(
            std::env::var_os("XDG_CACHE_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        Ok(Self::new(base.join("infrazeug/osv")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn query_path(&self, q: &Query) -> PathBuf {
        let mut h = Sha256::new();
        for part in [&q.ecosystem, &q.name, &q.version] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        self.dir
            .join("query")
            .join(format!("{}.json", hex::encode(&h.finalize()[..16])))
    }

    fn vuln_path(&self, v: &VulnRef) -> PathBuf {
        self.dir.join("vuln").join(format!(
            "{}__{}.json",
            sanitize(&v.id),
            sanitize(&v.modified)
        ))
    }

    /// Cached answer for `q`. With `max_age` the entry must be younger than
    /// that many seconds at `now`; without it any age is fine.
    pub fn get_query(&self, q: &Query, now: i64, max_age: Option<i64>) -> Option<Vec<VulnRef>> {
        let e: QueryEntry =
            serde_json::from_slice(&std::fs::read(self.query_path(q)).ok()?).ok()?;
        match max_age {
            Some(age) if now - e.fetched >= age => None,
            _ => Some(e.vulns),
        }
    }

    pub fn put_query(&self, q: &Query, now: i64, vulns: &[VulnRef]) -> Result<()> {
        let body = serde_json::to_string(&QueryEntry {
            fetched: now,
            vulns: vulns.to_vec(),
        })
        .expect("cache entry serializes");
        self.write(&self.query_path(q), &body)
    }

    pub fn get_vuln(&self, v: &VulnRef) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.vuln_path(v)).ok()?).ok()
    }

    pub fn put_vuln(&self, v: &VulnRef, detail: &Value) -> Result<()> {
        let body = serde_json::to_string(detail).expect("json serializes");
        self.write(&self.vuln_path(v), &body)
    }

    fn write(&self, path: &Path, body: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        write_atomic(path, body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q() -> Query {
        Query {
            ecosystem: "Debian:12".into(),
            name: "openssl".into(),
            version: "3.0.9-1".into(),
        }
    }

    #[test]
    fn ttl_applies_only_online() {
        let d = tempfile::tempdir().unwrap();
        let c = Cache::new(d.path());
        let refs = vec![VulnRef {
            id: "CVE-1".into(),
            modified: "2026-01-01T00:00:00Z".into(),
        }];
        assert!(c.get_query(&q(), 1000, Some(QUERY_TTL_SECS)).is_none());
        c.put_query(&q(), 1000, &refs).unwrap();
        let last_fresh = 1000 + QUERY_TTL_SECS - 1;
        assert_eq!(
            c.get_query(&q(), last_fresh, Some(QUERY_TTL_SECS)),
            Some(refs.clone())
        );
        assert!(c
            .get_query(&q(), last_fresh + 1, Some(QUERY_TTL_SECS))
            .is_none());
        assert_eq!(c.get_query(&q(), last_fresh + 99, None), Some(refs));
    }

    #[test]
    fn vuln_is_keyed_by_id_and_modified() {
        let d = tempfile::tempdir().unwrap();
        let c = Cache::new(d.path());
        let v1 = VulnRef {
            id: "CVE-1".into(),
            modified: "2026-01-01T00:00:00Z".into(),
        };
        let v2 = VulnRef {
            modified: "2026-02-01T00:00:00Z".into(),
            ..v1.clone()
        };
        c.put_vuln(&v1, &serde_json::json!({"id": "CVE-1"}))
            .unwrap();
        assert!(c.get_vuln(&v1).is_some());
        assert!(c.get_vuln(&v2).is_none());
    }

    #[test]
    fn cache_home_resolution() {
        let os = |s: &str| std::ffi::OsString::from(s);
        assert_eq!(
            cache_home_from(Some(&os("/x")), Some(&os("/h"))).unwrap(),
            PathBuf::from("/x")
        );
        assert_eq!(
            cache_home_from(Some(&os("rel")), Some(&os("/h"))).unwrap(),
            PathBuf::from("/h/.cache")
        );
        assert!(cache_home_from(None, None).is_err());
    }
}
