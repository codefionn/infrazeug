//! Post-apply SBOM collection.
//!
//! After a successful real apply, each eligible machine is queried with
//! read-only shell commands (os-release, the package database, and `helm list`
//! / `kubectl get pods` where a helm or kubectl node ran) over the executor
//! the apply used. Nothing here adds plan nodes, so plan digests, sealed plans
//! and postcard wire types are unchanged. Every per-host failure is a warning;
//! the apply result is never affected.
//!
//! Per-machine opt-in/out lives on [`SbomConfig`] (by machine name), not on
//! `Machine`, because `Machine` is serialized.
//!
//! Known gap: helm/kubectl nodes created at runtime by dynamic groups are not
//! in `Infra::nodes`, so their cluster contents are not collected.

use infrazeug_core::exec::OpExecutor;
use infrazeug_core::id::MachineId;
use infrazeug_core::infra::Infra;
use infrazeug_core::machine::{Machine, MachineKind};
use infrazeug_core::node::{NodeBody, NodeStatus};
use infrazeug_core::RunReport;
use infrazeug_sbom::{
    cluster, commands, cyclonedx, osrelease, packages, store, time, Component, Distro, Sbom,
    SbomFormat, Store,
};
use infrazeug_shell::ShellOp;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Env switch: `INFRAZEUG_SBOM=0` (or `false`/`off`/`no`) disables collection.
pub const SBOM_ENV: &str = "INFRAZEUG_SBOM";

/// Upper bound for the whole collection of one machine.
const MACHINE_TIMEOUT: Duration = Duration::from_secs(120);

/// SBOM settings carried by `RunConfig` and the playbook bundle.
///
/// Precedence, highest first: CLI flags (`--no-sbom`, `--sbom-repo`,
/// `INFRAZEUG_SBOM`; see [`SbomConfig::resolve`]), then values set on the
/// playbook bundle, then values set on `RunConfig` (see [`SbomConfig::merge`]).
/// Scalars (`repo_dir`, `repo_format`, `keep`, `store_root`, `store_name`) take the first
/// value that is set. `exclude` and `include_local` are unioned. `enabled` is
/// switched off if either side disables it, so no layer can silently re-enable
/// what another turned off.
#[derive(Clone, Debug)]
pub struct SbomConfig {
    /// Master switch (builder side). `--no-sbom` and `INFRAZEUG_SBOM=0` also disable.
    pub enabled: bool,
    /// Local machines (by name) to collect; Local is skipped otherwise.
    pub include_local: Vec<String>,
    /// Machines (by name) never collected.
    pub exclude: Vec<String>,
    /// Deterministic `<dir>/<machine>.cdx.json` copy for committing; never git-committed.
    pub repo_dir: Option<PathBuf>,
    /// Format of the repo copy (`<machine>.cdx.json` or `<machine>.spdx.json`);
    /// `None` means CycloneDX. The home store is always CycloneDX.
    pub repo_format: Option<SbomFormat>,
    /// Snapshots kept per machine in the home store; `None` means the default.
    pub keep: Option<usize>,
    /// Home store namespace (the `RunConfig` name); `None` uses `infrazeug`.
    pub store_name: Option<String>,
    /// Overrides the home store root (tests, custom locations).
    pub store_root: Option<PathBuf>,
}

impl Default for SbomConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_local: Vec::new(),
            exclude: Vec::new(),
            repo_dir: None,
            repo_format: None,
            keep: None,
            store_name: None,
            store_root: None,
        }
    }
}

