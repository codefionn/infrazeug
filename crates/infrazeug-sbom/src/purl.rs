//! Package URL (purl) construction.

use crate::model::{Distro, PackageManager};

fn encode_into(out: &mut String, s: &str, keep: &[char]) {
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '~') || keep.contains(&c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

/// Build `pkg:<ty>/<namespace>/<name>@<version>?<qualifiers>`.
///
/// Qualifiers are sorted by key; empty values are dropped. The namespace is
/// lowercased and may contain `/`.
pub fn build(
    ty: &str,
    namespace: Option<&str>,
    name: &str,
    version: Option<&str>,
    qualifiers: &[(&str, &str)],
) -> String {
    let mut out = format!("pkg:{ty}/");
    if let Some(ns) = namespace.filter(|n| !n.is_empty()) {
        for seg in ns.to_lowercase().split('/').filter(|s| !s.is_empty()) {
            encode_into(&mut out, seg, &[]);
            out.push('/');
        }
    }
    encode_into(&mut out, name, &[]);
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        out.push('@');
        encode_into(&mut out, v, &[]);
    }
    let mut q: Vec<_> = qualifiers.iter().filter(|(_, v)| !v.is_empty()).collect();
    q.sort();
    for (i, (k, v)) in q.into_iter().enumerate() {
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(k);
        out.push('=');
        encode_into(&mut out, v, &['/', ':']);
    }
    out
}

/// purl for an OS package. `version` excludes the epoch, which becomes a
/// qualifier as the purl spec asks.
pub fn os_package(
    pm: PackageManager,
    distro: Option<&Distro>,
    name: &str,
    version: &str,
    arch: Option<&str>,
    epoch: Option<&str>,
) -> String {
    let distro_q = distro.map(Distro::qualifier).unwrap_or_default();
    build(
        pm.purl_type(),
        distro.map(|d| d.id.as_str()),
        name,
        Some(version),
        &[
            ("arch", arch.unwrap_or("")),
            ("distro", &distro_q),
            ("epoch", epoch.unwrap_or("")),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn debian() -> Distro {
        Distro {
            id: "debian".into(),
            version_id: Some("12".into()),
            ..Default::default()
        }
    }

    #[test]
    fn deb_has_distro_and_arch() {
        let p = os_package(
            PackageManager::Dpkg,
            Some(&debian()),
            "openssl",
            "3.0.11-1",
            Some("amd64"),
            None,
        );
        assert_eq!(
            p,
            "pkg:deb/debian/openssl@3.0.11-1?arch=amd64&distro=debian-12"
        );
    }

    #[test]
    fn apk_and_rpm_types() {
        let alpine = Distro {
            id: "alpine".into(),
            version_id: Some("3.19".into()),
            ..Default::default()
        };
        assert_eq!(
            os_package(
                PackageManager::Apk,
                Some(&alpine),
                "musl",
                "1.2.4-r2",
                Some("x86_64"),
                None
            ),
            "pkg:apk/alpine/musl@1.2.4-r2?arch=x86_64&distro=alpine-3.19"
        );
        let fedora = Distro {
            id: "fedora".into(),
            version_id: Some("40".into()),
            ..Default::default()
        };
        assert_eq!(
            os_package(
                PackageManager::Rpm,
                Some(&fedora),
                "bash",
                "5.2.26-3.fc40",
                Some("x86_64"),
                Some("1")
            ),
            "pkg:rpm/fedora/bash@5.2.26-3.fc40?arch=x86_64&distro=fedora-40&epoch=1"
        );
    }

    #[test]
    fn special_characters_are_encoded() {
        let p = build("apk", Some("alpine"), "libstdc++", Some("1.0+b1"), &[]);
        assert_eq!(p, "pkg:apk/alpine/libstdc%2B%2B@1.0%2Bb1");
    }

    #[test]
    fn no_distro_no_namespace() {
        let p = os_package(PackageManager::Dpkg, None, "x", "1", None, None);
        assert_eq!(p, "pkg:deb/x@1");
    }
}
