//! `sbom` subcommand group: queries over the local SBOM store and the
//! vulnerability audit.
//!
//! Nothing here builds infra or opens a host transport. `sbom audit` is the
//! only command that uses the network (OSV.dev, no credentials), and not with
//! `--offline`; it also writes a `.vex.json` side file next to the audited
//! snapshot. Everything else is read-only. [`run_sbom`] needs only
//! the store location, so `cli::run` handles it before calling the playbook
//! factory, and `cli::dispatch` (the stock binary path) never touches the
//! bundle's infra for it. Usage errors (unknown machine, empty store, bad
//! timestamp) exit with code 2; [`execute`] returns them as
//! [`SbomCliError::Usage`] so tests can check them without exiting.

use clap::Subcommand;
use infrazeug_sbom::audit::{self, Finding, MachineReport, Severity, Unchecked, UNCHECKED_OFFLINE};
use infrazeug_sbom::cache::Cache;
use infrazeug_sbom::diff::{self, Diff};
use infrazeug_sbom::ignore::Ignore;
use infrazeug_sbom::query::{self, Hit};
use infrazeug_sbom::{
    cyclonedx, osv, sarif, spdx, time, vex, Component, ComponentKind, Sbom, Store,
};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

/// Exit code for usage errors.
pub const SBOM_USAGE_EXIT: i32 = 2;
/// Exit code of `sbom audit` when an active finding is at or above the threshold.
pub const SBOM_FINDINGS_EXIT: i32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum SbomCliError {
    /// Bad input or nothing to show; exit code 2.
    #[error("{0}")]
    Usage(String),
    /// `sbom audit` found active vulnerabilities; the report is already
    /// written. Exit code 1.
    #[error("{0} active finding(s)")]
    ActiveFindings(usize),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<infrazeug_sbom::Error> for SbomCliError {
    fn from(e: infrazeug_sbom::Error) -> Self {
        match e {
            // Bad configuration is the caller's to fix: exit 2, like usage errors.
            infrazeug_sbom::Error::Config(m) => Self::Usage(m),
            e => Self::Other(e.into()),
        }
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
        #[arg(long = "type", value_name = "TYPE", value_parser = ["os", "helm", "image", "app"], help = "Only this component type")]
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
    /// Check the latest snapshot of each machine against OSV.dev.
    ///
    /// Exit code 0: no active finding at or above --min-severity. 1: at least
    /// one. 2: usage, configuration or network error.
    Audit {
        #[arg(long, help = "Only this machine")]
        machine: Option<String>,
        #[arg(
            long,
            value_name = "TS",
            requires = "machine",
            help = "Audit this snapshot (stamp like 20261027T101500Z) instead of the latest"
        )]
        at: Option<String>,
        #[arg(long, help = "Use the cache only; never touch the network")]
        offline: bool,
        #[arg(long, default_value = "low", value_parser = ["low", "medium", "high", "critical"], help = "Lowest severity to report (unknown counts as medium)")]
        min_severity: String,
        #[arg(long, default_value = "table", value_parser = ["table", "json", "sarif"], help = "Output format")]
        format: String,
        #[arg(
            long,
            value_name = "PATH",
            help = "Suppressions (default: ./.infrazeug/sbom-ignore.toml if present)"
        )]
        ignore_file: Option<PathBuf>,
        #[arg(long, value_name = "PATH", help = "Write the report to this file")]
        output: Option<PathBuf>,
    },
}

/// Where `sbom audit` finds OSV, its cache and the clock.
#[derive(Clone, Debug)]
pub struct AuditEnv {
    /// OSV base URL.
    pub osv_url: String,
    /// Cache directory; `None` means `$XDG_CACHE_HOME/infrazeug/osv`.
    pub cache_dir: Option<PathBuf>,
    /// Unix seconds.
    pub now: i64,
}

impl AuditEnv {
    /// `INFRAZEUG_OSV_URL`, the XDG cache and the system clock.
    pub fn from_env() -> Self {
        Self {
            osv_url: osv::base_url(),
            cache_dir: None,
            now: time::unix_secs(std::time::SystemTime::now()),
        }
    }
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
        Err(SbomCliError::ActiveFindings(n)) => {
            let _ = out.flush();
            eprintln!("{n} active finding(s)");
            std::process::exit(SBOM_FINDINGS_EXIT);
        }
        Err(SbomCliError::Other(e)) => Err(e),
    }
}

