//! SBOM data model, independent of `infrazeug-core::Machine`.

use std::collections::BTreeMap;

/// Package manager family of a host OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageManager {
    Dpkg,
    Apk,
    Rpm,
}

impl PackageManager {
    /// purl type for this package manager.
    pub fn purl_type(self) -> &'static str {
        match self {
            Self::Dpkg => "deb",
            Self::Apk => "apk",
            Self::Rpm => "rpm",
        }
    }
}

/// Host OS identity from `/etc/os-release`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComponentKind {
    OsPackage,
    HelmChart,
    ContainerImage,
}

/// One entry of the bill of materials.
#[derive(Clone, Debug, PartialEq, Eq)]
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
