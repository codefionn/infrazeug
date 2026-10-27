//! `sbom list|show|query|diff` against a temp store seeded with fixture
//! snapshots. The build closure panics: the sbom commands must never build
//! infra (and so never open a transport).

use infrazeug_api::sbom_cli::{execute, SbomCliError, SbomCommands};
use infrazeug_api::{run, RunConfig};
use infrazeug_sbom::{cyclonedx, Component, ComponentKind, Sbom, Store};
use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

fn pkg(name: &str, ver: &str) -> Component {
    Component {
        kind: ComponentKind::OsPackage,
        name: name.into(),
        version: Some(ver.into()),
        purl: format!("pkg:deb/debian/{name}@{ver}"),
        arch: Some("amd64".into()),
        digest: None,
        properties: BTreeMap::new(),
        children: Vec::new(),
    }
}

fn chart(name: &str, ver: &str) -> Component {
    Component {
        kind: ComponentKind::HelmChart,
        name: name.into(),
        version: Some(ver.into()),
        purl: format!("pkg:helm/{name}/{name}@{ver}"),
        arch: None,
        digest: None,
        properties: BTreeMap::from([
            ("infrazeug:helm:release".to_string(), name.to_string()),
            (
                "infrazeug:helm:namespace".to_string(),
                "default".to_string(),
            ),
        ]),
        children: Vec::new(),
    }
}

fn seed(store: &Store, machine: &str, at: u64, components: Vec<Component>) {
    let s = Sbom {
        machine: machine.into(),
        generated_at: Some("2026-10-27T10:15:00Z".into()),
        distro: None,
        components,
    };
    store
        .save_at(
            machine,
            &cyclonedx::render(&s, false),
            UNIX_EPOCH + Duration::from_secs(at),
        )
        .unwrap();
}

/// web-1: two snapshots; db-1: one. openssl on both.
fn fixture() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let st = Store::new(d.path());
    seed(
        &st,
        "web-1",
        1_700_000_000,
        vec![pkg("openssl", "3.0.9"), pkg("curl", "8.0"), pkg("old", "1")],
    );
    seed(
        &st,
        "web-1",
        1_800_000_000,
        vec![
            pkg("openssl", "3.0.11"),
            pkg("curl", "8.0"),
            pkg("libssl3", "3.0.11"),
            chart("nginx", "1.2.0"),
        ],
    );
    seed(
        &st,
        "db-1",
        1_800_000_000,
        vec![pkg("openssl", "3.1.0"), pkg("postgresql", "16")],
    );
    (d, st)
}

fn cmd(args: &[&str]) -> SbomCommands {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(subcommand)]
        c: SbomCommands,
    }
    W::try_parse_from(std::iter::once("sbom").chain(args.iter().copied()))
        .unwrap()
        .c
}