impl SbomConfig {
    pub fn repo_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.repo_dir = Some(dir.into());
        self
    }

    /// Format of the repo copy only; stored snapshots stay CycloneDX.
    pub fn sbom_format(mut self, format: SbomFormat) -> Self {
        self.repo_format = Some(format);
        self
    }

    pub fn keep(mut self, keep: usize) -> Self {
        self.keep = Some(keep.max(1));
        self
    }

    pub fn include_local(mut self, machine: impl Into<String>) -> Self {
        self.include_local.push(machine.into());
        self
    }

    pub fn exclude(mut self, machine: impl Into<String>) -> Self {
        self.exclude.push(machine.into());
        self
    }

    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    pub fn store_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.store_root = Some(root.into());
        self
    }

    /// Combine `self` (the higher-precedence layer, normally the bundle) with
    /// `lower` (normally `RunConfig`). See the type docs for the rule.
    pub fn merge(mut self, lower: &SbomConfig) -> SbomConfig {
        self.enabled &= lower.enabled;
        for n in &lower.include_local {
            if !self.include_local.contains(n) {
                self.include_local.push(n.clone());
            }
        }
        for n in &lower.exclude {
            if !self.exclude.contains(n) {
                self.exclude.push(n.clone());
            }
        }
        self.repo_dir = self.repo_dir.or_else(|| lower.repo_dir.clone());
        self.repo_format = self.repo_format.or(lower.repo_format);
        self.keep = self.keep.or(lower.keep);
        self.store_name = self.store_name.or_else(|| lower.store_name.clone());
        self.store_root = self.store_root.or_else(|| lower.store_root.clone());
        self
    }

    /// Settings for one apply, or `None` when collection is switched off.
    pub fn resolve(
        &self,
        no_sbom: bool,
        repo_override: Option<PathBuf>,
        env: Option<&str>,
    ) -> Option<SbomConfig> {
        if !self.enabled || no_sbom || env.is_some_and(env_disables) {
            return None;
        }
        let mut cfg = self.clone();
        if repo_override.is_some() {
            cfg.repo_dir = repo_override;
        }
        Some(cfg)
    }

    fn store(&self) -> infrazeug_sbom::Result<Store> {
        let store = match &self.store_root {
            Some(root) => Store::new(root),
            None => Store::home(self.store_name.as_deref().unwrap_or("infrazeug"))?,
        };
        Ok(store.with_keep(self.keep.unwrap_or(Store::DEFAULT_KEEP)))
    }

    fn eligible(&self, m: &Machine) -> bool {
        if self.exclude.iter().any(|n| n == &m.name) {
            return false;
        }
        match m.kind {
            MachineKind::Local => self.include_local.iter().any(|n| n == &m.name),
            MachineKind::Remote { .. } | MachineKind::Container(_) => true,
        }
    }
}

