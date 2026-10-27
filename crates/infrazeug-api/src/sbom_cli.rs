//! `sbom` subcommand group: read-only queries over the local SBOM store.
//!
//! Nothing here builds infra or opens a transport. [`run_sbom`] needs only
//! the store location, so `cli::run` handles it before calling the playbook
//! factory, and `cli::dispatch` (the stock binary path) never touches the
//! bundle's infra for it. Usage errors (unknown machine, empty store, bad
//! timestamp) exit with code 2; [`execute`] returns them as
//! [`SbomCliError::Usage`] so tests can check them without exiting.

use clap::Subcommand;
use infrazeug_sbom::diff::{self, Diff};
use infrazeug_sbom::query::{self, Hit};
use infrazeug_sbom::{cyclonedx, spdx, time, Component, ComponentKind, Sbom, Store};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

/// Exit code for usage errors.
pub const SBOM_USAGE_EXIT: i32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum SbomCliError {
    /// Bad input or nothing to show; exit code 2.
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<infrazeug_sbom::Error> for SbomCliError {
    fn from(e: infrazeug_sbom::Error) -> Self {
        Self::Other(e.into())
    }
}

impl From<std::io::Error> for SbomCliError {
    fn from(e: std::io::Error) -> Self {
        Self::Other(e.into())
    }
}

type Res<T> = Result<T, SbomCliError>;

fn usage<T>(msg: impl Into<String>) -> Res<T> {
    Err(SbomCliError::Usage(msg.into()))
}

/// Subcommands of `sbom`.
#[derive(Subcommand, Clone, Debug)]
pub enum SbomCommands {
    /// List machines and their snapshots, newest first.
    List {
        #[arg(long, help = "Only this machine")]
        machine: Option<String>,
        #[arg(long, default_value = "table", value_parser = ["table", "json"], help = "Output format")]
        format: String,
    },
    /// Print one snapshot.
    Show {
        machine: String,
        #[arg(
            long,
            value_name = "TS",
            help = "Snapshot stamp like 20261027T101500Z (default: latest)"
        )]
        at: Option<String>,
        #[arg(long, default_value = "table", value_parser = ["table", "json", "cyclonedx", "spdx"], help = "Output format")]
        format: String,
    },
    /// Find components by name or purl (glob: * and ?, case-insensitive).
    Query {
        pattern: String,
        #[arg(long, help = "Only this machine")]
        machine: Option<String>,
        #[arg(long = "type", value_name = "TYPE", value_parser = ["os", "helm", "image"], help = "Only this component type")]
        kind: Option<String>,
        #[arg(
            long,
            help = "Search every snapshot, not just the latest of each machine"
        )]
        at_all: bool,
        #[arg(long, default_value = "table", value_parser = ["table", "json"], help = "Output format")]
        format: String,
    },
    /// Show added, removed and changed components between two snapshots.
    Diff {
        machine: String,
        #[arg(help = "Older snapshot stamp (default: the one before B)")]
        a: Option<String>,
        #[arg(help = "Newer snapshot stamp (default: latest)")]
        b: Option<String>,
        #[arg(long, default_value = "table", value_parser = ["table", "json"], help = "Output format")]
        format: String,
    },
}

/// Where the store lives: `--store <dir>` (a store root holding one directory
/// per machine), else `root` from the config, else the home store for `name`.
pub fn resolve_store(
    flag: Option<&PathBuf>,
    root: Option<&PathBuf>,
    name: &str,
) -> infrazeug_sbom::Result<Store> {
    match flag.or(root) {
        Some(dir) => Ok(Store::new(dir)),
        None => Store::home(name),
    }
}

