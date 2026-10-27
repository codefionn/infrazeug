//! SPDX 2.3 JSON writer. Same component order and deterministic mode as
//! [`crate::cyclonedx::render`]; CycloneDX stays the canonical stored format.
//!
//! Every top-level component becomes a package that the document DESCRIBES.
//! Nested components are packages too, with a CONTAINS relationship from
//! their parent. In
//! deterministic mode `creationInfo.created` is the Unix epoch, since SPDX
//! requires the field. The document namespace is derived from the machine
//! name and the sorted content, never from the timestamp.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cyclonedx::{ref_tree, RefNode};
use crate::{Component, Distro, Sbom};

const EPOCH: &str = "1970-01-01T00:00:00Z";
const NA: &str = "NOASSERTION";

fn spdx_id_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn package(i: usize, c: &Component) -> Value {
    let mut p = json!({
        "SPDXID": format!("SPDXRef-Package-{}-{}", i + 1, spdx_id_part(&c.name)),
        "name": c.name,
        "downloadLocation": NA,
        "filesAnalyzed": false,
        "licenseConcluded": NA,
        "licenseDeclared": NA,
        "copyrightText": NA,
    });
    let o = p.as_object_mut().expect("object");
    if let Some(v) = &c.version {
        o.insert("versionInfo".into(), json!(v));
    }
    if !c.purl.is_empty() {
        o.insert(
            "externalRefs".into(),
            json!([{
                "referenceCategory": "PACKAGE-MANAGER",
                "referenceType": "purl",
                "referenceLocator": c.purl,
            }]),
        );
    }
    if let Some((alg, hex)) = c.digest.as_deref().and_then(|d| d.split_once(':')) {
        let alg = match alg {
            "sha256" => Some("SHA256"),
            "sha512" => Some("SHA512"),
            _ => None,
        };
        if let Some(alg) = alg {
            o.insert(
                "checksums".into(),
                json!([{ "algorithm": alg, "checksumValue": hex }]),
            );
        }
    }
    if let Some(a) = &c.arch {
        o.insert("comment".into(), json!(format!("arch: {a}")));
    }
    p
}

/// The host OS as a package: same name and version as the CycloneDX
/// operating-system component.
fn os_package(d: &Distro) -> Value {
    let mut p = json!({
        "SPDXID": format!("SPDXRef-OperatingSystem-{}", spdx_id_part(&d.qualifier())),
        "name": d.id,
        "downloadLocation": NA,
        "filesAnalyzed": false,
        "primaryPackagePurpose": "OPERATING-SYSTEM",
        "licenseConcluded": NA,
        "licenseDeclared": NA,
        "copyrightText": NA,
    });
    let o = p.as_object_mut().expect("object");
    if let Some(v) = &d.version_id {
        o.insert("versionInfo".into(), json!(v));
    }
    if let Some(n) = &d.pretty_name {
        o.insert("comment".into(), json!(n));
    }
    p
}

/// Packages in output order (parents before their children) plus the
/// relationships: DESCRIBES for top-level packages, CONTAINS from a parent to
/// each nested one.
fn flatten(
    nodes: &[RefNode<'_>],
    parent: Option<&str>,
    count: &mut usize,
    packages: &mut Vec<Value>,
    rels: &mut Vec<Value>,
) {
    for n in nodes {
        let p = package(*count, n.component);
        *count += 1;
        let id = p["SPDXID"].as_str().expect("id").to_string();
        let (from, kind) = match parent {
            Some(p) => (p, "CONTAINS"),
            None => ("SPDXRef-DOCUMENT", "DESCRIBES"),
        };
        rels.push(json!({
            "spdxElementId": from,
            "relationshipType": kind,
            "relatedSpdxElement": id,
        }));
        packages.push(p);
        flatten(&n.children, Some(&id), count, packages, rels);
    }
}

/// Render SPDX 2.3 JSON (pretty, trailing newline).
pub fn render(sbom: &Sbom, deterministic: bool) -> String {
    let mut packages: Vec<Value> = sbom.distro.iter().map(os_package).collect();
    let mut relationships: Vec<Value> = packages
        .iter()
        .map(|p| {
            json!({
                "spdxElementId": "SPDXRef-DOCUMENT",
                "relationshipType": "DESCRIBES",
                "relatedSpdxElement": p["SPDXID"],
            })
        })
        .collect();
    // The number in an id counts components only, not the OS entry.
    let tree = ref_tree(sbom);
    flatten(&tree, None, &mut 0, &mut packages, &mut relationships);
    let mut h = Sha256::new();
    h.update(sbom.machine.as_bytes());
    h.update([0]);
    h.update(serde_json::to_vec(&packages).expect("packages serialize"));
    let ns = format!(
        "https://infrazeug.invalid/spdx/{}/{}",
        spdx_id_part(&sbom.machine),
        &hex::encode(h.finalize())[..32]
    );
    let created = if deterministic {
        EPOCH.to_string()
    } else {
        sbom.generated_at
            .clone()
            .unwrap_or_else(|| EPOCH.to_string())
    };
    let doc = json!({
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": sbom.machine,
        "documentNamespace": ns,
        "creationInfo": {
            "created": created,
            "creators": ["Tool: infrazeug-sbom"],
        },
        "packages": packages,
        "relationships": relationships,
    });
    let mut s = serde_json::to_string_pretty(&doc).expect("spdx serializes");
    s.push('\n');
    s
}