fn env_disables(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// Read `INFRAZEUG_SBOM` from the process environment.
pub fn env_value() -> Option<String> {
    std::env::var(SBOM_ENV).ok()
}

/// Collect and store an SBOM for every eligible machine touched by the apply.
/// Never fails: problems are logged as warnings. Returns the machine names that
/// were stored.
pub async fn run_hook(
    infra: &Infra,
    report: &RunReport,
    executor: &dyn OpExecutor,
    cfg: &SbomConfig,
) -> Vec<String> {
    run_hook_warnings(infra, report, executor, cfg, false)
        .await
        .0
}

/// Log a warning and, unless `suppress` is set because a terminal UI owns the
/// screen, write it to `err`. The default tracing filter hides WARN, so the
/// writer (stderr in production) is what makes a dropped SBOM visible.
fn emit_warning(err: &mut (dyn std::io::Write + Send), suppress: bool, machine: &str, msg: &str) {
    tracing::warn!(machine = %machine, "sbom: {msg}");
    if !suppress {
        let _ = writeln!(err, "warning: sbom: {machine}: {msg}");
    }
}

/// Like [`run_hook`], but also returns every `(machine, message)` warning
/// raised. Warnings go to stderr unless `suppress_stderr` is set; the caller
/// then owns showing the returned warnings.
pub async fn run_hook_warnings(
    infra: &Infra,
    report: &RunReport,
    executor: &dyn OpExecutor,
    cfg: &SbomConfig,
    suppress_stderr: bool,
) -> (Vec<String>, Vec<(String, String)>) {
    run_hook_warnings_to(
        infra,
        report,
        executor,
        cfg,
        suppress_stderr,
        &mut std::io::stderr(),
    )
    .await
}

/// [`run_hook_warnings`] with an explicit writer for the visible warnings.
pub async fn run_hook_warnings_to(
    infra: &Infra,
    report: &RunReport,
    executor: &dyn OpExecutor,
    cfg: &SbomConfig,
    suppress_stderr: bool,
    err: &mut (dyn std::io::Write + Send),
) -> (Vec<String>, Vec<(String, String)>) {
    let mut warnings: Vec<(String, String)> = Vec::new();
    let store = match cfg.store() {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("no store location, skipping: {e}");
            emit_warning(err, suppress_stderr, "-", &msg);
            warnings.push(("-".to_string(), msg));
            return (Vec::new(), warnings);
        }
    };
    let touched: BTreeSet<MachineId> = report.entries.iter().map(|e| e.machine_id).collect();
    let jobs = infra
        .machines
        .iter()
        .filter(|m| touched.contains(&m.id) && cfg.eligible(m))
        .map(|m| async move {
            let fut = collect_machine(infra, report, executor, m);
            match tokio::time::timeout(MACHINE_TIMEOUT, fut).await {
                Ok(r) => (m, r),
                Err(_) => (m, (Err("collection timed out".to_string()), Vec::new())),
            }
        });
    let mut stored = Vec::new();
    for (m, (result, soft)) in futures::future::join_all(jobs).await {
        for w in soft {
            emit_warning(err, suppress_stderr, &m.name, &w);
            warnings.push((m.name.clone(), w));
        }
        let sbom = match result {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("collection failed: {e}");
                emit_warning(err, suppress_stderr, &m.name, &msg);
                warnings.push((m.name.clone(), msg));
                continue;
            }
        };
        match persist(&store, cfg, &sbom) {
            Ok(()) => stored.push(m.name.clone()),
            Err(e) => {
                let msg = format!("write failed: {e}");
                emit_warning(err, suppress_stderr, &m.name, &msg);
                warnings.push((m.name.clone(), msg));
            }
        }
    }
    (stored, warnings)
}

fn persist(store: &Store, cfg: &SbomConfig, sbom: &Sbom) -> infrazeug_sbom::Result<()> {
    store.save(&sbom.machine, &cyclonedx::render(sbom, false))?;
    if let Some(dir) = &cfg.repo_dir {
        let format = cfg.repo_format.unwrap_or_default();
        store::write_repo_copy_as(dir, &sbom.machine, format, &format.render(sbom, true))?;
    }
    Ok(())
}

