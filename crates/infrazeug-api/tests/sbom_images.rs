//! Image content scan in the post-apply SBOM hook, over a fake executor that
//! answers the scan script like a node with containerd would. No real
//! containerd, no network.

use async_trait::async_trait;
use infrazeug_api::builder::InfraBuilder;
use infrazeug_api::sbom_hook::{run_hook_warnings, SbomConfig};
use infrazeug_api::{MachineId, NodeId, RunConfig, Targets};
use infrazeug_core::exec::OpExecutor;
use infrazeug_core::infra::Infra;
use infrazeug_core::machine::{Lifecycle, Machine, MachineKind};
use infrazeug_core::node::NodeStatus;
use infrazeug_core::{RunReport, VarSet};
use infrazeug_emulate::ContainerRef;
use infrazeug_sbom::commands::IMAGE_SCAN_SCRIPT;
use infrazeug_sbom::{cyclonedx, Component, ComponentKind, Sbom, Store};
use infrazeug_shell::local::ExecOutput;
use infrazeug_shell::{Result as ShellResult, ShellError, ShellOp};
use std::sync::Mutex;
use uuid::Uuid;

const DPKG_STATUS: &str = include_str!("../../infrazeug-sbom/tests/fixtures/dpkg-status.txt");
const COMPOSER: &str = include_str!("../../infrazeug-sbom/tests/fixtures/composer.lock");

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

/// One pod per `(image, digest-byte, namespace, labels-json)`.
fn pods(items: &[(&str, Option<u8>, &str, &str)]) -> String {
    let pods: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, (image, d, ns, labels))| {
            let status = match d {
                Some(d) => format!(
                    r#","status":{{"containerStatuses":[{{"name":"c","imageID":"{image}@{}"}}]}}"#,
                    digest(*d)
                ),
                None => String::new(),
            };
            format!(
                r#"{{"metadata":{{"namespace":"{ns}","name":"p{i}","labels":{labels}}},"spec":{{"containers":[{{"name":"c","image":"{image}"}}]}}{status}}}"#
            )
        })
        .collect();
    format!(r#"{{"items":[{}]}}"#, pods.join(","))
}

/// Scan output for a Debian image with PHP and a composer.lock.
fn php_scan(nonce: &str) -> String {
    let crictl = r#"{"info":{"imageSpec":{"config":{"Env":["PHP_VERSION=8.2.18"]}}}}"#;
    format!(
        "@@infrazeug:{nonce}:os-release@@\nID=debian\nVERSION_ID=\"12\"\n\n\
         @@infrazeug:{nonce}:dpkg-status@@\n{DPKG_STATUS}\n\
         @@infrazeug:{nonce}:crictl@@\n{crictl}\n\
         @@infrazeug:{nonce}:lock:/var/www/html/composer.lock@@\n{COMPOSER}\n\
         @@infrazeug:{nonce}:done@@\n"
    )
}

#[derive(Clone, Copy)]
enum Reply {
    Php,
    Exit(i32),
}

/// Debian host with kubectl and helm output; scan calls are recorded and
/// answered per image ref (matched by substring), default `Php`.
struct Node {
    pods: String,
    helm: String,
    replies: Vec<(&'static str, Reply)>,
    scans: Mutex<Vec<Vec<String>>>,
    others: Mutex<Vec<Vec<String>>>,
}

impl Node {
    fn new(pods: String) -> Self {
        Self {
            pods,
            helm: "[]".into(),
            replies: Vec::new(),
            scans: Default::default(),
            others: Default::default(),
        }
    }

