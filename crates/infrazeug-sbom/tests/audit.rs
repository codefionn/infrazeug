//! Audit pipeline against a local mock of OSV: batching, pagination, cache
//! TTL and offline behaviour, plus report formats built from canned answers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use infrazeug_sbom::audit::{self, Severity, UNCHECKED_OFFLINE};
use infrazeug_sbom::cache::{Cache, QUERY_TTL_SECS};
use infrazeug_sbom::ignore::Ignore;
use infrazeug_sbom::osv::{self, Answers, Query, MAX_BATCH};
use infrazeug_sbom::packages::{SOURCE_NAME, SOURCE_VERSION};
use infrazeug_sbom::{cyclonedx, sarif, vex, Component, ComponentKind, Distro, Sbom, Store};
use serde_json::{json, Value};

#[derive(Default)]
struct Mock {
    batches: Mutex<Vec<Value>>,
    vuln_gets: Mutex<Vec<String>>,
}

struct Server {
    rt: tokio::runtime::Runtime,
    url: String,
    mock: Arc<Mock>,
}

fn vuln_doc(id: &str) -> Value {
    json!({
        "id": id,
        "aliases": ["CVE-2023-0001"],
        "summary": format!("{id} summary"),
        "modified": "2026-01-01T00:00:00Z",
        "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}],
        "affected": [{
            "package": {"name": "openssl", "ecosystem": "Debian:12"},
            "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "0"}, {"fixed": "3.0.10-1"}]}],
        }],
    })
}

fn server() -> Server {
    let mock = Arc::new(Mock::default());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    async fn batch(State(m): State<Arc<Mock>>, Json(body): Json<Value>) -> Json<Value> {
        m.batches.lock().unwrap().push(body.clone());
        let results: Vec<Value> = body["queries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|q| {
                match (
                    q["package"]["name"].as_str().unwrap(),
                    q["page_token"].as_str(),
                ) {
                    ("paged", None) => json!({
                        "vulns": [{"id": "PAGED-1", "modified": "2026-01-01T00:00:00Z"}],
                        "next_page_token": "t1",
                    }),
                    ("paged", Some(_)) => {
                        json!({"vulns": [{"id": "PAGED-2", "modified": "2026-01-01T00:00:00Z"}]})
                    }
                    ("openssl", _) => {
                        json!({"vulns": [{"id": "DSA-1", "modified": "2026-01-01T00:00:00Z"}]})
                    }
                    _ => json!({}),
                }
            })
            .collect();
        Json(json!({ "results": results }))
    }
    async fn vuln(State(m): State<Arc<Mock>>, Path(id): Path<String>) -> Json<Value> {
        m.vuln_gets.lock().unwrap().push(id.clone());
        Json(vuln_doc(&id))
    }
    let app = Router::new()
        .route("/v1/querybatch", post(batch))
        .route("/v1/vulns/{id}", get(vuln))
        .with_state(mock.clone());
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    rt.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server { rt, url, mock }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = &self.rt;
    }
}

fn q(name: &str) -> Query {
    Query {
        ecosystem: "Debian:12".into(),
        name: name.into(),
        version: "1.0".into(),
    }
}

#[test]
fn batches_at_the_osv_limit() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let qs: Vec<Query> = (0..2500).map(|i| q(&format!("pkg{i}"))).collect();
    let (a, _) = osv::resolve_blocking(&qs, Some(&s.url), &Cache::new(d.path()), 1000).unwrap();
    assert_eq!(a.len(), 2500);
    assert!(a.values().all(|v| v.as_deref() == Some(&[][..])));
    let sizes: Vec<usize> = s
        .mock
        .batches
        .lock()
        .unwrap()
        .iter()
        .map(|b| b["queries"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, vec![MAX_BATCH, MAX_BATCH, 500]);
}

