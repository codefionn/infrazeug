//! `sbom audit` in process: the cache is seeded through the library, so no
//! test touches a real network. The OSV URL points at a closed port or at a
//! listener that must never see a connection.

use infrazeug_api::sbom_cli::{execute_with, AuditEnv, SbomCliError, SbomCommands};
use infrazeug_sbom::cache::Cache;
use infrazeug_sbom::osv::{Query, VulnRef};
use infrazeug_sbom::packages::{SOURCE_NAME, SOURCE_VERSION};
use infrazeug_sbom::{cyclonedx, Component, ComponentKind, Distro, Sbom, Store};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const NOW: i64 = 1_793_000_000;

fn pkg(name: &str, ver: &str, src: &str) -> Component {
    Component {
        kind: ComponentKind::OsPackage,
        name: name.into(),
        version: Some(ver.into()),
        purl: format!("pkg:deb/debian/{name}@{ver}"),
        arch: None,
        digest: None,
        properties: BTreeMap::from([
            (SOURCE_NAME.to_string(), src.to_string()),
            (SOURCE_VERSION.to_string(), ver.to_string()),
        ]),
        children: Vec::new(),
    }
}

struct Env {
    _store_dir: tempfile::TempDir,
    store: Store,
    cache_dir: tempfile::TempDir,
    snapshot: PathBuf,
}

fn setup() -> Env {
    let store_dir = tempfile::tempdir().unwrap();
    let store = Store::new(store_dir.path());
    let sbom = Sbom {
        machine: "web-1".into(),
        generated_at: Some("2026-10-27T10:15:00Z".into()),
        distro: Some(Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            pretty_name: None,
            id_like: vec![],
        }),
        components: vec![
            pkg("libssl3", "3.0.9-1", "openssl"),
            pkg("curl", "7.88-1", "curl"),
            Component {
                kind: ComponentKind::HelmChart,
                name: "nginx".into(),
                version: Some("1.0".into()),
                purl: "pkg:helm/nginx/nginx@1.0".into(),
                arch: None,
                digest: None,
                properties: BTreeMap::new(),
                children: Vec::new(),
            },
        ],
    };
    let snap = store
        .save_at(
            "web-1",
            &cyclonedx::render(&sbom, false),
            UNIX_EPOCH + Duration::from_secs(1_790_000_000),
        )
        .unwrap();
    Env {
        _store_dir: store_dir,
        store,
        cache_dir: tempfile::tempdir().unwrap(),
        snapshot: snap.path,
    }
}

fn vex_of(e: &Env) -> PathBuf {
    let n = e
        .snapshot
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .replace(".cdx.json", ".vex.json");
    e.snapshot.with_file_name(n)
}

fn q(name: &str, version: &str) -> Query {
    Query {
        ecosystem: "Debian:12".into(),
        name: name.into(),
        version: version.into(),
    }
}

/// Cache an answer: one advisory with the given database severity label.
fn cache_hit(dir: &Path, query: &Query, id: &str, severity: &str, alias: &str) {
    let cache = Cache::new(dir);
    let r = VulnRef {
        id: id.into(),
        modified: "2026-01-01T00:00:00Z".into(),
    };
    cache
        .put_query(query, NOW, std::slice::from_ref(&r))
        .unwrap();
    cache
        .put_vuln(
            &r,
            &json!({
                "id": id,
                "aliases": [alias],
                "summary": "something bad",
                "database_specific": {"severity": severity},
            }),
        )
        .unwrap();
}

fn cache_clean(dir: &Path, query: &Query) {
    Cache::new(dir).put_query(query, NOW, &[]).unwrap();
}

fn closed_url() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", l.local_addr().unwrap())
}

fn env(e: &Env, url: String) -> AuditEnv {
    AuditEnv {
        osv_url: url,
        cache_dir: Some(e.cache_dir.path().to_path_buf()),
        now: NOW,
    }
}

fn cmd(args: &[&str]) -> SbomCommands {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(subcommand)]
        c: SbomCommands,
    }
    W::try_parse_from(["sbom", "audit"].into_iter().chain(args.iter().copied()))
        .unwrap()
        .c
}

fn run(e: &Env, ae: &AuditEnv, args: &[&str]) -> (Result<(), SbomCliError>, String) {
    let mut buf = Vec::new();
    let r = execute_with(&e.store, &cmd(args), ae, &mut buf);
    (r, String::from_utf8(buf).unwrap())
}

