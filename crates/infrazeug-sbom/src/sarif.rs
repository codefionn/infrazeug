//! SARIF 2.1.0 output of an audit.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::audit::{Finding, MachineReport, Severity};

fn level(s: Severity) -> &'static str {
    match s {
        Severity::Critical | Severity::High => "error",
        Severity::Medium | Severity::Unknown => "warning",
        Severity::Low | Severity::None => "note",
    }
}

/// `file://` URI for `path`, made absolute against the current directory and
/// percent-encoded (everything except unreserved characters and `/`).
pub fn file_uri(path: &str) -> String {
    let p = std::path::Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let raw = abs.to_string_lossy();
    let mut out = String::from("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for b in raw.replace('\\', "/").bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One rule per vulnerability id, one result per finding at or above `min`.
/// Suppressed findings stay in with a `suppressions` entry.
pub fn render(reports: &[MachineReport], min: Severity) -> Value {
    let all: Vec<(&MachineReport, &Finding)> = reports
        .iter()
        .flat_map(|r| {
            r.findings
                .iter()
                .filter(|f| f.severity.at_least(min))
                .map(move |f| (r, f))
        })
        .collect();
    let mut rules: BTreeMap<&str, &Finding> = BTreeMap::new();
    for (_, f) in &all {
        rules.entry(f.id.as_str()).or_insert(f);
    }
    let index: BTreeMap<&str, usize> = rules.keys().enumerate().map(|(i, k)| (*k, i)).collect();
    let rule_list: Vec<Value> = rules
        .iter()
        .map(|(id, f)| {
            let mut r = json!({
                "id": id,
                "shortDescription": {"text": if f.summary.is_empty() { id } else { f.summary.as_str() }},
                "helpUri": format!("https://osv.dev/vulnerability/{id}"),
                "defaultConfiguration": {"level": level(f.severity)},
                "properties": {"severity": f.severity.label()},
            });
            if let Some(s) = f.score {
                r["properties"]["security-severity"] = json!(format!("{s:.1}"));
            }
            r
        })
        .collect();
    let results: Vec<Value> = all
        .iter()
        .map(|(r, f)| {
            let ver = f.version.as_deref().unwrap_or("-");
            let mut text = format!(
                "{} {} on {} is affected by {}",
                f.name, ver, f.machine, f.id
            );
            if let Some(via) = &f.via {
                text.push_str(&format!(" via {via}"));
            }
            if let Some(fix) = &f.fixed {
                text.push_str(&format!(" (fixed in {fix})"));
            }
            let mut res = json!({
                "ruleId": f.id,
                "ruleIndex": index[f.id.as_str()],
                "level": level(f.severity),
                "message": {"text": text},
                "locations": [{
                    "physicalLocation": {"artifactLocation": {"uri": file_uri(&r.path)}},
                    "logicalLocations": [{
                        "name": f.purl,
                        "fullyQualifiedName": format!("{}/{}", f.machine, f.purl),
                        "kind": "package",
                    }],
                }],
            });
            if let Some(reason) = &f.suppressed {
                res["suppressions"] =
                    json!([{"kind": "external", "status": "accepted", "justification": reason}]);
            }
            res
        })
        .collect();
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {"driver": {
                "name": "infrazeug-sbom",
                "informationUri": "https://osv.dev",
                "rules": rule_list,
            }},
            "results": results,
        }],
    })
}