async fn run_text(
    exec: &dyn OpExecutor,
    id: MachineId,
    argv: Vec<String>,
) -> Result<String, String> {
    let out = exec
        .execute(id, &ShellOp::run(argv))
        .await
        .map_err(|e| e.to_string())?;
    if out.exit_code != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("exit {}: {}", out.exit_code, err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn collect_machine(
    infra: &Infra,
    report: &RunReport,
    exec: &dyn OpExecutor,
    m: &Machine,
) -> (Result<Sbom, String>, Vec<String>) {
    let mut soft: Vec<String> = Vec::new();
    let r = collect_inner(infra, report, exec, m, &mut soft).await;
    (r, soft)
}

async fn collect_inner(
    infra: &Infra,
    report: &RunReport,
    exec: &dyn OpExecutor,
    m: &Machine,
    soft: &mut Vec<String>,
) -> Result<Sbom, String> {
    let mut components: Vec<Component> = Vec::new();
    let mut distro: Option<Distro> = None;

    // Host packages. Failure here (non-Linux host, no package database) is not
    // fatal if cluster contents can still be collected.
    let os = async {
        let text = run_text(exec, m.id, commands::os_release()).await?;
        let d = osrelease::parse(&text).ok_or("unparseable os-release")?;
        let pm = d
            .package_manager()
            .ok_or_else(|| format!("no supported package manager for distro '{}'", d.id))?;
        let out = run_text(exec, m.id, commands::os_packages(pm)).await?;
        Ok::<_, String>((packages::parse(pm, &out, Some(&d)), d))
    }
    .await;
    let mut os_err = None;
    match os {
        Ok((c, d)) => {
            components.extend(c);
            distro = Some(d);
        }
        Err(e) => os_err = Some(e),
    }

    let mut cluster_ok = false;
    for ctx in kube_contexts(infra, report, m.id) {
        let (what, argv) = match &ctx {
            KubeCtx::Helm(p) => ("helm list", commands::helm_list(p)),
            KubeCtx::Kubectl(p) => ("kubectl get pods", commands::kubectl_pods(p)),
        };
        let parsed = match run_text(exec, m.id, argv).await {
            Ok(text) => match &ctx {
                KubeCtx::Helm(_) => cluster::parse_helm_list(&text),
                KubeCtx::Kubectl(_) => cluster::parse_pods(&text),
            }
            .map_err(|e| e.to_string()),
            Err(e) => Err(e),
        };
        match parsed {
            Ok(found) => {
                cluster_ok = true;
                for c in found {
                    if !components.contains(&c) {
                        components.push(c);
                    }
                }
            }
            Err(e) => soft.push(format!("{what} failed: {e}")),
        }
    }

    if let Some(e) = os_err {
        if !cluster_ok {
            return Err(e);
        }
        soft.push(format!("host packages unavailable: {e}"));
    }
    Ok(Sbom {
        machine: m.name.clone(),
        generated_at: Some(time::rfc3339(time::unix_secs(SystemTime::now()))),
        distro,
        components,
    })
}

/// A helm or kubectl command prefix (command words plus kubeconfig/context).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum KubeCtx {
    Helm(Vec<String>),
    Kubectl(Vec<String>),
}

/// Contexts of helm/kubectl nodes that ran on `machine` in this apply.
fn kube_contexts(infra: &Infra, report: &RunReport, machine: MachineId) -> Vec<KubeCtx> {
    let mut found = BTreeSet::new();
    for e in &report.entries {
        if e.machine_id != machine
            || !matches!(e.status, NodeStatus::Changed | NodeStatus::Unchanged)
        {
            continue;
        }
        if let Some(NodeBody::Shell(op)) = infra
            .nodes
            .iter()
            .find(|n| n.id == e.node_id)
            .map(|n| &n.body)
        {
            ctx_from_op(op, &mut found);
        }
    }
    found.into_iter().collect()
}

fn ctx_from_op(op: &ShellOp, out: &mut BTreeSet<KubeCtx>) {
    match op {
        ShellOp::Run { argv, .. } => {
            if let Some(c) = ctx_from_tokens(argv) {
                out.insert(c);
            }
            // `sh -c '<helm ...> ...'` as built by the helm/kubectl crates:
            // every command segment is checked on its own.
            let sh = matches!(argv.first().map(String::as_str), Some("sh" | "bash"));
            if argv.len() >= 3 && sh && argv[1].starts_with('-') {
                for seg in shell_segments(&argv[2]) {
                    if let Some(c) = ctx_from_tokens(&seg) {
                        out.insert(c);
                    }
                }
            }
        }
        ShellOp::Seq { steps } => steps.iter().for_each(|s| ctx_from_op(s, out)),
        _ => {}
    }
}

/// Flags that take no value, so the next token is not their argument.
const BOOL_FLAGS: &[&str] = &[
    "--insecure-skip-tls-verify",
    "--debug",
    "--disable-compression",
    "--burst-limit-none",
    "--kube-insecure-skip-tls-verify",
    "--match-server-version",
    "--warnings-as-errors",
];

fn is_assign(t: &str) -> bool {
    t.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Wrapper flags that consume the next token as their value.
fn wrapper_flag_takes_value(wrapper: &str, flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    match wrapper {
        "sudo" => matches!(
            flag,
            "-u" | "-g"
                | "-C"
                | "-h"
                | "-p"
                | "-r"
                | "-t"
                | "-U"
                | "-T"
                | "-D"
                | "--user"
                | "--group"
                | "--host"
                | "--prompt"
                | "--chdir"
                | "--close-from"
                | "--role"
                | "--type"
        ),
        "env" => matches!(flag, "-u" | "-C" | "-S" | "--unset" | "--chdir"),
        _ => false,
    }
}

/// Split launch wrappers (`sudo`, `env VAR=x`, leading `VAR=x`, `exec`, ...)
/// from the program. Returns the wrappers to keep in front of the program
/// (`sudo` and `env` with their flags and assignments) and the index of the
/// program word. `exec`, `command` and `nohup` are shell words that cannot
/// start an argv, so they are dropped. Leading assignments get an `env` so the
/// result is a valid argv.
fn split_wrappers(tokens: &[String]) -> (Vec<String>, usize) {
    let mut keep: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        match t {
            "sudo" | "env" | "exec" | "command" | "nohup" => {
                let kept = matches!(t, "sudo" | "env");
                if kept {
                    keep.push(t.to_string());
                }
                i += 1;
                // Wrapper flags such as `sudo -E`, `sudo -u deploy`, `env -i`.
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if tokens[i] == "--" {
                        if kept {
                            keep.push("--".to_string());
                        }
                        i += 1;
                        break;
                    }
                    let takes = wrapper_flag_takes_value(t, &tokens[i]);
                    let width = if takes { 2 } else { 1 };
                    if kept {
                        keep.extend(tokens[i..(i + width).min(tokens.len())].iter().cloned());
                    }
                    i += width;
                }
            }
            _ if is_assign(t) => {
                if keep.is_empty() {
                    keep.push("env".to_string());
                }
                keep.push(t.to_string());
                i += 1;
            }
            _ => break,
        }
    }
    (keep, i)
}