/// Run an `sbom` command, writing to `out`.
pub fn execute(store: &Store, cmd: &SbomCommands, out: &mut dyn Write) -> Res<()> {
    execute_with(store, cmd, &AuditEnv::from_env(), out)
}

/// Like [`execute`], with the audit environment given explicitly.
pub fn execute_with(
    store: &Store,
    cmd: &SbomCommands,
    env: &AuditEnv,
    out: &mut dyn Write,
) -> Res<()> {
    match cmd {
        SbomCommands::Audit {
            machine,
            at,
            offline,
            min_severity,
            format,
            ignore_file,
            output,
        } => audit_cmd(
            store,
            &AuditArgs {
                machine: machine.as_deref(),
                at: at.as_deref(),
                offline: *offline,
                min: Severity::parse_threshold(min_severity)
                    .unwrap_or_else(|| unreachable!("clap restricts --min-severity")),
                format,
                ignore_file: ignore_file.as_deref(),
                output: output.as_deref(),
            },
            env,
            out,
        ),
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
        "app" => Ok(ComponentKind::Application),
        _ => usage(format!("unknown type `{s}` (use os, helm, image or app)")),
    }
}

fn kind_name(k: ComponentKind) -> &'static str {
    match k {
        ComponentKind::OsPackage => "os",
        ComponentKind::HelmChart => "helm",
        ComponentKind::ContainerImage => "image",
        ComponentKind::Application => "app",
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
    let mut v = json!({
        "type": kind_name(c.kind),
        "name": c.name,
        "version": c.version,
        "purl": c.purl,
        "arch": c.arch,
        "digest": c.digest,
        "properties": c.properties,
    });
    if !c.children.is_empty() {
        v["children"] = Value::Array(c.children.iter().map(component_json).collect());
    }
    v
}

fn item_json(i: &diff::Item) -> Value {
    let mut v = component_json(&i.component);
    if let Some(p) = &i.parent {
        v["via"] = json!(p);
    }
    v
}

