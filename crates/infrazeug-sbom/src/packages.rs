//! Parsers for host package manager output (dpkg, apk, rpm, pacman).
//!
//! All parsers skip malformed lines instead of failing: a half-readable
//! package list is still a useful SBOM.

use std::collections::BTreeMap;

use crate::model::{Component, ComponentKind, Distro, PackageManager};
use crate::purl;

fn package(
    pm: PackageManager,
    distro: Option<&Distro>,
    name: &str,
    version: &str,
    arch: Option<&str>,
    epoch: Option<&str>,
) -> Component {
    let full = match epoch {
        Some(e) => format!("{e}:{version}"),
        None => version.to_string(),
    };
    Component {
        kind: ComponentKind::OsPackage,
        name: name.to_string(),
        version: Some(full),
        purl: purl::os_package(pm, distro, name, version, arch, epoch),
        arch: arch.map(str::to_string),
        digest: None,
        properties: BTreeMap::new(),
        children: Vec::new(),
    }
}

/// Property names for the source package of a binary package. OSV keys distro
/// advisories by source package, so the audit needs these.
pub const SOURCE_NAME: &str = "infrazeug:source-name";
pub const SOURCE_VERSION: &str = "infrazeug:source-version";

fn with_source(mut c: Component, name: Option<&str>, version: Option<&str>) -> Component {
    if let Some(n) = name {
        c.properties.insert(SOURCE_NAME.to_string(), n.to_string());
    }
    if let Some(v) = version {
        c.properties
            .insert(SOURCE_VERSION.to_string(), v.to_string());
    }
    c
}

fn nonempty(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && s != "(none)").then_some(s)
}

/// Parse `dpkg-query -W -f '${Package}\t${Version}\t${Architecture}\t${db:Status-Abbrev}\t${source:Package}\t${source:Version}\n'`.
///
/// The two source columns are optional and become the `infrazeug:source-*`
/// properties.
///
/// Rows whose status is not installed (`rc`, `un`, ...) are dropped. A leading
/// `N:` in the version is the epoch and moves to the purl qualifier.
pub fn parse_dpkg(out: &str, distro: Option<&Distro>) -> Vec<Component> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 3 {
                return None;
            }
            if let Some(status) = f.get(3) {
                if status.chars().nth(1) != Some('i') {
                    return None;
                }
            }
            let (name, ver, arch) = (nonempty(f[0])?, nonempty(f[1])?, nonempty(f[2]));
            let (epoch, ver) = match ver.split_once(':') {
                Some((e, v)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => {
                    (Some(e), v)
                }
                _ => (None, ver),
            };
            let c = package(PackageManager::Dpkg, distro, name, ver, arch, epoch);
            let src = |i: usize| f.get(i).and_then(|s| nonempty(s));
            Some(with_source(c, src(4), src(5)))
        })
        .collect()
}

