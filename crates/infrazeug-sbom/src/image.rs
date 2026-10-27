//! Contents of container images, read on the node that runs them.
//!
//! [`commands::image_scan`](crate::commands::image_scan) mounts an image
//! read-only through containerd and prints delimited sections. This module
//! parses that output into child components of the image: OS packages (dpkg
//! status and `status.d`, apk, rpm), language runtimes from the image
//! environment, and packages from `composer.lock` and `package-lock.json`.
//! Results are cached on the controller by image digest.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cache::cache_home_from;
use crate::model::{
    Component, ComponentKind, Distro, PackageManager, PROP_CPE, PROP_DISTRO, PROP_IMAGE_UNCHECKED,
    PROP_LOCKFILE, PROP_OSV_ECOSYSTEM, PROP_OSV_NAME, PROP_SCOPE, PROP_VERSION_RAW,
};
use crate::probe::cpe_application;
use crate::store::write_atomic;
use crate::{osrelease, packages, purl, Error, Result};

/// Result of scanning one image: its children and what could not be checked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageScan {
    pub distro: Option<Distro>,
    pub components: Vec<Component>,
    /// Things the node could not check (no `rpm`, no `crictl`). A scan with
    /// notes depends on the node, so it is not cached.
    pub notes: Vec<String>,
}

impl ImageScan {
    /// Attach the scan to its image component: children, distro property and
    /// the unchecked note.
    pub fn apply(&self, image: &mut Component) {
        image.children = self.components.clone();
        if let Some(d) = &self.distro {
            image
                .properties
                .insert(PROP_DISTRO.to_string(), d.qualifier());
        }
        if !self.notes.is_empty() {
            image
                .properties
                .insert(PROP_IMAGE_UNCHECKED.to_string(), self.notes.join("; "));
        }
    }

    /// True when the result does not depend on tools of the node.
    pub fn cacheable(&self) -> bool {
        self.notes.is_empty()
    }
}

/// A random section nonce, so image content cannot forge section markers.
pub fn new_nonce() -> String {
    let s = std::collections::hash_map::RandomState::new();
    let mut h = s.build_hasher();
    h.write_u8(0);
    let a = h.finish();
    let mut h = s.build_hasher();
    h.write_u8(1);
    format!("{a:016x}{:016x}", h.finish())
}

/// True when `r` is safe to pass to `ctr` as an image name.
pub fn valid_ref(r: &str) -> bool {
    !r.is_empty()
        && !r.starts_with('-')
        && r.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'+')
        })
}

/// Names under which containerd may hold `image`: `<name>:<tag>` (or `:latest`
/// without a tag or digest) and `<name>@<digest>`.
pub fn candidate_refs(image: &Component) -> Vec<String> {
    let mut v = Vec::new();
    match (&image.version, &image.digest) {
        (Some(t), _) => v.push(format!("{}:{t}", image.name)),
        (None, None) => v.push(format!("{}:latest", image.name)),
        _ => {}
    }
    if let Some(d) = &image.digest {
        v.push(format!("{}@{d}", image.name));
    }
    v.retain(|r| valid_ref(r));
    v
}

/// Sections of the scan output by name; repeated names are concatenated.
fn sections(output: &str, nonce: &str) -> Result<BTreeMap<String, String>> {
    let prefix = format!("@@infrazeug:{nonce}:");
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut cur: Option<String> = None;
    let mut done = false;
    for line in output.lines() {
        if let Some(name) = line
            .strip_prefix(&prefix)
            .and_then(|r| r.strip_suffix("@@"))
        {
            if name == "done" {
                done = true;
                break;
            }
            map.entry(name.to_string()).or_default();
            cur = Some(name.to_string());
        } else if let Some(name) = &cur {
            let body = map.get_mut(name).expect("section was inserted");
            body.push_str(line);
            body.push('\n');
        }
    }
    if !done {
        return Err(Error::Config(
            "image scan output ended early (no done marker)".into(),
        ));
    }
    Ok(map)
}

