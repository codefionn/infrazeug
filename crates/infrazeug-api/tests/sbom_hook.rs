//! Post-apply SBOM hook: skip switches, failure isolation, stored output.
//!
//! The apply-level tests put a fake `kubectl` first on PATH and run a Local
//! machine, so the collected content does not depend on the host distro. They
//! mutate PATH/env, so everything runs inside one sequential test.

use async_trait::async_trait;
use infrazeug_api::builder::{self, InfraBuilder};
use infrazeug_api::sbom_hook::{run_hook_warnings, run_hook_warnings_to, SbomConfig, SBOM_ENV};
use infrazeug_api::{
    apply_bundle, test_infra, ApplyOptions, MachineId, NodeId, PlaybookBundle, Targets, TestOptions,
};
use infrazeug_core::exec::OpExecutor;
use infrazeug_core::infra::Infra;
use infrazeug_core::machine::{Lifecycle, Machine, MachineKind};
use infrazeug_core::node::NodeStatus;
use infrazeug_core::{RunReport, VarSet};
use infrazeug_emulate::ContainerRef;
use infrazeug_shell::local::ExecOutput;
use infrazeug_shell::{Result as ShellResult, ShellError, ShellOp};
use std::path::Path;
use uuid::Uuid;

const PODS: &str = r#"{"items":[{"metadata":{"namespace":"default","name":"web"},"spec":{"containers":[{"name":"c","image":"docker.io/library/nginx:1.25"}]},"status":{"containerStatuses":[{"name":"c","image":"docker.io/library/nginx:1.25","imageID":"docker.io/library/nginx@sha256:0000000000000000000000000000000000000000000000000000000000000001"}]}}]}"#;