#[test]
fn offline_audit_reads_cache_never_connects_and_exits_1_on_findings() {
    let e = setup();
    cache_hit(
        e.cache_dir.path(),
        &q("openssl", "3.0.9-1"),
        "DSA-1",
        "HIGH",
        "CVE-2024-1111",
    );
    cache_clean(e.cache_dir.path(), &q("curl", "7.88-1"));
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let ae = env(&e, format!("http://{}", trap.local_addr().unwrap()));
    let before = std::fs::read(&e.snapshot).unwrap();

    let (r, out) = run(&e, &ae, &["--offline"]);
    assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))), "{r:?}");
    assert!(
        out.contains("libssl3") && out.contains("DSA-1") && out.contains("CVE-2024-1111"),
        "{out}"
    );
    assert!(
        out.contains("1 x helm chart"),
        "helm is summarized as unchecked: {out}"
    );
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    assert_eq!(
        std::fs::read(&e.snapshot).unwrap(),
        before,
        "snapshot unchanged"
    );
    let vex = vex_of(&e);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&vex).unwrap()).unwrap();
    assert_eq!(v["vulnerabilities"][0]["id"], "DSA-1");
    assert_eq!(v["vulnerabilities"][0]["analysis"]["state"], "in_triage");
}

#[test]
fn offline_with_empty_cache_lists_unchecked_and_succeeds() {
    let e = setup();
    let ae = env(&e, closed_url());
    let (r, out) = run(&e, &ae, &["--offline"]);
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(
        out.matches("unchecked (offline, no cache)").count(),
        2,
        "{out}"
    );
}

#[test]
fn min_severity_gates_the_exit_code() {
    let e = setup();
    cache_hit(
        e.cache_dir.path(),
        &q("openssl", "3.0.9-1"),
        "DSA-1",
        "LOW",
        "CVE-1",
    );
    cache_clean(e.cache_dir.path(), &q("curl", "7.88-1"));
    let ae = env(&e, closed_url());
    let (r, _) = run(&e, &ae, &["--offline"]);
    assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))));
    let (r, out) = run(&e, &ae, &["--offline", "--min-severity", "medium"]);
    assert!(r.is_ok(), "{r:?}");
    assert!(!out.contains("DSA-1"));
}