/// Parse the output of [`crate::commands::image_scan`].
pub fn parse_scan(output: &str, nonce: &str) -> Result<ImageScan> {
    let sec = sections(output, nonce)?;
    let mut notes = Vec::new();
    let distro = sec.get("os-release").and_then(|t| osrelease::parse(t));
    let distro_ref = distro.as_ref();
    let mut components: Vec<Component> = Vec::new();

    if let Some(t) = sec.get("dpkg-status") {
        components.extend(packages::parse_dpkg_status(t, distro_ref));
    }
    if let Some(t) = sec.get("apk") {
        components.extend(packages::parse_apk(t, distro_ref));
    }
    if let Some(t) = sec.get("rpm") {
        components.extend(packages::parse(PackageManager::Rpm, t, distro_ref));
    }
    if sec.contains_key("rpm-unchecked") {
        notes.push("rpm packages (rpm is not installed on the node)".to_string());
    }
    if sec.contains_key("rpm-failed") {
        notes.push("rpm packages (rpm could not read the image database)".to_string());
    }

    if let Some(t) = sec.get("crictl") {
        components.extend(runtimes(&crictl_env(t)));
    } else if sec.contains_key("crictl-failed") || sec.contains_key("crictl-missing") {
        notes.push("runtime versions (crictl unavailable on the node)".to_string());
    }

    for (name, body) in &sec {
        let Some(path) = name.strip_prefix("lock:") else {
            continue;
        };
        let parsed = match path.rsplit('/').next() {
            Some("composer.lock") => parse_composer_lock(body),
            Some("package-lock.json") => parse_package_lock(body),
            _ => continue,
        };
        match parsed {
            Ok(mut found) => {
                for c in &mut found {
                    c.properties
                        .insert(PROP_LOCKFILE.to_string(), path.to_string());
                }
                components.extend(found);
            }
            Err(e) => notes.push(format!("{path} ({e})")),
        }
    }

    components.sort_by(|a, b| (&a.name, &a.version, &a.purl).cmp(&(&b.name, &b.version, &b.purl)));
    components.dedup();
    Ok(ImageScan {
        distro,
        components,
        notes,
    })
}

/// `KEY=value` pairs of the image config from `crictl inspecti -o json`.
pub fn crictl_env(json: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    for p in [
        "/info/imageSpec/config/Env",
        "/info/imageSpec/config/env",
        "/status/info/imageSpec/config/Env",
    ] {
        if let Some(Value::Array(a)) = v.pointer(p) {
            return a
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|e| e.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        }
    }
    Vec::new()
}

/// Env variable, runtime name (purl `generic` name), CPE vendor and product.
const RUNTIMES: &[(&str, &str, &str, &str)] = &[
    ("PHP_VERSION", "php", "php", "php"),
    ("NODE_VERSION", "node", "nodejs", "node.js"),
    ("PYTHON_VERSION", "python", "python", "python"),
    ("GOLANG_VERSION", "go", "golang", "go"),
    ("RUBY_VERSION", "ruby", "ruby-lang", "ruby"),
    ("JAVA_VERSION", "java", "oracle", "jdk"),
];

/// Runtime components for the version variables of official images. They
/// carry a CPE and a `pkg:generic` purl but no OSV mapping.
pub fn runtimes(env: &[(String, String)]) -> Vec<Component> {
    let mut out = Vec::new();
    for (var, name, vendor, product) in RUNTIMES {
        let Some((_, raw)) = env.iter().find(|(k, v)| k == var && !v.trim().is_empty()) else {
            continue;
        };
        let mut v = raw.trim();
        for prefix in ["go", "jdk-"] {
            v = v.strip_prefix(prefix).unwrap_or(v);
        }
        let v = v.split('+').next().unwrap_or(v);
        let mut properties = BTreeMap::new();
        properties.insert(PROP_CPE.to_string(), cpe_application(vendor, product, v));
        if v != raw.trim() {
            properties.insert(PROP_VERSION_RAW.to_string(), raw.trim().to_string());
        }
        out.push(Component {
            kind: ComponentKind::Application,
            name: (*name).to_string(),
            version: Some(v.to_string()),
            purl: purl::build("generic", None, name, Some(v), &[]),
            arch: None,
            digest: None,
            properties,
            children: Vec::new(),
        });
    }
    out
}