/// Read a helm/kubectl command prefix when the *executed program* of this
/// command is `helm`, `kubectl` or `k3s kubectl`. Every global flag between
/// the program and its subcommand is kept (`--kubeconfig`, `--context`,
/// `--server`, `--token-file`, `--insecure-skip-tls-verify`, ...), except the
/// namespace selectors, because collection lists all namespaces.
fn ctx_from_tokens(tokens: &[String]) -> Option<KubeCtx> {
    let (mut prefix, mut i) = split_wrappers(tokens);
    let base = |t: &str| t.rsplit('/').next().unwrap_or(t).to_string();
    let first = base(tokens.get(i)?);
    let is_helm = match first.as_str() {
        "helm" => true,
        "kubectl" => false,
        "k3s" if tokens.get(i + 1).map(String::as_str) == Some("kubectl") => {
            prefix.push("k3s".to_string());
            i += 1;
            false
        }
        _ => return None,
    };
    prefix.push(tokens[i].clone());
    i += 1;
    while i < tokens.len() && tokens[i].starts_with('-') {
        let flag = tokens[i].as_str();
        let (name, inline) = match flag.split_once('=') {
            Some((n, _)) => (n, true),
            None => (flag, false),
        };
        let takes_value =
            !inline && !BOOL_FLAGS.contains(&name) && !matches!(name, "-A" | "--all-namespaces");
        let width = if takes_value { 2 } else { 1 };
        let dropped = matches!(name, "-n" | "--namespace" | "-A" | "--all-namespaces");
        if !dropped {
            prefix.extend(tokens[i..(i + width).min(tokens.len())].iter().cloned());
        }
        i += width;
    }
    Some(if is_helm {
        KubeCtx::Helm(prefix)
    } else {
        KubeCtx::Kubectl(prefix)
    })
}