/// Parse a dpkg `status` file (or the concatenated `status.d/*` files of a
/// distroless image): blank-line separated paragraphs of `Field: value`
/// lines, continuation lines starting with a space.
///
/// A paragraph whose `Status` field does not end in `installed` (so `hold ok
/// installed` and `deinstall ok installed` are kept) is dropped; one without the field is kept, since distroless `status.d` files
/// are not always complete. `Source: name (version)` becomes the
/// `infrazeug:source-*` properties; without it the source is the package
/// itself at the binary version minus a `+bN` binNMU suffix.
pub fn parse_dpkg_status(text: &str, distro: Option<&Distro>) -> Vec<Component> {
    #[derive(Default)]
    struct Para<'a> {
        package: Option<&'a str>,
        version: Option<&'a str>,
        arch: Option<&'a str>,
        status: Option<&'a str>,
        source: Option<&'a str>,
    }
    fn flush(p: &mut Para, distro: Option<&Distro>, out: &mut Vec<Component>) {
        let p = std::mem::take(p);
        let (Some(name), Some(ver)) = (p.package, p.version) else {
            return;
        };
        if p.status
            .is_some_and(|s| s.split_whitespace().nth(2) != Some("installed"))
        {
            return;
        }
        let (epoch, plain) = match ver.split_once(':') {
            Some((e, v)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => (Some(e), v),
            _ => (None, ver),
        };
        let c = package(PackageManager::Dpkg, distro, name, plain, p.arch, epoch);
        let (src_name, src_ver) = match p.source {
            Some(src) => match src.split_once('(') {
                Some((n, v)) => (
                    nonempty(n).unwrap_or(name),
                    nonempty(v.trim_end_matches(')')).unwrap_or(ver),
                ),
                None => (nonempty(src).unwrap_or(name), ver),
            },
            None => (name, ver),
        };
        // `1.2-3+b1` is a binary-only rebuild of source version `1.2-3`.
        let src_ver = match src_ver.rfind("+b") {
            Some(i)
                if i + 2 < src_ver.len()
                    && src_ver[i + 2..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                &src_ver[..i]
            }
            _ => src_ver,
        };
        out.push(with_source(c, Some(src_name), Some(src_ver)));
    }
    let mut out = Vec::new();
    let mut cur = Para::default();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            flush(&mut cur, distro, &mut out);
        } else if line.starts_with([' ', '\t']) {
            // continuation of a multi-line field (Description, Conffiles)
        } else if let Some((k, v)) = line.split_once(':') {
            let v = nonempty(v);
            match k {
                "Package" => cur.package = v,
                "Version" => cur.version = v,
                "Architecture" => cur.arch = v,
                "Status" => cur.status = v,
                "Source" => cur.source = v,
                _ => {}
            }
        }
    }
    flush(&mut cur, distro, &mut out);
    out
}

/// Parse the apk installed database (`/lib/apk/db/installed`): blank-line
/// separated blocks of `P:` name, `V:` version, `A:` architecture and `o:`
/// origin (source package) lines.
pub fn parse_apk(db: &str, distro: Option<&Distro>) -> Vec<Component> {
    let mut out = Vec::new();
    type Cur<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    );
    let mut cur: Cur = (None, None, None, None);
    let mut flush = |cur: &mut Cur| {
        if let (Some(n), Some(v), arch, origin) = *cur {
            let c = package(PackageManager::Apk, distro, n, v, arch, None);
            // The origin package shares the binary package's version.
            out.push(with_source(c, origin, origin.map(|_| v)));
        }
        *cur = (None, None, None, None);
    };
    for line in db.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            flush(&mut cur);
        } else if let Some(v) = line.strip_prefix("P:") {
            cur.0 = nonempty(v);
        } else if let Some(v) = line.strip_prefix("V:") {
            cur.1 = nonempty(v);
        } else if let Some(v) = line.strip_prefix("A:") {
            cur.2 = nonempty(v);
        } else if let Some(v) = line.strip_prefix("o:") {
            cur.3 = nonempty(v);
        }
    }
    flush(&mut cur);
    out
}

/// Parse `rpm -qa --queryformat '%{NAME}\t%{EPOCH}\t%{VERSION}\t%{RELEASE}\t%{ARCH}\n'`.
///
/// `(none)` epochs and architectures are treated as absent. `gpg-pubkey`
/// entries are imported keys, not software, and are skipped.
pub fn parse_rpm(out: &str, distro: Option<&Distro>) -> Vec<Component> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 5 {
                return None;
            }
            let name = nonempty(f[0])?;
            if name == "gpg-pubkey" {
                return None;
            }
            let version = nonempty(f[2])?;
            let ver = match nonempty(f[3]) {
                Some(rel) => format!("{version}-{rel}"),
                None => version.to_string(),
            };
            Some(package(
                PackageManager::Rpm,
                distro,
                name,
                &ver,
                nonempty(f[4]),
                nonempty(f[1]),
            ))
        })
        .collect()
}