#[test]
fn follows_next_page_token() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let (a, _) =
        osv::resolve_blocking(&[q("paged")], Some(&s.url), &Cache::new(d.path()), 1000).unwrap();
    let ids: Vec<&str> = a[&q("paged")]
        .as_ref()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["PAGED-1", "PAGED-2"]);
    let b = s.mock.batches.lock().unwrap();
    assert_eq!(b.len(), 2);
    assert!(b[0]["queries"][0].get("page_token").is_none());
    assert_eq!(b[1]["queries"][0]["page_token"], "t1");
    // Queries carry package name, ecosystem and version, not a purl.
    assert_eq!(b[0]["queries"][0]["package"]["ecosystem"], "Debian:12");
    assert_eq!(b[0]["queries"][0]["version"], "1.0");
}

#[test]
fn cache_ttl_controls_network_use() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let cache = Cache::new(d.path());
    let qs = [q("openssl")];
    let run = |now| {
        osv::resolve_blocking(&qs, Some(&s.url), &cache, now)
            .unwrap()
            .0
    };
    let first = run(1000);
    assert_eq!(first[&qs[0]].as_ref().unwrap()[0]["id"], "DSA-1");
    assert_eq!(s.mock.batches.lock().unwrap().len(), 1);
    run(1000 + QUERY_TTL_SECS - 1);
    assert_eq!(s.mock.batches.lock().unwrap().len(), 1, "fresh: no request");
    run(1000 + QUERY_TTL_SECS + 1);
    assert_eq!(s.mock.batches.lock().unwrap().len(), 2, "expired: refetch");
    // Details are keyed by id+modified and were not fetched again.
    assert_eq!(s.mock.vuln_gets.lock().unwrap().len(), 1);
}

#[test]
fn offline_uses_cache_at_any_age_and_never_connects() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let cache = Cache::new(d.path());
    let qs = [q("openssl"), q("uncached")];
    osv::resolve_blocking(&qs[..1], Some(&s.url), &cache, 1000).unwrap();
    let requests = s.mock.batches.lock().unwrap().len();

    // A listener nobody accepts from: any connection attempt would queue here.
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let _ = trap.local_addr().unwrap();
    let (a, _) = osv::resolve_blocking(&qs, None, &cache, 1000 + 100 * QUERY_TTL_SECS).unwrap();
    assert!(a[&qs[0]].is_some(), "stale cache still answers offline");
    assert!(a[&qs[1]].is_none(), "uncached query stays unanswered");
    assert_eq!(s.mock.batches.lock().unwrap().len(), requests);
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn network_error_fails_the_whole_call() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let d = tempfile::tempdir().unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let err = osv::resolve_blocking(&[q("a")], Some(&url), &Cache::new(d.path()), 1).unwrap_err();
    assert!(matches!(err, infrazeug_sbom::Error::Http(_)), "{err}");
}

#[test]
fn works_inside_a_running_runtime() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = rt.block_on(async {
        osv::resolve_blocking(&[q("a")], Some(&s.url), &Cache::new(d.path()), 1)
    });
    assert!(r.is_ok());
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
        arch: Some("amd64".into()),
        digest: None,
        properties,
        children: Vec::new(),
    }
}

fn fixture_sbom() -> Sbom {
    Sbom {
        machine: "web-1".into(),
        generated_at: Some("2026-10-27T10:15:00Z".into()),
        distro: Some(Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            pretty_name: Some("Debian GNU/Linux 12 (bookworm)".into()),
            id_like: vec![],
        }),
        components: vec![
            pkg("libssl3", "3.0.9-1", Some(("openssl", "3.0.9-1"))),
            pkg("openssl", "3.0.9-1", Some(("openssl", "3.0.9-1"))),
            pkg("curl", "7.88.1-10", Some(("curl", "7.88.1-10"))),
            Component {
                kind: ComponentKind::HelmChart,
                name: "nginx".into(),
                version: Some("1.2.0".into()),
                purl: "pkg:helm/nginx/nginx@1.2.0".into(),
                arch: None,
                digest: None,
                properties: BTreeMap::new(),
                children: Vec::new(),
            },
            Component {
                kind: ComponentKind::ContainerImage,
                name: "nginx".into(),
                version: Some("1.25".into()),
                purl: "pkg:oci/nginx@sha256%3Aabc".into(),
                arch: None,
                digest: Some("sha256:abc".into()),
                properties: BTreeMap::new(),
                children: Vec::new(),
            },
        ],
    }
}