fn out(st: &Store, args: &[&str]) -> String {
    let mut buf = Vec::new();
    execute(st, &cmd(args), &mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

fn usage_err(st: &Store, args: &[&str]) -> String {
    match execute(st, &cmd(args), &mut Vec::new()) {
        Err(SbomCliError::Usage(m)) => m,
        other => panic!("expected usage error, got {other:?}"),
    }
}

#[test]
fn list_shows_snapshots_newest_first() {
    let (_d, st) = fixture();
    let t = out(&st, &["list"]);
    let lines: Vec<&str> = t.lines().collect();
    assert!(lines[0].starts_with("MACHINE"));
    assert_eq!(lines.len(), 4);
    assert!(lines[1].starts_with("db-1"));
    assert!(
        lines[2].contains("web-1")
            && lines[2].contains("20270115T080000Z")
            && lines[2].ends_with('4')
    );
    assert!(lines[3].contains("20231114T221320Z") && lines[3].ends_with('3'));
    let j: serde_json::Value = serde_json::from_str(&out(
        &st,
        &["list", "--machine", "web-1", "--format", "json"],
    ))
    .unwrap();
    assert_eq!(j.as_array().unwrap().len(), 1);
    assert_eq!(j[0]["snapshots"][0]["components"], 4);
}

#[test]
fn show_all_formats() {
    let (_d, st) = fixture();
    let t = out(&st, &["show", "db-1"]);
    assert!(t.starts_with("TYPE"));
    assert!(
        t.contains("os") && t.contains("postgresql") && t.contains("pkg:deb/debian/postgresql@16")
    );
    let cdx: serde_json::Value =
        serde_json::from_str(&out(&st, &["show", "db-1", "--format", "cyclonedx"])).unwrap();
    assert_eq!(cdx["bomFormat"], "CycloneDX");
    let sp: serde_json::Value =
        serde_json::from_str(&out(&st, &["show", "db-1", "--format", "spdx"])).unwrap();
    assert_eq!(sp["spdxVersion"], "SPDX-2.3");
    assert_eq!(sp["packages"].as_array().unwrap().len(), 2);
    let js: serde_json::Value =
        serde_json::from_str(&out(&st, &["show", "db-1", "--format", "json"])).unwrap();
    assert_eq!(js.as_array().unwrap().len(), 2);
    // --at picks the older snapshot
    let old = out(&st, &["show", "web-1", "--at", "20231114T221320Z"]);
    assert!(old.contains("old") && !old.contains("libssl3"));
    // spdx rendering is stable across runs
    assert_eq!(
        out(&st, &["show", "web-1", "--format", "spdx"]),
        out(&st, &["show", "web-1", "--format", "spdx"])
    );
}

#[test]
fn query_name_purl_type_machine() {
    let (_d, st) = fixture();
    let t = out(&st, &["query", "openssl*"]);
    assert_eq!(t.lines().count(), 3, "{t}");
    assert!(
        t.contains("db-1") && t.contains("web-1") && t.contains("3.1.0") && t.contains("3.0.11")
    );
    assert!(!t.contains("3.0.9"), "latest snapshot only");
    // glob over name catches libssl3 too, case-insensitive
    assert!(out(&st, &["query", "*SSL*", "--machine", "web-1"]).contains("libssl3"));
    // purl match
    let t = out(&st, &["query", "pkg:deb/*/postgresql@*"]);
    assert!(t.contains("postgresql") && t.lines().count() == 2);
    // type filter
    let t = out(&st, &["query", "*", "--type", "helm"]);
    assert!(t.contains("nginx") && t.lines().count() == 2);
    assert_eq!(
        out(&st, &["query", "nginx", "--type", "os"])
            .lines()
            .count(),
        1
    );
    // machine filter
    let t = out(&st, &["query", "openssl", "--machine", "db-1"]);
    assert!(t.contains("db-1") && !t.contains("web-1"));
    // all snapshots
    let j: serde_json::Value = serde_json::from_str(&out(
        &st,
        &["query", "openssl", "--at-all", "--format", "json"],
    ))
    .unwrap();
    assert_eq!(j.as_array().unwrap().len(), 3);
    assert!(j[0]["machine"].is_string() && j[0]["purl"].is_string());
}

#[test]
fn diff_defaults_and_explicit() {
    let (_d, st) = fixture();
    let t = out(&st, &["diff", "web-1"]);
    assert!(t.contains("+  os") && t.contains("libssl3"), "{t}");
    assert!(t.contains("+  helm") && t.contains("nginx"));
    assert!(t.contains("-  os") && t.contains("old"));
    assert!(t.contains("~  os") && t.contains("3.0.9 -> 3.0.11"));
    assert!(t.contains("2 added, 1 removed, 1 changed"));
    let a = out(
        &st,
        &[
            "diff",
            "web-1",
            "20231114T221320Z",
            "20270115T080000Z",
            "--format",
            "json",
        ],
    );
    let b = out(&st, &["diff", "web-1", "--format", "json"]);
    assert_eq!(a, b);
    let j: serde_json::Value = serde_json::from_str(&a).unwrap();
    assert_eq!(j["added"].as_array().unwrap().len(), 2);
    assert_eq!(j["changed"][0]["name"], "openssl");
    // same snapshot twice: no differences, still ok
    let same = out(
        &st,
        &["diff", "web-1", "20270115T080000Z", "20270115T080000Z"],
    );
    assert!(same.contains("no differences"));
}

#[test]
fn at_accepts_file_stamp_and_rfc3339() {
    let (_d, st) = fixture();
    let a = out(&st, &["show", "web-1", "--at", "20231114T221320Z"]);
    let b = out(&st, &["show", "web-1", "--at", "2023-11-14T22:13:20Z"]);
    assert_eq!(a, b);
    assert!(a.contains("old"));
    let same = out(
        &st,
        &[
            "diff",
            "web-1",
            "2023-11-14T22:13:20Z",
            "2027-01-15T08:00:00Z",
        ],
    );
    let same_stamps = out(
        &st,
        &["diff", "web-1", "20231114T221320Z", "20270115T080000Z"],
    );
    assert_eq!(same, same_stamps);
    assert!(
        usage_err(&st, &["show", "web-1", "--at", "2023-11-14T22:13:20+01:00"])
            .contains("invalid timestamp")
    );
}

#[test]
fn usage_errors() {
    let (_d, st) = fixture();
    assert!(usage_err(&st, &["show", "nope"]).contains("unknown machine `nope`"));
    assert!(usage_err(&st, &["diff", "nope"]).contains("unknown machine"));
    assert!(usage_err(&st, &["query", "x", "--machine", "nope"]).contains("unknown machine"));
    assert!(usage_err(&st, &["list", "--machine", "nope"]).contains("unknown machine"));
    assert!(usage_err(&st, &["show", "web-1", "--at", "20000101T000000Z"]).contains("no snapshot"));
    assert!(usage_err(&st, &["show", "web-1", "--at", "yesterday"]).contains("invalid timestamp"));
    // db-1 has one snapshot: default diff has nothing to compare
    assert!(usage_err(&st, &["diff", "db-1"]).contains("nothing to diff"));
    let empty = tempfile::tempdir().unwrap();
    let es = Store::new(empty.path());
    assert!(usage_err(&es, &["list"]).contains("no SBOM snapshots"));
    assert!(usage_err(&es, &["query", "x"]).contains("no SBOM snapshots"));
    assert!(usage_err(&es, &["show", "m"]).contains("unknown machine"));
}

#[tokio::test]
async fn run_dispatches_sbom_without_building_infra() {
    let (d, _st) = fixture();
    run(
        ["bin", "sbom", "--store", d.path().to_str().unwrap(), "list"]
            .into_iter()
            .map(String::from),
        RunConfig::new("sbom-cli-test"),
        |_| panic!("sbom must not build infra"),
    )
    .await
    .expect("sbom list via run()");
    // --store can follow the subcommand too (global flag)
    run(
        [
            "bin",
            "sbom",
            "query",
            "openssl",
            "--store",
            d.path().to_str().unwrap(),
        ]
        .into_iter()
        .map(String::from),
        RunConfig::new("sbom-cli-test"),
        |_| panic!("sbom must not build infra"),
    )
    .await
    .expect("sbom query via run()");
}

fn k3s(containerd: &str) -> Component {
    let mut child = pkg("containerd", containerd);
    child.kind = ComponentKind::Application;
    child.arch = None;
    child
        .properties
        .insert("infrazeug:bundled-in".to_string(), "k3s".to_string());
    let mut parent = pkg("k3s", "1.30.4");
    parent.kind = ComponentKind::Application;
    parent.arch = None;
    parent.children.push(child);
    parent
}

fn nested_fixture() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let st = Store::new(d.path());
    seed(
        &st,
        "n1",
        1_700_000_000,
        vec![k3s("1.7.1"), pkg("openssl", "3")],
    );
    seed(
        &st,
        "n1",
        1_800_000_000,
        vec![k3s("1.7.2"), pkg("openssl", "3")],
    );
    (d, st)
}

#[test]
fn nested_query_show_and_diff() {
    let (_d, st) = nested_fixture();

    // query finds the nested component and names its parent
    let t = out(&st, &["query", "containerd"]);
    assert!(t.lines().next().unwrap().ends_with("VIA"), "{t}");
    assert!(t.contains("1.7.2") && t.trim_end().ends_with("k3s"), "{t}");
    let v: serde_json::Value =
        serde_json::from_str(&out(&st, &["query", "containerd", "--format", "json"])).unwrap();
    assert_eq!(v[0]["via"], "k3s");
    assert_eq!(v[0]["type"], "app");
    // without nested hits there is no VIA column
    assert!(!out(&st, &["query", "openssl"]).contains("VIA"));
    assert_eq!(
        out(&st, &["query", "containerd", "--type", "app"])
            .lines()
            .count(),
        2
    );
    assert_eq!(
        out(&st, &["query", "containerd", "--type", "os"])
            .lines()
            .count(),
        1
    );

    // show indents children under the parent
    let t = out(&st, &["show", "n1"]);
    let lines: Vec<&str> = t.lines().collect();
    let k = lines.iter().position(|l| l.contains(" k3s ")).unwrap();
    assert!(lines[k + 1].contains("  containerd"), "{t}");
    let j: serde_json::Value =
        serde_json::from_str(&out(&st, &["show", "n1", "--format", "json"])).unwrap();
    let top = j
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "k3s")
        .unwrap();
    assert_eq!(top["children"][0]["name"], "containerd");

    // diff reports the nested change with its parent
    let t = out(&st, &["diff", "n1"]);
    assert!(
        t.contains("containerd (in k3s)") && t.contains("1.7.1 -> 1.7.2"),
        "{t}"
    );
    assert!(t.contains("0 added, 0 removed, 1 changed"), "{t}");
    let v: serde_json::Value =
        serde_json::from_str(&out(&st, &["diff", "n1", "--format", "json"])).unwrap();
    assert_eq!(v["changed"][0]["via"], "k3s");
}
