//! Post-apply SBOM collection.
//!
//! After a successful real apply, each eligible machine is queried with
//! read-only shell commands (os-release, the package database, and `helm list`
//! / `kubectl get pods` where a helm or kubectl node ran) over the executor
//! the apply used. Nothing here adds plan nodes, so plan digests, sealed plans
//! and postcard wire types are unchanged. Every per-host failure is a warning;
//! the apply result is never affected.
//!
//! After the cluster contents, built-in probes (k3s, rke2, helm, kubectl) and
//! the extras from [`SbomConfig::sbom_extra`] run on the machines they match.
//! A probe only runs if its program exists (`command -v`); a missing program
//! is silent, a failing one is a warning and the component is left out.
//!
//! On a machine with a kubectl node, every container image the pods use is
//! also scanned on that node (see [`SbomConfig::sbom_scan_images`]): a
//! read-only containerd mount, no registry pulls. Its packages become child
//! components of the image. One failing image is one warning.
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
use infrazeug_sbom::image::{self, ImageCache, ImageScan};
use infrazeug_sbom::probe::{self, Builtin, Extra};
use infrazeug_sbom::{
    cluster, commands, cyclonedx, model, osrelease, packages, store, time, Component,
    ComponentKind, Distro, Sbom, SbomFormat, Store,
};
use infrazeug_shell::ShellOp;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Env switch: `INFRAZEUG_SBOM=0` (or `false`/`off`/`no`) disables collection.
pub const SBOM_ENV: &str = "INFRAZEUG_SBOM";

/// Upper bound for the whole collection of one machine.
const MACHINE_TIMEOUT: Duration = Duration::from_secs(120);

/// Time one machine may spend on image scans, on top of [`MACHINE_TIMEOUT`].
/// Images not started by then are reported as unchecked.
const IMAGE_SCAN_BUDGET: Duration = Duration::from_secs(480);

/// Upper bound for one image scan.
const IMAGE_SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// Default for [`SbomConfig::sbom_image_scan_limit`].
pub const DEFAULT_IMAGE_SCAN_LIMIT: usize = 50;

/// SBOM settings carried by `RunConfig` and the playbook bundle.
///
/// Precedence, highest first: CLI flags (`--no-sbom`, `--sbom-repo`,
/// `INFRAZEUG_SBOM`; see [`SbomConfig::resolve`]), then values set on the
/// playbook bundle, then values set on `RunConfig` (see [`SbomConfig::merge`]).
/// Scalars (`repo_dir`, `repo_format`, `keep`, `store_root`, `store_name`) take the first
/// value that is set. `exclude` and `include_local` are unioned. `enabled` is
/// switched off if either side disables it, so no layer can silently re-enable
/// what another turned off. `extras` are unioned. `builtin_probes` is ANDed
/// like `enabled`, as is `scan_images`. `image_scan_limit` and `image_cache`
/// take the first value that is set.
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
    /// Extra components for the machines a selector matches.
    pub extras: Vec<(MachineSelector, Extra)>,
    /// Run the built-in probes (k3s, rke2, helm, kubectl) on every eligible machine.
    pub builtin_probes: bool,
    /// Scan the contents of container images on cluster nodes.
    pub scan_images: bool,
    /// Uncached image digests scanned per apply; `None` means
    /// [`DEFAULT_IMAGE_SCAN_LIMIT`].
    pub image_scan_limit: Option<usize>,
    /// Directory of the digest-keyed image scan cache; `None` means
    /// `$XDG_CACHE_HOME/infrazeug/image-sbom`.
    pub image_cache: Option<PathBuf>,
}

/// Which machines an extra applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineSelector {
    /// Every machine.
    All,
    /// The machine with this name.
    Name(String),
    /// Machines in the group with this name. A name no group has matches nothing.
    Group(String),
    /// Machines with this tag: `key` matches the key, `key=value` both.
    Tag(String),
}

impl MachineSelector {
    pub fn name(name: impl Into<String>) -> Self {
        Self::Name(name.into())
    }

    pub fn group(name: impl Into<String>) -> Self {
        Self::Group(name.into())
    }

    pub fn tag(tag: impl Into<String>) -> Self {
        Self::Tag(tag.into())
    }

