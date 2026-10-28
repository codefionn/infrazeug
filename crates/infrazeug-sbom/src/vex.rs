//! CycloneDX 1.6 VEX side file for an audited snapshot.
//!
//! One entry per vulnerability id. Active findings are `in_triage`; suppressed
//! ones are `not_affected` with the ignore reason as detail. When one id is
//! active on some components and suppressed on others, the entry is
//! `in_triage`. Each `affects` item carries `versions` with status
//! `affected` or `unaffected`, and suppression reasons and `via` go in
//! vulnerability-level properties. `affects` points at the `bom-ref` of the
//! component in the snapshot, which stays untouched.

use serde_json::{json, Value};

use crate::audit::{Finding, MachineReport};

/// Render the VEX document for `report`. `timestamp` is RFC 3339.
pub fn render(report: &MachineReport, timestamp: &str) -> String {
    let mut ids: Vec<&str> = report.findings.iter().map(|f| f.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    let vulns: Vec<Value> = ids
        .iter()
        .map(|id| {
            let group: Vec<&Finding> = report.findings.iter().filter(|f| f.id == *id).collect();
            // Prefer an active finding as the source of the shared fields.
            let first = group
                .iter()
                .find(|f| f.suppressed.is_none())
                .unwrap_or(&group[0]);
            let mut rating = json!({
                "source": {"name": "OSV", "url": format!("https://osv.dev/vulnerability/{id}")},
                "severity": first.severity.label(),
            });
            if let Some(s) = first.score {
                rating["score"] = json!(s);
                rating["method"] = json!(first.method.unwrap_or("CVSSv31"));
            }
            let all_suppressed = group.iter().all(|f| f.suppressed.is_some());
            let analysis = if all_suppressed {
                json!({"state": "not_affected", "detail": group[0].suppressed})
            } else {
                json!({"state": "in_triage"})
            };
            let mut refs: Vec<(&str, &Finding)> =
                group.iter().map(|f| (f.bom_ref.as_str(), *f)).collect();
            refs.sort_by_key(|(r, f)| (*r, f.suppressed.is_some()));
            refs.dedup_by_key(|(r, _)| *r);
            let affects: Vec<Value> = refs
                .iter()
                .map(|(r, f)| match &f.version {
                    Some(ver) => json!({
                        "ref": r,
                        "versions": [{
                            "version": ver,
                            "status": if f.suppressed.is_some() { "unaffected" } else { "affected" },
                        }],
                    }),
                    None => json!({"ref": r}),
                })
                .collect();
            // Per-ref notes live in vulnerability-level properties because the
            // schema allows only `ref` and `versions` inside `affects` items.
            let mut notes: Vec<(&str, String)> = Vec::new();
            for f in &group {
                if let Some(reason) = &f.suppressed {
                    notes.push((
                        "infrazeug:not-affected",
                        format!("{}: {reason}", f.bom_ref),
                    ));
                }
                if let Some(via) = &f.via {
                    notes.push(("infrazeug:via", format!("{}: {via}", f.bom_ref)));
                }
            }
            notes.sort();
            notes.dedup();
            let properties: Vec<Value> = notes
                .into_iter()
                .map(|(n, v)| json!({"name": n, "value": v}))
                .collect();
            let mut v = json!({
                "id": id,
                "source": {"name": "OSV", "url": format!("https://osv.dev/vulnerability/{id}")},
                "ratings": [rating],
                "description": first.summary,
                "analysis": analysis,
                "affects": affects,
            });
            if !properties.is_empty() {
                v["properties"] = json!(properties);
            }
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
