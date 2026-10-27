//! Vulnerability audit of one SBOM snapshot. Pure: snapshot, OSV answers and
//! suppressions in, report out. Fetching lives in [`crate::osv`].
//!
//! OS packages are looked up by (ecosystem, source package name, source
//! version), because OSV keys distro advisories by source package. Helm
//! charts and container images are listed as unchecked: OSV has no ecosystem
//! for them and image layers are not scanned.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::cvss;
use crate::cyclonedx::{ref_tree, RefNode};
use crate::ignore::Ignore;
use crate::model::{
    Component, ComponentKind, Distro, Sbom, PROP_CPE, PROP_DISTRO, PROP_HELM_RELEASE,
    PROP_IMAGE_UNCHECKED, PROP_OSV_ECOSYSTEM, PROP_OSV_NAME,
};
use crate::osv::{self, Answers, Query};
use crate::packages::{SOURCE_NAME, SOURCE_VERSION};

/// Reason text for queries that no cache entry can answer offline.
pub const UNCHECKED_OFFLINE: &str = "unchecked (offline, no cache)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Unknown,
    None,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    /// Parse a `--min-severity` value.
    pub fn parse_threshold(s: &str) -> Option<Self> {
        match s {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }

    /// Position on the threshold scale. `unknown` ranks like medium.
    fn rank(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Low => 1,
            Self::Medium | Self::Unknown => 2,
            Self::High => 3,
            Self::Critical => 4,
        }
    }

    pub fn at_least(self, min: Self) -> bool {
        self.rank() >= min.rank()
    }

    fn from_score(score: f64) -> Self {
        match score {
            s if s <= 0.0 => Self::None,
            s if s < 4.0 => Self::Low,
            s if s < 7.0 => Self::Medium,
            s if s < 9.0 => Self::High,
            _ => Self::Critical,
        }
    }

    /// Map a database string such as `LOW`, `MODERATE`, `negligible`.
    fn from_label(s: &str) -> Option<Self> {
        match s
            .trim()
            .trim_end_matches('*')
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "negligible" | "unimportant" | "low" => Some(Self::Low),
            "moderate" | "medium" => Some(Self::Medium),
            "important" | "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// Severity of an OSV advisory: CVSS v3 vector first, then the database's own
/// label, then the ecosystem's label, else unknown.
pub fn severity_of(v: &Value) -> (Severity, Option<f64>) {
    let (s, score, _) = severity_detail(v);
    (s, score)
}

/// CycloneDX rating method for a CVSS v3 vector.
fn method_of(vector: &str) -> &'static str {
    if vector.starts_with("CVSS:3.0") {
        "CVSSv3"
    } else {
        "CVSSv31"
    }
}

fn severity_detail(v: &Value) -> (Severity, Option<f64>, Option<&'static str>) {
    let from_vector = v
        .get("severity")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("type").and_then(Value::as_str) == Some("CVSS_V3"))
        .filter_map(|s| s.get("score").and_then(Value::as_str))
        .find_map(|vec| cvss::base_score(vec).map(|sc| (sc, method_of(vec))));
    if let Some((score, method)) = from_vector {
        return (Severity::from_score(score), Some(score), Some(method));
    }
    // Non-CVSS entries such as {type: "Ubuntu", score: "medium"}.
    let typed = v
        .get("severity")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("type").and_then(Value::as_str) != Some("CVSS_V3"))
        .filter_map(|s| s.get("score").and_then(Value::as_str))
        .find_map(Severity::from_label);
    if let Some(s) = typed {
        return (s, None, None);
    }
    let label = |o: &Value| {
        ["severity", "urgency", "priority"].iter().find_map(|k| {
            o.get(*k)
                .and_then(Value::as_str)
                .and_then(Severity::from_label)
        })
    };
    if let Some(s) = v.get("database_specific").and_then(label) {
        return (s, None, None);
    }
    for a in v
        .get("affected")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(s) = a
            .get("ecosystem_specific")
            .and_then(label)
            .or_else(|| a.get("database_specific").and_then(label))
        {
            return (s, None, None);
        }
    }
    (Severity::Unknown, None, None)
}

/// One advisory as it applies to one queried package.
#[derive(Clone, Debug, PartialEq)]
pub struct VulnInfo {
    pub id: String,
    pub aliases: Vec<String>,
    pub summary: String,
    pub severity: Severity,
    pub score: Option<f64>,
    /// CycloneDX rating method (`CVSSv3` or `CVSSv31`) when `score` is set.
    pub method: Option<&'static str>,
    pub fixed: Option<String>,
}

