//! Real SBOM from an emulated container machine. Real applies never start
//! container machines (only test/emulate-first do), so the container is started
//! by hand and the hook runs over a `PodmanExec` backed executor, as the
//! transport would. Skips cleanly when no podman/docker runtime exists or the
//! container cannot start (same gating as
//! `infrazeug-emulate-oci/tests/container_template.rs`).

use async_trait::async_trait;
use infrazeug_api::sbom_hook::{run_hook, SbomConfig};
use infrazeug_api::{MachineId, NodeId};
use infrazeug_core::exec::OpExecutor;
use infrazeug_core::infra::Infra;
use infrazeug_core::machine::{Lifecycle, Machine, MachineKind};
use infrazeug_core::node::NodeStatus;
use infrazeug_core::report::RunReportEntry;
use infrazeug_core::{RunReport, VarSet};
use infrazeug_emulate::ContainerRef;
use infrazeug_emulate_oci::PodmanExec;
use infrazeug_shell::local::ExecOutput;
use infrazeug_shell::{Result as ShellResult, ShellOp};
use uuid::Uuid;

struct ContainerExecutor(PodmanExec);

#[async_trait]
impl OpExecutor for ContainerExecutor {
    async fn execute(&self, _id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
        self.0.execute(op).await
    }
}

fn runtime() -> Option<&'static str> {
    ["podman", "docker"].into_iter().find(|r| {
        std::process::Command::new(r)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

#[tokio::test]
async fn container_machine_sbom_has_os_packages() {
    let Some(rt) = runtime() else {
        eprintln!("skipping: no podman/docker runtime available");
        return;
    };
    let name = format!("izg-sbom-test-{}", Uuid::new_v4());
    let image = "docker.io/library/alpine:3.19";
    let start = std::process::Command::new(rt)
        .args(["run", "-d", "--rm", "--name", &name, image, "sleep", "120"])
        .output()
        .expect("spawn runtime");
    if !start.status.success() {
        eprintln!(
            "skipping: could not start container: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        return;
    }

    let machine = Machine {
        id: MachineId(Uuid::new_v4()),
        name: "alpine".into(),
        kind: MachineKind::Container(ContainerRef::Prebuilt(
            infrazeug_emulate::ImageRef::docker_io("alpine", "3.19"),
        )),
        vars: VarSet::new(),
        groups: Vec::new(),
        tags: Vec::new(),
        max_parallel_nodes: None,
        lifecycle: Lifecycle::Persistent,
        like: None,
        lazy: false,
    };
    let infra = Infra::new().add_machine(machine.clone()).unwrap();
    let mut report = RunReport::default();
    report.entries.push(RunReportEntry {
        node_id: NodeId(Uuid::new_v4()),
        node_name: "noop".into(),
        machine_id: machine.id,
        status: NodeStatus::Changed,
        duration: Default::default(),
        message: None,
    });
    let root = tempfile::tempdir().unwrap();
    let cfg = SbomConfig::default().store_root(root.path().join("playbook"));
    let exec = ContainerExecutor(PodmanExec {
        runtime: rt.to_string(),
        container: name.clone(),
    });

    let stored = run_hook(&infra, &report, &exec, &cfg).await;

    let _ = std::process::Command::new(rt)
        .args(["rm", "-f", &name])
        .output();
    assert_eq!(stored, ["alpine"]);
    let body = std::fs::read_to_string(root.path().join("playbook/alpine/latest.cdx.json"))
        .expect("latest.cdx.json written");
    assert!(body.contains("pkg:apk/alpine/musl@"), "{body}");
    assert!(body.contains("distro=alpine-3.19"), "{body}");
}
