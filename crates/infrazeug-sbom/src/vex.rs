//! CycloneDX 1.6 VEX side file for an audited snapshot.
//!
//! Active findings are `in_triage`; suppressed ones are `not_affected` with
//! the ignore reason as detail. `affects` points at the `bom-ref` of the
//! component in the snapshot, which stays untouched.

use serde_json::{json, Value};

use crate::audit::{Finding, MachineReport};

/// Render the VEX document for `report`. `timestamp` is RFC 3339.
pub fn render(report: &MachineReport, timestamp: &str) -> String {
    let mut ids: Vec<(&str, bool)> = report
        .findings
        .iter()
        .map(|f| (f.id.as_str(), f.suppressed.is_some()))
        .collect();
    ids.sort();
    ids.dedup();
    let vulns: Vec<Value> = ids
        .iter()
        .map(|(id, suppressed)| {
            let group: Vec<&Finding> = report
                .findings
                .iter()
                .filter(|f| f.id == *id && f.suppressed.is_some() == *suppressed)
                .collect();
            let first = group[0];
            let mut rating = json!({
                "source": {"name": "OSV", "url": format!("https://osv.dev/vulnerability/{id}")},
                "severity": first.severity.label(),
            });
            if let Some(s) = first.score {
                rating["score"] = json!(s);
                rating["method"] = json!("CVSSv31");
            }
            let analysis = if *suppressed {
                json!({"state": "not_affected", "detail": first.suppressed})
            } else {
                json!({"state": "in_triage"})
            };
            let mut refs: Vec<&str> = group.iter().map(|f| f.bom_ref.as_str()).collect();
            refs.sort();
            refs.dedup();
            let mut v = json!({
                "id": id,
                "source": {"name": "OSV", "url": format!("https://osv.dev/vulnerability/{id}")},
                "ratings": [rating],
                "description": first.summary,
                "analysis": analysis,
                "affects": refs.iter().map(|r| json!({"ref": r})).collect::<Vec<_>>(),
            });
            if let Some(fix) = &first.fixed {
                v["recommendation"] = json!(format!("Upgrade to {fix}"));
            }
            v
        })
        .collect();
    let doc = json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "tools": {"components": [{"type": "application", "name": "infrazeug-sbom"}]},
            "component": {
                "type": "device",
                "bom-ref": format!("machine:{}", report.machine),
                "name": report.machine,
            },
            "properties": [{"name": "infrazeug:snapshot", "value": report.snapshot}],
        },
        "vulnerabilities": vulns,
    });
    let mut s = serde_json::to_string_pretty(&doc).expect("json serializes");
    s.push('\n');
    s
}
