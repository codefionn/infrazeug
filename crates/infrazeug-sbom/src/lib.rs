//! Software bill of materials for infrazeug machines.
//!
//! Pure data and parsing only: no transport, no plan nodes. The apply hook (in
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
//! - [`cyclonedx`]: writer (deterministic mode) and reader
//! - [`store`]: home store, retention, repo copy

pub mod cluster;
pub mod commands;
pub mod cyclonedx;
pub mod model;
pub mod osrelease;
pub mod packages;
pub mod purl;
pub mod store;
pub mod time;

pub use model::{Component, ComponentKind, Distro, PackageManager, Sbom};
pub use store::{Snapshot, Store};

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
    #[error("neither XDG_DATA_HOME nor HOME is set to an absolute path")]
    NoDataHome,
}

pub type Result<T> = std::result::Result<T, Error>;