#[test]
fn network_error_without_offline_is_a_usage_error_and_prints_no_report() {
    let e = setup();
    let ae = env(&e, closed_url());
    let (r, out) = run(&e, &ae, &[]);
    match r {
        Err(SbomCliError::Usage(m)) => assert!(m.contains("network error"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(out.is_empty(), "no partial report: {out}");
    assert!(!vex_of(&e).exists());
}

#[test]
fn json_sarif_and_output_file() {
    let e = setup();
    cache_hit(
        e.cache_dir.path(),
        &q("openssl", "3.0.9-1"),
        "DSA-1",
        "CRITICAL",
        "CVE-1",
    );
    cache_clean(e.cache_dir.path(), &q("curl", "7.88-1"));
    let ae = env(&e, closed_url());
    let (_, out) = run(&e, &ae, &["--offline", "--format", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["schema"], "infrazeug-sbom-audit/1");
    assert_eq!(v["machines"][0]["findings"][0]["severity"], "critical");
    assert_eq!(v["machines"][0]["unchecked"][0]["type"], "helm");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.sarif");
    let (r, out) = run(
        &e,
        &ae,
        &[
            "--offline",
            "--format",
            "sarif",
            "--output",
            file.to_str().unwrap(),
        ],
    );
    assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))));
    assert!(out.is_empty(), "report went to the file");
    let s: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(s["version"], "2.1.0");
    assert_eq!(s["runs"][0]["results"][0]["ruleId"], "DSA-1");
    assert_eq!(
        s["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        infrazeug_sbom::sarif::file_uri(&e.snapshot.display().to_string())
    );
}

#[test]
fn image_findings_show_via_column_and_sarif_uri_is_encoded() {
    use infrazeug_sbom::model::{PROP_DISTRO, PROP_HELM_RELEASE};
    let parent = tempfile::Builder::new()
        .prefix("my store ")
        .tempdir()
        .unwrap();
    let store = Store::new(parent.path());
    let mut image = Component {
        kind: ComponentKind::ContainerImage,
        name: "shop/php".into(),
        version: Some("8.2".into()),
        purl: "pkg:oci/php@sha256%3Adef".into(),
        arch: None,
        digest: Some("sha256:def".into()),
        properties: BTreeMap::from([
            (PROP_DISTRO.to_string(), "debian-11".to_string()),
            (PROP_HELM_RELEASE.to_string(), "web/shop".to_string()),
        ]),
        children: vec![pkg("libssl1.1", "1.1.1w-0", "openssl")],
    };
    image.children[0].version = Some("1.1.1w-0".into());
    let sbom = Sbom {
        machine: "web-1".into(),
        generated_at: None,
        distro: Some(Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            pretty_name: None,
            id_like: vec![],
        }),
        components: vec![image],
    };
    let snap = store
        .save_at(
            "web-1",
            &cyclonedx::render(&sbom, false),
            UNIX_EPOCH + Duration::from_secs(1_790_000_000),
        )
        .unwrap();
    let cache = tempfile::tempdir().unwrap();
    let query = Query {
        ecosystem: "Debian:11".into(),
        name: "openssl".into(),
        version: "1.1.1w-0".into(),
    };
    cache_hit(cache.path(), &query, "DSA-OLD", "HIGH", "CVE-2024-9");
    let e = Env {
        _store_dir: parent,
        store,
        cache_dir: cache,
        snapshot: snap.path,
    };
    let ae = env(&e, closed_url());
    let (r, out) = run(&e, &ae, &["--offline"]);
    assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))), "{r:?}");
    assert!(out.contains("VIA"), "{out}");
    assert!(out.contains("shop/php:8.2 (helm web/shop)"), "{out}");

    let (_, out) = run(&e, &ae, &["--offline", "--format", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["machines"][0]["findings"][0]["via"],
        "shop/php:8.2 (helm web/shop)"
    );

    let (_, out) = run(&e, &ae, &["--offline", "--format", "sarif"]);
    let s: serde_json::Value = serde_json::from_str(&out).unwrap();
    let uri = s["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
        ["uri"]
        .as_str()
        .unwrap();
    assert!(
        uri.starts_with("file:///") && uri.contains("my%20store%20"),
        "{uri}"
    );
}

#[test]
fn suppressions_and_config_errors() {
    let e = setup();
    cache_hit(
        e.cache_dir.path(),
        &q("openssl", "3.0.9-1"),
        "DSA-1",
        "HIGH",
        "CVE-2024-1111",
    );
    cache_clean(e.cache_dir.path(), &q("curl", "7.88-1"));
    let ae = env(&e, closed_url());
    let dir = tempfile::tempdir().unwrap();
    let ig = dir.path().join("ignore.toml");
    let ig_s = ig.to_str().unwrap();

    // Alias match: suppressed, listed separately, exit 0.
    std::fs::write(
        &ig,
        "[[ignore]]\nid = \"CVE-2024-1111\"\nreason = \"not reachable\"\n",
    )
    .unwrap();
    let (r, out) = run(&e, &ae, &["--offline", "--ignore-file", ig_s]);
    assert!(r.is_ok(), "{r:?}");
    assert!(
        out.contains("suppressed:") && out.contains("not reachable"),
        "{out}"
    );
    assert!(out.contains("0 active, 1 suppressed"), "{out}");
    let vex = vex_of(&e);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&vex).unwrap()).unwrap();
    assert_eq!(v["vulnerabilities"][0]["analysis"]["state"], "not_affected");
    assert_eq!(
        v["vulnerabilities"][0]["analysis"]["detail"],
        "not reachable"
    );

    // purl glob that does not match, and a different machine, do not suppress.
    for extra in ["purl = \"pkg:deb/debian/curl*\"", "machine = \"db-1\""] {
        std::fs::write(
            &ig,
            format!("[[ignore]]\nid = \"DSA-1\"\nreason = \"r\"\n{extra}\n"),
        )
        .unwrap();
        let (r, _) = run(&e, &ae, &["--offline", "--ignore-file", ig_s]);
        assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))), "{extra}");
    }
    // ...while matching scope does.
    std::fs::write(
        &ig,
        "[[ignore]]\nid = \"DSA-1\"\nreason = \"r\"\npurl = \"pkg:deb/debian/libssl*\"\nmachine = \"web-1\"\nexpires = \"2099-01-01\"\n",
    )
    .unwrap();
    assert!(run(&e, &ae, &["--offline", "--ignore-file", ig_s])
        .0
        .is_ok());

    // Expired: no suppression.
    std::fs::write(
        &ig,
        "[[ignore]]\nid = \"DSA-1\"\nreason = \"r\"\nexpires = \"2020-01-01\"\n",
    )
    .unwrap();
    let (r, _) = run(&e, &ae, &["--offline", "--ignore-file", ig_s]);
    assert!(matches!(r, Err(SbomCliError::ActiveFindings(1))));

    // Missing reason and missing file: exit 2.
    std::fs::write(&ig, "[[ignore]]\nid = \"DSA-1\"\n").unwrap();
    match run(&e, &ae, &["--offline", "--ignore-file", ig_s]).0 {
        Err(SbomCliError::Usage(m)) => assert!(m.contains("reason"), "{m}"),
        other => panic!("{other:?}"),
    }
    let missing = dir.path().join("nope.toml");
    assert!(matches!(
        run(
            &e,
            &ae,
            &["--offline", "--ignore-file", missing.to_str().unwrap()]
        )
        .0,
        Err(SbomCliError::Usage(_))
    ));
}

#[test]
fn usage_errors() {
    let e = setup();
    let ae = env(&e, closed_url());
    for args in [
        vec!["--offline", "--machine", "nope"],
        vec!["--offline", "--machine", "web-1", "--at", "yesterday"],
        vec![
            "--offline",
            "--machine",
            "web-1",
            "--at",
            "20000101T000000Z",
        ],
    ] {
        assert!(
            matches!(run(&e, &ae, &args).0, Err(SbomCliError::Usage(_))),
            "{args:?}"
        );
    }
    let empty = tempfile::tempdir().unwrap();
    let es = Store::new(empty.path());
    let r = execute_with(&es, &cmd(&["--offline"]), &ae, &mut Vec::new());
    assert!(matches!(r, Err(SbomCliError::Usage(_))));
}