fn install_fake_kubectl(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("kubectl");
    std::fs::write(&p, format!("#!/bin/sh\ncat <<'EOF'\n{PODS}\nEOF\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn local_bundle(op: Vec<&str>) -> PlaybookBundle {
    let id = MachineId(Uuid::new_v4());
    let node = infrazeug_core::infra::shell_node(
        NodeId(Uuid::new_v4()),
        "step",
        ShellOp::run(op.into_iter().map(String::from).collect()),
        Targets::Machine(id),
    );
    InfraBuilder::new()
        .machine(builder::local(id, "box"))
        .unwrap()
        .node(node)
        .unwrap()
        .build()
}

fn latest(root: &Path) -> std::path::PathBuf {
    root.join("box/latest.cdx.json")
}

async fn apply(b: &PlaybookBundle, opts: ApplyOptions) -> anyhow::Result<RunReport> {
    apply_bundle(b, opts).await
}

#[tokio::test]
async fn hook_switches_and_outputs() {
    let tools = tempfile::tempdir().unwrap();
    install_fake_kubectl(tools.path());
    let old_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{old_path}", tools.path().display()));
    std::env::remove_var(SBOM_ENV);

    let node = vec!["kubectl", "version"];

    // Local machines are skipped unless opted in.
    let root = tempfile::tempdir().unwrap();
    let b = local_bundle(node.clone()).with_sbom(SbomConfig::default().store_root(root.path()));
    apply(&b, ApplyOptions::default()).await.unwrap();
    assert!(!latest(root.path()).exists(), "local must be opt-in");

    // Opted in: a real apply stores a CycloneDX file with the cluster image.
    let sbom = SbomConfig::default()
        .include_local("box")
        .store_root(root.path());
    let b = local_bundle(node.clone()).with_sbom(sbom.clone());
    apply(&b, ApplyOptions::default()).await.unwrap();
    let body = std::fs::read_to_string(latest(root.path())).unwrap();
    assert!(body.contains("\"bomFormat\": \"CycloneDX\""), "{body}");
    assert!(body.contains("nginx"), "{body}");

    // Excluded wins over include_local.
    let root2 = tempfile::tempdir().unwrap();
    let ex = sbom.clone().exclude("box").store_root(root2.path());
    apply(
        &local_bundle(node.clone()).with_sbom(ex),
        ApplyOptions::default(),
    )
    .await
    .unwrap();
    assert!(!latest(root2.path()).exists());

    // --no-sbom, builder switch and INFRAZEUG_SBOM=0 all skip.
    let root3 = tempfile::tempdir().unwrap();
    let cfg = sbom.clone().store_root(root3.path());
    let b = local_bundle(node.clone()).with_sbom(cfg.clone());
    apply(
        &b,
        ApplyOptions {
            no_sbom: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!latest(root3.path()).exists(), "--no-sbom");
    apply(
        &local_bundle(node.clone()).with_sbom(cfg.clone().disabled()),
        ApplyOptions::default(),
    )
    .await
    .unwrap();
    assert!(!latest(root3.path()).exists(), "builder switch");
    std::env::set_var(SBOM_ENV, "0");
    apply(&b, ApplyOptions::default()).await.unwrap();
    assert!(!latest(root3.path()).exists(), "INFRAZEUG_SBOM=0");
    std::env::remove_var(SBOM_ENV);

    // Never on --dry-run or test.
    apply(
        &b,
        ApplyOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    test_infra(&b, TestOptions::default()).await.ok();
    assert!(!latest(root3.path()).exists(), "dry-run/test");

    // Never after a failed apply.
    let mut bad = local_bundle(vec!["false"]);
    bad.sbom = cfg.clone();
    apply(&bad, ApplyOptions::default()).await.ok();
    assert!(!latest(root3.path()).exists(), "failed apply");

    // Collection failure is a warning: apply still succeeds, nothing stored.
    let root4 = tempfile::tempdir().unwrap();
    std::fs::remove_file(tools.path().join("kubectl")).unwrap();
    let b = local_bundle(vec!["true", "kubectl"]).with_sbom(sbom.clone().store_root(root4.path()));
    // `true kubectl` is not a kubectl node (kubectl is only an argument), so the
    // cluster side is never queried. Warnings are not visible through
    // `apply_bundle`; they are asserted in the executor-level tests below.
    let r = apply(&b, ApplyOptions::default()).await;
    assert!(r.is_ok(), "apply must succeed despite collection trouble");

    // Repo copy: written to the configured dir and byte-identical on re-apply.
    install_fake_kubectl(tools.path());
    let root5 = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let cfg = sbom.store_root(root5.path());
    let b = local_bundle(node);
    let b = b.with_sbom(cfg);
    let opts = || ApplyOptions {
        sbom_repo: Some(repo.path().to_path_buf()),
        ..Default::default()
    };
    apply(&b, opts()).await.unwrap();
    let first = std::fs::read(repo.path().join("box.cdx.json")).unwrap();
    assert!(!String::from_utf8_lossy(&first).contains("timestamp"));
    apply(&b, opts()).await.unwrap();
    let second = std::fs::read(repo.path().join("box.cdx.json")).unwrap();
    assert_eq!(first, second);

    std::env::set_var("PATH", old_path);
}

/// A guarded probe command (`sh -c 'command -v "$1" ...' sh <program> ...`).
fn probe_program(argv: &[String]) -> Option<&str> {
    (argv.first().map(String::as_str) == Some("sh")
        && argv.get(2).is_some_and(|s| s.contains("command -v")))
    .then(|| argv.get(4).map(String::as_str))
    .flatten()
}

fn exit(code: i32, stdout: &str) -> ExecOutput {
    ExecOutput {
        exit_code: code,
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

/// Fake executor: Debian host answers; machines in `broken` always error.
struct FakeExec {
    broken: Vec<MachineId>,
}

#[async_trait]
impl OpExecutor for FakeExec {
    async fn execute(&self, id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
        if self.broken.contains(&id) {
            return Err(ShellError::Other("connection refused".into()));
        }
        let ShellOp::Run { argv, .. } = op else {
            return Err(ShellError::Other("unexpected op".into()));
        };
        if probe_program(argv).is_some() {
            return Ok(exit(127, ""));
        }
        let out = match argv[0].as_str() {
            "sh" => "ID=debian\nVERSION_ID=\"12\"\n",
            "dpkg-query" => "openssl\t3.0.11-1\tamd64\tii \n",
            other => return Err(ShellError::Other(format!("unexpected {other}"))),
        };
        Ok(ExecOutput {
            exit_code: 0,
            stdout: out.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }
}

fn container(name: &str) -> Machine {
    Machine {
        id: MachineId(Uuid::new_v4()),
        name: name.into(),
        kind: MachineKind::Container(ContainerRef::Prebuilt(
            infrazeug_emulate::ImageRef::docker_io("debian", "12"),
        )),
        vars: VarSet::new(),
        groups: Vec::new(),
        tags: Vec::new(),
        max_parallel_nodes: None,
        lifecycle: Lifecycle::Persistent,
        like: None,
        lazy: false,
    }
}

#[tokio::test]
async fn one_failing_host_does_not_block_others() {
    let (good, bad) = (container("good"), container("bad"));
    let infra = Infra::new()
        .add_machine(good.clone())
        .unwrap()
        .add_machine(bad.clone())
        .unwrap();
    let mut report = RunReport::default();
    for m in [&good, &bad] {
        report.entries.push(infrazeug_core::report::RunReportEntry {
            node_id: NodeId(Uuid::new_v4()),
            node_name: "n".into(),
            machine_id: m.id,
            status: NodeStatus::Changed,
            duration: Default::default(),
            message: None,
        });
    }
    let root = tempfile::tempdir().unwrap();
    let cfg = SbomConfig::default().store_root(root.path());
    let exec = FakeExec {
        broken: vec![bad.id],
    };
    let (stored, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg, false).await;
    assert_eq!(stored, ["good"]);
    assert!(warnings.iter().any(|(m, _)| m == "bad"), "{warnings:?}");
    assert!(!warnings.iter().any(|(m, _)| m == "good"));
    let body = std::fs::read_to_string(root.path().join("good/latest.cdx.json")).unwrap();
    assert!(body.contains("pkg:deb/debian/openssl@3.0.11-1?arch=amd64&distro=debian-12"));
    assert!(!root.path().join("bad").exists());
}

/// Records every argv; answers like [`FakeExec`] but `kubectl` fails.
struct RecExec {
    seen: std::sync::Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl OpExecutor for RecExec {
    async fn execute(&self, id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
        if let ShellOp::Run { argv, .. } = op {
            if probe_program(argv).is_some() {
                return Ok(exit(127, ""));
            }
            if argv
                .iter()
                .take(6)
                .any(|a| matches!(a.as_str(), "kubectl" | "k3s" | "helm"))
            {
                self.seen.lock().unwrap().push(argv.clone());
                return Ok(ExecOutput {
                    exit_code: 1,
                    stdout: Vec::new(),
                    stderr: b"connection refused".to_vec(),
                });
            }
        }
        FakeExec { broken: vec![] }.execute(id, op).await
    }
}

fn hook_inputs(nodes: Vec<Vec<&str>>) -> (Infra, RunReport) {
    let m = container("host");
    let mut b = InfraBuilder::new().machine(m.clone()).unwrap();
    let mut report = RunReport::default();
    for argv in nodes {
        let nid = NodeId(Uuid::new_v4());
        let node = infrazeug_core::infra::shell_node(
            nid,
            "step",
            ShellOp::run(argv.into_iter().map(String::from).collect()),
            Targets::Machine(m.id),
        );
        b = b.node(node).unwrap();
        report.entries.push(infrazeug_core::report::RunReportEntry {
            node_id: nid,
            node_name: "n".into(),
            machine_id: m.id,
            status: NodeStatus::Changed,
            duration: Default::default(),
            message: None,
        });
    }
    (b.build().infra, report)
}

#[tokio::test]
async fn helm_install_is_not_a_cluster_node_but_real_kubectl_is() {
    let root = tempfile::tempdir().unwrap();
    let cfg = SbomConfig::default().store_root(root.path());

    let (infra, report) = hook_inputs(vec![vec!["apt-get", "install", "-y", "helm"]]);
    let exec = RecExec {
        seen: Default::default(),
    };
    let (stored, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg, false).await;
    assert_eq!(stored, ["host"]);
    assert!(exec.seen.lock().unwrap().is_empty(), "no cluster query");
    assert!(warnings.is_empty(), "{warnings:?}");

    let (infra, report) = hook_inputs(vec![vec![
        "k3s",
        "kubectl",
        "--kubeconfig",
        "/k/c",
        "--server",
        "https://s:6443",
        "-n",
        "x",
        "apply",
        "-f",
        "a.yaml",
    ]]);
    let exec = RecExec {
        seen: Default::default(),
    };
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg, false).await;
    let seen = exec.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let cmd = seen[0].join(" ");
    assert!(
        cmd.starts_with("k3s kubectl --kubeconfig /k/c --server https://s:6443 "),
        "{cmd}"
    );
    assert!(!cmd.contains("-n x"), "{cmd}");
    assert!(
        warnings
            .iter()
            .any(|(m, w)| m == "host" && w.contains("kubectl get pods failed")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn suppressed_warnings_are_returned_not_printed() {
    let root = tempfile::tempdir().unwrap();
    let cfg = SbomConfig::default().store_root(root.path());
    let inputs = || hook_inputs(vec![vec!["kubectl", "apply", "-f", "a.yaml"]]);
    let exec = || RecExec {
        seen: Default::default(),
    };

    let (infra, report) = inputs();
    let mut quiet = Vec::new();
    let (_, warnings) =
        run_hook_warnings_to(&infra, &report, &exec(), &cfg, true, &mut quiet).await;
    assert!(
        warnings
            .iter()
            .any(|(_, w)| w.contains("kubectl get pods failed")),
        "{warnings:?}"
    );
    assert!(quiet.is_empty(), "{}", String::from_utf8_lossy(&quiet));

    let (infra, report) = inputs();
    let mut loud = Vec::new();
    let (_, warnings) =
        run_hook_warnings_to(&infra, &report, &exec(), &cfg, false, &mut loud).await;
    let text = String::from_utf8(loud).unwrap();
    assert!(!warnings.is_empty());
    for (machine, msg) in &warnings {
        assert!(
            text.contains(&format!("warning: sbom: {machine}: {msg}\n")),
            "{text}"
        );
    }
}

#[tokio::test]
async fn env_and_sudo_wrappers_reach_the_collection_command() {
    let root = tempfile::tempdir().unwrap();
    let cfg = SbomConfig::default().store_root(root.path());
    let (infra, report) = hook_inputs(vec![vec![
        "env",
        "KUBECONFIG=/k",
        "kubectl",
        "apply",
        "-f",
        "a.yaml",
    ]]);
    let exec = RecExec {
        seen: Default::default(),
    };
    run_hook_warnings(&infra, &report, &exec, &cfg, true).await;
    let seen = exec.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0]
            .join(" ")
            .starts_with("env KUBECONFIG=/k kubectl get pods"),
        "{seen:?}"
    );
}