    /// True when `m` is selected. Groups are looked up by name in `infra`.
    pub fn matches(&self, infra: &Infra, m: &Machine) -> bool {
        match self {
            Self::All => true,
            Self::Name(n) => &m.name == n,
            Self::Group(g) => infra
                .groups
                .iter()
                .any(|grp| &grp.name == g && m.groups.contains(&grp.id)),
            Self::Tag(t) => match t.split_once('=') {
                Some((k, v)) => m.tags.iter().any(|x| x.key == k && x.value == v),
                None => m.tags.iter().any(|x| &x.key == t),
            },
        }
    }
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
            extras: Vec::new(),
            builtin_probes: true,
            scan_images: true,
            image_scan_limit: None,
            image_cache: None,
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

    /// Add a component to the SBOM of every machine `selector` matches: a
    /// fixed one ([`Extra::fixed`]) or one found by a read-only command
    /// ([`Extra::probe`]).
    pub fn sbom_extra(mut self, selector: MachineSelector, extra: Extra) -> Self {
        self.extras.push((selector, extra));
        self
    }

    /// Turn the built-in probes (k3s with its bundled Kubernetes and
    /// containerd, rke2, helm, kubectl) on or off. They are on by default.
    pub fn builtin_probes(mut self, on: bool) -> Self {
        self.builtin_probes = on;
        self
    }

    /// Scan the contents of the container images found on a cluster node
    /// (on by default). Needs `k3s ctr` or `ctr` on the node.
    pub fn sbom_scan_images(mut self, on: bool) -> Self {
        self.scan_images = on;
        self
    }

    /// At most `n` uncached image digests are scanned per apply (default 50);
    /// the rest are reported as a warning and marked unchecked.
    pub fn sbom_image_scan_limit(mut self, n: usize) -> Self {
        self.image_scan_limit = Some(n);
        self
    }