fn lock_component(
    ty: &str,
    ecosystem: &str,
    full_name: &str,
    raw_version: &str,
    dev: bool,
) -> Option<Component> {
    let version = raw_version.strip_prefix('v').unwrap_or(raw_version);
    if full_name.is_empty() || version.is_empty() || version.starts_with("dev-") {
        return None;
    }
    let (ns, name) = match full_name.rsplit_once('/') {
        Some((ns, n)) => (Some(ns), n),
        None => (None, full_name),
    };
    let mut properties = BTreeMap::from([
        (PROP_OSV_ECOSYSTEM.to_string(), ecosystem.to_string()),
        (PROP_OSV_NAME.to_string(), full_name.to_string()),
    ]);
    if version != raw_version {
        properties.insert(PROP_VERSION_RAW.to_string(), raw_version.to_string());
    }
    if dev {
        properties.insert(PROP_SCOPE.to_string(), "dev".to_string());
    }
    Some(Component {
        kind: ComponentKind::OsPackage,
        name: full_name.to_string(),
        version: Some(version.to_string()),
        purl: purl::build(ty, ns, name, Some(version), &[]),
        arch: None,
        digest: None,
        properties,
        children: Vec::new(),
    })
}

fn json_err(what: &'static str, source: serde_json::Error) -> Error {
    Error::Json { what, source }
}

/// Packages of a `composer.lock` (`packages`, and `packages-dev` marked
/// `infrazeug:scope=dev`) as `pkg:composer/<vendor>/<name>` with OSV
/// ecosystem `Packagist`.
pub fn parse_composer_lock(text: &str) -> Result<Vec<Component>> {
    let v: Value = serde_json::from_str(text).map_err(|e| json_err("composer.lock", e))?;
    let mut out = Vec::new();
    for (key, dev) in [("packages", false), ("packages-dev", true)] {
        for p in v.get(key).and_then(Value::as_array).into_iter().flatten() {
            let (Some(n), Some(ver)) = (
                p.get("name").and_then(Value::as_str),
                p.get("version").and_then(Value::as_str),
            ) else {
                continue;
            };
            out.extend(lock_component("composer", "Packagist", n, ver, dev));
        }
    }
    Ok(out)
}

/// Packages of a `package-lock.json`: lockfileVersion 2 and 3 `packages`
/// (path keyed), else the v1 `dependencies` tree. `pkg:npm`, OSV ecosystem
/// `npm`. Linked workspace entries and the root project are skipped.
pub fn parse_package_lock(text: &str) -> Result<Vec<Component>> {
    let v: Value = serde_json::from_str(text).map_err(|e| json_err("package-lock.json", e))?;
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |name: &str, p: &Value| {
        let Some(ver) = p.get("version").and_then(Value::as_str) else {
            return;
        };
        if !seen.insert((name.to_string(), ver.to_string())) {
            return;
        }
        let dev = p.get("dev").and_then(Value::as_bool).unwrap_or(false);
        out.extend(lock_component("npm", "npm", name, ver, dev));
    };
    if let Some(Value::Object(pkgs)) = v.get("packages") {
        for (path, p) in pkgs {
            if path.is_empty() || p.get("link").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let name = match p.get("name").and_then(Value::as_str) {
                Some(n) => n,
                None => match path.rsplit_once("node_modules/") {
                    Some((_, n)) => n,
                    None => continue,
                },
            };
            add(name, p);
        }
    } else if let Some(Value::Object(deps)) = v.get("dependencies") {
        fn walk(deps: &serde_json::Map<String, Value>, add: &mut dyn FnMut(&str, &Value)) {
            for (name, p) in deps {
                add(name, p);
                if let Some(Value::Object(inner)) = p.get("dependencies") {
                    walk(inner, add);
                }
            }
        }
        walk(deps, &mut add);
    }
    Ok(out)
}

/// Scan results on the controller, one JSON file per image digest.
#[derive(Clone, Debug)]
pub struct ImageCache {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    v: u32,
    scan: ImageScan,
}

/// Bump when the parsers change what a scan of the same image yields.
const CACHE_VERSION: u32 = 1;

