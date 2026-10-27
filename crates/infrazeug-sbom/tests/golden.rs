//! Golden CycloneDX output and determinism. Regenerate the golden file with
//! `UPDATE_GOLDEN=1 cargo test -p infrazeug-sbom --test golden`
//! (covers both `golden.cdx.json` and `golden.spdx.json`).

use infrazeug_sbom::{
    cluster, cyclonedx, osrelease, packages, probe, spdx, Component, ComponentKind, Sbom,
    SbomFormat,
};

const GOLDEN: &str = "tests/fixtures/golden.cdx.json";

fn sample(reverse: bool) -> Sbom {
    let distro = osrelease::parse(include_str!("fixtures/os-release.debian"));
    let mut components =
        packages::parse_dpkg(include_str!("fixtures/dpkg-query.txt"), distro.as_ref());
    components.extend(cluster::parse_helm_list(include_str!("fixtures/helm-list.json")).unwrap());
    components.extend(cluster::parse_pods(include_str!("fixtures/kubectl-pods.json")).unwrap());
    if reverse {
        components.reverse();
    }
    Sbom {
        machine: "web-1".into(),
        generated_at: Some("2026-10-27T10:15:00Z".into()),
        distro,
        components,
    }
}

#[test]
fn matches_golden() {
    let out = cyclonedx::render(&sample(false), true);
    let path = format!("{}/{GOLDEN}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &out).unwrap();
    }
    assert_eq!(out, std::fs::read_to_string(&path).unwrap());
}

#[test]
fn deterministic_with_reordered_input() {
    let a = cyclonedx::render(&sample(false), true);
    let b = cyclonedx::render(&sample(true), true);
    assert_eq!(a, b);
    assert!(!a.contains("timestamp"));
}

#[test]
fn timestamp_only_in_non_deterministic_mode() {
    let out = cyclonedx::render(&sample(false), false);
    assert!(out.contains("\"timestamp\": \"2026-10-27T10:15:00Z\""));
}

#[test]
fn different_content_gets_different_serial() {
    let mut s = sample(false);
    let a = cyclonedx::render(&s, true);
    s.components.pop();
    let b = cyclonedx::render(&s, true);
    let serial = |o: &str| {
        o.lines()
            .find(|l| l.contains("serialNumber"))
            .unwrap()
            .to_string()
    };
    assert_ne!(serial(&a), serial(&b));
}

#[test]
fn parse_round_trips() {
    let s = sample(false);
    let back = cyclonedx::parse(&cyclonedx::render(&s, false)).unwrap();
    assert_eq!(back.machine, s.machine);
    assert_eq!(back.generated_at, s.generated_at);
    assert_eq!(back.distro, s.distro);
    let mut want = s.components.clone();
    want.sort_by(|a, b| (a.kind, &a.name, &a.purl).cmp(&(b.kind, &b.name, &b.purl)));
    let mut got = back.components;
    got.sort_by(|a, b| (a.kind, &a.name, &a.purl).cmp(&(b.kind, &b.name, &b.purl)));
    assert_eq!(got, want);
    let libc = got.iter().find(|c| c.name == "libc6").unwrap();
    assert_eq!(libc.properties["infrazeug:source-name"], "glibc");
    assert_eq!(
        libc.properties["infrazeug:source-version"],
        "2.36-9+deb12u4"
    );
}

#[test]
fn apk_source_props_round_trip() {
    let distro = osrelease::parse("ID=alpine\nVERSION_ID=3.19.1\n");
    let components =
        packages::parse_apk(include_str!("fixtures/apk-installed.txt"), distro.as_ref());
    let s = Sbom {
        machine: "alp-1".into(),
        generated_at: None,
        distro,
        components,
    };
    let back = cyclonedx::parse(&cyclonedx::render(&s, true)).unwrap();
    let c = back
        .components
        .iter()
        .find(|c| c.name == "libstdc++")
        .unwrap();
    assert_eq!(c.properties["infrazeug:source-name"], "gcc");
    assert_eq!(
        c.properties["infrazeug:source-version"],
        "13.2.1_git20231014-r0"
    );
}

