//! Extra components and built-in probes in the post-apply SBOM hook, over a
//! fake executor (no PATH changes, no network).

use async_trait::async_trait;
use infrazeug_api::sbom_hook::{run_hook_warnings, MachineSelector, SbomConfig};
use infrazeug_api::RunConfig;
use infrazeug_api::{MachineId, NodeId, SbomExtra as Extra};
use infrazeug_core::exec::OpExecutor;
use infrazeug_core::id::{GroupId, Tag};
use infrazeug_core::infra::Infra;
use infrazeug_core::machine::{Group, Lifecycle, Machine, MachineKind};
use infrazeug_core::node::NodeStatus;
use infrazeug_core::{RunReport, VarSet};
use infrazeug_emulate::ContainerRef;
use infrazeug_sbom::{cyclonedx, ComponentKind, Sbom, Store};
use infrazeug_shell::local::ExecOutput;
use infrazeug_shell::{Result as ShellResult, ShellError, ShellOp};
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

const K3S: &str = include_str!("../../infrazeug-sbom/tests/fixtures/k3s-version.txt");
const CTR: &str = include_str!("../../infrazeug-sbom/tests/fixtures/k3s-ctr-version.txt");

/// Debian host. Guarded probes answer from `programs` (program name to
/// `(exit code, stdout)`); a program not listed is not installed (exit 127).
struct ProbeExec {
    programs: HashMap<&'static str, (i32, &'static str)>,
    seen: Mutex<Vec<Vec<String>>>,
}

impl ProbeExec {
    fn new(programs: &[(&'static str, i32, &'static str)]) -> Self {
        Self {
            programs: programs.iter().map(|(p, c, o)| (*p, (*c, *o))).collect(),
            seen: Default::default(),
        }
    }
}

fn out(code: i32, stdout: &str) -> ExecOutput {
    ExecOutput {
        exit_code: code,
        stdout: stdout.as_bytes().to_vec(),
        stderr: if code == 0 {
            Vec::new()
        } else {
            b"boom".to_vec()
        },
    }
}

#[async_trait]
impl OpExecutor for ProbeExec {
    async fn execute(&self, _id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
        let ShellOp::Run { argv, .. } = op else {
            return Err(ShellError::Other("unexpected op".into()));
        };
        self.seen.lock().unwrap().push(argv.clone());
        // Skip launch wrappers to find the shell.
        let at = argv.iter().position(|a| a == "sh").unwrap_or(0);
        let argv = &argv[at..];
        if argv.get(2).is_some_and(|s| s.contains("command -v")) {
            // sh -c <script> sh <program> <args...>
            let prog = argv[4].as_str();
            let key = if prog == "k3s" && argv.get(5).map(String::as_str) == Some("ctr") {
                "k3s ctr"
            } else {
                prog
            };
            return Ok(match self.programs.get(key) {
                Some((c, o)) => out(*c, o),
                None => out(127, ""),
            });
        }
        match argv[0].as_str() {
            "sh" => Ok(out(0, "ID=debian\nVERSION_ID=\"12\"\n")),
            "dpkg-query" => Ok(out(0, "openssl\t3.0.11-1\tamd64\tii \n")),
            other => Err(ShellError::Other(format!("unexpected {other}"))),
        }
    }
}

fn machine(name: &str, groups: Vec<GroupId>, tags: Vec<Tag>) -> Machine {
    Machine {
        id: MachineId(Uuid::new_v4()),
        name: name.into(),
        kind: MachineKind::Container(ContainerRef::Prebuilt(
            infrazeug_emulate::ImageRef::docker_io("debian", "12"),
        )),
        vars: VarSet::new(),
        groups,
        tags,
        max_parallel_nodes: None,
        lifecycle: Lifecycle::Persistent,
        like: None,
        lazy: false,
    }
}

fn infra_of(machines: Vec<Machine>, groups: Vec<Group>) -> (Infra, RunReport) {
    let mut infra = Infra::new();
    for g in groups {
        infra = infra.add_group(g).unwrap();
    }
    let mut report = RunReport::default();
    for m in machines {
        report.entries.push(infrazeug_core::report::RunReportEntry {
            node_id: NodeId(Uuid::new_v4()),
            node_name: "n".into(),
            machine_id: m.id,
            status: NodeStatus::Changed,
            duration: Default::default(),
            message: None,
        });
        infra = infra.add_machine(m).unwrap();
    }
    (infra, report)
}

fn stored(root: &std::path::Path, machine: &str) -> Sbom {
    let store = Store::new(root);
    cyclonedx::parse(&store.load_latest(machine).unwrap().expect("snapshot")).unwrap()
}

