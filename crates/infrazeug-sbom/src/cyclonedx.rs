//! CycloneDX 1.6 JSON writer and reader.
//!
//! Output uses typed structs, so key order is the field order below and does
//! not depend on serde_json feature flags. Deterministic mode drops the
//! timestamp, sorts components, derives bom-refs from content and derives the
//! serial number from a hash of the body, so equal inputs give equal bytes.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{Component, ComponentKind, Distro, Sbom};
use crate::{Error, Result};

const ARCH: &str = "infrazeug:arch";
const PRETTY: &str = "infrazeug:pretty-name";
const ID_LIKE: &str = "infrazeug:id-like";

#[derive(Serialize, Deserialize)]
struct Bom {
    #[serde(rename = "bomFormat")]
    bom_format: String,
    #[serde(rename = "specVersion")]
    spec_version: String,
    #[serde(rename = "serialNumber")]
    serial_number: String,
    version: u32,
    metadata: Metadata,
    #[serde(default)]
    components: Vec<Comp>,
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<Tools>,
    component: Comp,
}

#[derive(Serialize, Deserialize)]
struct Tools {
    components: Vec<Comp>,
}

#[derive(Serialize, Deserialize)]
struct Comp {
    #[serde(rename = "type")]
    ty: String,
    #[serde(rename = "bom-ref", default, skip_serializing_if = "String::is_empty")]
    bom_ref: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purl: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hashes: Vec<Hash>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    properties: Vec<Prop>,
}

#[derive(Serialize, Deserialize)]
struct Hash {
    alg: String,
    content: String,
}

#[derive(Serialize, Deserialize)]
struct Prop {
    name: String,
    value: String,
}

fn type_of(k: ComponentKind) -> &'static str {
    match k {
        ComponentKind::OsPackage => "library",
        ComponentKind::HelmChart => "application",
        ComponentKind::ContainerImage => "container",
    }
}

fn props(m: &BTreeMap<String, String>) -> Vec<Prop> {
    m.iter()
        .map(|(k, v)| Prop {
            name: k.clone(),
            value: v.clone(),
        })
        .collect()
}

fn hashes(digest: &Option<String>) -> Vec<Hash> {
    let Some((algo, hex)) = digest.as_deref().and_then(|d| d.split_once(':')) else {
        return Vec::new();
    };
    let alg = match algo {
        "sha256" => "SHA-256",
        "sha512" => "SHA-512",
        _ => return Vec::new(),
    };
    vec![Hash {
        alg: alg.into(),
        content: hex.into(),
    }]
}

/// Base for a stable bom-ref; helm charts share a purl across releases.
fn ref_base(c: &Component) -> String {
    match c.kind {
        ComponentKind::HelmChart => format!(
            "helm:{}/{}",
            c.properties
                .get("infrazeug:helm:namespace")
                .map_or("", String::as_str),
            c.properties
                .get("infrazeug:helm:release")
                .map_or(c.name.as_str(), String::as_str),
        ),
        _ => c.purl.clone(),
    }
}

fn os_comp(d: &Distro) -> Comp {
    let mut properties = Vec::new();
    if let Some(p) = &d.pretty_name {
        properties.push(Prop {
            name: PRETTY.into(),
            value: p.clone(),
        });
    }
    if !d.id_like.is_empty() {
        properties.push(Prop {
            name: ID_LIKE.into(),
            value: d.id_like.join(" "),
        });
    }
    Comp {
        ty: "operating-system".into(),
        bom_ref: format!("os:{}", d.qualifier()),
        name: d.id.clone(),
        version: d.version_id.clone(),
        purl: None,
        hashes: Vec::new(),
        properties,
    }
}

/// Components in the canonical output order shared by all renderers.
pub(crate) fn sorted_components(sbom: &Sbom) -> Vec<&Component> {
    let mut sorted: Vec<&Component> = sbom.components.iter().collect();
    sorted.sort_by(|a, b| {
        (
            a.kind,
            &a.name,
            &a.version,
            &a.purl,
            &a.digest,
            &a.properties,
        )
            .cmp(&(
                b.kind,
                &b.name,
                &b.version,
                &b.purl,
                &b.digest,
                &b.properties,
            ))
    });
    sorted
}

