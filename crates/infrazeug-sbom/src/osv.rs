//! OSV.dev client and the mapping from a host distro to an OSV ecosystem.
//!
//! This is the only module that opens a network connection, and only when
//! the caller passes a [`Client`]. No credentials are involved.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache::{Cache, QUERY_TTL_SECS};
use crate::model::Distro;
use crate::{Error, Result};

pub const DEFAULT_URL: &str = "https://api.osv.dev";
/// Environment variable that overrides the OSV base URL (used by tests).
pub const URL_ENV: &str = "INFRAZEUG_OSV_URL";
/// OSV rejects `querybatch` requests with more queries than this.
pub const MAX_BATCH: usize = 1000;
/// Vulnerability detail requests in flight at once.
pub const VULN_CONCURRENCY: usize = 8;

/// One package version to look up. Deduplicated by all three fields.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Query {
    pub ecosystem: String,
    pub name: String,
    pub version: String,
}

/// A hit from `querybatch`: advisory id and its last-modified stamp.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VulnRef {
    pub id: String,
    #[serde(default)]
    pub modified: String,
}

/// Raw OSV advisories per query. `None` means no answer is available
/// (offline without a cache entry).
pub type Answers = HashMap<Query, Option<Vec<Value>>>;

/// Base URL from [`URL_ENV`], else [`DEFAULT_URL`].
pub fn base_url() -> String {
    std::env::var(URL_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_URL.to_string())
}

/// OSV ecosystem for a distro, or `None` when OSV has no matching one.
///
/// Assumptions, from the OSV ecosystem list: Debian is `Debian:<major>`;
/// Ubuntu is `Ubuntu:<YY.MM>` with `:LTS` appended for April releases of even
/// years; Alpine is `Alpine:v<major.minor>`; Rocky and Alma use the major
/// version. RHEL maps to the bare `Red Hat` ecosystem, which OSV only fills
/// for some products, so results there are best effort.
pub fn ecosystem(d: &Distro) -> Option<String> {
    let v = d.version_id.as_deref()?.trim();
    let mut parts = v.split('.');
    let major = parts.next().filter(|s| !s.is_empty())?;
    let minor = parts.next();
    match d.id.as_str() {
        "debian" => Some(format!("Debian:{major}")),
        "ubuntu" => {
            let minor = minor?;
            let even = major.parse::<u32>().ok()? % 2 == 0;
            let lts = even && minor == "04";
            Some(format!(
                "Ubuntu:{major}.{minor}{}",
                if lts { ":LTS" } else { "" }
            ))
        }
        "alpine" => Some(format!("Alpine:v{major}.{}", minor?)),
        "rocky" => Some(format!("Rocky Linux:{major}")),
        "almalinux" => Some(format!("AlmaLinux:{major}")),
        "rhel" => Some("Red Hat".to_string()),
        _ => None,
    }
}

/// HTTP client for the two OSV endpoints the audit needs.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    pub fn new(base: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("infrazeug-sbom/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
        })
    }

    async fn send(&self, url: &str, req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Http(format!("{url}: {}", chain(&e))))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let body: String = body.chars().take(200).collect();
            return Err(Error::Http(format!("{url}: HTTP {status} {body}")));
        }
        resp.json()
            .await
            .map_err(|e| Error::Http(format!("{url}: bad response: {e}")))
    }

    /// Look up `queries`, batching at [`MAX_BATCH`] and following
    /// `next_page_token` per query. The result lines up with `queries`.
    pub async fn query_batch(&self, queries: &[Query]) -> Result<Vec<Vec<VulnRef>>> {
        let url = format!("{}/v1/querybatch", self.base);
        let mut out: Vec<Vec<VulnRef>> = vec![Vec::new(); queries.len()];
        // (query index, page token)
        let mut pending: Vec<(usize, Option<String>)> =
            (0..queries.len()).map(|i| (i, None)).collect();
        while !pending.is_empty() {
            let mut next = Vec::new();
            for chunk in pending.chunks(MAX_BATCH) {
                let body = json!({
                    "queries": chunk.iter().map(|(i, tok)| {
                        let q = &queries[*i];
                        let mut o = json!({
                            "package": {"name": q.name, "ecosystem": q.ecosystem},
                            "version": q.version,
                        });
                        if let Some(t) = tok {
                            o["page_token"] = json!(t);
                        }
                        o
                    }).collect::<Vec<_>>()
                });
                let v = self.send(&url, self.http.post(&url).json(&body)).await?;
                let results = v
                    .get("results")
                    .and_then(Value::as_array)
                    .filter(|r| r.len() == chunk.len())
                    .ok_or_else(|| {
                        Error::Http(format!("{url}: results do not match the queries sent"))
                    })?;
                for ((i, _), r) in chunk.iter().zip(results) {
                    for h in r
                        .get("vulns")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if let Ok(h) = serde_json::from_value::<VulnRef>(h.clone()) {
                            out[*i].push(h);
                        }
                    }
                    if let Some(t) = r
                        .get("next_page_token")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        next.push((*i, Some(t.to_string())));
                    }
                }
            }
            pending = next;
        }
        Ok(out)
    }

    /// Full advisory for `id`.
    pub async fn vuln(&self, id: &str) -> Result<Value> {
        let url = format!("{}/v1/vulns/{}", self.base, id);
        self.send(&url, self.http.get(&url)).await
    }
}

fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

/// Answer `queries` from the cache and, unless `client` is `None`, from OSV.
///
/// Without a client (offline) the cache is read at any age and never written;
/// queries it cannot fully answer map to `None`. With a client, answers
/// younger than 24 hours come from the cache and the rest go out in batches.
/// Any network error fails the whole call, so partial data is never used.
/// Cache write failures only add to `warnings`.
pub async fn resolve(
    queries: &[Query],
    client: Option<&Client>,
    cache: &Cache,
    now: i64,
    warnings: &mut Vec<String>,
) -> Result<Answers> {
    let unique: Vec<Query> = queries
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let max_age = client.map(|_| QUERY_TTL_SECS);
    let mut refs: HashMap<Query, Vec<VulnRef>> = HashMap::new();
    let mut stale = Vec::new();
    for q in &unique {
        match cache.get_query(q, now, max_age) {
            Some(r) => {
                refs.insert(q.clone(), r);
            }
            None => stale.push(q.clone()),
        }
    }
    if let Some(client) = client {
        if !stale.is_empty() {
            let fetched = client.query_batch(&stale).await?;
            for (q, r) in stale.drain(..).zip(fetched) {
                if let Err(e) = cache.put_query(&q, now, &r) {
                    warnings.push(format!("osv cache: {e}"));
                }
                refs.insert(q, r);
            }
        }
    }
    let mut details: HashMap<VulnRef, Value> = HashMap::new();
    let wanted: BTreeSet<(String, String)> = refs
        .values()
        .flatten()
        .map(|r| (r.id.clone(), r.modified.clone()))
        .collect();
    let mut missing: Vec<VulnRef> = Vec::new();
    for (id, modified) in wanted {
        let r = VulnRef { id, modified };
        match cache.get_vuln(&r) {
            Some(d) => {
                details.insert(r, d);
            }
            None => missing.push(r),
        }
    }
    if let Some(c) = client {
        use futures::stream::{StreamExt, TryStreamExt};
        let fetched: Vec<(VulnRef, Value)> = futures::stream::iter(missing)
            .map(|r| async move {
                let d = c.vuln(&r.id).await?;
                Ok::<_, Error>((r, d))
            })
            .buffer_unordered(VULN_CONCURRENCY)
            .try_collect()
            .await?;
        for (r, d) in fetched {
            if let Err(e) = cache.put_vuln(&r, &d) {
                warnings.push(format!("osv cache: {e}"));
            }
            details.insert(r, d);
        }
    }
    let mut out = Answers::new();
    for q in unique {
        let answer = refs.get(&q).and_then(|rs| {
            rs.iter()
                .map(|r| details.get(r).cloned())
                .collect::<Option<Vec<Value>>>()
        });
        out.insert(q, answer);
    }
    Ok(out)
}

/// Run [`resolve`] to completion on a private runtime in a helper thread, so
/// it also works when the caller is already inside a tokio runtime.
pub fn resolve_blocking(
    queries: &[Query],
    base_url: Option<&str>,
    cache: &Cache,
    now: i64,
) -> Result<(Answers, Vec<String>)> {
    let client = base_url.map(Client::new).transpose()?;
    std::thread::scope(|s| {
        s.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::Http(e.to_string()))?;
            let mut warnings = Vec::new();
            let a = rt.block_on(resolve(queries, client.as_ref(), cache, now, &mut warnings))?;
            Ok((a, warnings))
        })
        .join()
        .unwrap_or_else(|_| Err(Error::Http("audit worker panicked".into())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(id: &str, v: Option<&str>) -> Distro {
        Distro {
            id: id.into(),
            version_id: v.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn ecosystem_table() {
        let cases: [(&str, Option<&str>, Option<&str>); 17] = [
            ("debian", Some("12"), Some("Debian:12")),
            ("debian", Some("11"), Some("Debian:11")),
            ("debian", None, None),
            ("ubuntu", Some("22.04"), Some("Ubuntu:22.04:LTS")),
            ("ubuntu", Some("24.04"), Some("Ubuntu:24.04:LTS")),
            ("ubuntu", Some("23.10"), Some("Ubuntu:23.10")),
            ("ubuntu", Some("23.04"), Some("Ubuntu:23.04")),
            ("alpine", Some("3.19.1"), Some("Alpine:v3.19")),
            ("alpine", Some("3.20"), Some("Alpine:v3.20")),
            ("rocky", Some("9.3"), Some("Rocky Linux:9")),
            ("almalinux", Some("8.9"), Some("AlmaLinux:8")),
            ("rhel", Some("9.2"), Some("Red Hat")),
            ("fedora", Some("40"), None),
            ("linuxmint", Some("21"), None),
            ("arch", None, None),
            ("alpine", Some("3"), None),
            ("ubuntu", Some("22"), None),
        ];
        for (id, v, want) in cases {
            assert_eq!(ecosystem(&d(id, v)).as_deref(), want, "{id} {v:?}");
        }
    }
}
