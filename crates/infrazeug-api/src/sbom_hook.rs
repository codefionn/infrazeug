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
    cluster, commands, cyclonedx, osrelease, packages, store, time, Component, Distro, Sbom, Store,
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
    /// Snapshots kept per machine in the home store.
    pub keep: usize,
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
            keep: Store::DEFAULT_KEEP,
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

    pub fn keep(mut self, keep: usize) -> Self {
        self.keep = keep.max(1);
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
        Ok(store.with_keep(self.keep))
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
    run_hook_warnings(infra, report, executor, cfg).await.0
}

/// Print a warning to stderr unless a terminal UI owns the screen. The default
/// tracing filter hides WARN, so stderr is what makes a dropped SBOM visible.
fn emit_warning(machine: &str, msg: &str) {
    tracing::warn!(machine = %machine, "sbom: {msg}");
    if !crate::report_emit::terminal_ui_active() {
        eprintln!("warning: sbom: {machine}: {msg}");
    }
}

/// Like [`run_hook`], but also returns every `(machine, message)` warning raised.
pub async fn run_hook_warnings(
    infra: &Infra,
    report: &RunReport,
    executor: &dyn OpExecutor,
    cfg: &SbomConfig,
) -> (Vec<String>, Vec<(String, String)>) {
    let mut warnings: Vec<(String, String)> = Vec::new();
    let store = match cfg.store() {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("no store location, skipping: {e}");
            emit_warning("-", &msg);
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
            emit_warning(&m.name, &w);
            warnings.push((m.name.clone(), w));
        }
        let sbom = match result {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("collection failed: {e}");
                emit_warning(&m.name, &msg);
                warnings.push((m.name.clone(), msg));
                continue;
            }
        };
        match persist(&store, cfg, &sbom) {
            Ok(()) => stored.push(m.name.clone()),
            Err(e) => {
                let msg = format!("write failed: {e}");
                emit_warning(&m.name, &msg);
                warnings.push((m.name.clone(), msg));
            }
        }
    }
    (stored, warnings)
}

fn persist(store: &Store, cfg: &SbomConfig, sbom: &Sbom) -> infrazeug_sbom::Result<()> {
    store.save(&sbom.machine, &cyclonedx::render(sbom, false))?;
    if let Some(dir) = &cfg.repo_dir {
        store::write_repo_copy(dir, &sbom.machine, &cyclonedx::render(sbom, true))?;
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
            // `sh -c '<helm ...> ...'` as built by the helm/kubectl crates.
            if argv.len() >= 3 && argv[0] == "sh" && argv[1].starts_with('-') {
                if let Some(c) = ctx_from_tokens(&shell_tokens(&argv[2])) {
                    out.insert(c);
                }
            }
        }
        ShellOp::Seq { steps } => steps.iter().for_each(|s| ctx_from_op(s, out)),
        _ => {}
    }
}

/// Find `helm` / `kubectl` / `k3s kubectl` in a token list and keep its
/// `--kubeconfig` / `--context` flags (namespace is dropped: we list `-A`).
fn ctx_from_tokens(tokens: &[String]) -> Option<KubeCtx> {
    let start = tokens.iter().position(|t| t == "helm" || t == "kubectl")?;
    let is_helm = tokens[start] == "helm";
    let mut prefix = Vec::new();
    if !is_helm && start > 0 && tokens[start - 1] == "k3s" {
        prefix.push("k3s".to_string());
    }
    prefix.push(tokens[start].clone());
    let mut i = start + 1;
    while i + 1 < tokens.len() && matches!(tokens[i].as_str(), "--kubeconfig" | "--context" | "-n")
    {
        if tokens[i] != "-n" {
            prefix.push(tokens[i].clone());
            prefix.push(tokens[i + 1].clone());
        }
        i += 2;
    }
    Some(if is_helm {
        KubeCtx::Helm(prefix)
    } else {
        KubeCtx::Kubectl(prefix)
    })
}

/// Split a script on whitespace, honouring the single-quote escaping used by
/// `infrazeug_k8s::shell_escape`. Good enough to read back a command prefix.
fn shell_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut quoted = false;
    for ch in s.chars() {
        match ch {
            '\'' => {
                quoted = !quoted;
                has = true;
            }
            c if c.is_whitespace() && !quoted => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        shell_tokens(s)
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
    fn context_from_argv_and_script() {
        let argv = t("k3s kubectl --kubeconfig /a/b --context prod -n ns get pods");
        assert_eq!(
            ctx_from_tokens(&argv),
            Some(KubeCtx::Kubectl(t(
                "k3s kubectl --kubeconfig /a/b --context prod"
            )))
        );
        let script = t("set -e; helm --kubeconfig '/p q/c' repo update");
        assert_eq!(
            ctx_from_tokens(&script),
            Some(KubeCtx::Helm(vec![
                "helm".into(),
                "--kubeconfig".into(),
                "/p q/c".into()
            ]))
        );
        assert_eq!(ctx_from_tokens(&t("ls -la")), None);
    }
}