/// Rows of `show` for `cs`, children indented under their parent.
fn show_rows(cs: &[Component], depth: usize, rows: &mut Vec<Vec<String>>) {
    for c in cs {
        rows.push(vec![
            kind_name(c.kind).to_string(),
            format!("{}{}", "  ".repeat(depth), c.name),
            version(c),
            c.purl.clone(),
        ]);
        show_rows(&c.children, depth + 1, rows);
    }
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
            let mut rows: Vec<Vec<String>> = Vec::new();
            show_rows(&sbom.components, 0, &mut rows);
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
                if let Some(p) = &h.parent {
                    c["via"] = json!(p.name);
                }
                c
            })
            .collect();
        out.write_all(pretty(&Value::Array(v)).as_bytes())?;
    } else {
        // The VIA column (containing image or application) only appears when
        // a hit is nested, so output without nesting is unchanged.
        let via = hits.iter().any(|h| h.parent.is_some());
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
                if via {
                    r.push(h.parent.as_ref().map_or("-".into(), |p| p.name.clone()));
                }
                r
            })
            .collect();
        let mut header: Vec<&str> = if all {
            vec!["MACHINE", "SNAPSHOT", "NAME", "VERSION", "PURL"]
        } else {
            vec!["MACHINE", "NAME", "VERSION", "PURL"]
        };
        if via {
            header.push("VIA");
        }
        out.write_all(table(&header, &rows).as_bytes())?;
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
            "added": d.added.iter().map(item_json).collect::<Vec<_>>(),
            "removed": d.removed.iter().map(item_json).collect::<Vec<_>>(),
            "changed": d.changed.iter().map(|c| {
                let mut v = json!({
                    "type": kind_name(c.after.kind),
                    "name": c.after.name,
                    "before": component_json(&c.before),
                    "after": component_json(&c.after),
                });
                if let Some(p) = &c.parent {
                    v["via"] = json!(p);
                }
                v
            }).collect::<Vec<_>>(),
        });
        out.write_all(pretty(&v).as_bytes())?;
    } else {
        writeln!(
            out,
            "{} {} -> {}",
            snaps[0].machine, snap_a.timestamp, snap_b.timestamp
        )?;
        let mut rows: Vec<Vec<String>> = Vec::new();
        let row = |sign: &str, c: &Component, parent: &Option<String>, ver: String| {
            let name = match parent {
                Some(p) => format!("{} (in {p})", c.name),
                None => c.name.clone(),
            };
            vec![sign.to_string(), kind_name(c.kind).to_string(), name, ver]
        };
        for i in &d.added {
            rows.push(row("+", &i.component, &i.parent, version(i)));
        }
        for i in &d.removed {
            rows.push(row("-", &i.component, &i.parent, version(i)));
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
            rows.push(row("~", &ch.after, &ch.parent, ver));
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

struct AuditArgs<'a> {
    machine: Option<&'a str>,
    at: Option<&'a str>,
    offline: bool,
    min: Severity,
    format: &'a str,
    ignore_file: Option<&'a std::path::Path>,
    output: Option<&'a std::path::Path>,
}

const DEFAULT_IGNORE_FILE: &str = "./.infrazeug/sbom-ignore.toml";

/// Exit 1 means "active findings", so every other failure (bad ignore file,
/// corrupt snapshot, unwritable output) must exit 2.
fn audit_cmd(store: &Store, a: &AuditArgs, env: &AuditEnv, out: &mut dyn Write) -> Res<()> {
    audit_inner(store, a, env, out).map_err(|e| match e {
        SbomCliError::Other(e) => SbomCliError::Usage(format!("{e:#}")),
        e => e,
    })
}

fn audit_inner(store: &Store, a: &AuditArgs, env: &AuditEnv, out: &mut dyn Write) -> Res<()> {
    // Pick the snapshots first: usage errors should not wait for the network.
    let mut picked = Vec::new();
    match a.machine {
        Some(m) => {
            let snaps = snapshots_of(store, m)?;
            picked.push(match a.at {
                Some(ts) => pick(&snaps, m, ts)?,
                None => snaps[0].clone(),
            });
        }
        None => {
            let machines = store.machines()?;
            if machines.is_empty() {
                return usage(format!("no SBOM snapshots in {}", store.root().display()));
            }
            for m in machines {
                picked.push(snapshots_of(store, &m)?.remove(0));
            }
        }
    }
    let today = time::rfc3339(env.now)[..10].to_string();
    let ignore = match a.ignore_file {
        Some(p) => Ignore::load(p, false, &today)?,
        None => Ignore::load(std::path::Path::new(DEFAULT_IGNORE_FILE), true, &today)?,
    };
    for w in ignore.warnings() {
        eprintln!("warning: {w}");
    }
    let mut sboms = Vec::new();
    let mut queries = Vec::new();
    for snap in &picked {
        let sbom = load_sbom(store, snap)?;
        queries.extend(audit::queries(&sbom));
        sboms.push(sbom);
    }
    let cache = match &env.cache_dir {
        Some(d) => Cache::new(d),
        None => Cache::home()?,
    };
    let url = (!a.offline).then_some(env.osv_url.as_str());
    let (answers, warnings) =
        osv::resolve_blocking(&queries, url, &cache, env.now).map_err(|e| match e {
            infrazeug_sbom::Error::Http(m) => SbomCliError::Usage(format!(
                "network error: {m} (nothing audited; use --offline to audit from the cache)"
            )),
            e => e.into(),
        })?;
    for w in warnings {
        eprintln!("warning: {w}");
    }
    let stamp = time::rfc3339(env.now);
    let mut reports = Vec::new();
    for (snap, sbom) in picked.iter().zip(&sboms) {
        let report = audit::audit(
            sbom,
            &snap.timestamp,
            &snap.path.display().to_string(),
            &answers,
            &ignore,
        );
        store.save_vex(snap, &vex::render(&report, &stamp))?;
        reports.push(report);
    }
    let text = match a.format {
        "json" => pretty(&audit::to_json(&reports, a.min)),
        "sarif" => pretty(&sarif::render(&reports, a.min)),
        _ => audit_table(&reports, a.min),
    };
    match a.output {
        Some(p) => std::fs::write(p, text)?,
        None => out.write_all(text.as_bytes())?,
    }
    match audit::active_count(&reports, a.min) {
        0 => Ok(()),
        n => Err(SbomCliError::ActiveFindings(n)),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max - 3).collect();
        format!("{head}...")
    }
}