pub fn vuln_info(v: &Value, q: &Query) -> VulnInfo {
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let summary = match text("summary") {
        "" => text("details").lines().next().unwrap_or("").trim(),
        s => s,
    };
    let aliases = v
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let fixed = v
        .get("affected")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| {
            let p = a.get("package");
            p.and_then(|p| p.get("name")).and_then(Value::as_str) == Some(q.name.as_str())
                && p.and_then(|p| p.get("ecosystem"))
                    .and_then(Value::as_str)
                    .is_none_or(|e| e == q.ecosystem)
        })
        .flat_map(|a| {
            a.get("ranges")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .flat_map(|r| {
            r.get("events")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .find_map(|e| e.get("fixed").and_then(Value::as_str))
        .map(str::to_string);
    let (severity, score, method) = severity_detail(v);
    VulnInfo {
        id: text("id").to_string(),
        aliases,
        summary: summary.to_string(),
        severity,
        score,
        method,
        fixed,
    }
}

/// What the audit does with one component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Query(Query),
    Unchecked(String),
}

fn image_reason(c: &Component) -> String {
    match c.properties.get(PROP_IMAGE_UNCHECKED) {
        Some(note) if !note.is_empty() => {
            format!("container image: contents not fully scanned ({note})")
        }
        _ if c.children.is_empty() && !c.properties.contains_key(PROP_DISTRO) => {
            "container image: contents not scanned".into()
        }
        _ => "container image: no OSV ecosystem (contents are audited as nested components)".into(),
    }
}

/// Packages with an explicit OSV mapping (lockfile packages) use it instead
/// of the distro ecosystem.
fn lockfile_target(c: &Component) -> Option<Target> {
    let prop = |k: &str| c.properties.get(k).filter(|v| !v.is_empty());
    let (e, n) = (prop(PROP_OSV_ECOSYSTEM)?, prop(PROP_OSV_NAME)?);
    Some(match c.version.as_ref() {
        Some(v) => Target::Query(Query {
            ecosystem: e.clone(),
            name: n.clone(),
            version: v.clone(),
        }),
        None => Target::Unchecked("no version".into()),
    })
}

/// Parse an `infrazeug:distro` value (`debian-12`, `alpine-3.19`, `arch`).
pub fn parse_distro(s: &str) -> Distro {
    if let Some((id, v)) = s.rsplit_once('-') {
        if v.starts_with(|c: char| c.is_ascii_digit()) {
            return Distro {
                id: id.to_string(),
                version_id: Some(v.to_string()),
                ..Default::default()
            };
        }
    }
    Distro {
        id: s.to_string(),
        ..Default::default()
    }
}

/// A component to audit, with the distro that applies to it and where it
/// was found.
struct Item<'a> {
    c: &'a Component,
    bom_ref: String,
    distro: Option<Distro>,
    /// Image (and helm release) or parent that contains the component.
    via: Option<String>,
}

fn via_of(parent: &Component) -> String {
    if parent.kind != ComponentKind::ContainerImage {
        return parent.name.clone();
    }
    let mut s = match &parent.version {
        Some(v) => format!("{}:{v}", parent.name),
        None => parent.name.clone(),
    };
    if let Some(r) = parent
        .properties
        .get(PROP_HELM_RELEASE)
        .filter(|r| !r.is_empty())
    {
        s.push_str(&format!(" (helm {r})"));
    }
    s
}

fn items(sbom: &Sbom) -> Vec<Item<'_>> {
    fn walk<'a>(
        nodes: Vec<RefNode<'a>>,
        distro: &Option<Distro>,
        via: &Option<String>,
        out: &mut Vec<Item<'a>>,
    ) {
        for n in nodes {
            out.push(Item {
                c: n.component,
                bom_ref: n.bom_ref,
                distro: distro.clone(),
                via: via.clone(),
            });
            let (d, v) = if n.component.kind == ComponentKind::ContainerImage {
                (
                    n.component
                        .properties
                        .get(PROP_DISTRO)
                        .filter(|d| !d.is_empty())
                        .map(|d| parse_distro(d)),
                    Some(via_of(n.component)),
                )
            } else {
                (
                    distro.clone(),
                    via.clone().or_else(|| Some(via_of(n.component))),
                )
            };
            walk(n.children, &d, &v, out);
        }
    }
    let mut out = Vec::new();
    walk(ref_tree(sbom), &sbom.distro, &None, &mut out);
    out
}

