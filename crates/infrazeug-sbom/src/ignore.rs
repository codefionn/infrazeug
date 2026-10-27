//! Suppressions for `sbom audit`, read from a TOML file:
//!
//! ```toml
//! [[ignore]]
//! id = "CVE-2023-1234"          # matches the OSV id or any alias
//! purl = "pkg:deb/debian/zlib*" # optional glob
//! machine = "web-1"             # optional
//! reason = "not reachable"      # required
//! expires = "2027-01-31"        # optional, last day it applies
//! ```

use std::path::Path;

use serde::Deserialize;

use crate::store::sanitize;
use crate::time::parse_rfc3339;
use crate::{glob, Error, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    id: String,
    purl: Option<String>,
    machine: Option<String>,
    reason: Option<String>,
    expires: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    ignore: Vec<RawEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub purl: Option<String>,
    pub machine: Option<String>,
    pub reason: String,
    /// `YYYY-MM-DD`.
    pub expires: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Ignore {
    entries: Vec<Entry>,
    warnings: Vec<String>,
}

impl Ignore {
    /// Parse `text`. `today` is `YYYY-MM-DD` (UTC); entries with an earlier
    /// `expires` do not suppress and produce a warning.
    pub fn parse(text: &str, today: &str) -> Result<Self> {
        let raw: RawFile =
            toml::from_str(text).map_err(|e| Error::Config(format!("ignore file: {e}")))?;
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        for (n, r) in raw.ignore.into_iter().enumerate() {
            let n = n + 1;
            let reason = r.reason.map(|s| s.trim().to_string()).unwrap_or_default();
            if reason.is_empty() {
                return Err(Error::Config(format!(
                    "ignore file: entry {n} (`{}`) needs a non-empty reason",
                    r.id
                )));
            }
            if r.id.trim().is_empty() {
                return Err(Error::Config(format!(
                    "ignore file: entry {n} has an empty id"
                )));
            }
            if let Some(e) = &r.expires {
                if parse_rfc3339(&format!("{e}T00:00:00Z")).is_none() {
                    return Err(Error::Config(format!(
                        "ignore file: entry {n} (`{}`): expires `{e}` is not YYYY-MM-DD",
                        r.id
                    )));
                }
                if e.as_str() < today {
                    warnings.push(format!(
                        "ignore entry for {} expired on {e}; it no longer suppresses",
                        r.id
                    ));
                    continue;
                }
            }
            entries.push(Entry {
                id: r.id.trim().to_string(),
                purl: r.purl,
                machine: r.machine,
                reason,
                expires: r.expires,
            });
        }
        Ok(Self { entries, warnings })
    }

    /// Read `path`. A missing file is an error unless `optional`.
    pub fn load(path: &Path, optional: bool, today: &str) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t, today)
                .map_err(|e| Error::Config(format!("{}: {e}", path.display()))),
            Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(Error::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Warnings about expired entries.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The reason of the first active entry that covers this finding.
    pub fn suppression(
        &self,
        machine: &str,
        purl: &str,
        id: &str,
        aliases: &[String],
    ) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| {
                (e.id.eq_ignore_ascii_case(id)
                    || aliases.iter().any(|a| e.id.eq_ignore_ascii_case(a)))
                    && e.purl.as_deref().is_none_or(|p| glob::matches(p, purl))
                    && e.machine
                        .as_deref()
                        .is_none_or(|m| m == machine || sanitize(m) == sanitize(machine))
            })
            .map(|e| e.reason.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-10-27";

    #[test]
    fn matches_id_alias_purl_and_machine() {
        let ig = Ignore::parse(
            r#"
            [[ignore]]
            id = "CVE-1"
            reason = "alias match"
            [[ignore]]
            id = "DSA-2"
            purl = "pkg:deb/debian/zlib*"
            machine = "web-1"
            reason = "scoped"
            "#,
            TODAY,
        )
        .unwrap();
        let al = vec!["CVE-1".to_string()];
        assert_eq!(
            ig.suppression("m", "pkg:x", "DEBIAN-CVE-1", &al),
            Some("alias match")
        );
        assert_eq!(ig.suppression("m", "pkg:x", "other", &[]), None);
        let z = "pkg:deb/debian/zlib1g@1";
        assert_eq!(ig.suppression("web-1", z, "DSA-2", &[]), Some("scoped"));
        assert_eq!(ig.suppression("web-2", z, "DSA-2", &[]), None);
        assert_eq!(
            ig.suppression("web-1", "pkg:deb/debian/curl@1", "DSA-2", &[]),
            None
        );
    }

    #[test]
    fn expired_entries_warn_and_do_not_suppress() {
        let ig = Ignore::parse(
            "[[ignore]]\nid=\"CVE-1\"\nreason=\"r\"\nexpires=\"2026-10-26\"\n\
             [[ignore]]\nid=\"CVE-2\"\nreason=\"r\"\nexpires=\"2026-10-27\"\n",
            TODAY,
        )
        .unwrap();
        assert_eq!(ig.suppression("m", "p", "CVE-1", &[]), None);
        assert_eq!(ig.suppression("m", "p", "CVE-2", &[]), Some("r"));
        assert_eq!(ig.warnings().len(), 1);
        assert!(ig.warnings()[0].contains("CVE-1"));
    }

    #[test]
    fn config_errors() {
        for bad in [
            "[[ignore]]\nid=\"CVE-1\"\n",
            "[[ignore]]\nid=\"CVE-1\"\nreason=\"  \"\n",
            "[[ignore]]\nid=\"CVE-1\"\nreason=\"r\"\nexpires=\"soon\"\n",
            "[[ignore]]\nreason=\"r\"\n",
            "[[ignore]]\nid=\"a\"\nreason=\"r\"\nbogus=1\n",
            "not toml [",
        ] {
            assert!(
                matches!(Ignore::parse(bad, TODAY), Err(Error::Config(_))),
                "{bad}"
            );
        }
    }
}