fn cfg(root: &std::path::Path) -> SbomConfig {
    SbomConfig::default().store_root(root)
}

#[tokio::test]
async fn k3s_fixture_yields_k3s_with_nested_kubernetes_and_containerd() {
    let (infra, report) = infra_of(vec![machine("n1", vec![], vec![])], vec![]);
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[("k3s", 0, K3S), ("k3s ctr", 0, CTR)]);
    let (done, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg(root.path()), true).await;
    assert_eq!(done, ["n1"]);
    assert!(warnings.is_empty(), "{warnings:?}");
    let sbom = stored(root.path(), "n1");
    let apps: Vec<_> = sbom
        .components
        .iter()
        .filter(|c| c.kind == ComponentKind::Application)
        .collect();
    // Only k3s at top level; kubernetes and containerd are nested below it.
    assert_eq!(apps.len(), 1);
    let k3s = apps[0];
    assert_eq!(k3s.name, "k3s");
    assert_eq!(k3s.properties["infrazeug:osv:ecosystem"], "Go");
    let names: Vec<_> = k3s.children.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["containerd", "kubernetes"]);
    for c in &k3s.children {
        assert_eq!(c.properties["infrazeug:bundled-in"], "k3s");
        assert_eq!(c.properties["infrazeug:osv:ecosystem"], "Go");
    }
    assert_eq!(
        k3s.children[0].properties["infrazeug:osv:name"],
        "github.com/containerd/containerd"
    );
    assert_eq!(
        k3s.children[1].properties["infrazeug:osv:name"],
        "k8s.io/kubernetes"
    );
    assert!(sbom.components.iter().any(|c| c.name == "openssl"));
}

#[tokio::test]
async fn missing_binaries_are_silent() {
    let (infra, report) = infra_of(vec![machine("n1", vec![], vec![])], vec![]);
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[]);
    let c = cfg(root.path()).sbom_extra(
        MachineSelector::All,
        Extra::probe("php", ["php", "-v"], r"PHP (\d+\.\d+\.\d+)"),
    );
    let (done, warnings) = run_hook_warnings(&infra, &report, &exec, &c, true).await;
    assert_eq!(done, ["n1"]);
    assert!(warnings.is_empty(), "{warnings:?}");
    let sbom = stored(root.path(), "n1");
    assert!(sbom
        .components
        .iter()
        .all(|c| c.kind != ComponentKind::Application));
}

#[tokio::test]
async fn probe_failure_warns_and_leaves_component_out() {
    let (infra, report) = infra_of(vec![machine("n1", vec![], vec![])], vec![]);
    let root = tempfile::tempdir().unwrap();
    // rke2 exists but fails, helm prints junk, php prints nothing matching.
    let exec = ProbeExec::new(&[
        ("rke2", 1, ""),
        ("helm", 0, "Error: nope"),
        ("php", 0, "no version here"),
        ("k3s", 0, K3S),
        ("k3s ctr", 1, ""),
    ]);
    let c = cfg(root.path()).sbom_extra(
        MachineSelector::All,
        Extra::probe("php", ["php", "-v"], r"PHP (\d+\.\d+\.\d+)"),
    );
    let (done, warnings) = run_hook_warnings(&infra, &report, &exec, &c, true).await;
    assert_eq!(done, ["n1"], "apply-side result is unaffected");
    let msgs: Vec<&str> = warnings.iter().map(|(_, w)| w.as_str()).collect();
    assert!(
        msgs.iter()
            .any(|w| w.starts_with("probe rke2 failed: exit 1")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|w| w.starts_with("probe helm failed")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|w| w.contains("probe php failed")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|w| w.starts_with("probe k3s ctr failed")),
        "{msgs:?}"
    );
    assert!(warnings.iter().all(|(m, _)| m == "n1"));
    let sbom = stored(root.path(), "n1");
    let names: Vec<_> = sbom
        .components
        .iter()
        .filter(|c| c.kind == ComponentKind::Application)
        .map(|c| c.name.as_str())
        .collect();
    // k3s survives its failed ctr call, with kubernetes only.
    assert_eq!(names, ["k3s"]);
    let k3s = sbom.components.iter().find(|c| c.name == "k3s").unwrap();
    assert_eq!(k3s.children.len(), 1);
}

#[tokio::test]
async fn builtin_probes_can_be_turned_off() {
    let (infra, report) = infra_of(vec![machine("n1", vec![], vec![])], vec![]);
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[("k3s", 0, K3S)]);
    let c = cfg(root.path()).builtin_probes(false);
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &c, true).await;
    assert!(warnings.is_empty());
    assert!(exec
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|a| !a.iter().any(|t| t == "k3s")));
    assert!(stored(root.path(), "n1")
        .components
        .iter()
        .all(|c| c.kind != ComponentKind::Application));
    // Either layer can switch them off.
    assert!(!SbomConfig::default().merge(&c).builtin_probes);
    assert!(!c.merge(&SbomConfig::default()).builtin_probes);
}