/// Split a script into commands (on unquoted `;`, `&&`, `||`, `|`, `&` and
/// newlines), each split into words. Honours single and double quotes, which
/// is enough to read back a command prefix; it is not a shell parser.
fn shell_segments(s: &str) -> Vec<Vec<String>> {
    let mut segs: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    macro_rules! word {
        () => {
            if has {
                words.push(std::mem::take(&mut cur));
                has = false;
            }
        };
    }
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
                has = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has = true;
                }
            }
            (None, ';' | '|' | '&' | '\n') => {
                word!();
                if !words.is_empty() {
                    segs.push(std::mem::take(&mut words));
                }
            }
            (None, c) if c.is_whitespace() => word!(),
            (None, c) => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        words.push(cur);
    }
    if !words.is_empty() {
        segs.push(words);
    }
    segs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        shell_segments(s).into_iter().next().unwrap_or_default()
    }

    #[test]
    fn format_merge_and_spdx_repo_copy() {
        let merged =
            SbomConfig::default().merge(&SbomConfig::default().sbom_format(SbomFormat::Spdx));
        assert_eq!(merged.repo_format, Some(SbomFormat::Spdx));
        let bundle_wins = SbomConfig::default()
            .sbom_format(SbomFormat::CycloneDx)
            .merge(&SbomConfig::default().sbom_format(SbomFormat::Spdx));
        assert_eq!(bundle_wins.repo_format, Some(SbomFormat::CycloneDx));

        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let cfg = SbomConfig::default()
            .store_root(home.path())
            .repo_dir(repo.path())
            .sbom_format(SbomFormat::Spdx);
        let sbom = Sbom {
            machine: "m1".into(),
            generated_at: Some("2026-10-27T10:15:00Z".into()),
            distro: None,
            components: Vec::new(),
        };
        let store = cfg.store().unwrap();
        persist(&store, &cfg, &sbom).unwrap();
        let copy = repo.path().join("m1.spdx.json");
        let first = std::fs::read_to_string(&copy).unwrap();
        assert!(first.contains("SPDX-2.3") && !first.contains("2026-10-27"));
        assert!(!repo.path().join("m1.cdx.json").exists());
        persist(&store, &cfg, &sbom).unwrap();
        assert_eq!(first, std::fs::read_to_string(&copy).unwrap());
        // the home store stays CycloneDX
        assert!(store
            .load_latest("m1")
            .unwrap()
            .unwrap()
            .contains("CycloneDX"));
    }

    #[test]
    fn env_values() {
        assert!(env_disables("0") && env_disables(" False "));
        assert!(!env_disables("1") && !env_disables(""));
    }

    #[test]
    fn resolve_switches() {
        let c = SbomConfig::default();
        assert!(c.resolve(false, None, None).is_some());
        assert!(c.resolve(true, None, None).is_none());
        assert!(c.resolve(false, None, Some("0")).is_none());
        assert!(c.resolve(false, None, Some("1")).is_some());
        assert!(c.clone().disabled().resolve(false, None, None).is_none());
        let r = c.resolve(false, Some("x".into()), None).unwrap();
        assert_eq!(r.repo_dir, Some(PathBuf::from("x")));
    }

    #[test]
    fn merge_precedence() {
        let bundle = SbomConfig::default().repo_dir("b").exclude("x");
        let run = SbomConfig::default()
            .repo_dir("r")
            .keep(3)
            .exclude("y")
            .exclude("x");
        let m = bundle.merge(&run);
        assert_eq!(
            m.repo_dir,
            Some(PathBuf::from("b")),
            "bundle beats RunConfig"
        );
        assert_eq!(m.keep, Some(3), "unset bundle field filled from RunConfig");
        assert_eq!(m.exclude, vec!["x".to_string(), "y".to_string()]);
        let off = SbomConfig::default().merge(&SbomConfig::default().disabled());
        assert!(!off.enabled);
        let bundle_keep = SbomConfig::default().keep(7).merge(&run);
        assert_eq!(bundle_keep.keep, Some(7));
    }

    #[test]
    fn context_from_argv_and_script() {
        let argv = t("k3s kubectl --kubeconfig /a/b --context prod -n ns get pods");
        assert_eq!(
            ctx_from_tokens(&argv),
            Some(KubeCtx::Kubectl(t(
                "k3s kubectl --kubeconfig /a/b --context prod"
            )))
        );
        let script = t("set -e; helm --kubeconfig '/p q/c' repo update");
        assert_eq!(ctx_from_tokens(&script), None);
        let segs = shell_segments("set -e; helm --kubeconfig '/p q/c' repo update");
        assert_eq!(
            ctx_from_tokens(&segs[1]),
            Some(KubeCtx::Helm(vec![
                "helm".into(),
                "--kubeconfig".into(),
                "/p q/c".into()
            ]))
        );
        assert_eq!(ctx_from_tokens(&t("ls -la")), None);
    }

    #[test]
    fn bool_global_flags_do_not_swallow_the_subcommand() {
        assert_eq!(
            ctx_from_tokens(&t("helm --kube-insecure-skip-tls-verify upgrade x")),
            Some(KubeCtx::Helm(t("helm --kube-insecure-skip-tls-verify")))
        );
        assert_eq!(
            ctx_from_tokens(&t(
                "kubectl --match-server-version --warnings-as-errors apply -f x"
            )),
            Some(KubeCtx::Kubectl(t(
                "kubectl --match-server-version --warnings-as-errors"
            )))
        );
    }

    #[test]
    fn helm_as_argument_is_not_a_cluster_node() {
        assert_eq!(ctx_from_tokens(&t("apt-get install -y helm")), None);
        assert_eq!(ctx_from_tokens(&t("echo kubectl")), None);
        let mut out = BTreeSet::new();
        ctx_from_op(
            &ShellOp::run(vec![
                "sh".into(),
                "-c".into(),
                "apt-get install -y helm".into(),
            ]),
            &mut out,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn all_global_flags_are_kept() {
        let c = ctx_from_tokens(&t(
            "k3s kubectl --kubeconfig X --server Y --insecure-skip-tls-verify --token-file=/t -n ns apply -f a",
        ));
        assert_eq!(
            c,
            Some(KubeCtx::Kubectl(t(
                "k3s kubectl --kubeconfig X --server Y --insecure-skip-tls-verify --token-file=/t"
            )))
        );
        let c = ctx_from_tokens(&t("kubectl --namespace=ns -A --context=c get pods"));
        assert_eq!(c, Some(KubeCtx::Kubectl(t("kubectl --context=c"))));
    }

    #[test]
    fn wrappers_and_segments() {
        let helm = |s: &str| Some(KubeCtx::Helm(t(s)));
        assert_eq!(ctx_from_tokens(&t("sudo helm list")), helm("sudo helm"));
        assert_eq!(
            ctx_from_tokens(&t("sudo -E env A=1 helm list")),
            helm("sudo -E env A=1 helm")
        );
        // A bare leading assignment is shell syntax; the argv needs `env`.
        assert_eq!(ctx_from_tokens(&t("A=1 helm list")), helm("env A=1 helm"));
        assert_eq!(ctx_from_tokens(&t("exec helm list")), helm("helm"));
        assert_eq!(
            ctx_from_tokens(&t("sudo -- helm list")),
            helm("sudo -- helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("env -- kubectl apply")),
            Some(KubeCtx::Kubectl(t("env -- kubectl")))
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo -u deploy helm upgrade x")),
            helm("sudo -u deploy helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("env -u FOO KUBECONFIG=/k helm list")),
            helm("env -u FOO KUBECONFIG=/k helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("env KUBECONFIG=/k kubectl apply -f x")),
            Some(KubeCtx::Kubectl(t("env KUBECONFIG=/k kubectl")))
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo k3s kubectl get pods")),
            Some(KubeCtx::Kubectl(t("sudo k3s kubectl")))
        );
        let c = ctx_from_tokens(&t("sudo -u deploy helm upgrade x")).unwrap();
        let KubeCtx::Helm(p) = c else { panic!() };
        assert_eq!(
            infrazeug_sbom::commands::helm_list(&p).join(" "),
            "sudo -u deploy helm list -A --max 100000 -o json"
        );
        // the wrapped program is what decides
        assert_eq!(ctx_from_tokens(&t("sudo -u deploy ls helm")), None);
        let mut out = BTreeSet::new();
        ctx_from_op(
            &ShellOp::run(vec![
                "sh".into(),
                "-c".into(),
                "apt-get install -y helm && helm --kube-context \"a b\" upgrade x".into(),
            ]),
            &mut out,
        );
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec![KubeCtx::Helm(vec![
                "helm".into(),
                "--kube-context".into(),
                "a b".into()
            ])]
        );
    }
}