    /// Keep the image scan cache in `dir` instead of the user cache directory.
    pub fn image_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.image_cache = Some(dir.into());
        self
    }

    /// Combine `self` (the higher-precedence layer, normally the bundle) with
    /// `lower` (normally `RunConfig`). See the type docs for the rule.
    pub fn merge(mut self, lower: &SbomConfig) -> SbomConfig {
        self.enabled &= lower.enabled;
        self.builtin_probes &= lower.builtin_probes;
        self.scan_images &= lower.scan_images;
        self.image_scan_limit = self.image_scan_limit.or(lower.image_scan_limit);
        self.image_cache = self.image_cache.or_else(|| lower.image_cache.clone());
        for e in &lower.extras {
            if !self.extras.contains(e) {
                self.extras.push(e.clone());
            }
        }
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

    fn image_cache(&self) -> Option<ImageCache> {
        match &self.image_cache {
            Some(dir) => Some(ImageCache::new(dir)),
            None => ImageCache::home().ok(),
        }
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
    // Shared by all machines of this apply.
    let scans_started = AtomicUsize::new(0);
    let scans_started = &scans_started;
    let timeout = if cfg.scan_images {
        MACHINE_TIMEOUT + IMAGE_SCAN_BUDGET + IMAGE_SCAN_TIMEOUT
    } else {
        MACHINE_TIMEOUT
    };
    let jobs = infra
        .machines
        .iter()
        .filter(|m| touched.contains(&m.id) && cfg.eligible(m))
        .map(|m| async move {
            let fut = collect_machine(infra, report, executor, m, cfg, scans_started);
            match tokio::time::timeout(timeout, fut).await {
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

/// Outcome of one guarded probe command.
enum ProbeRun {
    Output(String),
    /// The program is not installed: nothing to report.
    Missing,
    Failed(String),
}

async fn run_probe(
    exec: &dyn OpExecutor,
    id: MachineId,
    prefix: &[String],
    argv: &[String],
) -> ProbeRun {
    let mut full = prefix.to_vec();
    full.extend(commands::if_installed(argv));
    match exec.execute(id, &ShellOp::run(full)).await {
        Err(e) => ProbeRun::Failed(e.to_string()),
        Ok(out) if out.exit_code == commands::NOT_INSTALLED => ProbeRun::Missing,
        Ok(out) if out.exit_code != 0 => ProbeRun::Failed(format!(
            "exit {}: {}",
            out.exit_code,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(out) => ProbeRun::Output(String::from_utf8_lossy(&out.stdout).into_owned()),
    }
}

/// Launch wrappers (`sudo`, `env ...`) that a `k3s kubectl` node used, so
/// `k3s ctr` can reach the containerd socket the same way.
fn k3s_wrapper(ctxs: &[KubeCtx]) -> Vec<String> {
    ctxs.iter()
        .find_map(|c| match c {
            KubeCtx::Kubectl(p) => p.iter().position(|t| t == "k3s").map(|i| p[..i].to_vec()),
            KubeCtx::Helm(_) => None,
        })
        .unwrap_or_default()
}

/// `sudo` with its flags, as a node that ran on `machine` used it. This is
/// the fallback for `k3s ctr` on machines where no `k3s kubectl` node ran
/// (agents and extra servers of a cluster): the playbook reaches root there
/// through `sudo`, so the read-only probe does the same. A wrapper that
/// switches to another user or group is not used. `sudo -n` wins over other
/// forms because it never prompts.
fn sudo_wrapper(infra: &Infra, report: &RunReport, machine: MachineId) -> Vec<String> {
    fn walk(op: &ShellOp, out: &mut BTreeSet<Vec<String>>) {
        match op {
            ShellOp::Run { argv, .. } => {
                if let Some(p) = sudo_prefix(argv) {
                    out.insert(p);
                }
            }
            ShellOp::Seq { steps } => steps.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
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
            walk(op, &mut found);
        }
    }
    found
        .iter()
        .find(|p| p.iter().any(|t| t == "-n" || t == "--non-interactive"))
        .or_else(|| found.iter().next())
        .cloned()
        .unwrap_or_default()
}

/// `sudo` and its flags at the start of `tokens`. `None` when the command
/// does not start with `sudo` or runs as another user or group.
fn sudo_prefix(tokens: &[String]) -> Option<Vec<String>> {
    if tokens.first().map(String::as_str) != Some("sudo") {
        return None;
    }
    let mut keep = vec!["sudo".to_string()];
    let mut i = 1;
    while i < tokens.len() && tokens[i].starts_with('-') && tokens[i] != "--" {
        let flag = tokens[i].as_str();
        let other_identity = if flag.starts_with("--") {
            flag.starts_with("--user")
                || flag.starts_with("--group")
                || flag.starts_with("--other-user")
        } else {
            flag.chars().any(|c| matches!(c, 'u' | 'g' | 'U'))
        };
        if other_identity {
            return None;
        }
        let width = if wrapper_flag_takes_value("sudo", flag) {
            2
        } else {
            1
        };
        keep.extend(tokens[i..(i + width).min(tokens.len())].iter().cloned());
        i += width;
    }
    Some(keep)
}

/// Launch wrappers (`sudo`, `env ...`) in front of the first kubectl command,
/// for the image scan: the k3s one if there is a `k3s kubectl`, else any.
fn scan_wrapper(ctxs: &[KubeCtx]) -> Vec<String> {
    let k3s = k3s_wrapper(ctxs);
    if !k3s.is_empty() {
        return k3s;
    }
    ctxs.iter()
        .find_map(|c| match c {
            KubeCtx::Kubectl(p) => p
                .iter()
                .position(|t| t.rsplit('/').next() == Some("kubectl"))
                .map(|i| p[..i].to_vec()),
            KubeCtx::Helm(_) => None,
        })
        .unwrap_or_default()
}

/// `helm` command for reading releases when only a plain `kubectl` node ran:
/// same wrappers and global flags, minus `--context` (helm calls it
/// `--kube-context`). `None` for `k3s kubectl` or unusual flags.
fn helm_from_kubectl(ctxs: &[KubeCtx]) -> Option<(Vec<String>, Vec<String>)> {
    ctxs.iter().find_map(|c| {
        let KubeCtx::Kubectl(p) = c else { return None };
        let i = p
            .iter()
            .position(|t| t.rsplit('/').next() == Some("kubectl"))?;
        let flags = &p[i + 1..];
        if flags.iter().any(|t| t.starts_with("--context")) || p.iter().any(|t| t == "k3s") {
            return None;
        }
        let mut helm = vec!["helm".to_string()];
        helm.extend(flags.iter().cloned());
        Some((p[..i].to_vec(), commands::helm_list(&helm)))
    })
}

struct ImageScanRun<'a> {
    prefix: &'a [String],
    cache: Option<ImageCache>,
    limit: usize,
    started: &'a AtomicUsize,
}

fn image_label(c: &Component) -> String {
    match (&c.version, &c.digest) {
        (Some(t), _) => format!("{}:{t}", c.name),
        (None, Some(d)) => format!("{}@{d}", c.name),
        (None, None) => c.name.clone(),
    }
}

/// Result of one scan command.
enum ScanOutcome {
    Scanned(ImageScan),
    /// No `k3s ctr` / `ctr` on this machine: nothing here runs containers.
    NoContainerd,
    /// The node does not hold this image (it runs on another node).
    Absent,
    /// containerd cannot be reached; further images on this machine would
    /// fail the same way.
    Unreachable(String),
    Failed(String),
}

async fn scan_one(
    exec: &dyn OpExecutor,
    id: MachineId,
    prefix: &[String],
    image: &Component,
) -> ScanOutcome {
    let refs = image::candidate_refs(image);
    if refs.is_empty() {
        return ScanOutcome::Failed("no usable image reference".into());
    }
    let nonce = image::new_nonce();
    let mut argv = prefix.to_vec();
    argv.extend(commands::image_scan(&nonce, &refs));
    let op = ShellOp::run(argv);
    let run = tokio::time::timeout(IMAGE_SCAN_TIMEOUT, exec.execute(id, &op));
    let out = match run.await {
        Err(_) => return ScanOutcome::Failed("timed out".into()),
        Ok(Err(e)) => return ScanOutcome::Failed(e.to_string()),
        Ok(Ok(o)) => o,
    };
    match out.exit_code {
        0 => match image::parse_scan(&String::from_utf8_lossy(&out.stdout), &nonce) {
            Ok(s) => ScanOutcome::Scanned(s),
            Err(e) => ScanOutcome::Failed(e.to_string()),
        },
        commands::SCAN_NO_CONTAINERD => ScanOutcome::NoContainerd,
        commands::SCAN_IMAGE_ABSENT => ScanOutcome::Absent,
        commands::SCAN_CONTAINERD_UNREACHABLE => {
            ScanOutcome::Unreachable(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
        code => ScanOutcome::Failed(format!(
            "exit {code}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Scan the container images in `components` and attach the results as
/// children. Cached digests cost nothing; the rest count against the
/// per-apply limit. Failures are warnings in `soft`.
async fn scan_images(
    exec: &dyn OpExecutor,
    id: MachineId,
    run: &ImageScanRun<'_>,
    components: &mut [Component],
    soft: &mut Vec<String>,
) {
    let deadline = Instant::now() + IMAGE_SCAN_BUDGET;
    let mut over_limit: Vec<String> = Vec::new();
    let mut out_of_time: Vec<String> = Vec::new();
    for c in components
        .iter_mut()
        .filter(|c| c.kind == ComponentKind::ContainerImage)
    {
        if let Some(scan) = c.digest.as_deref().and_then(|d| run.cache.as_ref()?.get(d)) {
            scan.apply(c);
            continue;
        }
        let label = image_label(c);
        if Instant::now() >= deadline {
            c.properties.insert(
                model::PROP_IMAGE_UNCHECKED.to_string(),
                "scan time budget used up".to_string(),
            );
            out_of_time.push(label);
            continue;
        }
        if run.started.fetch_add(1, Ordering::SeqCst) >= run.limit {
            run.started.fetch_sub(1, Ordering::SeqCst);
            c.properties.insert(
                model::PROP_IMAGE_UNCHECKED.to_string(),
                format!("image scan limit of {} reached", run.limit),
            );
            over_limit.push(label);
            continue;
        }
        match scan_one(exec, id, run.prefix, c).await {
            ScanOutcome::Scanned(scan) => {
                scan.apply(c);
                if let (Some(d), Some(cache)) = (c.digest.as_deref(), run.cache.as_ref()) {
                    // A cache that cannot be written only costs a rescan.
                    let _ = cache.put(d, &scan);
                }
            }
            ScanOutcome::NoContainerd => {
                run.started.fetch_sub(1, Ordering::SeqCst);
                return;
            }
            ScanOutcome::Absent => {
                run.started.fetch_sub(1, Ordering::SeqCst);
            }
            ScanOutcome::Unreachable(e) => {
                run.started.fetch_sub(1, Ordering::SeqCst);
                soft.push(format!("image scan skipped, containerd unreachable: {e}"));
                return;
            }
            ScanOutcome::Failed(e) => soft.push(format!("image {label} scan failed: {e}")),
        }
    }
    for (what, list) in [
        ("image scan limit reached", over_limit),
        ("image scan time budget used up", out_of_time),
    ] {
        if !list.is_empty() {
            let shown: Vec<&str> = list.iter().take(5).map(String::as_str).collect();
            let more = list.len().saturating_sub(shown.len());
            soft.push(format!(
                "{what}; {} images unchecked: {}{}",
                list.len(),
                shown.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ));
        }
    }
}

/// Built-in probes and extras. Failures become warnings in `soft`.
async fn collect_apps(
    exec: &dyn OpExecutor,
    id: MachineId,
    builtin: bool,
    extras: &[&Extra],
    k3s_prefix: &[String],
    soft: &mut Vec<String>,
) -> Vec<Component> {
    let mut found = Vec::new();
    if builtin {
        for b in Builtin::ALL {
            let name = b.program();
            let out = match run_probe(exec, id, &[], &b.argv()).await {
                ProbeRun::Output(o) => o,
                ProbeRun::Missing => continue,
                ProbeRun::Failed(e) => {
                    soft.push(format!("probe {name} failed: {e}"));
                    continue;
                }
            };
            let ctr = if b == Builtin::K3s {
                match run_probe(exec, id, k3s_prefix, &commands::k3s_ctr_version()).await {
                    ProbeRun::Output(o) if probe::parse_ctr_version(&o).is_ok() => Some(o),
                    ProbeRun::Output(_) => {
                        soft.push("probe k3s ctr: no version in output".into());
                        None
                    }
                    ProbeRun::Missing => None,
                    ProbeRun::Failed(e) => {
                        soft.push(format!("probe k3s ctr failed: {e}"));
                        None
                    }
                }
            } else {
                None
            };
            let parsed = match b {
                Builtin::K3s => probe::parse_k3s(&out, ctr.as_deref()),
                _ => b.parse(&out),
            };
            match parsed {
                Ok(c) => found.push(c),
                Err(e) => soft.push(format!("probe {name} failed: {e}")),
            }
        }
    }
    for extra in extras {
        match extra {
            Extra::Static(s) => found.push(probe::static_component(s)),
            Extra::Probe(p) => {
                if p.argv.is_empty() {
                    soft.push(format!("probe {} failed: empty argv", p.name));
                    continue;
                }
                if let Err(e) = probe::validate_probe(p) {
                    soft.push(e.to_string());
                    continue;
                }
                match run_probe(exec, id, &[], &p.argv).await {
                    ProbeRun::Missing => {}
                    ProbeRun::Failed(e) => soft.push(format!("probe {} failed: {e}", p.name)),
                    ProbeRun::Output(o) => match probe::probe_component(p, &o) {
                        Ok(c) => found.push(c),
                        Err(e) => soft.push(format!("probe {} failed: {e}", p.name)),
                    },
                }
            }
        }
    }
    found
}

async fn collect_machine(
    infra: &Infra,
    report: &RunReport,
    exec: &dyn OpExecutor,
    m: &Machine,
    cfg: &SbomConfig,
    scans_started: &AtomicUsize,
) -> (Result<Sbom, String>, Vec<String>) {
    let mut soft: Vec<String> = Vec::new();
    let r = collect_inner(infra, report, exec, m, cfg, scans_started, &mut soft).await;
    (r, soft)
}

async fn collect_inner(
    infra: &Infra,
    report: &RunReport,
    exec: &dyn OpExecutor,
    m: &Machine,
    cfg: &SbomConfig,
    scans_started: &AtomicUsize,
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
    let ctxs = kube_contexts(infra, report, m.id);
    let mut wrap = k3s_wrapper(&ctxs);
    if wrap.is_empty() {
        wrap = sudo_wrapper(infra, report, m.id);
    }
    let scan_wrap = scan_wrapper(&ctxs);
    let helm_fallback = helm_from_kubectl(&ctxs);
    let mut hints: Vec<cluster::HelmHint> = Vec::new();
    let mut pod_images = false;
    for ctx in ctxs {
        let (what, argv) = match &ctx {
            KubeCtx::Helm(p) => ("helm list", commands::helm_list(p)),
            KubeCtx::Kubectl(p) => ("kubectl get pods", commands::kubectl_pods(p)),
        };
        let parsed = match run_text(exec, m.id, argv).await {
            Ok(text) => match &ctx {
                KubeCtx::Helm(_) => cluster::parse_helm_list(&text),
                KubeCtx::Kubectl(_) => {
                    pod_images = true;
                    if let Ok(h) = cluster::pod_helm_hints(&text) {
                        hints.extend(h);
                    }
                    cluster::parse_pods(&text)
                }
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

    if pod_images {
        let mut releases: Vec<Component> = components
            .iter()
            .filter(|c| c.kind == ComponentKind::HelmChart)
            .cloned()
            .collect();
        if releases.is_empty() && !hints.is_empty() {
            if let Some((prefix, argv)) = &helm_fallback {
                if let ProbeRun::Output(o) = run_probe(exec, m.id, prefix, argv).await {
                    releases = cluster::parse_helm_list(&o).unwrap_or_default();
                }
            }
        }
        cluster::attribute_helm(&mut components, &hints, &releases);
    }
    if cfg.scan_images && pod_images {
        let scan = ImageScanRun {
            prefix: &scan_wrap,
            cache: cfg.image_cache(),
            limit: cfg.image_scan_limit.unwrap_or(DEFAULT_IMAGE_SCAN_LIMIT),
            started: scans_started,
        };
        scan_images(exec, m.id, &scan, &mut components, soft).await;
    }

    let extras: Vec<&Extra> = cfg
        .extras
        .iter()
        .filter(|(sel, _)| sel.matches(infra, m))
        .map(|(_, e)| e)
        .collect();
    let found = collect_apps(exec, m.id, cfg.builtin_probes, &extras, &wrap, soft).await;
    for c in found {
        if !components.contains(&c) {
            components.push(c);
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
                // `export KUBECONFIG=/path` earlier in the script applies to
                // the helm and kubectl commands after it.
                let mut exported: Option<String> = None;
                for seg in shell_segments(&argv[2]) {
                    if let Some(v) = exported_kubeconfig(&seg) {
                        exported = v;
                        continue;
                    }
                    if let Some(c) = ctx_from_tokens(&seg) {
                        let c = exported
                            .as_deref()
                            .and_then(|kc| with_kubeconfig(&c, &seg, kc))
                            .unwrap_or(c);
                        out.insert(c);
                    }
                }
            }
        }
        ShellOp::Seq { steps } => steps.iter().for_each(|s| ctx_from_op(s, out)),
        _ => {}
    }
}

/// The value of an `export KUBECONFIG=...` command. Outer `None`: this is not
/// such a command. Inner `None`: the value is not a literal path (it is empty
/// or expands a variable), so nothing is known about the commands after it.
fn exported_kubeconfig(seg: &[String]) -> Option<Option<String>> {
    if seg.first().map(String::as_str) != Some("export") {
        return None;
    }
    let v = seg[1..]
        .iter()
        .find_map(|t| t.strip_prefix("KUBECONFIG="))?;
    let literal = !v.is_empty() && !v.contains(['$', '`']);
    Some(literal.then(|| v.to_string()))
}

/// `ctx` again with `env KUBECONFIG=<kubeconfig>` in front of the program, for
/// a `helm` or plain `kubectl` command that names no kubeconfig itself.
/// `k3s kubectl` is left alone: it has its own default.
fn with_kubeconfig(ctx: &KubeCtx, seg: &[String], kubeconfig: &str) -> Option<KubeCtx> {
    let (KubeCtx::Helm(p) | KubeCtx::Kubectl(p)) = ctx;
    if p.iter()
        .any(|t| t == "k3s" || t.starts_with("--kubeconfig") || t.starts_with("KUBECONFIG="))
    {
        return None;
    }
    let (_, i) = split_wrappers(seg);
    let mut tokens = seg[..i].to_vec();
    tokens.push("env".to_string());
    tokens.push(format!("KUBECONFIG={kubeconfig}"));
    tokens.extend(seg[i..].iter().cloned());
    ctx_from_tokens(&tokens)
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
    // Combined short flags such as `sudo -iu deploy`: walk the letters left to
    // right. The first letter that takes a value consumes the next token only
    // when it is the last letter; otherwise the rest is an attached value
    // (`-uroot`).
    if wrapper == "sudo" && flag.len() > 2 && !flag.starts_with("--") {
        let letters: Vec<char> = flag.chars().skip(1).collect();
        for (idx, l) in letters.iter().enumerate() {
            if wrapper_flag_takes_value(wrapper, &format!("-{l}")) {
                return idx == letters.len() - 1;
            }
        }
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
    fn image_scan_settings_merge() {
        let d = SbomConfig::default();
        assert!(d.scan_images && d.image_scan_limit.is_none());
        // Like `enabled`, either layer can switch the scan off.
        assert!(
            !d.clone()
                .merge(&d.clone().sbom_scan_images(false))
                .scan_images
        );
        assert!(!d.clone().sbom_scan_images(false).merge(&d).scan_images);
        let m = d
            .clone()
            .sbom_image_scan_limit(5)
            .merge(&d.clone().sbom_image_scan_limit(9).image_cache_dir("c"));
        assert_eq!(m.image_scan_limit, Some(5));
        assert_eq!(m.image_cache, Some(PathBuf::from("c")));
    }

    #[test]
    fn helm_list_command_is_derived_from_plain_kubectl_only() {
        let k = |v: &[&str]| vec![KubeCtx::Kubectl(v.iter().map(|s| s.to_string()).collect())];
        let (wrap, argv) = helm_from_kubectl(&k(&[
            "sudo",
            "env",
            "KUBECONFIG=/k",
            "kubectl",
            "--kubeconfig",
            "/c",
        ]))
        .unwrap();
        assert_eq!(wrap, ["sudo", "env", "KUBECONFIG=/k"]);
        assert_eq!(&argv[..3], ["helm", "--kubeconfig", "/c"]);
        assert!(argv.contains(&"list".to_string()));
        assert!(helm_from_kubectl(&k(&["k3s", "kubectl"])).is_none());
        assert!(helm_from_kubectl(&k(&["kubectl", "--context", "x"])).is_none());
        assert_eq!(
            scan_wrapper(&k(&["sudo", "k3s", "kubectl"])),
            ["sudo".to_string()]
        );
        assert_eq!(
            scan_wrapper(&k(&["env", "A=b", "kubectl"])),
            ["env".to_string(), "A=b".to_string()]
        );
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
        // Combined short flags: `-iu` ends in a value flag.
        assert_eq!(
            ctx_from_tokens(&t("sudo -iu deploy helm list")),
            helm("sudo -iu deploy helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo -uroot helm list")),
            helm("sudo -uroot helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo -iuroot helm list")),
            helm("sudo -iuroot helm")
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo -Eu deploy kubectl get pods")),
            Some(KubeCtx::Kubectl(t("sudo -Eu deploy kubectl")))
        );
        assert_eq!(
            ctx_from_tokens(&t("sudo -Ei helm list")),
            helm("sudo -Ei helm")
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
        // an exported KUBECONFIG reaches later helm and kubectl commands
        let mut out = BTreeSet::new();
        ctx_from_op(
            &ShellOp::run(vec![
                "sh".into(),
                "-ec".into(),
                "helm version\nexport KUBECONFIG=/etc/k.yaml\nhelm list -n a -q | grep x\n\
                 sudo kubectl get ns; helm --kubeconfig /o status r; k3s kubectl get ns\n\
                 export KUBECONFIG=\"$OTHER\"; helm status r"
                    .into(),
            ]),
            &mut out,
        );
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec![
                KubeCtx::Helm(t("env KUBECONFIG=/etc/k.yaml helm")),
                KubeCtx::Helm(t("helm")),
                KubeCtx::Helm(t("helm --kubeconfig /o")),
                KubeCtx::Kubectl(t("k3s kubectl")),
                KubeCtx::Kubectl(t("sudo env KUBECONFIG=/etc/k.yaml kubectl")),
            ]
        );
        assert_eq!(sudo_prefix(&t("sudo -n sh -c x")), Some(t("sudo -n")));
        assert_eq!(sudo_prefix(&t("sudo -E -- ls -l")), Some(t("sudo -E")));
        assert_eq!(sudo_prefix(&t("sudo -u deploy ls")), None);
        assert_eq!(sudo_prefix(&t("sudo -iu deploy ls")), None);
        assert_eq!(sudo_prefix(&t("env A=1 sudo ls")), None);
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
