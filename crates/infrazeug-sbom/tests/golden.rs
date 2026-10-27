//! Golden CycloneDX output and determinism. Regenerate the golden file with
//! `UPDATE_GOLDEN=1 cargo test -p infrazeug-sbom --test golden`.

use infrazeug_sbom::{cluster, cyclonedx, osrelease, packages, Sbom};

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
}

#[test]
fn duplicate_components_get_unique_refs() {
    let mut s = sample(false);
    let first = s.components[0].clone();
    s.components.push(first);
    let out = cyclonedx::render(&s, true);
    assert!(out.contains("#2\""));
}