    fn scan_count(&self) -> usize {
        self.scans.lock().unwrap().len()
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
impl OpExecutor for Node {
    async fn execute(&self, _id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
        let ShellOp::Run { argv, .. } = op else {
            return Err(ShellError::Other("unexpected op".into()));
        };
        if let Some(at) = argv.iter().position(|a| a == IMAGE_SCAN_SCRIPT) {
            self.scans.lock().unwrap().push(argv.clone());
            // sh -c <script> sh <nonce> <refs...>
            let nonce = &argv[at + 2];
            let refs = argv[at + 3..].join(" ");
            let reply = self
                .replies
                .iter()
                .find(|(k, _)| refs.contains(k))
                .map(|(_, r)| *r)
                .unwrap_or(Reply::Php);
            return Ok(match reply {
                Reply::Php => out(0, &php_scan(nonce)),
                Reply::Exit(c) => out(c, ""),
            });
        }
        self.others.lock().unwrap().push(argv.clone());
        let at = argv.iter().position(|a| a == "sh").unwrap_or(0);
        if argv[at..].get(2).is_some_and(|s| s.contains("command -v")) {
            return Ok(out(127, ""));
        }
        let prog = argv
            .iter()
            .find(|a| matches!(a.as_str(), "kubectl" | "helm" | "dpkg-query" | "sh"))
            .map(String::as_str);
        match prog {
            Some("kubectl") => Ok(out(0, &self.pods)),
            Some("helm") => Ok(out(0, &self.helm)),
            Some("dpkg-query") => Ok(out(0, "openssl\t3.0.11-1\tamd64\tii \n")),
            Some("sh") => Ok(out(0, "ID=debian\nVERSION_ID=\"12\"\n")),
            _ => Err(ShellError::Other(format!("unexpected {argv:?}"))),
        }
    }
}

fn host() -> Machine {
    Machine {
        id: MachineId(Uuid::new_v4()),
        name: "node1".into(),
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

/// One shell node per argv, all on one machine, all reported changed.
fn inputs(nodes: Vec<Vec<&str>>) -> (Infra, RunReport) {
    let m = host();
    let mut b = InfraBuilder::new().machine(m.clone()).unwrap();
    let mut report = RunReport::default();
    for (i, argv) in nodes.into_iter().enumerate() {
        let nid = NodeId(Uuid::new_v4());
        let node = infrazeug_core::infra::shell_node(
            nid,
            format!("step{i}"),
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

struct Dirs {
    store: tempfile::TempDir,
    cache: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self {
            store: tempfile::tempdir().unwrap(),
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn cfg(&self) -> SbomConfig {
        SbomConfig::default()
            .store_root(self.store.path())
            .image_cache_dir(self.cache.path())
    }

    fn sbom(&self) -> Sbom {
        let store = Store::new(self.store.path());
        cyclonedx::parse(&store.load_latest("node1").unwrap().expect("snapshot")).unwrap()
    }
}

fn images(s: &Sbom) -> Vec<&Component> {
    s.components
        .iter()
        .filter(|c| c.kind == ComponentKind::ContainerImage)
        .collect()
}

const KUBECTL: [&str; 3] = ["kubectl", "apply", "-f"];

fn kubectl_node() -> Vec<Vec<&'static str>> {
    vec![vec![KUBECTL[0], KUBECTL[1], KUBECTL[2], "a.yaml"]]
}

#[tokio::test]
async fn php_image_gets_packages_runtime_and_composer_children() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let exec = Node::new(pods(&[("docker.io/library/php:8.2", Some(1), "web", "{}")]));
    let (stored, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert_eq!(stored, ["node1"]);
    assert!(warnings.is_empty(), "{warnings:?}");

    let sbom = d.sbom();
    let imgs = images(&sbom);
    assert_eq!(imgs.len(), 1);
    let img = imgs[0];
    assert_eq!(img.properties["infrazeug:distro"], "debian-12");
    let kids: Vec<&Component> = img.children.iter().collect();
    let by = |n: &str| kids.iter().find(|c| c.name == n).copied().unwrap();

    let ssl = by("libssl3");
    assert_eq!(ssl.kind, ComponentKind::OsPackage);
    assert_eq!(ssl.properties["infrazeug:source-name"], "openssl");
    assert_eq!(
        ssl.properties["infrazeug:source-version"],
        "3.0.11-1~deb12u2"
    );

    let php = by("php");
    assert_eq!(php.purl, "pkg:generic/php@8.2.18");
    assert_eq!(
        php.properties["infrazeug:cpe"],
        "cpe:2.3:a:php:php:8.2.18:*:*:*:*:*:*:*"
    );
    let sf = by("symfony/http-foundation");
    assert_eq!(sf.purl, "pkg:composer/symfony/http-foundation@6.4.1");
    assert_eq!(sf.properties["infrazeug:osv:ecosystem"], "Packagist");

    // The host's own package is still a top-level component.
    assert!(sbom.components.iter().any(|c| c.name == "openssl"));
}

#[tokio::test]
async fn scan_runs_behind_the_cluster_wrappers_and_script_is_read_only() {
    let d = Dirs::new();
    let (infra, report) = inputs(vec![vec![
        "sudo",
        "env",
        "KUBECONFIG=/k",
        "kubectl",
        "apply",
        "-f",
        "a.yaml",
    ]]);
    let exec = Node::new(pods(&[("docker.io/library/php:8.2", Some(1), "web", "{}")]));
    run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    let scans = exec.scans.lock().unwrap();
    assert_eq!(scans.len(), 1);
    let argv = &scans[0];
    assert_eq!(argv[..4], ["sudo", "env", "KUBECONFIG=/k", "sh"]);
    assert_eq!(argv[4], "-c");
    let script = &argv[5];
    assert!(script.contains("images mount") && !script.contains("--rw"));
    assert!(script.contains("trap cleanup EXIT"));
    // Candidate refs: tag first, then digest.
    assert_eq!(argv[8], "docker.io/library/php:8.2");
    assert_eq!(argv[9], format!("docker.io/library/php@{}", digest(1)));
}

#[tokio::test]
async fn second_apply_hits_the_digest_cache_and_skips_the_scan() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let exec = Node::new(pods(&[
        ("docker.io/library/php:8.2", Some(1), "web", "{}"),
        ("docker.io/library/busybox:1", None, "web", "{}"),
    ]));
    run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert_eq!(exec.scan_count(), 2);
    assert!(d.cache.path().join(format!("{}.json", digest(1))).exists());
    assert_eq!(std::fs::read_dir(d.cache.path()).unwrap().count(), 1);

    run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    // php came from the cache; busybox has no digest and is scanned again.
    assert_eq!(exec.scan_count(), 3);
    let sbom = d.sbom();
    let php = images(&sbom)
        .into_iter()
        .find(|c| c.name.ends_with("/php"))
        .unwrap();
    assert!(php.children.iter().any(|c| c.name == "php"));
}

#[tokio::test]
async fn limit_caps_uncached_scans_with_a_warning() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let items: Vec<(String, u8)> = (1..=5)
        .map(|i| (format!("ghcr.io/o/img{i}:1"), i))
        .collect();
    let refs: Vec<(&str, Option<u8>, &str, &str)> = items
        .iter()
        .map(|(n, i)| (n.as_str(), Some(*i), "web", "{}"))
        .collect();
    let exec = Node::new(pods(&refs));
    let cfg = d.cfg().sbom_image_scan_limit(3);
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg, true).await;
    assert_eq!(exec.scan_count(), 3);
    let w: Vec<&str> = warnings.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("image scan limit reached; 2 images unchecked"),
        "{w:?}"
    );

    let sbom = d.sbom();
    let unchecked = images(&sbom)
        .into_iter()
        .filter(|c| c.properties.contains_key("infrazeug:image-unchecked"))
        .count();
    assert_eq!(unchecked, 2);

    // Cached digests do not count against the limit: the next apply scans
    // the two that are missing.
    run_hook_warnings(&infra, &report, &exec, &cfg, true).await;
    assert_eq!(exec.scan_count(), 5);
}

#[tokio::test]
async fn the_default_limit_is_fifty() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let items: Vec<String> = (0..52).map(|i| format!("ghcr.io/o/img{i:02}:1")).collect();
    let refs: Vec<(&str, Option<u8>, &str, &str)> = items
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), Some(i as u8 + 1), "web", "{}"))
        .collect();
    let exec = Node::new(pods(&refs));
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert_eq!(exec.scan_count(), 50);
    assert!(
        warnings
            .iter()
            .any(|(_, w)| w.contains("2 images unchecked")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn one_failing_image_is_one_warning_and_the_rest_are_scanned() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let mut exec = Node::new(pods(&[
        ("ghcr.io/o/bad:1", Some(1), "web", "{}"),
        ("ghcr.io/o/good:1", Some(2), "web", "{}"),
    ]));
    exec.replies.push(("o/bad:1", Reply::Exit(5)));
    let (stored, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert_eq!(stored, ["node1"]);
    let w: Vec<&str> = warnings.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].starts_with("image ghcr.io/o/bad:1 scan failed: exit 5"),
        "{w:?}"
    );
    assert_eq!(exec.scan_count(), 2);
    let sbom = d.sbom();
    let good = images(&sbom)
        .into_iter()
        .find(|c| c.name.ends_with("/good"))
        .unwrap();
    assert!(!good.children.is_empty());
    // A failed scan is not cached.
    assert!(!d.cache.path().join(format!("{}.json", digest(1))).exists());
}

#[tokio::test]
async fn no_containerd_or_image_on_another_node_is_silent() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let mut exec = Node::new(pods(&[
        ("ghcr.io/o/a:1", Some(1), "web", "{}"),
        ("ghcr.io/o/b:1", Some(2), "web", "{}"),
    ]));
    exec.replies.push(("o/a:1", Reply::Exit(3)));
    exec.replies.push(("o/b:1", Reply::Exit(3)));
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(exec.scan_count(), 2);