#[test]
fn duplicate_components_get_unique_refs() {
    let mut s = sample(false);
    let first = s.components[0].clone();
    s.components.push(first);
    let out = cyclonedx::render(&s, true);
    assert!(out.contains("#2\""));
}

const GOLDEN_SPDX: &str = "tests/fixtures/golden.spdx.json";

#[test]
fn spdx_matches_golden() {
    let out = spdx::render(&sample(false), true);
    let path = format!("{}/{GOLDEN_SPDX}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &out).unwrap();
    }
    assert_eq!(out, std::fs::read_to_string(&path).unwrap());
}

#[test]
fn spdx_deterministic_with_reordered_input() {
    let a = spdx::render(&sample(false), true);
    let b = spdx::render(&sample(true), true);
    assert_eq!(a, b);
    assert!(!a.contains("2026-10-27"));
    assert!(spdx::render(&sample(false), false).contains("2026-10-27T10:15:00Z"));
}

#[test]
fn spdx_has_required_fields() {
    let v: serde_json::Value = serde_json::from_str(&spdx::render(&sample(false), true)).unwrap();
    assert_eq!(v["spdxVersion"], "SPDX-2.3");
    assert_eq!(v["dataLicense"], "CC0-1.0");
    assert_eq!(v["SPDXID"], "SPDXRef-DOCUMENT");
    assert!(v["documentNamespace"]
        .as_str()
        .unwrap()
        .starts_with("https://"));
    assert!(v["creationInfo"]["created"].is_string());
    assert!(!v["creationInfo"]["creators"].as_array().unwrap().is_empty());
    let pkgs = v["packages"].as_array().unwrap();
    assert!(!pkgs.is_empty());
    let mut ids = std::collections::BTreeSet::new();
    let os: Vec<_> = pkgs
        .iter()
        .filter(|p| p["primaryPackagePurpose"] == "OPERATING-SYSTEM")
        .collect();
    assert_eq!(os.len(), 1);
    assert_eq!(os[0]["name"], "debian");
    assert_eq!(os[0]["versionInfo"], "12");
    for p in pkgs.iter().filter(|p| p["primaryPackagePurpose"].is_null()) {
        let id = p["SPDXID"].as_str().unwrap();
        assert!(id.starts_with("SPDXRef-"));
        assert!(id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'));
        assert!(ids.insert(id.to_string()), "duplicate {id}");
        assert!(p["name"].is_string());
        assert_eq!(p["downloadLocation"], "NOASSERTION");
        assert_eq!(p["externalRefs"][0]["referenceCategory"], "PACKAGE-MANAGER");
        assert_eq!(p["externalRefs"][0]["referenceType"], "purl");
    }
    ids.insert(os[0]["SPDXID"].as_str().unwrap().to_string());
    let rels = v["relationships"].as_array().unwrap();
    assert_eq!(rels.len(), pkgs.len());
    assert!(rels.iter().all(|r| r["relationshipType"] == "DESCRIBES"
        && r["spdxElementId"] == "SPDXRef-DOCUMENT"
        && ids.contains(r["relatedSpdxElement"].as_str().unwrap())));
}

#[test]
fn spdx_namespace_follows_content() {
    let ns = |s: &Sbom| {
        let v: serde_json::Value = serde_json::from_str(&spdx::render(s, true)).unwrap();
        v["documentNamespace"].as_str().unwrap().to_string()
    };
    let mut s = sample(false);
    let a = ns(&s);
    assert_eq!(a, ns(&sample(true)));
    s.components.pop();
    assert_ne!(a, ns(&s));
}

#[test]
fn format_picks_suffix_and_renderer() {
    assert_eq!(SbomFormat::Spdx.repo_suffix(), ".spdx.json");
    assert_eq!(SbomFormat::default(), SbomFormat::CycloneDx);
    let s = sample(false);
    assert_eq!(SbomFormat::Spdx.render(&s, true), spdx::render(&s, true));
    assert_eq!(
        SbomFormat::CycloneDx.render(&s, true),
        cyclonedx::render(&s, true)
    );
}

// Nested components and applications.

const NESTED: &str = "tests/fixtures/nested.cdx.json";
const NESTED_SPDX: &str = "tests/fixtures/nested.spdx.json";

fn nested_sample(reverse: bool) -> Sbom {
    let distro = osrelease::parse(include_str!("fixtures/os-release.debian"));
    let mut components =
        packages::parse_dpkg(include_str!("fixtures/dpkg-query.txt"), distro.as_ref());
    components.extend(cluster::parse_helm_list(include_str!("fixtures/helm-list.json")).unwrap());
    components.push(
        probe::parse_k3s(
            include_str!("fixtures/k3s-version.txt"),
            Some(include_str!("fixtures/k3s-ctr-version.txt")),
        )
        .unwrap(),
    );
    components.push(probe::parse_kubectl(include_str!("fixtures/kubectl-version.json")).unwrap());
    if reverse {
        components.reverse();
        components[..].iter_mut().for_each(|c| c.children.reverse());
    }
    Sbom {
        machine: "node-1".into(),
        generated_at: Some("2026-10-27T10:15:00Z".into()),
        distro,
        components,
    }
}

fn golden(path: &str, out: &str) {
    let path = format!("{}/{path}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, out).unwrap();
    }
    assert_eq!(out, std::fs::read_to_string(&path).unwrap());
}

#[test]
fn nested_matches_golden() {
    golden(NESTED, &cyclonedx::render(&nested_sample(false), true));
    golden(NESTED_SPDX, &spdx::render(&nested_sample(false), true));
}

#[test]
fn nested_deterministic_with_reordered_input() {
    assert_eq!(
        cyclonedx::render(&nested_sample(false), true),
        cyclonedx::render(&nested_sample(true), true)
    );
    assert_eq!(
        spdx::render(&nested_sample(false), true),
        spdx::render(&nested_sample(true), true)
    );
}

fn canon(mut cs: Vec<Component>) -> Vec<Component> {
    cs.sort_by(|a, b| (a.kind, &a.name, &a.purl).cmp(&(b.kind, &b.name, &b.purl)));
    for c in &mut cs {
        c.children = canon(std::mem::take(&mut c.children));
    }
    cs
}

#[test]
fn nested_round_trips() {
    let s = nested_sample(false);
    let back = cyclonedx::parse(&cyclonedx::render(&s, false)).unwrap();
    assert_eq!(canon(back.components.clone()), canon(s.components.clone()));
    let k3s = back.components.iter().find(|c| c.name == "k3s").unwrap();
    assert_eq!(k3s.kind, ComponentKind::Application);
    assert_eq!(k3s.children.len(), 2);
    // Helm charts share the CycloneDX type and stay helm charts.
    assert!(back
        .components
        .iter()
        .any(|c| c.kind == ComponentKind::HelmChart));
    // The marker property is not left on the component.
    assert!(!k3s.properties.contains_key("infrazeug:kind"));
}

#[test]
fn nested_components_have_unique_refs_and_spdx_contains() {
    let s = nested_sample(false);
    let refs = cyclonedx::component_refs(&s);
    let mut seen = std::collections::HashSet::new();
    assert!(refs.iter().all(|(_, r)| seen.insert(r.clone())));
    // k3s, kubectl, plus the two children of k3s are all listed.
    assert!(refs
        .iter()
        .any(|(c, r)| c.name == "containerd" && r.contains('>')));

    let doc: serde_json::Value = serde_json::from_str(&spdx::render(&s, true)).unwrap();
    let rels = doc["relationships"].as_array().unwrap();
    assert_eq!(rels.len(), doc["packages"].as_array().unwrap().len());
    let contains: Vec<_> = rels
        .iter()
        .filter(|r| r["relationshipType"] == "CONTAINS")
        .collect();
    assert_eq!(contains.len(), 2);
    assert!(contains
        .iter()
        .all(|r| r["spdxElementId"].as_str().unwrap().contains("-k3s")));
}

#[test]
fn stage3_golden_still_parses() {
    let old = std::fs::read_to_string(format!("{}/{GOLDEN}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert!(!old.contains("infrazeug:kind"));
    let back = cyclonedx::parse(&old).unwrap();
    assert_eq!(canon(back.components), canon(sample(false).components));
}