/// Parse `pacman -Q`: one `name version` pair per line. The version is
/// `[epoch:]pkgver-pkgrel`. pacman does not print the architecture here, so
/// the purl has no `arch` qualifier.
pub fn parse_pacman(out: &str, distro: Option<&Distro>) -> Vec<Component> {
    out.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let (name, full) = (f.next()?, f.next()?);
            if f.next().is_some() {
                return None;
            }
            let (epoch, ver) = match full.split_once(':') {
                Some((e, v)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => {
                    (Some(e), v)
                }
                _ => (None, full),
            };
            let ver = nonempty(ver)?;
            Some(package(
                PackageManager::Pacman,
                distro,
                name,
                ver,
                None,
                epoch,
            ))
        })
        .collect()
}

/// Dispatch to the parser for `pm`.
pub fn parse(pm: PackageManager, out: &str, distro: Option<&Distro>) -> Vec<Component> {
    match pm {
        PackageManager::Dpkg => parse_dpkg(out, distro),
        PackageManager::Apk => parse_apk(out, distro),
        PackageManager::Rpm => parse_rpm(out, distro),
        PackageManager::Pacman => parse_pacman(out, distro),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(id: &str, v: &str) -> Distro {
        Distro {
            id: id.into(),
            version_id: Some(v.into()),
            ..Default::default()
        }
    }

    #[test]
    fn dpkg_fixture() {
        let c = parse_dpkg(
            include_str!("../tests/fixtures/dpkg-query.txt"),
            Some(&d("debian", "12")),
        );
        // rc (removed, config left) and malformed rows are dropped.
        let names: Vec<_> = c.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["openssl", "libc6", "tzdata", "bash"]);
        assert_eq!(
            c[0].purl,
            "pkg:deb/debian/openssl@3.0.11-1?arch=amd64&distro=debian-12"
        );
        assert_eq!(c[0].arch.as_deref(), Some("amd64"));
        assert_eq!(
            c[1].purl,
            "pkg:deb/debian/libc6@2.36-9%2Bdeb12u4?arch=amd64&distro=debian-12"
        );
    }

    #[test]
    fn dpkg_source_properties() {
        let c = parse_dpkg(
            include_str!("../tests/fixtures/dpkg-query.txt"),
            Some(&d("debian", "12")),
        );
        let libc = c.iter().find(|c| c.name == "libc6").unwrap();
        assert_eq!(libc.properties[SOURCE_NAME], "glibc");
        assert_eq!(libc.properties[SOURCE_VERSION], "2.36-9+deb12u4");
        // Short rows have no source columns.
        let bash = c.iter().find(|c| c.name == "bash").unwrap();
        assert!(bash.properties.is_empty());
    }

    #[test]
    fn dpkg_epoch() {
        let c = parse_dpkg(
            include_str!("../tests/fixtures/dpkg-query.txt"),
            Some(&d("debian", "12")),
        );
        let tz = c.iter().find(|c| c.name == "tzdata").unwrap();
        assert_eq!(tz.version.as_deref(), Some("2:2024a-0+deb12u1"));
        assert_eq!(
            tz.purl,
            "pkg:deb/debian/tzdata@2%3A2024a-0%2Bdeb12u1?arch=all&distro=debian-12"
        );
    }

    #[test]
    fn dpkg_without_status_column() {
        let c = parse_dpkg("a\t1.0\tamd64\n", None);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].purl, "pkg:deb/a@1.0?arch=amd64");
    }

    #[test]
    fn apk_fixture() {
        let c = parse_apk(
            include_str!("../tests/fixtures/apk-installed.txt"),
            Some(&d("alpine", "3.19")),
        );
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].name, "musl");
        assert_eq!(
            c[0].purl,
            "pkg:apk/alpine/musl@1.2.4-r2?arch=x86_64&distro=alpine-3.19"
        );
        assert_eq!(c[1].name, "libstdc++");
        assert_eq!(c[1].properties[SOURCE_NAME], "gcc");
        assert_eq!(c[1].properties[SOURCE_VERSION], "13.2.1_git20231014-r0");
        assert!(c[0].properties.is_empty());
        assert!(c[1].purl.contains("libstdc%2B%2B@"));
        // Last block has no trailing blank line and no arch.
        assert_eq!(c[2].name, "busybox");
        assert_eq!(c[2].arch, None);
    }

    #[test]
    fn rpm_fixture() {
        let c = parse_rpm(
            include_str!("../tests/fixtures/rpm-qa.txt"),
            Some(&d("fedora", "40")),
        );
        let names: Vec<_> = c.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["bash", "glibc", "kernel-core"]);
        // "(none)" epoch is absent, explicit epoch is a qualifier.
        assert_eq!(c[0].version.as_deref(), Some("1:5.2.26-3.fc40"));
        assert_eq!(
            c[0].purl,
            "pkg:rpm/fedora/bash@5.2.26-3.fc40?arch=x86_64&distro=fedora-40&epoch=1"
        );
        assert_eq!(c[1].version.as_deref(), Some("2.39-17.fc40"));
        assert!(!c[1].purl.contains("epoch"));
    }

    #[test]
    fn dpkg_status_file() {
        let c = parse_dpkg_status(
            include_str!("../tests/fixtures/dpkg-status.txt"),
            Some(&d("debian", "12")),
        );
        let names: Vec<_> = c.iter().map(|c| c.name.as_str()).collect();
        // Removed package and the paragraph without a version are dropped.
        assert_eq!(names, ["libssl3", "curl", "bash", "libc6"]);
        // Explicit `Source: name (version)`; the +b1 rebuild suffix is cut.
        assert_eq!(c[0].properties[SOURCE_NAME], "openssl");
        assert_eq!(c[0].properties[SOURCE_VERSION], "3.0.11-1~deb12u2");
        assert_eq!(c[0].version.as_deref(), Some("3.0.11-1~deb12u2+b1"));
        // `Source: curl` without a version: the binary version.
        assert_eq!(c[1].properties[SOURCE_NAME], "curl");
        assert_eq!(c[1].properties[SOURCE_VERSION], "7.88.1-10+deb12u5");
        // No Source field: the package is its own source, binNMU cut.
        assert_eq!(c[2].properties[SOURCE_NAME], "bash");
        assert_eq!(c[2].properties[SOURCE_VERSION], "5.2.15-2");
        // Epoch moves into the purl like parse_dpkg does.
        assert_eq!(c[3].version.as_deref(), Some("2:2.36-9+deb12u4+b1"));
        assert_eq!(c[3].properties[SOURCE_NAME], "glibc");
        assert!(c[3].purl.starts_with("pkg:deb/debian/libc6@2%3A2.36"));
    }

    #[test]
    fn dpkg_status_keeps_held_and_deinstall_but_installed() {
        let text = "Package: a\nStatus: hold ok installed\nVersion: 1\n\n\
                    Package: b\nStatus: deinstall ok installed\nVersion: 2\n\n\
                    Package: c\nStatus: install ok config-files\nVersion: 3\n\n\
                    Package: d\nStatus: install ok half-installed\nVersion: 4\n\n";
        let c = parse_dpkg_status(text, None);
        let names: Vec<_> = c.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn dpkg_status_d_files_without_status_are_kept() {
        let text = "Package: base-files\nVersion: 12.4\nArchitecture: amd64\n\n\
                    Package: tzdata\nStatus: install ok installed\nVersion: 2024a-0\n\n";
        let c = parse_dpkg_status(text, None);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name, "base-files");
    }

    #[test]
    fn pacman_fixture() {
        let arch = d("arch", "");
        let arch = Distro {
            version_id: None,
            ..arch
        };
        let c = parse_pacman(
            "bash 5.3.9-1\ncontainers-common 1:0.67.0-2\n\nbroken\nfoo 1 extra\n",
            Some(&arch),
        );
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].purl, "pkg:alpm/arch/bash@5.3.9-1?distro=arch");
        assert_eq!(c[1].version.as_deref(), Some("1:0.67.0-2"));
        assert_eq!(
            c[1].purl,
            "pkg:alpm/arch/containers-common@1%3A0.67.0-2?distro=arch"
        );
        assert!(parse_pacman("", None).is_empty());
    }

    #[test]
    fn empty_inputs() {
        assert!(parse_dpkg("", None).is_empty());
        assert!(parse_apk("", None).is_empty());
        assert!(parse_rpm("\n", None).is_empty());
    }
}