fn canned() -> Answers {
    let mut a = Answers::new();
    a.insert(
        Query {
            ecosystem: "Debian:12".into(),
            name: "openssl".into(),
            version: "3.0.9-1".into(),
        },
        Some(vec![vuln_doc("DSA-1")]),
    );
    a.insert(
        Query {
            ecosystem: "Debian:12".into(),
            name: "curl".into(),
            version: "7.88.1-10".into(),
        },
        Some(vec![json!({
            "id": "CVE-2024-0002",
            "summary": "curl thing",
            "database_specific": {"severity": "LOW"},
        })]),
    );
    a
}

fn report(ignore: &Ignore) -> audit::MachineReport {
    audit::audit(
        &fixture_sbom(),
        "20261027T101500Z",
        "store/web-1/20261027T101500Z.cdx.json",
        &canned(),
        ignore,
    )
}

fn golden(name: &str, got: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    assert_eq!(got, std::fs::read_to_string(&path).unwrap(), "{name}");
}

#[test]
fn os_packages_use_source_name_and_helm_image_are_unchecked() {
    let r = report(&Ignore::default());
    // libssl3 and openssl share one query but are two findings.
    let dsa: Vec<_> = r.findings.iter().filter(|f| f.id == "DSA-1").collect();
    assert_eq!(dsa.len(), 2);
    assert_eq!(dsa[0].fixed.as_deref(), Some("3.0.10-1"));
    assert_eq!(dsa[0].severity, Severity::Critical);
    let kinds: Vec<_> = r.unchecked.iter().map(|u| u.kind).collect();
    assert_eq!(
        kinds,
        [ComponentKind::HelmChart, ComponentKind::ContainerImage]
    );
    assert!(r.findings.iter().all(|f| f.id != "nginx"));
}

#[test]
fn missing_answers_are_listed_as_unchecked_offline() {
    let r = audit::audit(
        &fixture_sbom(),
        "s",
        "p",
        &Answers::new(),
        &Ignore::default(),
    );
    assert!(r.findings.is_empty());
    let offline = r
        .unchecked
        .iter()
        .filter(|u| u.reason == UNCHECKED_OFFLINE)
        .count();
    assert_eq!(offline, 3);
}

#[test]
fn json_report_golden() {
    let v = audit::to_json(&[report(&Ignore::default())], Severity::Low);
    golden(
        "audit.json",
        &(serde_json::to_string_pretty(&v).unwrap() + "\n"),
    );
}

#[test]
fn threshold_filters_and_suppression_moves_findings() {
    let ig = Ignore::parse(
        "[[ignore]]\nid = \"CVE-2023-0001\"\nreason = \"patched out of band\"\npurl = \"pkg:deb/debian/libssl3*\"\n",
        "2026-10-27",
    )
    .unwrap();
    let r = report(&ig);
    assert_eq!(r.active(Severity::Low).len(), 2, "openssl + curl");
    assert_eq!(r.suppressed(Severity::Low).len(), 1, "libssl3 via alias");
    assert_eq!(r.active(Severity::High).len(), 1);
    assert_eq!(r.active(Severity::Critical).len(), 1);
    assert_eq!(
        audit::active_count(std::slice::from_ref(&r), Severity::Critical),
        1
    );
    let only_low = audit::active_count(&[r], Severity::Low);
    assert_eq!(only_low, 2);
}