fn item_target(i: &Item<'_>) -> Target {
    match (&i.distro, i.c.kind, i.via.is_some()) {
        (None, ComponentKind::OsPackage, true) if lockfile_target(i.c).is_none() => {
            Target::Unchecked("image distro unknown".into())
        }
        _ => target(i.distro.as_ref(), i.c),
    }
}

/// Applications are audited through their explicit OSV mapping only.
fn application_target(c: &Component) -> Target {
    let prop = |k: &str| c.properties.get(k).filter(|v| !v.is_empty());
    match (
        prop(crate::model::PROP_OSV_ECOSYSTEM),
        prop(crate::model::PROP_OSV_NAME),
        c.version.as_ref(),
    ) {
        (Some(e), Some(n), Some(v)) => Target::Query(Query {
            ecosystem: e.clone(),
            name: n.clone(),
            version: v.clone(),
        }),
        (Some(_), Some(_), None) => Target::Unchecked("no version".into()),
        _ if c.properties.contains_key(PROP_CPE) => {
            Target::Unchecked("runtime: no OSV advisories (CPE recorded, not matched)".into())
        }
        _ => Target::Unchecked("application: no OSV mapping".into()),
    }
}

/// Decide how `c` is audited on a host with `distro`.
pub fn target(distro: Option<&Distro>, c: &Component) -> Target {
    match c.kind {
        ComponentKind::HelmChart => {
            return Target::Unchecked("helm chart: no OSV ecosystem".into())
        }
        ComponentKind::ContainerImage => return Target::Unchecked(image_reason(c)),
        ComponentKind::Application => return application_target(c),
        ComponentKind::OsPackage => {
            if let Some(t) = lockfile_target(c) {
                return t;
            }
        }
    }
    let Some(d) = distro else {
        return Target::Unchecked("host distro unknown".into());
    };
    let Some(ecosystem) = osv::ecosystem(d) else {
        return Target::Unchecked(format!("no OSV ecosystem for {}", d.qualifier()));
    };
    let name = c.properties.get(SOURCE_NAME).unwrap_or(&c.name);
    let version = c.properties.get(SOURCE_VERSION).or(c.version.as_ref());
    match version {
        Some(v) => Target::Query(Query {
            ecosystem,
            name: name.clone(),
            version: v.clone(),
        }),
        None => Target::Unchecked("no version".into()),
    }
}

/// Distinct queries `sbom` needs, sorted.
pub fn queries(sbom: &Sbom) -> Vec<Query> {
    items(sbom)
        .iter()
        .filter_map(|i| match item_target(i) {
            Target::Query(q) => Some(q),
            Target::Unchecked(_) => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    pub machine: String,
    /// `bom-ref` of the component in the audited snapshot.
    pub bom_ref: String,
    pub name: String,
    pub version: Option<String>,
    pub purl: String,
    pub id: String,
    pub aliases: Vec<String>,
    pub severity: Severity,
    pub score: Option<f64>,
    /// See [`VulnInfo::method`].
    pub method: Option<&'static str>,
    pub fixed: Option<String>,
    pub summary: String,
    /// Reason of the suppressing ignore entry.
    pub suppressed: Option<String>,
    /// Image (with helm release) or parent component that contains the
    /// package; `None` for packages of the host itself.
    pub via: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unchecked {
    pub kind: ComponentKind,
    pub name: String,
    pub version: Option<String>,
    pub purl: String,
    pub reason: String,
    /// Same as [`Finding::via`].
    pub via: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MachineReport {
    pub machine: String,
    /// Snapshot stamp.
    pub snapshot: String,
    /// Path of the audited snapshot, as given.
    pub path: String,
    /// Active and suppressed findings, most severe first.
    pub findings: Vec<Finding>,
    pub unchecked: Vec<Unchecked>,
}

impl MachineReport {
    pub fn active(&self, min: Severity) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| f.suppressed.is_none() && f.severity.at_least(min))
            .collect()
    }

    pub fn suppressed(&self, min: Severity) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| f.suppressed.is_some() && f.severity.at_least(min))
            .collect()
    }
}

/// Number of active findings at or above `min` over all reports.
pub fn active_count(reports: &[MachineReport], min: Severity) -> usize {
    reports.iter().map(|r| r.active(min).len()).sum()
}