    // 127 means no ctr at all: stop after the first image.
    let d = Dirs::new();
    let mut exec = Node::new(pods(&[
        ("ghcr.io/o/a:1", Some(1), "web", "{}"),
        ("ghcr.io/o/b:1", Some(2), "web", "{}"),
    ]));
    exec.replies.push(("o/", Reply::Exit(127)));
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(exec.scan_count(), 1);
}

#[tokio::test]
async fn scan_can_be_switched_off() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let exec = Node::new(pods(&[("docker.io/library/php:8.2", Some(1), "web", "{}")]));
    let cfg = d.cfg().sbom_scan_images(false);
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &cfg, true).await;
    assert!(warnings.is_empty());
    assert_eq!(exec.scan_count(), 0);
    let sbom = d.sbom();
    assert!(images(&sbom)[0].children.is_empty());

    // RunConfig reaches the hook config through the same switch.
    let rc = RunConfig::new("t")
        .sbom_scan_images(false)
        .sbom_image_scan_limit(7);
    assert!(!rc.sbom.scan_images);
    assert_eq!(rc.sbom.image_scan_limit, Some(7));
}

#[tokio::test]
async fn images_carry_the_helm_release_that_owns_their_pods() {
    let d = Dirs::new();
    let (infra, report) = inputs(vec![
        vec!["helm", "install", "shop", "chart"],
        vec!["kubectl", "apply", "-f", "a.yaml"],
    ]);
    let mut exec = Node::new(pods(&[
        (
            "docker.io/library/nginx:1.25",
            Some(1),
            "web",
            r#"{"app.kubernetes.io/instance":"shop","helm.sh/chart":"shop-1.2.3"}"#,
        ),
        (
            "docker.io/library/redis:7",
            Some(2),
            "web",
            r#"{"app.kubernetes.io/instance":"shop"}"#,
        ),
        (
            "docker.io/library/mysql:8",
            Some(3),
            "web",
            r#"{"app.kubernetes.io/instance":"gone","app.kubernetes.io/managed-by":"Helm"}"#,
        ),
    ]));
    exec.helm =
        r#"[{"name":"shop","namespace":"web","chart":"shop-1.2.3","app_version":"1"}]"#.into();
    run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    let sbom = d.sbom();
    let rel = |n: &str| {
        images(&sbom)
            .into_iter()
            .find(|c| c.name.ends_with(n))
            .and_then(|c| c.properties.get("infrazeug:helm-release").cloned())
    };
    assert_eq!(rel("/nginx").as_deref(), Some("web/shop"));
    assert_eq!(rel("/redis"), None, "no helm marker label");
    assert_eq!(rel("/mysql"), None, "release not in helm list");
}

