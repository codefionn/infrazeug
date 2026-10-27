//! Read-only SBOM tools and resources (`sbom_query`, `sbom_audit`,
//! `sbom://<machine>/latest`).
//!
//! Security invariants: no secrets are involved, nothing is written (no VEX
//! side file, no cache fill), and `sbom_audit` is cache-only. It resolves
//! OSV answers with no base URL, so no HTTP client is ever built.

use infrazeug_sbom::audit::{self, Severity};
use infrazeug_sbom::cache::Cache;
use infrazeug_sbom::ignore::Ignore;
use infrazeug_sbom::{cyclonedx, osv, query, time, Component, ComponentKind, Store};
use rmcp::model::{AnnotateAble, RawResource, Resource, ResourceContents};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

pub const SBOM_QUERY: &str = "sbom_query";
pub const SBOM_AUDIT: &str = "sbom_audit";

/// URI scheme prefix of SBOM resources.
pub const SBOM_URI_PREFIX: &str = "sbom://";

/// Ignore file read relative to the working directory (same as the CLI).
const DEFAULT_IGNORE_FILE: &str = "./.infrazeug/sbom-ignore.toml";

/// Input for the `sbom_query` builtin.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SbomQueryInput {
    /// Glob matched case-insensitively against package name and purl (e.g. `openssl*`).
    pub pattern: String,
    /// Limit the search to one machine.
    #[serde(default)]
    pub machine: Option<String>,
    /// Limit to one component type: `os`, `helm` or `image`.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

/// Input for the `sbom_audit` builtin. Always offline: only cached OSV answers are used.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SbomAuditInput {
    /// Audit one machine (default: all machines in the store).
    pub machine: Option<String>,
    /// Minimum severity to report: `low` (default), `medium`, `high` or `critical`.
    pub min_severity: Option<String>,
}

/// Error split matching MCP error kinds.
#[derive(Debug)]
pub enum SbomToolError {
    /// Bad input (maps to invalid_params).
    Invalid(String),
    /// Runtime failure (maps to internal_error).
    Internal(String),
}

impl From<infrazeug_sbom::Error> for SbomToolError {
    fn from(e: infrazeug_sbom::Error) -> Self {
        Self::Internal(e.to_string())
    }
}

fn kind_of(s: &str) -> Result<ComponentKind, SbomToolError> {
    match s {
        "os" => Ok(ComponentKind::OsPackage),
        "helm" => Ok(ComponentKind::HelmChart),
        "image" => Ok(ComponentKind::ContainerImage),
        "app" => Ok(ComponentKind::Application),
        _ => Err(SbomToolError::Invalid(format!(
            "unknown type `{s}` (use os, helm, image or app)"
        ))),
    }
}

fn kind_name(k: ComponentKind) -> &'static str {
    match k {
        ComponentKind::OsPackage => "os",
        ComponentKind::HelmChart => "helm",
        ComponentKind::ContainerImage => "image",
        ComponentKind::Application => "app",
    }
}

fn component_json(c: &Component) -> Value {
    let mut v = json!({
        "type": kind_name(c.kind),
        "name": c.name,
        "version": c.version,
        "purl": c.purl,
        "arch": c.arch,
        "digest": c.digest,
        "properties": c.properties,
    });
    if !c.children.is_empty() {
        v["children"] = Value::Array(c.children.iter().map(component_json).collect());
    }
    v
}

/// Search the latest snapshot of each machine.
pub fn query_json(store: &Store, input: SbomQueryInput) -> Result<Value, SbomToolError> {
    let kind = input.kind.as_deref().map(kind_of).transpose()?;
    let hits = query::search(store, &input.pattern, input.machine.as_deref(), kind, false)?;
    Ok(json!({
        "hits": hits.iter().map(|h| json!({
            "machine": h.machine,
            "snapshot": h.timestamp,
            "component": component_json(&h.component),
            "via": h.parent.as_ref().map(|p| p.name.clone()),
        })).collect::<Vec<_>>(),
    }))
}