/// Audit one snapshot against `answers`.
pub fn audit(
    sbom: &Sbom,
    snapshot: &str,
    path: &str,
    answers: &Answers,
    ignore: &Ignore,
) -> MachineReport {
    let mut findings = Vec::new();
    let mut unchecked = Vec::new();
    for item in items(sbom) {
        let Item {
            c, bom_ref, via, ..
        } = &item;
        let reason = match item_target(&item) {
            Target::Unchecked(r) => r,
            Target::Query(q) => match answers.get(&q) {
                Some(Some(vulns)) => {
                    for v in vulns {
                        let info = vuln_info(v, &q);
                        let suppressed = ignore
                            .suppression(&sbom.machine, &c.purl, &info.id, &info.aliases)
                            .map(str::to_string);
                        findings.push(Finding {
                            machine: sbom.machine.clone(),
                            bom_ref: bom_ref.clone(),
                            via: via.clone(),
                            name: c.name.clone(),
                            version: c.version.clone(),
                            purl: c.purl.clone(),
                            id: info.id,
                            aliases: info.aliases,
                            severity: info.severity,
                            score: info.score,
                            method: info.method,
                            fixed: info.fixed,
                            summary: info.summary,
                            suppressed,
                        });
                    }
                    continue;
                }
                _ => UNCHECKED_OFFLINE.to_string(),
            },
        };
        unchecked.push(Unchecked {
            kind: c.kind,
            name: c.name.clone(),
            version: c.version.clone(),
            purl: c.purl.clone(),
            reason,
            via: via.clone(),
        });
    }
    findings.sort_by(|a, b| {
        (
            std::cmp::Reverse(a.severity.rank()),
            &a.name,
            &a.version,
            &a.id,
            &a.bom_ref,
        )
            .cmp(&(
                std::cmp::Reverse(b.severity.rank()),
                &b.name,
                &b.version,
                &b.id,
                &b.bom_ref,
            ))
    });
    MachineReport {
        machine: sbom.machine.clone(),
        snapshot: snapshot.to_string(),
        path: path.to_string(),
        findings,
        unchecked,
    }
}

/// First alias that is a CVE id.
pub fn first_cve(f: &Finding) -> Option<&str> {
    if f.id.starts_with("CVE-") {
        return Some(&f.id);
    }
    f.aliases
        .iter()
        .map(String::as_str)
        .find(|a| a.starts_with("CVE-"))
}

fn finding_json(f: &Finding) -> Value {
    let mut v = json!({
        "package": f.name,
        "version": f.version,
        "purl": f.purl,
        "id": f.id,
        "aliases": f.aliases,
        "severity": f.severity.label(),
        "score": f.score,
        "fixed": f.fixed,
        "summary": f.summary,
    });
    if let Some(r) = &f.suppressed {
        v["reason"] = json!(r);
    }
    if let Some(via) = &f.via {
        v["via"] = json!(via);
    }
    v
}