#[tokio::test]
async fn failure_to_parse_scan_output_is_a_warning() {
    // A truncated scan (no done marker) must not produce partial children.
    struct Truncated(Node);
    #[async_trait]
    impl OpExecutor for Truncated {
        async fn execute(&self, id: MachineId, op: &ShellOp) -> ShellResult<ExecOutput> {
            if let ShellOp::Run { argv, .. } = op {
                if let Some(at) = argv.iter().position(|a| a == IMAGE_SCAN_SCRIPT) {
                    let n = &argv[at + 2];
                    return Ok(out(
                        0,
                        &format!("@@infrazeug:{n}:os-release@@\nID=debian\n"),
                    ));
                }
            }
            self.0.execute(id, op).await
        }
    }
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let exec = Truncated(Node::new(pods(&[("ghcr.io/o/a:1", Some(1), "web", "{}")])));
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    assert!(
        warnings.iter().any(|(_, w)| w.contains("scan failed")),
        "{warnings:?}"
    );
    assert!(images(&d.sbom())[0].children.is_empty());
}

#[tokio::test]
async fn unreachable_containerd_warns_once_and_stops_scanning() {
    let d = Dirs::new();
    let (infra, report) = inputs(kubectl_node());
    let mut exec = Node::new(pods(&[
        ("ghcr.io/o/a:1", Some(1), "web", "{}"),
        ("ghcr.io/o/b:1", Some(2), "web", "{}"),
        ("ghcr.io/o/c:1", Some(3), "web", "{}"),
    ]));
    exec.replies.push(("o/", Reply::Exit(6)));
    let (_, warnings) = run_hook_warnings(&infra, &report, &exec, &d.cfg(), true).await;
    let w: Vec<&str> = warnings.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("containerd unreachable"), "{w:?}");
    assert_eq!(exec.scan_count(), 1);
}
