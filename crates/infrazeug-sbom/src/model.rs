//! SBOM data model, independent of `infrazeug-core::Machine`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Package manager family of a host OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageManager {
    Dpkg,
    Apk,
    Rpm,
    Pacman,
}

impl PackageManager {
    /// purl type for this package manager.
    pub fn purl_type(self) -> &'static str {
        match self {
            Self::Dpkg => "deb",
            Self::Apk => "apk",
            Self::Rpm => "rpm",
            Self::Pacman => "alpm",
        }
    }
}

/// Host OS identity from `/etc/os-release`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distro {
    /// `ID`, lowercase (`debian`, `alpine`, `fedora`).
    pub id: String,
    /// `VERSION_ID`; absent on rolling releases and Debian testing/sid.
    pub version_id: Option<String>,
    pub pretty_name: Option<String>,
    /// `ID_LIKE` entries.
    pub id_like: Vec<String>,
}

impl Distro {
    /// Package manager inferred from `ID`, then `ID_LIKE`.
    pub fn package_manager(&self) -> Option<PackageManager> {
        std::iter::once(self.id.as_str())
            .chain(self.id_like.iter().map(String::as_str))
            .find_map(|id| match id {
                "debian" | "ubuntu" | "raspbian" | "linuxmint" | "kali" | "pop" => {
                    Some(PackageManager::Dpkg)
                }
                "alpine" => Some(PackageManager::Apk),
                "fedora"
                | "rhel"
                | "centos"
                | "rocky"
                | "almalinux"
                | "ol"
                | "amzn"
                | "sles"
                | "suse"
                | "opensuse"
                | "opensuse-leap"
                | "opensuse-tumbleweed" => Some(PackageManager::Rpm),
                "arch" | "archarm" | "manjaro" | "endeavouros" | "cachyos" => {
                    Some(PackageManager::Pacman)
                }
                _ => None,
            })
    }

    /// purl `distro` qualifier: `debian-12`, or just `debian` without a version.
    pub fn qualifier(&self) -> String {
        match &self.version_id {
            Some(v) => format!("{}-{}", self.id, v),
            None => self.id.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ComponentKind {
    OsPackage,
    HelmChart,
    ContainerImage,
    /// A binary or application found by a probe or declared as an extra
    /// (k3s, helm, a runtime). CycloneDX type `application` plus a marker
    /// property, since helm charts use the same type.
    Application,
}

/// One entry of the bill of materials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Component {
    pub kind: ComponentKind,
    pub name: String,
    /// Package version (with epoch), chart version, or image tag.
    pub version: Option<String>,
    pub purl: String,
    pub arch: Option<String>,
    /// Content digest such as `sha256:<hex>` (images).
    pub digest: Option<String>,
    /// Extra facts (helm release and namespace, image namespaces, ...).
    pub properties: BTreeMap<String, String>,
    /// Components contained in this one (software bundled in a binary, packages
    /// found inside an image). Rendered as nested CycloneDX `components`.
    pub children: Vec<Component>,
}

/// Property: OSV ecosystem (`Go`, `npm`, ...) used to audit the component.
pub const PROP_OSV_ECOSYSTEM: &str = "infrazeug:osv:ecosystem";
/// Property: package name in that OSV ecosystem.
pub const PROP_OSV_NAME: &str = "infrazeug:osv:name";
/// Property: CPE 2.3 string, for tools that match on CPE.
pub const PROP_CPE: &str = "infrazeug:cpe";
/// Property on a nested component: name of the component that ships it.
pub const PROP_BUNDLED_IN: &str = "infrazeug:bundled-in";
/// Property: the version string as the tool printed it, when `version` was
/// normalised (leading `v` and `+build` metadata removed for OSV).
pub const PROP_VERSION_RAW: &str = "infrazeug:version-raw";

/// Property on an image component: distro of its root filesystem
/// (`debian-12`, same shape as the purl `distro` qualifier). Audit uses it to
/// pick the OSV ecosystem for the image's OS packages.
pub const PROP_DISTRO: &str = "infrazeug:distro";
/// Property on an image component: `<namespace>/<release>` of the helm
/// release whose pods use the image (comma separated when several).
pub const PROP_HELM_RELEASE: &str = "infrazeug:helm-release";
/// Property on an image component: what the content scan could not check
/// (`;` separated), for example the scan limit or a missing `rpm`.
pub const PROP_IMAGE_UNCHECKED: &str = "infrazeug:image-unchecked";
/// Property on a package found in a lockfile: path of that file in the image.
pub const PROP_LOCKFILE: &str = "infrazeug:lockfile";
/// Property on a lockfile package: `dev` for development dependencies.
pub const PROP_SCOPE: &str = "infrazeug:scope";

impl Component {
    /// Components below this one, depth first, each with its direct parent.
    pub fn descendants(&self) -> Vec<(&Component, &Component)> {
        let mut out = Vec::new();
        fn walk<'a>(p: &'a Component, out: &mut Vec<(&'a Component, &'a Component)>) {
            for c in &p.children {
                out.push((c, p));
                walk(c, out);
            }
        }
        walk(self, &mut out);
        out
    }
}

/// SBOM for one machine at one point in time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sbom {
    /// Machine name (the store key).
    pub machine: String,
    /// RFC 3339 UTC; dropped from output in deterministic mode.
    pub generated_at: Option<String>,
    pub distro: Option<Distro>,
    pub components: Vec<Component>,
}