fn finding_row(f: &Finding, reason: bool, via: bool) -> Vec<String> {
    let mut r = vec![
        f.machine.clone(),
        f.name.clone(),
        version_of(f.version.as_deref()),
        f.id.clone(),
        audit::first_cve(f).unwrap_or("-").to_string(),
        match f.score {
            Some(s) => format!("{} ({s:.1})", f.severity.label()),
            None => f.severity.label().to_string(),
        },
        f.fixed.clone().unwrap_or_else(|| "-".into()),
    ];
    if via {
        r.push(f.via.clone().unwrap_or_else(|| "-".into()));
    }
    if reason {
        r.push(f.suppressed.clone().unwrap_or_default());
    }
    r.push(truncate(&f.summary, 60));
    r
}

fn version_of(v: Option<&str>) -> String {
    v.unwrap_or("-").to_string()
}

fn audit_table(reports: &[MachineReport], min: Severity) -> String {
    let mut s = String::new();
    let active: Vec<&Finding> = reports.iter().flat_map(|r| r.active(min)).collect();
    let suppressed: Vec<&Finding> = reports.iter().flat_map(|r| r.suppressed(min)).collect();
    let unchecked: Vec<(&str, &Unchecked)> = reports
        .iter()
        .flat_map(|r| r.unchecked.iter().map(move |u| (r.machine.as_str(), u)))
        .collect();
    let head = [
        "MACHINE", "PACKAGE", "VERSION", "VULN", "CVE", "SEVERITY", "FIXED",
    ];
    let via = active.iter().chain(&suppressed).any(|f| f.via.is_some());
    let mut head = head.to_vec();
    if via {
        head.push("VIA");
    }
    if active.is_empty() {
        s.push_str(&format!(
            "no active vulnerabilities at or above {}\n",
            min.label()
        ));
    } else {
        let rows: Vec<Vec<String>> = active.iter().map(|f| finding_row(f, false, via)).collect();
        let mut h = head.clone();
        h.push("SUMMARY");
        s.push_str(&table(&h, &rows));
    }
    if !suppressed.is_empty() {
        s.push_str("\nsuppressed:\n");
        let rows: Vec<Vec<String>> = suppressed
            .iter()
            .map(|f| finding_row(f, true, via))
            .collect();
        let mut h = head.clone();
        h.extend(["REASON", "SUMMARY"]);
        s.push_str(&table(&h, &rows));
    }
    let offline: Vec<Vec<String>> = unchecked
        .iter()
        .filter(|(_, u)| u.reason == UNCHECKED_OFFLINE)
        .map(|(m, u)| {
            vec![
                m.to_string(),
                u.name.clone(),
                version_of(u.version.as_deref()),
                u.reason.clone(),
            ]
        })
        .collect();
    if !offline.is_empty() {
        s.push('\n');
        s.push_str(&table(
            &["MACHINE", "PACKAGE", "VERSION", "STATUS"],
            &offline,
        ));
    }
    let mut groups: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for (_, u) in &unchecked {
        if u.reason != UNCHECKED_OFFLINE {
            *groups.entry(u.reason.as_str()).or_default() += 1;
        }
    }
    if !groups.is_empty() {
        let parts: Vec<String> = groups.iter().map(|(r, n)| format!("{n} x {r}")).collect();
        s.push_str(&format!("\nunchecked: {}\n", parts.join("; ")));
    }
    s.push_str(&format!(
        "\n{} active, {} suppressed, {} unchecked ({} machine(s), min severity {})\n",
        active.len(),
        suppressed.len(),
        unchecked.len(),
        reports.len(),
        min.label()
    ));
    s
}