/// Run an `sbom` command against stdout. Usage errors print to stderr and
/// exit with code 2; other errors are returned.
pub fn run_sbom(store: &Store, cmd: &SbomCommands) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    match execute(store, cmd, &mut out) {
        Ok(()) => Ok(()),
        Err(SbomCliError::Usage(msg)) => {
            let _ = out.flush();
            eprintln!("error: {msg}");
            std::process::exit(SBOM_USAGE_EXIT);
        }
        Err(SbomCliError::Other(e)) => Err(e),
    }
}

/// Run an `sbom` command, writing to `out`.
pub fn execute(store: &Store, cmd: &SbomCommands, out: &mut dyn Write) -> Res<()> {
    match cmd {
        SbomCommands::List { machine, format } => list(store, machine.as_deref(), format, out),
        SbomCommands::Show {
            machine,
            at,
            format,
        } => show(store, machine, at.as_deref(), format, out),
        SbomCommands::Query {
            pattern,
            machine,
            kind,
            at_all,
            format,
        } => {
            let kind = kind.as_deref().map(parse_kind).transpose()?;
            query_cmd(
                store,
                pattern,
                machine.as_deref(),
                kind,
                *at_all,
                format,
                out,
            )
        }
        SbomCommands::Diff {
            machine,
            a,
            b,
            format,
        } => diff_cmd(store, machine, a.as_deref(), b.as_deref(), format, out),
    }
}

fn parse_kind(s: &str) -> Res<ComponentKind> {
    match s {
        "os" => Ok(ComponentKind::OsPackage),
        "helm" => Ok(ComponentKind::HelmChart),
        "image" => Ok(ComponentKind::ContainerImage),
        _ => usage(format!("unknown type `{s}` (use os, helm or image)")),
    }
}

fn kind_name(k: ComponentKind) -> &'static str {
    match k {
        ComponentKind::OsPackage => "os",
        ComponentKind::HelmChart => "helm",
        ComponentKind::ContainerImage => "image",
    }
}

fn pretty(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).expect("json serializes");
    s.push('\n');
    s
}

/// Left-aligned columns separated by two spaces; the last column is not padded.
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for r in rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut s = String::new();
    let mut line = |cells: Vec<&str>| {
        let last = cells.len() - 1;
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i == last {
                    c.to_string()
                } else {
                    format!("{c:<w$}", w = widths[i])
                }
            })
            .collect();
        s.push_str(parts.join("  ").trim_end());
        s.push('\n');
    };
    line(header.to_vec());
    for r in rows {
        line(r.iter().map(String::as_str).collect());
    }
    s
}

fn version(c: &Component) -> String {
    c.version.clone().unwrap_or_else(|| "-".into())
}

fn component_json(c: &Component) -> Value {
    json!({
        "type": kind_name(c.kind),
        "name": c.name,
        "version": c.version,
        "purl": c.purl,
        "arch": c.arch,
        "digest": c.digest,
        "properties": c.properties,
    })
}

fn load_sbom(store: &Store, snap: &infrazeug_sbom::Snapshot) -> Res<Sbom> {
    Ok(cyclonedx::parse(&store.load(snap)?)?)
}

/// Accept the file stamp (`20261027T101500Z`) or RFC3339 UTC
/// (`2026-10-27T10:15:00Z`) and return the file stamp.
fn check_stamp(ts: &str) -> Res<String> {
    match time::to_file_stamp(ts) {
        Some(s) => Ok(s),
        None => usage(format!(
            "invalid timestamp `{ts}` (expected 20261027T101500Z or 2026-10-27T10:15:00Z; see `sbom list`)"
        )),
    }
}

fn snapshots_of(store: &Store, machine: &str) -> Res<Vec<infrazeug_sbom::Snapshot>> {
    let snaps = store.snapshots(machine)?;
    if snaps.is_empty() {
        let known = store.machines()?;
        return usage(if known.is_empty() {
            format!(
                "unknown machine `{machine}`: no SBOM snapshots in {}",
                store.root().display()
            )
        } else {
            format!("unknown machine `{machine}` (known: {})", known.join(", "))
        });
    }
    Ok(snaps)
}