/// Stable JSON report. Findings below `min` are left out.
pub fn to_json(reports: &[MachineReport], min: Severity) -> Value {
    let machines: Vec<Value> = reports
        .iter()
        .map(|r| {
            let active = r.active(min);
            let suppressed = r.suppressed(min);
            json!({
                "machine": r.machine,
                "snapshot": r.snapshot,
                "path": r.path,
                "counts": {
                    "active": active.len(),
                    "suppressed": suppressed.len(),
                    "unchecked": r.unchecked.len(),
                },
                "findings": active.iter().map(|f| finding_json(f)).collect::<Vec<_>>(),
                "suppressed": suppressed.iter().map(|f| finding_json(f)).collect::<Vec<_>>(),
                "unchecked": r.unchecked.iter().map(|u| {
                    let mut o = json!({
                    "type": match u.kind {
                        ComponentKind::OsPackage => "os",
                        ComponentKind::HelmChart => "helm",
                        ComponentKind::ContainerImage => "image",
                        ComponentKind::Application => "app",
                    },
                    "name": u.name,
                    "version": u.version,
                    "purl": u.purl,
                    "reason": u.reason,
                    });
                    if let Some(via) = &u.via {
                        o["via"] = json!(via);
                    }
                    o
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "schema": "infrazeug-sbom-audit/1",
        "source": "osv.dev",
        "min_severity": min.label(),
        "machines": machines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn deb() -> Distro {
        Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            ..Default::default()
        }
    }

    fn pkg(name: &str, ver: &str, src: Option<(&str, &str)>) -> Component {
        let mut properties = BTreeMap::new();
        if let Some((n, v)) = src {
            properties.insert(SOURCE_NAME.to_string(), n.to_string());
            properties.insert(SOURCE_VERSION.to_string(), v.to_string());
        }
        Component {
            kind: ComponentKind::OsPackage,
            name: name.into(),
            version: Some(ver.into()),
            purl: format!("pkg:deb/debian/{name}@{ver}"),
            arch: None,
            digest: None,
            properties,
            children: Vec::new(),
        }
    }

    #[test]
    fn queries_use_source_name_and_keep_epoch() {
        let sbom = Sbom {
            machine: "m".into(),
            generated_at: None,
            distro: Some(deb()),
            components: vec![
                pkg("libssl3", "1:3.0.9-1", Some(("openssl", "1:3.0.9-1"))),
                pkg("openssl", "1:3.0.9-1", Some(("openssl", "1:3.0.9-1"))),
                pkg("curl", "7.88", None),
            ],
        };
        let q = queries(&sbom);
        assert_eq!(q.len(), 2, "deduplicated: {q:?}");
        assert_eq!(q[0].name, "curl");
        assert_eq!(q[1].name, "openssl");
        assert_eq!(q[1].version, "1:3.0.9-1");
        assert_eq!(q[1].ecosystem, "Debian:12");
    }

    #[test]
    fn severity_fallback_chain() {
        let v = json!({"severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}]});
        assert_eq!(severity_of(&v), (Severity::Critical, Some(9.8)));
        let v = json!({"database_specific": {"severity": "MODERATE"}});
        assert_eq!(severity_of(&v), (Severity::Medium, None));
        let v = json!({"affected": [{"ecosystem_specific": {"severity": "unimportant"}}]});
        assert_eq!(severity_of(&v), (Severity::Low, None));
        let v = json!({"affected": [{"ecosystem_specific": {"urgency": "high**"}}]});
        assert_eq!(severity_of(&v), (Severity::High, None));
        let v = json!({"affected": [{"ecosystem_specific": {"urgency": "not yet assigned"}}]});
        assert_eq!(severity_of(&v), (Severity::Unknown, None));
        // A v4-only advisory has no usable vector and no label.
        let v = json!({"severity": [{"type": "CVSS_V4", "score": "CVSS:4.0/AV:N"}]});
        assert_eq!(severity_of(&v), (Severity::Unknown, None));
    }

    #[test]
    fn unknown_ranks_like_medium() {
        assert!(Severity::Unknown.at_least(Severity::Medium));
        assert!(!Severity::Unknown.at_least(Severity::High));
        assert!(!Severity::None.at_least(Severity::Low));
    }

    #[test]
    fn fixed_version_comes_from_the_matching_package() {
        let v = json!({"id": "X", "affected": [
            {"package": {"name": "other", "ecosystem": "Debian:12"}, "ranges": [{"events": [{"fixed": "9"}]}]},
            {"package": {"name": "openssl", "ecosystem": "Debian:12"}, "ranges": [{"events": [{"introduced": "0"}, {"fixed": "3.0.10-1"}]}]},
        ]});
        let q = Query {
            ecosystem: "Debian:12".into(),
            name: "openssl".into(),
            version: "3.0.9".into(),
        };
        assert_eq!(vuln_info(&v, &q).fixed.as_deref(), Some("3.0.10-1"));
    }

    #[test]
    fn applications_use_their_osv_mapping_and_nested_ones_are_queried() {
        let k3s = crate::probe::parse_k3s(
            include_str!("../tests/fixtures/k3s-version.txt"),
            Some(include_str!("../tests/fixtures/k3s-ctr-version.txt")),
        )
        .unwrap();
        let mut plain = k3s.clone();
        plain.children.clear();
        plain.properties.clear();
        plain.name = "mystery".into();
        plain.purl = "pkg:generic/mystery@1".into();
        let sbom = Sbom {
            machine: "m".into(),
            generated_at: None,
            distro: None,
            components: vec![k3s, plain.clone()],
        };
        let q = queries(&sbom);
        let got: Vec<(&str, &str, &str)> = q
            .iter()
            .map(|q| (q.ecosystem.as_str(), q.name.as_str(), q.version.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("Go", "github.com/containerd/containerd", "1.7.17-k3s1"),
                ("Go", "github.com/k3s-io/k3s", "1.30.4"),
                ("Go", "k8s.io/kubernetes", "1.30.4"),
            ]
        );
        assert!(
            matches!(target(None, &plain), Target::Unchecked(r) if r.contains("no OSV mapping"))
        );
    }
}