/// Audit the latest snapshots from cached OSV answers only.
///
/// `cache` is the OSV cache to read. `now` is unix seconds. This never uses
/// the network: `resolve_blocking` gets no base URL, so queries without a
/// cached answer come back as `unchecked (offline, no cache)`.
pub fn audit_json(
    store: &Store,
    cache: &Cache,
    input: SbomAuditInput,
    now: i64,
) -> Result<Value, SbomToolError> {
    let min = match input.min_severity.as_deref() {
        None => Severity::Low,
        Some(s) => Severity::parse_threshold(s).ok_or_else(|| {
            SbomToolError::Invalid(format!(
                "unknown min_severity `{s}` (use low, medium, high or critical)"
            ))
        })?,
    };
    let machines = match &input.machine {
        Some(m) => vec![m.clone()],
        None => store.machines()?,
    };
    let today = time::rfc3339(now)[..10].to_string();
    let ignore = Ignore::load(std::path::Path::new(DEFAULT_IGNORE_FILE), true, &today)?;
    let mut picked = Vec::new();
    for m in &machines {
        let snaps = store.snapshots(m)?;
        let Some(snap) = snaps.into_iter().next() else {
            return Err(SbomToolError::Invalid(format!(
                "no SBOM snapshot for machine `{m}`"
            )));
        };
        let sbom = cyclonedx::parse(&store.load(&snap)?)?;
        picked.push((snap, sbom));
    }
    let queries: Vec<_> = picked.iter().flat_map(|(_, s)| audit::queries(s)).collect();
    // base_url None: cache only, TTL ignored, no HTTP client is built.
    let (answers, resolve_warnings) = osv::resolve_blocking(&queries, None, cache, now)?;
    let reports: Vec<_> = picked
        .iter()
        .map(|(snap, sbom)| {
            audit::audit(
                sbom,
                &snap.timestamp,
                &snap.path.display().to_string(),
                &answers,
                &ignore,
            )
        })
        .collect();
    let mut v = audit::to_json(&reports, min);
    if let Some(o) = v.as_object_mut() {
        o.insert("offline".into(), json!(true));
        let warnings: Vec<&String> = ignore.warnings().iter().chain(&resolve_warnings).collect();
        o.insert("warnings".into(), json!(warnings));
    }
    Ok(v)
}

/// URI of the latest SBOM of `machine`.
pub fn latest_uri(machine: &str) -> String {
    format!("{SBOM_URI_PREFIX}{machine}/latest")
}

/// One resource per machine with a snapshot in the store.
pub fn resources(store: &Store) -> Vec<Resource> {
    store
        .machines()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            RawResource::new(latest_uri(&m), format!("sbom-{m}"))
                .with_title(format!("Latest SBOM of {m}"))
                .with_description(
                    "CycloneDX 1.6 JSON of the newest snapshot (packages, helm charts, images)",
                )
                .with_mime_type("application/json")
                .no_annotation()
        })
        .collect()
}

/// Contents of `sbom://<machine>/latest`.
pub fn read_latest(store: &Store, uri: &str) -> Result<ResourceContents, SbomToolError> {
    let machine = uri
        .strip_prefix(SBOM_URI_PREFIX)
        .and_then(|r| r.strip_suffix("/latest"))
        .filter(|m| !m.is_empty() && !m.contains('/'))
        .ok_or_else(|| {
            SbomToolError::Invalid(format!(
                "bad SBOM URI `{uri}` (use sbom://<machine>/latest)"
            ))
        })?;
    let body = store
        .load_latest(machine)?
        .ok_or_else(|| SbomToolError::Invalid(format!("no SBOM for machine `{machine}`")))?;
    Ok(ResourceContents::text(body, uri.to_string()).with_mime_type("application/json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_roundtrip_rejects_bad() {
        let dir = std::env::temp_dir().join(format!("izmcp-uri-{}", std::process::id()));
        let store = Store::new(&dir);
        assert!(read_latest(&store, "sbom://a/b/latest").is_err());
        assert!(read_latest(&store, "sbom:///latest").is_err());
        assert!(read_latest(&store, "sbom://nope/latest").is_err());
    }

    #[test]
    fn bad_type_is_invalid() {
        assert!(kind_of("zip").is_err());
        assert_eq!(kind_name(kind_of("helm").unwrap()), "helm");
    }
}