#[tokio::test]
async fn selectors_by_name_group_and_tag() {
    let gid = GroupId(Uuid::new_v4());
    let web = Group {
        id: gid,
        name: "web".into(),
        vars: VarSet::new(),
    };
    let (infra, report) = infra_of(
        vec![
            machine("a", vec![gid], vec![]),
            machine("b", vec![], vec![Tag::new("role", "db")]),
            machine("c", vec![], vec![]),
        ],
        vec![web],
    );
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[]);
    let c = cfg(root.path())
        .builtin_probes(false)
        .sbom_extra(MachineSelector::name("c"), Extra::fixed("by-name", "1"))
        .sbom_extra(MachineSelector::group("web"), Extra::fixed("by-group", "2"))
        .sbom_extra(MachineSelector::tag("role=db"), Extra::fixed("by-tag", "3"))
        .sbom_extra(MachineSelector::tag("role"), Extra::fixed("by-key", "4"))
        .sbom_extra(MachineSelector::group("nope"), Extra::fixed("nowhere", "5"));
    let (done, warnings) = run_hook_warnings(&infra, &report, &exec, &c, true).await;
    assert_eq!(done.len(), 3);
    assert!(warnings.is_empty(), "{warnings:?}");
    let apps = |m: &str| -> Vec<String> {
        stored(root.path(), m)
            .components
            .into_iter()
            .filter(|c| c.kind == ComponentKind::Application)
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(apps("a"), ["by-group"]);
    assert_eq!(apps("b"), ["by-key", "by-tag"]);
    assert_eq!(apps("c"), ["by-name"]);
}

#[tokio::test]
async fn static_and_probe_extras_with_osv_mapping() {
    let (infra, report) = infra_of(vec![machine("n1", vec![], vec![])], vec![]);
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[("php", 0, "PHP 8.3.9 (cli) (built: Jul 2024)\n")]);
    let c = cfg(root.path())
        .builtin_probes(false)
        .sbom_extra(
            MachineSelector::All,
            Extra::fixed("vault", "1.15.0").osv("Go", "github.com/hashicorp/vault"),
        )
        .sbom_extra(
            MachineSelector::All,
            Extra::probe("php", ["php", "-v"], r"PHP (\d+\.\d+\.\d+)")
                .purl("pkg:generic/php@{version}")
                .cpe("cpe:2.3:a:php:php:{version}:*:*:*:*:*:*:*"),
        );
    run_hook_warnings(&infra, &report, &exec, &c, true).await;
    let sbom = stored(root.path(), "n1");
    let php = sbom.components.iter().find(|c| c.name == "php").unwrap();
    assert_eq!(php.version.as_deref(), Some("8.3.9"));
    assert_eq!(php.purl, "pkg:generic/php@8.3.9");
    assert_eq!(
        php.properties["infrazeug:cpe"],
        "cpe:2.3:a:php:php:8.3.9:*:*:*:*:*:*:*"
    );
    let vault = sbom.components.iter().find(|c| c.name == "vault").unwrap();
    assert_eq!(
        vault.properties["infrazeug:osv:name"],
        "github.com/hashicorp/vault"
    );
}