impl ImageCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$XDG_CACHE_HOME/infrazeug/image-sbom`, else under `~/.cache`.
    pub fn home() -> Result<Self> {
        let base = cache_home_from(
            std::env::var_os("XDG_CACHE_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        Ok(Self::new(base.join("infrazeug/image-sbom")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, digest: &str) -> Option<PathBuf> {
        let (algo, hex) = digest.split_once(':')?;
        let ok = matches!(algo, "sha256" | "sha512")
            && !hex.is_empty()
            && hex.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| self.dir.join(format!("{digest}.json")))
    }

    /// The cached scan, or `None` when absent, unreadable or from another
    /// cache version.
    pub fn get(&self, digest: &str) -> Option<ImageScan> {
        let text = std::fs::read_to_string(self.path(digest)?).ok()?;
        let e: Entry = serde_json::from_str(&text).ok()?;
        (e.v == CACHE_VERSION).then_some(e.scan)
    }

    /// Store a scan; refuses scans that depend on the node's tools.
    pub fn put(&self, digest: &str, scan: &ImageScan) -> Result<()> {
        let Some(path) = self.path(digest).filter(|_| scan.cacheable()) else {
            return Ok(());
        };
        std::fs::create_dir_all(&self.dir).map_err(|source| Error::Io {
            path: self.dir.display().to_string(),
            source,
        })?;
        let body = serde_json::to_string(&Entry {
            v: CACHE_VERSION,
            scan: scan.clone(),
        })
        .map_err(|e| json_err("image cache", e))?;
        write_atomic(&path, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PROP_DISTRO, PROP_IMAGE_UNCHECKED};

    const N: &str = "n0nce";

    /// What the script prints for a php:8.x-like image: Debian base, PHP in
    /// the env, a composer.lock.
    fn php_output() -> String {
        let crictl = r#"{"status":{"id":"sha256:x"},"info":{"imageSpec":{"config":{"Env":["PATH=/usr/bin","PHP_VERSION=8.2.18","PHP_INI_DIR=/usr/local/etc/php"]}}}}"#;
        format!(
            "@@infrazeug:{N}:os-release@@\nID=debian\nVERSION_ID=\"12\"\n\n\
             @@infrazeug:{N}:dpkg-status@@\n{}\n\
             @@infrazeug:{N}:crictl@@\n{crictl}\n\
             @@infrazeug:{N}:lock:/var/www/html/composer.lock@@\n{}\n\
             @@infrazeug:{N}:lock:/app/package-lock.json@@\n{}\n\
             @@infrazeug:{N}:done@@\n",
            include_str!("../tests/fixtures/dpkg-status.txt"),
            include_str!("../tests/fixtures/composer.lock"),
            include_str!("../tests/fixtures/package-lock-v3.json"),
        )
    }

    fn image() -> Component {
        Component {
            kind: ComponentKind::ContainerImage,
            name: "docker.io/library/php".into(),
            version: Some("8.2".into()),
            purl: "pkg:oci/php".into(),
            arch: None,
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            properties: BTreeMap::new(),
            children: Vec::new(),
        }
    }

    #[test]
    fn php_like_image() {
        let scan = parse_scan(&php_output(), N).unwrap();
        assert!(scan.notes.is_empty(), "{:?}", scan.notes);
        let by = |n: &str| scan.components.iter().find(|c| c.name == n).unwrap();

        let ssl = by("libssl3");
        assert_eq!(ssl.kind, ComponentKind::OsPackage);
        assert_eq!(ssl.properties[packages::SOURCE_NAME], "openssl");
        assert!(ssl.purl.contains("distro=debian-12"));

        let php = by("php");
        assert_eq!(php.kind, ComponentKind::Application);
        assert_eq!(php.version.as_deref(), Some("8.2.18"));
        assert_eq!(php.purl, "pkg:generic/php@8.2.18");
        assert_eq!(
            php.properties[PROP_CPE],
            "cpe:2.3:a:php:php:8.2.18:*:*:*:*:*:*:*"
        );
        assert!(!php.properties.contains_key(PROP_OSV_NAME));

        let sf = by("symfony/http-foundation");
        assert_eq!(sf.purl, "pkg:composer/symfony/http-foundation@6.4.1");
        assert_eq!(sf.version.as_deref(), Some("6.4.1"));
        assert_eq!(sf.properties[PROP_VERSION_RAW], "v6.4.1");
        assert_eq!(sf.properties[PROP_OSV_ECOSYSTEM], "Packagist");
        assert_eq!(sf.properties[PROP_OSV_NAME], "symfony/http-foundation");
        assert_eq!(sf.properties[PROP_LOCKFILE], "/var/www/html/composer.lock");
        assert_eq!(by("phpunit/phpunit").properties[PROP_SCOPE], "dev");
        assert!(!scan.components.iter().any(|c| c.name == "acme/dev-thing"));

        let mut img = image();
        scan.apply(&mut img);
        assert_eq!(img.properties[PROP_DISTRO], "debian-12");
        assert_eq!(img.children.len(), scan.components.len());
        assert!(img.descendants().iter().all(|(_, p)| p.name == img.name));
    }

    #[test]
    fn missing_done_marker_is_an_error() {
        let out = format!("@@infrazeug:{N}:os-release@@\nID=debian\n");
        assert!(parse_scan(&out, N).is_err());
        // Another nonce's markers are ordinary text.
        assert!(parse_scan(&php_output(), "other").is_err());
    }

    #[test]
    fn unchecked_notes_keep_a_scan_out_of_the_cache() {
        let out = format!(
            "@@infrazeug:{N}:os-release@@\nID=fedora\nVERSION_ID=40\n\
             @@infrazeug:{N}:rpm-unchecked@@\n@@infrazeug:{N}:crictl-missing@@\n\
             @@infrazeug:{N}:done@@\n"
        );
        let scan = parse_scan(&out, N).unwrap();
        assert_eq!(scan.notes.len(), 2);
        assert!(!scan.cacheable());
        let mut img = image();
        scan.apply(&mut img);
        assert!(img.properties[PROP_IMAGE_UNCHECKED].contains("rpm"));
    }

    #[test]
    fn rpm_and_apk_sections() {
        let out = format!(
            "@@infrazeug:{N}:os-release@@\nID=fedora\nVERSION_ID=40\n\
             @@infrazeug:{N}:rpm@@\n{}\
             @@infrazeug:{N}:crictl@@\n{{}}\n\
             @@infrazeug:{N}:done@@\n",
            include_str!("../tests/fixtures/rpm-qa.txt"),
        );
        let scan = parse_scan(&out, N).unwrap();
        assert!(scan.components.iter().any(|c| c.name == "glibc"));
        let apk = format!(
            "@@infrazeug:{N}:os-release@@\nID=alpine\nVERSION_ID=3.19\n\
             @@infrazeug:{N}:apk@@\n{}\n@@infrazeug:{N}:crictl@@\n{{}}\n@@infrazeug:{N}:done@@\n",
            include_str!("../tests/fixtures/apk-installed.txt"),
        );
        let scan = parse_scan(&apk, N).unwrap();
        assert!(scan.components.iter().any(|c| c.name == "busybox"));
    }

    #[test]
    fn package_lock_v3_and_v1() {
        let v3 =
            parse_package_lock(include_str!("../tests/fixtures/package-lock-v3.json")).unwrap();
        let names: Vec<_> = v3.iter().map(|c| c.name.as_str()).collect();
        // Root, links skipped; nested path gives the inner name; `name` wins.
        assert_eq!(names, ["@babel/core", "real-name", "express", "qs"]);
        let babel = &v3[0];
        assert_eq!(babel.purl, "pkg:npm/%40babel/core@7.23.0");
        assert_eq!(babel.properties[PROP_OSV_ECOSYSTEM], "npm");
        assert_eq!(babel.properties[PROP_OSV_NAME], "@babel/core");
        assert_eq!(babel.properties[PROP_SCOPE], "dev");

        let v1 =
            parse_package_lock(include_str!("../tests/fixtures/package-lock-v1.json")).unwrap();
        let names: Vec<_> = v1.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["@types/node", "express", "qs"]);
        assert_eq!(v1[1].purl, "pkg:npm/express@4.17.1");
    }

    #[test]
    fn broken_lockfile_becomes_a_note() {
        let out = format!(
            "@@infrazeug:{N}:lock:/app/composer.lock@@\n{{not json\n@@infrazeug:{N}:done@@\n"
        );
        let scan = parse_scan(&out, N).unwrap();
        assert!(scan.components.is_empty());
        assert!(scan.notes[0].starts_with("/app/composer.lock"));
    }

    #[test]
    fn runtime_versions() {
        let env: Vec<(String, String)> = [
            ("NODE_VERSION", "20.11.1"),
            ("GOLANG_VERSION", "go1.22.3"),
            ("JAVA_VERSION", "jdk-17.0.2+8"),
            ("PYTHON_VERSION", ""),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        let r = runtimes(&env);
        let names: Vec<_> = r.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["node", "go", "java"]);
        assert_eq!(
            r[0].properties[PROP_CPE],
            "cpe:2.3:a:nodejs:node.js:20.11.1:*:*:*:*:*:*:*"
        );
        assert_eq!(r[1].version.as_deref(), Some("1.22.3"));
        assert_eq!(r[1].properties[PROP_VERSION_RAW], "go1.22.3");
        assert_eq!(r[2].version.as_deref(), Some("17.0.2"));
    }

    #[test]
    fn refs_for_containerd() {
        let c = image();
        assert_eq!(
            candidate_refs(&c),
            [
                "docker.io/library/php:8.2".to_string(),
                format!("docker.io/library/php@sha256:{}", "a".repeat(64))
            ]
        );
        assert!(!valid_ref("--rw"));
        assert!(!valid_ref("a b"));
        assert!(!valid_ref("a;b"));
    }

    #[test]
    fn cache_round_trip_by_digest() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImageCache::new(dir.path().join("image-sbom"));
        let d = format!("sha256:{}", "b".repeat(64));
        assert_eq!(cache.get(&d), None);
        let scan = parse_scan(&php_output(), N).unwrap();
        cache.put(&d, &scan).unwrap();
        assert!(cache.dir().join(format!("{d}.json")).exists());
        assert_eq!(cache.get(&d), Some(scan.clone()));
        // Node-dependent scans and malformed digests are not stored.
        let noted = ImageScan {
            notes: vec!["x".into()],
            ..scan.clone()
        };
        let d2 = format!("sha256:{}", "c".repeat(64));
        cache.put(&d2, &noted).unwrap();
        assert_eq!(cache.get(&d2), None);
        cache.put("../evil", &scan).unwrap();
        assert_eq!(cache.get("../evil"), None);
        assert_eq!(std::fs::read_dir(cache.dir()).unwrap().count(), 1);
    }

    #[test]
    fn scanned_children_reach_spdx_and_diff_with_their_image() {
        use crate::{diff, spdx, Sbom};
        let mut img = image();
        parse_scan(&php_output(), N).unwrap().apply(&mut img);
        let mk = |img: &Component| Sbom {
            machine: "m".into(),
            generated_at: None,
            distro: None,
            components: vec![img.clone()],
        };
        let spdx = spdx::render(&mk(&img), true);
        assert!(spdx.contains("\"CONTAINS\""), "{spdx}");
        let mut newer = img.clone();
        newer
            .children
            .iter_mut()
            .find(|c| c.name == "libssl3")
            .unwrap()
            .version = Some("3.0.12-1".into());
        let d = diff::diff(&mk(&img), &mk(&newer));
        assert_eq!(d.changed.len(), 1);
        assert_eq!(
            d.changed[0].parent.as_deref(),
            Some("docker.io/library/php")
        );
    }

    #[test]
    fn children_survive_cyclonedx_round_trip() {
        use crate::{cyclonedx, Sbom};
        let mut img = image();
        parse_scan(&php_output(), N).unwrap().apply(&mut img);
        let sbom = Sbom {
            machine: "m".into(),
            generated_at: None,
            distro: None,
            components: vec![img.clone()],
        };
        let back = cyclonedx::parse(&cyclonedx::render(&sbom, true)).unwrap();
        assert_eq!(back.components[0].properties, img.properties);
        assert_eq!(back.components[0].children.len(), img.children.len());
    }
}
