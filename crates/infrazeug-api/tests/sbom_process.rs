//! Real-process exit codes for `sbom`: the in-process tests cannot see
//! `process::exit`.
//!
//! The test-only binary is enabled for test builds by a self dev-dependency;
//! `--features sbom-probe` also works.

#![cfg(feature = "sbom-probe")]

use std::process::Command;

fn probe() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sbom-probe"))
}

#[test]
fn unknown_machine_exits_2() {
    let d = tempfile::tempdir().unwrap();
    let out = probe()
        .args(["sbom", "show", "nosuch", "--store"])
        .arg(d.path())
        .output()
        .expect("spawn sbom-probe");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown machine `nosuch`"), "{err}");
}

#[test]
fn bad_timestamp_exits_2_and_list_exits_0() {
    let d = tempfile::tempdir().unwrap();
    let st = infrazeug_sbom::Store::new(d.path());
    let sbom = infrazeug_sbom::Sbom {
        machine: "m1".into(),
        generated_at: None,
        distro: None,
        components: Vec::new(),
    };
    st.save("m1", &infrazeug_sbom::cyclonedx::render(&sbom, false))
        .unwrap();
    let bad = probe()
        .args(["sbom", "show", "m1", "--at", "yesterday", "--store"])
        .arg(d.path())
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let ok = probe()
        .args(["sbom", "list", "--store"])
        .arg(d.path())
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
}

/// Store with one Debian 12 machine whose single package has a cached advisory
/// of the given severity, plus a cache dir. Returns (store, cache home).
fn audit_fixture(severity: &str) -> (tempfile::TempDir, tempfile::TempDir) {
    use infrazeug_sbom::cache::Cache;
    use infrazeug_sbom::osv::{Query, VulnRef};
    use infrazeug_sbom::{Component, ComponentKind, Distro};
    let store_dir = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let sbom = infrazeug_sbom::Sbom {
        machine: "m1".into(),
        generated_at: None,
        distro: Some(Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            pretty_name: None,
            id_like: vec![],
        }),
        components: vec![Component {
            kind: ComponentKind::OsPackage,
            name: "zlib1g".into(),
            version: Some("1.2".into()),
            purl: "pkg:deb/debian/zlib1g@1.2".into(),
            arch: None,
            digest: None,
            properties: Default::default(),
            children: Vec::new(),
        }],
    };
    infrazeug_sbom::Store::new(store_dir.path())
        .save("m1", &infrazeug_sbom::cyclonedx::render(&sbom, false))
        .unwrap();
    let cache = Cache::new(xdg.path().join("infrazeug/osv"));
    let q = Query {
        ecosystem: "Debian:12".into(),
        name: "zlib1g".into(),
        version: "1.2".into(),
    };
    let r = VulnRef {
        id: "DSA-9".into(),
        modified: "m".into(),
    };
    let now = infrazeug_sbom::time::unix_secs(std::time::SystemTime::now());
    cache.put_query(&q, now, std::slice::from_ref(&r)).unwrap();
    cache
        .put_vuln(
            &r,
            &serde_json::json!({"id": "DSA-9", "database_specific": {"severity": severity}}),
        )
        .unwrap();
    (store_dir, xdg)
}

fn audit(store: &std::path::Path, xdg: &std::path::Path, args: &[&str]) -> std::process::Output {
    let cwd = tempfile::tempdir().unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l); // closed port: any network use fails
    probe()
        .current_dir(cwd.path())
        .env("XDG_CACHE_HOME", xdg)
        .env("INFRAZEUG_OSV_URL", url)
        .args(["sbom", "audit", "--store"])
        .arg(store)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn audit_exit_codes() {
    let (store, xdg) = audit_fixture("HIGH");
    let found = audit(store.path(), xdg.path(), &["--offline"]);
    assert_eq!(found.status.code(), Some(1), "{found:?}");
    assert!(String::from_utf8_lossy(&found.stdout).contains("DSA-9"));

    let gated = audit(
        store.path(),
        xdg.path(),
        &["--offline", "--min-severity", "critical"],
    );
    assert_eq!(gated.status.code(), Some(0), "{gated:?}");

    // Same fixture without --offline: the cache is fresh, so no network use.
    let online = audit(store.path(), xdg.path(), &[]);
    assert_eq!(online.status.code(), Some(1), "{online:?}");

    let (store2, xdg2) = audit_fixture("LOW");
    let ok = audit(
        store2.path(),
        xdg2.path(),
        &["--offline", "--min-severity", "high"],
    );
    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
    // Stale/empty cache and no --offline reaches the closed port: exit 2.
    let empty = tempfile::tempdir().unwrap();
    let net = audit(store.path(), empty.path(), &[]);
    assert_eq!(net.status.code(), Some(2), "{net:?}");
    assert!(String::from_utf8_lossy(&net.stderr).contains("network error"));
    assert!(net.stdout.is_empty());
}

#[test]
fn audit_config_errors_and_expired_warning_exit_codes() {
    let (store, xdg) = audit_fixture("HIGH");
    let d = tempfile::tempdir().unwrap();
    let ig = d.path().join("i.toml");
    std::fs::write(&ig, "[[ignore]]\nid = \"DSA-9\"\n").unwrap();
    let bad = audit(
        store.path(),
        xdg.path(),
        &["--offline", "--ignore-file", ig.to_str().unwrap()],
    );
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("reason"));

    std::fs::write(
        &ig,
        "[[ignore]]\nid = \"DSA-9\"\nreason = \"x\"\nexpires = \"2020-01-01\"\n",
    )
    .unwrap();
    let exp = audit(
        store.path(),
        xdg.path(),
        &["--offline", "--ignore-file", ig.to_str().unwrap()],
    );
    assert_eq!(
        exp.status.code(),
        Some(1),
        "expired entry does not suppress"
    );
    assert!(String::from_utf8_lossy(&exp.stderr).contains("expired"));

    std::fs::write(&ig, "[[ignore]]\nid = \"DSA-9\"\nreason = \"x\"\n").unwrap();
    let sup = audit(
        store.path(),
        xdg.path(),
        &["--offline", "--ignore-file", ig.to_str().unwrap()],
    );
    assert_eq!(sup.status.code(), Some(0), "{sup:?}");
}

#[test]
fn audit_missing_ignore_file_exits_2() {
    let d = tempfile::tempdir().unwrap();
    let st = infrazeug_sbom::Store::new(d.path());
    let sbom = infrazeug_sbom::Sbom {
        machine: "m1".into(),
        generated_at: None,
        distro: None,
        components: Vec::new(),
    };
    st.save("m1", &infrazeug_sbom::cyclonedx::render(&sbom, false))
        .unwrap();
    let out = probe()
        .args(["sbom", "audit", "--offline", "--store"])
        .arg(d.path())
        .arg("--ignore-file")
        .arg(d.path().join("nope.toml"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