fn pick(
    snaps: &[infrazeug_sbom::Snapshot],
    machine: &str,
    ts: &str,
) -> Res<infrazeug_sbom::Snapshot> {
    let stamp = check_stamp(ts)?;
    match snaps.iter().find(|s| s.timestamp == stamp) {
        Some(s) => Ok(s.clone()),
        None => usage(format!(
            "no snapshot `{ts}` for machine `{machine}` (have: {})",
            snaps
                .iter()
                .map(|s| s.timestamp.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn list(store: &Store, machine: Option<&str>, format: &str, out: &mut dyn Write) -> Res<()> {
    let machines = match machine {
        Some(m) => {
            snapshots_of(store, m)?;
            vec![infrazeug_sbom::store::sanitize(m)]
        }
        None => {
            let ms = store.machines()?;
            if ms.is_empty() {
                return usage(format!("no SBOM snapshots in {}", store.root().display()));
            }
            ms
        }
    };
    let mut entries = Vec::new();
    for m in &machines {
        let mut snaps = Vec::new();
        for s in store.snapshots(m)? {
            let n = load_sbom(store, &s)?.components.len();
            snaps.push((s.timestamp, n));
        }
        entries.push((m.clone(), snaps));
    }
    if format == "json" {
        let v: Vec<Value> = entries
            .iter()
            .map(|(m, snaps)| {
                json!({
                    "machine": m,
                    "snapshots": snaps.iter().map(|(t, n)| json!({"timestamp": t, "components": n})).collect::<Vec<_>>(),
                })
            })
            .collect();
        out.write_all(pretty(&Value::Array(v)).as_bytes())?;
    } else {
        let rows: Vec<Vec<String>> = entries
            .iter()
            .flat_map(|(m, snaps)| {
                snaps
                    .iter()
                    .map(move |(t, n)| vec![m.clone(), t.clone(), n.to_string()])
            })
            .collect();
        out.write_all(table(&["MACHINE", "TIMESTAMP", "COMPONENTS"], &rows).as_bytes())?;
    }
    Ok(())
}

fn show(
    store: &Store,
    machine: &str,
    at: Option<&str>,
    format: &str,
    out: &mut dyn Write,
) -> Res<()> {
    let snaps = snapshots_of(store, machine)?;
    let snap = match at {
        Some(ts) => pick(&snaps, machine, ts)?,
        None => snaps[0].clone(),
    };
    let raw = store.load(&snap)?;
    let text = match format {
        "cyclonedx" => raw,
        "spdx" => spdx::render(&cyclonedx::parse(&raw)?, false),
        "json" => {
            let sbom = cyclonedx::parse(&raw)?;
            pretty(&Value::Array(
                sbom.components.iter().map(component_json).collect(),
            ))
        }
        _ => {
            let sbom = cyclonedx::parse(&raw)?;
            let rows: Vec<Vec<String>> = sbom
                .components
                .iter()
                .map(|c| {
                    vec![
                        kind_name(c.kind).to_string(),
                        c.name.clone(),
                        version(c),
                        c.purl.clone(),
                    ]
                })
                .collect();
            table(&["TYPE", "NAME", "VERSION", "PURL"], &rows)
        }
    };
    out.write_all(text.as_bytes())?;
    Ok(())
}

fn query_cmd(
    store: &Store,
    pattern: &str,
    machine: Option<&str>,
    kind: Option<ComponentKind>,
    all: bool,
    format: &str,
    out: &mut dyn Write,
) -> Res<()> {
    if let Some(m) = machine {
        snapshots_of(store, m)?;
    } else if store.machines()?.is_empty() {
        return usage(format!("no SBOM snapshots in {}", store.root().display()));
    }
    let hits: Vec<Hit> = query::search(store, pattern, machine, kind, all)?;
    if format == "json" {
        let v: Vec<Value> = hits
            .iter()
            .map(|h| {
                let mut c = component_json(&h.component);
                c["machine"] = json!(h.machine);
                c["snapshot"] = json!(h.timestamp);
                c
            })
            .collect();
        out.write_all(pretty(&Value::Array(v)).as_bytes())?;
    } else {
        let rows: Vec<Vec<String>> = hits
            .iter()
            .map(|h| {
                let mut r = vec![h.machine.clone()];
                if all {
                    r.push(h.timestamp.clone());
                }
                r.extend([
                    h.component.name.clone(),
                    version(&h.component),
                    h.component.purl.clone(),
                ]);
                r
            })
            .collect();
        let header: &[&str] = if all {
            &["MACHINE", "SNAPSHOT", "NAME", "VERSION", "PURL"]
        } else {
            &["MACHINE", "NAME", "VERSION", "PURL"]
        };
        out.write_all(table(header, &rows).as_bytes())?;
    }
    Ok(())
}

fn diff_cmd(
    store: &Store,
    machine: &str,
    a: Option<&str>,
    b: Option<&str>,
    format: &str,
    out: &mut dyn Write,
) -> Res<()> {
    let snaps = snapshots_of(store, machine)?;
    let snap_b = match b {
        Some(ts) => pick(&snaps, machine, ts)?,
        None => snaps[0].clone(),
    };
    let snap_a = match a {
        Some(ts) => pick(&snaps, machine, ts)?,
        None => match snaps.iter().find(|s| s.timestamp < snap_b.timestamp) {
            Some(s) => s.clone(),
            None => {
                return usage(format!(
                    "machine `{machine}` has no snapshot older than {}; nothing to diff",
                    snap_b.timestamp
                ))
            }
        },
    };
    let d: Diff = diff::diff(&load_sbom(store, &snap_a)?, &load_sbom(store, &snap_b)?);
    if format == "json" {
        let v = json!({
            "machine": snaps[0].machine,
            "from": snap_a.timestamp,
            "to": snap_b.timestamp,
            "added": d.added.iter().map(component_json).collect::<Vec<_>>(),
            "removed": d.removed.iter().map(component_json).collect::<Vec<_>>(),
            "changed": d.changed.iter().map(|c| json!({
                "type": kind_name(c.after.kind),
                "name": c.after.name,
                "before": component_json(&c.before),
                "after": component_json(&c.after),
            })).collect::<Vec<_>>(),
        });
        out.write_all(pretty(&v).as_bytes())?;
    } else {
        writeln!(
            out,
            "{} {} -> {}",
            snaps[0].machine, snap_a.timestamp, snap_b.timestamp
        )?;
        let mut rows: Vec<Vec<String>> = Vec::new();
        let row = |sign: &str, c: &Component, ver: String| {
            vec![
                sign.to_string(),
                kind_name(c.kind).to_string(),
                c.name.clone(),
                ver,
            ]
        };
        for c in &d.added {
            rows.push(row("+", c, version(c)));
        }
        for c in &d.removed {
            rows.push(row("-", c, version(c)));
        }
        for ch in &d.changed {
            let ver = if ch.before.version == ch.after.version {
                format!(
                    "{} (digest {} -> {})",
                    version(&ch.before),
                    ch.before.digest.as_deref().unwrap_or("-"),
                    ch.after.digest.as_deref().unwrap_or("-")
                )
            } else {
                format!("{} -> {}", version(&ch.before), version(&ch.after))
            };
            rows.push(row("~", &ch.after, ver));
        }
        if rows.is_empty() {
            writeln!(out, "no differences")?;
        } else {
            out.write_all(table(&["", "TYPE", "NAME", "VERSION"], &rows).as_bytes())?;
            writeln!(
                out,
                "{} added, {} removed, {} changed",
                d.added.len(),
                d.removed.len(),
                d.changed.len()
            )?;
        }
    }
    Ok(())
}
