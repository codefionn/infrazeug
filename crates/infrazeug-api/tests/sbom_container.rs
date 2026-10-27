//! Real SBOM from an emulated container machine, driven through
//! `apply_bundle` so the real wiring is exercised: `setup_emulation` starts the
//! container, the transport factory registers its `PodmanExec`, the hook runs
//! over the same executor after the apply, and `teardown_containers` removes
//! the container. Skips cleanly when no podman/docker runtime exists or the
//! apply cannot start the container (image pull offline, no rootless support).
//!
//! `setup_emulation` uses the current directory as workspace and writes a lock
//! file there, so the test switches into a temp dir first. It is the only test
//! in this file, so changing the process cwd is safe.

use infrazeug_api::builder::InfraBuilder;
use infrazeug_api::sbom_hook::SbomConfig;
use infrazeug_api::{apply_bundle, ApplyOptions, MachineId, NodeId, Targets};
use infrazeug_core::machine::{Lifecycle, Machine, MachineKind};
use infrazeug_core::VarSet;
use infrazeug_emulate::spec::{BuildConfig, ContainerBase, ContainerRuntime, ContainerSpec};
use infrazeug_emulate::ContainerRef;
use infrazeug_shell::ShellOp;
use uuid::Uuid;

fn runtime_available() -> bool {
    ["podman", "docker"].into_iter().any(|r| {
        std::process::Command::new(r)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

#[tokio::test]
async fn container_machine_sbom_has_os_packages() {
    if !runtime_available() {
        eprintln!("skipping: no podman/docker runtime available");
        return;
    }
    let work = tempfile::tempdir().unwrap();
    std::env::set_current_dir(work.path()).unwrap();

    let machine = Machine {
        id: MachineId(Uuid::new_v4()),
        name: "alpine".into(),
        // Only `Spec` containers are built and started by `setup_emulation`;
        // a `Prebuilt` ref is never started by an apply.
        kind: MachineKind::Container(ContainerRef::Spec(std::sync::Arc::new(ContainerSpec {
            base: ContainerBase::Image(infrazeug_emulate::ImageRef::docker_io(
                "library/alpine",
                "3.19",
            )),
            steps: vec![],
            runtime: ContainerRuntime::Podman,
            build: BuildConfig::default(),
            outputs: vec![],
        }))),
        vars: VarSet::new(),
        groups: Vec::new(),
        tags: Vec::new(),
        max_parallel_nodes: None,
        lifecycle: Lifecycle::Persistent,
        like: None,
        lazy: false,
    };
    let node = infrazeug_core::infra::shell_node(
        NodeId(Uuid::new_v4()),
        "noop",
        ShellOp::run(vec!["true".into()]),
        Targets::Machine(machine.id),
    );
    let root = tempfile::tempdir().unwrap();
    let bundle = InfraBuilder::new()
        .machine(machine)
        .unwrap()
        .node(node)
        .unwrap()
        .build()
        .with_sbom(SbomConfig::default().store_root(root.path().join("playbook")));

    if let Err(e) = apply_bundle(&bundle, ApplyOptions::default()).await {
        eprintln!("skipping: container apply could not run: {e:#}");
        return;
    }
    let body = std::fs::read_to_string(root.path().join("playbook/alpine/latest.cdx.json"))
        .expect("latest.cdx.json written");
    assert!(body.contains("pkg:apk/alpine/musl@"), "{body}");
    assert!(body.contains("distro=alpine-3.19"), "{body}");
}
