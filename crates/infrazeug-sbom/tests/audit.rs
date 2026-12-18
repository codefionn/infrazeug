//! Audit pipeline against a local mock of OSV: batching, pagination, cache
//! TTL and offline behaviour, plus report formats built from canned answers.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

struct Server {
    rt: tokio::runtime::Runtime,
    url: String,
    mock: Arc<Mock>,
}

fn vuln_doc(id: &str) -> Value {
    if id == "UBU-1" {
        return json!({
            "id": id,
            "summary": "ubuntu rated",
            "modified": "2026-01-01T00:00:00Z",
            "severity": [{"type": "Ubuntu", "score": "medium"}],
        });
    }
    if id == "V30-1" {
        return json!({
            "id": id,
            "summary": "v3.0 vector",
            "modified": "2026-01-01T00:00:00Z",
            "severity": [{"type": "CVSS_V3", "score": "CVSS:3.0/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}],
        });
    }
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
                let eco = q["package"]["ecosystem"].as_str().unwrap_or("");
                let name = q["package"]["name"].as_str().unwrap();
                let hit =
                    |id: &str| json!({"vulns": [{"id": id, "modified": "2026-01-01T00:00:00Z"}]});
                if name.starts_with("many") {
                    return hit(&format!("MANY-{name}"));
                }
                match (name, q["page_token"].as_str()) {
                    ("openssl", _) if eco == "Debian:11" => hit("DSA-OLD"),
                    ("monolog/monolog", _) if eco == "Packagist" => hit("PKG-1"),
                    ("lodash", _) if eco == "npm" => hit("NPM-1"),
                    ("ubuntu-thing", _) => hit("UBU-1"),
                    ("v30-thing", _) => hit("V30-1"),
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
        let now = m.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        m.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(40)).await;
        m.in_flight.fetch_sub(1, Ordering::SeqCst);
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
    let trap_addr = trap.local_addr().unwrap();
    // Point the configured OSV base URL at the trap, so a client built from
    // the environment (as the online path does) would connect to it.
    // No other test in this binary reads the variable.
    std::env::set_var(osv::URL_ENV, format!("http://{trap_addr}"));
    assert_eq!(osv::base_url(), format!("http://{trap_addr}"));
    let (a, _) = osv::resolve_blocking(&qs, None, &cache, 1000 + 100 * QUERY_TTL_SECS).unwrap();
    std::env::remove_var(osv::URL_ENV);
    assert!(a[&qs[0]].is_some(), "stale cache still answers offline");
    assert!(a[&qs[1]].is_none(), "uncached query stays unanswered");
    assert_eq!(s.mock.batches.lock().unwrap().len(), requests);
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    // The trap is live: a connection to its address would have shown up.
    let _probe = std::net::TcpStream::connect(trap_addr).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(trap.accept().is_ok(), "trap accepts connections");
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
            sarif::file_uri("store/web-1/20261027T101500Z.cdx.json")
        );
        assert!(loc["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .unwrap()
            .starts_with("file:///"));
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

fn mapped(
    kind: ComponentKind,
    name: &str,
    ver: &str,
    purl: &str,
    eco: &str,
    osv: &str,
) -> Component {
    let mut properties = BTreeMap::new();
    properties.insert(
        infrazeug_sbom::model::PROP_OSV_ECOSYSTEM.to_string(),
        eco.to_string(),
    );
    properties.insert(
        infrazeug_sbom::model::PROP_OSV_NAME.to_string(),
        osv.to_string(),
    );
    Component {
        kind,
        name: name.into(),
        version: Some(ver.into()),
        purl: purl.into(),
        arch: None,
        digest: None,
        properties,
        children: Vec::new(),
    }
}

/// A host with a php-like image: Debian 11 packages, a composer package, an
/// npm package, the PHP runtime (CPE only) and a Go binary with a mapping.
fn php_sbom() -> Sbom {
    use infrazeug_sbom::model::{PROP_CPE, PROP_DISTRO, PROP_HELM_RELEASE};
    let mut php = Component {
        kind: ComponentKind::Application,
        name: "php".into(),
        version: Some("8.2.20".into()),
        purl: "pkg:generic/php@8.2.20".into(),
        arch: None,
        digest: None,
        properties: BTreeMap::new(),
        children: Vec::new(),
    };
    php.properties.insert(
        PROP_CPE.into(),
        "cpe:2.3:a:php:php:8.2.20:*:*:*:*:*:*:*".into(),
    );
    let mut ssl = pkg("openssl", "1.1.1w-0", Some(("openssl", "1.1.1w-0")));
    ssl.purl = "pkg:deb/debian/openssl@1.1.1w-0?distro=debian-11".into();
    let go = mapped(
        ComponentKind::Application,
        "tool",
        "1.30.4",
        "pkg:generic/tool@1.30.4",
        "Go",
        "github.com/example/tool",
    );
    let mut image = Component {
        kind: ComponentKind::ContainerImage,
        name: "shop/php".into(),
        version: Some("8.2-fpm".into()),
        purl: "pkg:oci/php@sha256%3Adef".into(),
        arch: None,
        digest: Some("sha256:def".into()),
        properties: BTreeMap::new(),
        children: vec![
            ssl,
            mapped(
                ComponentKind::OsPackage,
                "monolog/monolog",
                "3.0.0",
                "pkg:composer/monolog/monolog@3.0.0",
                "Packagist",
                "monolog/monolog",
            ),
            mapped(
                ComponentKind::OsPackage,
                "lodash",
                "4.17.0",
                "pkg:npm/lodash@4.17.0",
                "npm",
                "lodash",
            ),
            php,
            go,
        ],
    };
    image
        .properties
        .insert(PROP_DISTRO.into(), "debian-11".into());
    image
        .properties
        .insert(PROP_HELM_RELEASE.into(), "web/shop".into());
    let mut sbom = fixture_sbom();
    sbom.components = vec![pkg("curl", "7.88.1-10", Some(("curl", "7.88.1-10"))), image];
    sbom
}

fn audit_php(s: &Server, ig: &Ignore) -> (audit::MachineReport, Vec<Value>) {
    let sbom = php_sbom();
    let d = tempfile::tempdir().unwrap();
    let qs = audit::queries(&sbom);
    let (answers, _) =
        osv::resolve_blocking(&qs, Some(&s.url), &Cache::new(d.path()), 1000).unwrap();
    let r = audit::audit(
        &sbom,
        "20261027T101500Z",
        "store/web-1/x.cdx.json",
        &answers,
        ig,
    );
    let sent = s.mock.batches.lock().unwrap().clone();
    (r, sent)
}

#[test]
fn image_findings_use_image_distro_lockfile_ecosystems_and_show_via() {
    let s = server();
    let (r, sent) = audit_php(&s, &Ignore::default());
    let mut queried: Vec<(String, String, String)> = sent
        .iter()
        .flat_map(|b| b["queries"].as_array().unwrap().clone())
        .map(|q| {
            (
                q["package"]["ecosystem"].as_str().unwrap().to_string(),
                q["package"]["name"].as_str().unwrap().to_string(),
                q["version"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    queried.sort();
    let t = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
    assert_eq!(
        queried,
        [
            t("Debian:11", "openssl", "1.1.1w-0"),
            t("Debian:12", "curl", "7.88.1-10"),
            t("Go", "github.com/example/tool", "1.30.4"),
            t("Packagist", "monolog/monolog", "3.0.0"),
            t("npm", "lodash", "4.17.0"),
        ]
    );
    let via = "shop/php:8.2-fpm (helm web/shop)";
    let by = |id: &str| r.findings.iter().find(|f| f.id == id).unwrap();
    assert_eq!(by("DSA-OLD").via.as_deref(), Some(via));
    assert_eq!(by("PKG-1").via.as_deref(), Some(via));
    assert_eq!(by("NPM-1").via.as_deref(), Some(via));
    let host_findings = r.findings.iter().filter(|f| f.via.is_none()).count();
    assert_eq!(host_findings, 0, "curl has no hits");
    let php = r.unchecked.iter().find(|u| u.name == "php").unwrap();
    assert!(php.reason.contains("no OSV advisories"), "{}", php.reason);
    assert_eq!(php.via.as_deref(), Some(via));
    let img = r
        .unchecked
        .iter()
        .find(|u| u.kind == ComponentKind::ContainerImage)
        .unwrap();
    assert!(img.reason.contains("nested components"), "{}", img.reason);

    let v = audit::to_json(&[r], Severity::Low);
    golden(
        "audit-image.json",
        &(serde_json::to_string_pretty(&v).unwrap() + "\n"),
    );
}

#[test]
fn image_without_distro_marks_os_packages_unchecked() {
    let mut sbom = php_sbom();
    sbom.components[1]
        .properties
        .remove(infrazeug_sbom::model::PROP_DISTRO);
    let qs: Vec<_> = audit::queries(&sbom)
        .iter()
        .map(|q| q.name.clone())
        .collect();
    assert!(!qs.contains(&"openssl".to_string()), "{qs:?}");
    assert!(
        qs.contains(&"lodash".to_string()),
        "lockfile packages keep their mapping"
    );
    let r = audit::audit(&sbom, "s", "p", &Answers::new(), &Ignore::default());
    assert!(r
        .unchecked
        .iter()
        .any(|u| u.reason == "image distro unknown"));
}

#[test]
fn ubuntu_severity_type_maps_to_a_label() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let q = Query {
        ecosystem: "Debian:12".into(),
        name: "ubuntu-thing".into(),
        version: "1".into(),
    };
    let (a, _) = osv::resolve_blocking(
        std::slice::from_ref(&q),
        Some(&s.url),
        &Cache::new(d.path()),
        1,
    )
    .unwrap();
    let info = audit::vuln_info(&a[&q].as_ref().unwrap()[0], &q);
    assert_eq!(info.severity, Severity::Medium);
    assert_eq!(info.score, None);
}

#[test]
fn vuln_details_are_fetched_concurrently_but_bounded() {
    let s = server();
    let d = tempfile::tempdir().unwrap();
    let qs: Vec<Query> = (0..40).map(|i| q(&format!("many{i}"))).collect();
    let (a, _) = osv::resolve_blocking(&qs, Some(&s.url), &Cache::new(d.path()), 1).unwrap();
    assert_eq!(a.len(), 40);
    assert_eq!(s.mock.vuln_gets.lock().unwrap().len(), 40);
    let max = s.mock.max_in_flight.load(Ordering::SeqCst);
    assert!(max > 1, "requests overlap, max {max}");
    assert!(max <= osv::VULN_CONCURRENCY, "bounded, max {max}");
}

#[test]
fn vex_has_one_entry_per_id_with_per_affect_analysis_and_cvss_method() {
    let ig = Ignore::parse(
        "[[ignore]]\nid = \"DSA-1\"\nreason = \"patched\"\npurl = \"pkg:deb/debian/libssl3*\"\n",
        "2026-10-27",
    )
    .unwrap();
    let rep = report(&ig);
    let v: Value = serde_json::from_str(&vex::render(&rep, "t")).unwrap();
    let vulns = v["vulnerabilities"].as_array().unwrap();
    let dsa: Vec<_> = vulns.iter().filter(|x| x["id"] == "DSA-1").collect();
    assert_eq!(dsa.len(), 1, "one entry for a mixed id");
    assert_eq!(dsa[0]["analysis"]["state"], "in_triage");
    let status = |r: &str| {
        dsa[0]["affects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["ref"].as_str().unwrap().contains(r))
            .unwrap()["versions"][0]["status"]
            .clone()
    };
    assert_eq!(status("libssl3"), "unaffected");
    assert_eq!(status("openssl@"), "affected");
    for vu in vulns {
        for a in vu["affects"].as_array().unwrap() {
            for k in a.as_object().unwrap().keys() {
                assert!(k == "ref" || k == "versions", "schema-invalid key {k}");
            }
        }
    }
    let props = dsa[0]["properties"].as_array().unwrap();
    assert!(props.iter().any(|p| p["name"] == "infrazeug:not-affected"
        && p["value"].as_str().unwrap().contains("patched")));
    assert_eq!(dsa[0]["ratings"][0]["method"], "CVSSv31");

    // A 3.0 vector is labelled CVSSv3.
    let info = audit::vuln_info(&vuln_doc("V30-1"), &q("v30-thing"));
    assert_eq!(info.method, Some("CVSSv3"));
    let mut rep = report(&Ignore::default());
    rep.findings[0].method = info.method;
    rep.findings[0].score = Some(9.8);
    let id = rep.findings[0].id.clone();
    let v: Value = serde_json::from_str(&vex::render(&rep, "t")).unwrap();
    let e = v["vulnerabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == id.as_str())
        .unwrap();
    assert_eq!(e["ratings"][0]["method"], "CVSSv3");
}

#[test]
fn vex_names_via_in_vulnerability_properties() {
    let (r, _) = audit_php(&server(), &Ignore::default());
    let v: Value = serde_json::from_str(&vex::render(&r, "t")).unwrap();
    let e = v["vulnerabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "DSA-OLD")
        .unwrap();
    let props = e["properties"].as_array().unwrap();
    assert!(props.iter().any(|p| p["name"] == "infrazeug:via"
        && p["value"]
            .as_str()
            .unwrap()
            .ends_with("shop/php:8.2-fpm (helm web/shop)")));
}

#[test]
fn sarif_uri_is_an_encoded_file_url() {
    let mut rep = report(&Ignore::default());
    rep.path = "/tmp/my store/web 1/a#b.cdx.json".into();
    let s = sarif::render(&[rep], Severity::Low);
    let uri =
        &s["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"];
    assert_eq!(uri, "file:///tmp/my%20store/web%201/a%23b.cdx.json");
    assert!(sarif::file_uri("rel/x.json").starts_with("file:///"));
}

#[test]
fn sarif_message_names_the_image() {
    let (r, _) = audit_php(&server(), &Ignore::default());
    let s = sarif::render(&[r], Severity::Low);
    let msgs: Vec<&str> = s["runs"][0]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["message"]["text"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("via shop/php:8.2-fpm (helm web/shop)")),
        "{msgs:?}"
    );
}