#[tokio::test]
async fn run_config_extras_merge_with_bundle_and_reach_the_hook() {
    let gid = GroupId(Uuid::new_v4());
    let web = Group {
        id: gid,
        name: "web".into(),
        vars: VarSet::new(),
    };
    let (infra, report) = infra_of(
        vec![
            machine("a", vec![gid], vec![]),
            machine("b", vec![], vec![Tag::new("role", "db")]),
            machine("c", vec![], vec![]),
        ],
        vec![web],
    );
    let root = tempfile::tempdir().unwrap();
    let run = RunConfig::new("t")
        .sbom_extra(MachineSelector::name("c"), Extra::fixed("by-name", "1"))
        .sbom_extra(MachineSelector::group("web"), Extra::fixed("by-group", "2"))
        .sbom_extra(MachineSelector::tag("role=db"), Extra::fixed("by-tag", "3"))
        .sbom_builtin_probes(false);
    let bundle =
        SbomConfig::default().sbom_extra(MachineSelector::All, Extra::fixed("from-bundle", "9"));
    let merged = bundle.merge(&run.sbom).store_root(root.path());
    assert_eq!(merged.extras.len(), 4);
    assert!(!merged.builtin_probes);

    let exec = ProbeExec::new(&[("k3s", 0, K3S)]);
    let (done, warnings) = run_hook_warnings(&infra, &report, &exec, &merged, true).await;
    assert_eq!(done.len(), 3);
    assert!(warnings.is_empty(), "{warnings:?}");
    let apps = |m: &str| -> Vec<String> {
        stored(root.path(), m)
            .components
            .into_iter()
            .filter(|c| c.kind == ComponentKind::Application)
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(apps("a"), ["by-group", "from-bundle"]);
    assert_eq!(apps("b"), ["by-tag", "from-bundle"]);
    assert_eq!(apps("c"), ["by-name", "from-bundle"]);
}

#[test]
fn extras_union_on_merge() {
    let a = SbomConfig::default().sbom_extra(MachineSelector::All, Extra::fixed("x", "1"));
    let b = SbomConfig::default()
        .sbom_extra(MachineSelector::All, Extra::fixed("x", "1"))
        .sbom_extra(MachineSelector::name("m"), Extra::fixed("y", "2"));
    assert_eq!(a.merge(&b).extras.len(), 2);
}

#[tokio::test]
async fn ctr_uses_the_sudo_wrapper_of_the_k3s_node() {
    use infrazeug_api::builder::InfraBuilder;
    use infrazeug_api::Targets;
    let m = machine("n1", vec![], vec![]);
    let nid = NodeId(Uuid::new_v4());
    let node = infrazeug_core::infra::shell_node(
        nid,
        "step",
        ShellOp::run(
            [
                "sudo", "-u", "root", "k3s", "kubectl", "apply", "-f", "a.yaml",
            ]
            .map(String::from)
            .to_vec(),
        ),
        Targets::Machine(m.id),
    );
    let infra = InfraBuilder::new()
        .machine(m.clone())
        .unwrap()
        .node(node)
        .unwrap()
        .build()
        .infra;
    let report = RunReport {
        entries: vec![infrazeug_core::report::RunReportEntry {
            node_id: nid,
            node_name: "n".into(),
            machine_id: m.id,
            status: NodeStatus::Changed,
            duration: Default::default(),
            message: None,
        }],
    };
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[("k3s", 0, K3S), ("k3s ctr", 0, CTR)]);
    run_hook_warnings(&infra, &report, &exec, &cfg(root.path()), true).await;
    let seen = exec.seen.lock().unwrap();
    let ctr = seen
        .iter()
        .find(|a| a.iter().any(|t| t == "ctr"))
        .expect("ctr call");
    assert_eq!(&ctr[..3], ["sudo", "-u", "root"], "{ctr:?}");
    let version = seen
        .iter()
        .find(|a| a.last().map(String::as_str) == Some("--version") && a.iter().any(|t| t == "k3s"))
        .unwrap();
    assert_eq!(version[0], "sh", "plain version call needs no wrapper");
}

#[tokio::test]
async fn ctr_falls_back_to_the_sudo_of_other_nodes_on_the_machine() {
    use infrazeug_api::builder::InfraBuilder;
    use infrazeug_api::Targets;
    let m = machine("agent", vec![], vec![]);
    let nid = NodeId(Uuid::new_v4());
    let node = infrazeug_core::infra::shell_node(
        nid,
        "step",
        ShellOp::run(
            ["sudo", "-n", "sh", "-c", "true"]
                .map(String::from)
                .to_vec(),
        ),
        Targets::Machine(m.id),
    );
    let infra = InfraBuilder::new()
        .machine(m.clone())
        .unwrap()
        .node(node)
        .unwrap()
        .build()
        .infra;
    let report = RunReport {
        entries: vec![infrazeug_core::report::RunReportEntry {
            node_id: nid,
            node_name: "n".into(),
            machine_id: m.id,
            status: NodeStatus::Changed,
            duration: Default::default(),
            message: None,
        }],
    };
    let root = tempfile::tempdir().unwrap();
    let exec = ProbeExec::new(&[("k3s", 0, K3S), ("k3s ctr", 0, CTR)]);
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg(root.path()), true).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    let seen = exec.seen.lock().unwrap();
    let ctr = seen
        .iter()
        .find(|a| a.iter().any(|t| t == "ctr"))
        .expect("ctr call");
    assert_eq!(&ctr[..3], ["sudo", "-n", "sh"], "{ctr:?}");
    let k3s = stored(root.path(), "agent")
        .components
        .into_iter()
        .find(|c| c.name == "k3s")
        .unwrap();
    assert!(k3s.children.iter().any(|c| c.name == "containerd"));
}