#[test]
fn sarif_is_structurally_valid() {
    let ig = Ignore::parse(
        "[[ignore]]\nid = \"CVE-2024-0002\"\nreason = \"accepted\"\n",
        "2026-10-27",
    )
    .unwrap();
    let s = sarif::render(&[report(&ig)], Severity::Low);
    assert_eq!(s["version"], "2.1.0");
    assert!(s["$schema"].as_str().unwrap().contains("sarif"));
    let run = &s["runs"][0];
    let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
    let ids: Vec<&str> = rules.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["CVE-2024-0002", "DSA-1"], "one rule per vuln id");
    let results = run["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for r in results {
        let idx = r["ruleIndex"].as_u64().unwrap() as usize;
        assert_eq!(rules[idx]["id"], r["ruleId"]);
        assert!(["error", "warning", "note"].contains(&r["level"].as_str().unwrap()));
        let loc = &r["locations"][0];
        assert_eq!(
            loc["physicalLocation"]["artifactLocation"]["uri"],
            "store/web-1/20261027T101500Z.cdx.json"
        );
        let l = &loc["logicalLocations"][0];
        assert!(l["fullyQualifiedName"]
            .as_str()
            .unwrap()
            .starts_with("web-1/pkg:deb/"));
    }
    let crit = results.iter().find(|r| r["ruleId"] == "DSA-1").unwrap();
    assert_eq!(crit["level"], "error");
    let sup = results
        .iter()
        .find(|r| r["ruleId"] == "CVE-2024-0002")
        .unwrap();
    assert_eq!(sup["suppressions"][0]["justification"], "accepted");
}

#[test]
fn vex_side_file_leaves_snapshot_alone_and_follows_retention() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path()).with_keep(2);
    let sbom = fixture_sbom();
    let body = cyclonedx::render(&sbom, false);
    let at = |n: u64| UNIX_EPOCH + Duration::from_secs(1_793_000_000 + n);
    let snap = store.save_at("web-1", &body, at(0)).unwrap();

    let ig = Ignore::parse(
        "[[ignore]]\nid = \"CVE-2024-0002\"\nreason = \"accepted\"\n",
        "2026-10-27",
    )
    .unwrap();
    let rep = audit::audit(
        &sbom,
        &snap.timestamp,
        &snap.path.display().to_string(),
        &canned(),
        &ig,
    );
    let vex_path = store
        .save_vex(&snap, &vex::render(&rep, "2026-10-27T10:20:00Z"))
        .unwrap();
    assert_eq!(
        vex_path.file_name().unwrap().to_str().unwrap(),
        format!("{}.vex.json", snap.timestamp)
    );
    assert_eq!(
        std::fs::read_to_string(&snap.path).unwrap(),
        body,
        "snapshot unchanged"
    );

    let v: Value = serde_json::from_str(&std::fs::read_to_string(&vex_path).unwrap()).unwrap();
    assert_eq!(v["specVersion"], "1.6");
    let vulns = v["vulnerabilities"].as_array().unwrap();
    let dsa = vulns.iter().find(|x| x["id"] == "DSA-1").unwrap();
    assert_eq!(dsa["analysis"]["state"], "in_triage");
    assert_eq!(dsa["affects"].as_array().unwrap().len(), 2);
    assert_eq!(dsa["source"]["name"], "OSV");
    let sup = vulns.iter().find(|x| x["id"] == "CVE-2024-0002").unwrap();
    assert_eq!(sup["analysis"]["state"], "not_affected");
    assert_eq!(sup["analysis"]["detail"], "accepted");
    // Refs resolve to components of the snapshot.
    let doc: Value = serde_json::from_str(&body).unwrap();
    let refs: Vec<&str> = doc["components"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["bom-ref"].as_str())
        .collect();
    for a in dsa["affects"].as_array().unwrap() {
        assert!(refs.contains(&a["ref"].as_str().unwrap()), "{a}");
    }

    // The side file is not a snapshot.
    assert_eq!(store.snapshots("web-1").unwrap().len(), 1);
    let s2 = store.save_at("web-1", &body, at(10)).unwrap();
    let s3 = store.save_at("web-1", &body, at(20)).unwrap();
    assert!(!vex_path.exists(), "pruned snapshot takes its vex along");
    store.save_vex(&s2, "{}").unwrap();
    store.save_vex(&s3, "{}").unwrap();
    assert!(store.vex_path(&s3).exists());
    assert_eq!(store.snapshots("web-1").unwrap().len(), 2);
    // An orphan left behind by older code is cleaned on the next save.
    let orphan = d.path().join("web-1/20200101T000000Z.vex.json");
    std::fs::write(&orphan, "{}").unwrap();
    store.save_at("web-1", &body, at(30)).unwrap();
    assert!(!orphan.exists());
}
