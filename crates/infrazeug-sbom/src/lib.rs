//! Software bill of materials for infrazeug machines.
//!
//! Data and parsing, no plan nodes. Only [`osv`] (used by `sbom audit`) opens
//! a network connection. The apply hook (in
//! `infrazeug-api`) runs the read-only argv from [`commands`] on each machine
//! after a successful apply, feeds the stdout text to the parsers here, and
//! stores the CycloneDX 1.6 JSON from [`cyclonedx::render`] in a [`Store`].
//!
//! Nothing here touches postcard wire types, so plan digests and sealed plans
//! are unaffected (SOUL locked semantics).
//!
//! Layout:
//! - [`model`]: [`Sbom`], [`Component`], [`Distro`]
//! - [`osrelease`], [`packages`], [`cluster`]: parsers for command output
//! - [`purl`]: package URL construction
//! - [`probe`]: extra components, built-in probes (k3s, rke2, helm, kubectl)
//! - [`cyclonedx`]: writer (deterministic mode) and reader
//! - [`spdx`]: SPDX 2.3 JSON writer
//! - [`glob`], [`query`], [`diff`]: read-side tools for the CLI
//! - [`store`]: home store, retention, repo copy, VEX side files
//! - [`osv`], [`cvss`], [`cache`], [`ignore`], [`audit`], [`vex`], [`sarif`]:
//!   vulnerability audit against OSV.dev

pub mod audit;
pub mod cache;
pub mod cluster;
pub mod commands;
pub mod cvss;
pub mod cyclonedx;
pub mod diff;
pub mod glob;
pub mod ignore;
pub mod image;
pub mod model;
pub mod osrelease;
pub mod osv;
pub mod packages;
pub mod probe;
pub mod purl;
pub mod query;
pub mod sarif;
pub mod spdx;
pub mod store;
pub mod time;
pub mod vex;

pub use model::{Component, ComponentKind, Distro, PackageManager, Sbom};
pub use store::{Snapshot, Store};

/// Document format of the deterministic repo copy. CycloneDX stays the
/// canonical stored format; this only picks what is written next to the playbook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SbomFormat {
    #[default]
    CycloneDx,
    Spdx,
}

impl SbomFormat {
    /// File name suffix of a repo copy.
    pub fn repo_suffix(self) -> &'static str {
        match self {
            Self::CycloneDx => ".cdx.json",
            Self::Spdx => ".spdx.json",
        }
    }

    /// Render `sbom` in this format.
    pub fn render(self, sbom: &Sbom, deterministic: bool) -> String {
        match self {
            Self::CycloneDx => cyclonedx::render(sbom, deterministic),
            Self::Spdx => spdx::render(sbom, deterministic),
        }
    }
}

/// Errors from parsing, rendering and storing SBOMs.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{what}: invalid JSON: {source}")]
    Json {
        what: &'static str,
        source: serde_json::Error,
    },
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    /// Network or protocol failure talking to OSV.
    #[error("osv: {0}")]
    Http(String),
    /// Bad ignore file or other configuration.
    #[error("{0}")]
    Config(String),
    #[error("neither XDG_DATA_HOME nor HOME is set to an absolute path")]
    NoDataHome,
}

pub type Result<T> = std::result::Result<T, Error>;