/// Each component with the `bom-ref` [`render`] gives it, in output order.
/// Duplicates of one base get a `#n` suffix. Other documents (VEX) use this to
/// point at the same components.
pub fn component_refs(sbom: &Sbom) -> Vec<(&Component, String)> {
    let mut used: HashMap<String, u32> = HashMap::new();
    sorted_components(sbom)
        .into_iter()
        .map(|c| {
            let base = ref_base(c);
            let n = used.entry(base.clone()).or_insert(0);
            *n += 1;
            let bom_ref = if *n == 1 { base } else { format!("{base}#{n}") };
            (c, bom_ref)
        })
        .collect()
}

/// Render CycloneDX 1.6 JSON (pretty, trailing newline).
pub fn render(sbom: &Sbom, deterministic: bool) -> String {
    let mut components: Vec<Comp> = sbom.distro.iter().map(os_comp).collect();
    for (c, bom_ref) in component_refs(sbom) {
        let mut properties = props(&c.properties);
        if let Some(a) = &c.arch {
            properties.insert(
                0,
                Prop {
                    name: ARCH.into(),
                    value: a.clone(),
                },
            );
        }
        components.push(Comp {
            ty: type_of(c.kind).into(),
            bom_ref,
            name: c.name.clone(),
            version: c.version.clone(),
            purl: Some(c.purl.clone()),
            hashes: hashes(&c.digest),
            properties,
        });
    }
    let mut bom = Bom {
        bom_format: "CycloneDX".into(),
        spec_version: "1.6".into(),
        serial_number: String::new(),
        version: 1,
        metadata: Metadata {
            timestamp: if deterministic {
                None
            } else {
                sbom.generated_at.clone()
            },
            tools: Some(Tools {
                components: vec![Comp {
                    ty: "application".into(),
                    bom_ref: String::new(),
                    name: "infrazeug-sbom".into(),
                    version: None,
                    purl: None,
                    hashes: Vec::new(),
                    properties: Vec::new(),
                }],
            }),
            component: Comp {
                ty: "device".into(),
                bom_ref: format!("machine:{}", sbom.machine),
                name: sbom.machine.clone(),
                version: None,
                purl: None,
                hashes: Vec::new(),
                properties: Vec::new(),
            },
        },
        components,
    };
    // Serial is a UUID-shaped hash of the body, so it only changes with content.
    let digest = Sha256::digest(to_json(&bom).as_bytes());
    let mut b: [u8; 16] = digest[..16].try_into().expect("sha256 is 32 bytes");
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    bom.serial_number = format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    );
    to_json(&bom)
}

fn to_json(bom: &Bom) -> String {
    let mut s = serde_json::to_string_pretty(bom).expect("bom serializes");
    s.push('\n');
    s
}

/// Read back a document written by [`render`]. Foreign documents load too, as
/// far as their components map onto the model; unknown types are skipped.
pub fn parse(json: &str) -> Result<Sbom> {
    let bom: Bom = serde_json::from_str(json).map_err(|source| Error::Json {
        what: "cyclonedx",
        source,
    })?;
    let mut distro = None;
    let mut components = Vec::new();
    for c in bom.components {
        let mut properties: BTreeMap<String, String> = c
            .properties
            .into_iter()
            .map(|p| (p.name, p.value))
            .collect();
        let kind = match c.ty.as_str() {
            "operating-system" => {
                distro = Some(Distro {
                    id: c.name,
                    version_id: c.version,
                    pretty_name: properties.remove(PRETTY),
                    id_like: properties
                        .remove(ID_LIKE)
                        .map(|s| s.split_whitespace().map(str::to_string).collect())
                        .unwrap_or_default(),
                });
                continue;
            }
            "library" => ComponentKind::OsPackage,
            "application" => ComponentKind::HelmChart,
            "container" => ComponentKind::ContainerImage,
            _ => continue,
        };
        let digest = c.hashes.first().and_then(|h| match h.alg.as_str() {
            "SHA-256" => Some(format!("sha256:{}", h.content)),
            "SHA-512" => Some(format!("sha512:{}", h.content)),
            _ => None,
        });
        components.push(Component {
            kind,
            name: c.name,
            version: c.version,
            purl: c.purl.unwrap_or_default(),
            arch: properties.remove(ARCH),
            digest,
            properties,
        });
    }
    Ok(Sbom {
        machine: bom.metadata.component.name,
        generated_at: bom.metadata.timestamp,
        distro,
        components,
    })
}
