//! Parsers for live cluster contents: `helm list -A -o json` and
//! `kubectl get pods -A -o json`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::model::{Component, ComponentKind};
use crate::{purl, Error, Result};

#[derive(Deserialize)]
struct HelmRelease {
    name: String,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    chart: String,
    #[serde(default)]
    app_version: String,
}

/// Split helm's `<chart>-<version>` string. The version starts at the first
/// `-` followed by `digits.`, so `foo-2fa-1.2.3` is chart `foo-2fa`.
pub fn split_chart(chart: &str) -> (&str, Option<&str>) {
    for (i, _) in chart.match_indices('-') {
        let rest = &chart[i + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && rest.as_bytes().get(digits) == Some(&b'.') {
            return (&chart[..i], Some(rest));
        }
    }
    (chart, None)
}

/// Parse `helm list -A -o json`. An empty list (`[]`, or `null` from older
/// helm) yields no components.
pub fn parse_helm_list(json: &str) -> Result<Vec<Component>> {
    let releases: Option<Vec<HelmRelease>> =
        serde_json::from_str(json).map_err(|source| Error::Json {
            what: "helm list",
            source,
        })?;
    Ok(releases
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let (chart, version) = split_chart(&r.chart);
            // Chart repository is not in `helm list`; the purl spec's
            // fallback is the chart name as namespace.
            let mut properties = BTreeMap::from([
                ("infrazeug:helm:release".to_string(), r.name),
                ("infrazeug:helm:namespace".to_string(), r.namespace),
            ]);
            if !r.app_version.is_empty() {
                properties.insert("infrazeug:helm:app-version".into(), r.app_version);
            }
            Component {
                kind: ComponentKind::HelmChart,
                name: chart.to_string(),
                version: version.map(str::to_string),
                purl: purl::build("helm", Some(chart), chart, version, &[]),
                arch: None,
                digest: None,
                properties,
                children: Vec::new(),
            }
        })
        .collect())
}

/// A container image reference split into parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    /// Registry host, `docker.io` when the reference has none.
    pub registry: String,
    /// Repository path, `library/` added for single-segment Docker Hub names.
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    pub fn parse(image: &str) -> Self {
        let (rest, digest) = match image.split_once('@') {
            Some((r, d)) => (r, Some(d.to_string())),
            None => (image, None),
        };
        let slash = rest.rfind('/');
        let (path, tag) = match rest.rfind(':') {
            Some(c) if slash.is_none_or(|s| c > s) => (&rest[..c], Some(rest[c + 1..].to_string())),
            _ => (rest, None),
        };
        let (registry, mut repository) = match path.split_once('/') {
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_string(), rest.to_string())
            }
            Some(_) => ("docker.io".to_string(), path.to_string()),
            None => ("docker.io".to_string(), format!("library/{path}")),
        };
        let hub = matches!(registry.as_str(), "docker.io" | "index.docker.io");
        if hub && !repository.contains('/') {
            repository = format!("library/{repository}");
        }
        let registry = if hub {
            "docker.io".to_string()
        } else {
            registry
        };
        Self {
            registry,
            repository,
            tag,
            digest,
        }
    }

    /// Last path segment, the purl name.
    pub fn name(&self) -> &str {
        self.repository
            .rsplit('/')
            .next()
            .unwrap_or(&self.repository)
    }
}

/// Find `sha256:<64 hex>` or `sha512:<128 hex>` inside an imageID or ref.
pub fn extract_digest(s: &str) -> Option<String> {
    for (algo, len) in [("sha256:", 64), ("sha512:", 128)] {
        if let Some(i) = s.find(algo) {
            let hex = &s[i + algo.len()..];
            let n = hex.bytes().take_while(u8::is_ascii_hexdigit).count();
            if n == len {
                return Some(format!("{algo}{}", hex[..n].to_ascii_lowercase()));
            }
        }
    }
    None
}

#[derive(Deserialize)]
struct PodList {
    #[serde(default)]
    items: Vec<Pod>,
}

#[derive(Deserialize)]
struct Pod {
    metadata: PodMeta,
    #[serde(default)]
    spec: PodSpec,
    #[serde(default)]
    status: PodStatus,
}

#[derive(Deserialize, Default)]
struct PodMeta {
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PodSpec {
    #[serde(default)]
    containers: Vec<ContainerSpec>,
    #[serde(default)]
    init_containers: Vec<ContainerSpec>,
    #[serde(default)]
    ephemeral_containers: Vec<ContainerSpec>,
}

#[derive(Deserialize)]
struct ContainerSpec {
    #[serde(default)]
    name: String,
    #[serde(default)]
    image: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PodStatus {
    #[serde(default)]
    container_statuses: Vec<ContainerStatus>,
    #[serde(default)]
    init_container_statuses: Vec<ContainerStatus>,
    #[serde(default)]
    ephemeral_container_statuses: Vec<ContainerStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainerStatus {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "imageID")]
    image_id: String,
}

/// Distinct (image ref, digest) pairs of a pod's containers. Init and
/// ephemeral containers count. The digest comes from the status `imageID`,
/// else from an `@sha256:` in the image ref.
fn pod_images(pod: &Pod) -> Vec<(String, Option<String>)> {
    let specs = pod
        .spec
        .containers
        .iter()
        .chain(&pod.spec.init_containers)
        .chain(&pod.spec.ephemeral_containers);
    let statuses: Vec<&ContainerStatus> = pod
        .status
        .container_statuses
        .iter()
        .chain(&pod.status.init_container_statuses)
        .chain(&pod.status.ephemeral_container_statuses)
        .collect();
    let mut out = Vec::new();
    for c in specs {
        if c.image.is_empty() {
            continue;
        }
        let digest = statuses
            .iter()
            .find(|s| s.name == c.name)
            .and_then(|s| extract_digest(&s.image_id))
            .or_else(|| extract_digest(&c.image));
        let key = (c.image.clone(), digest);
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

/// Parse `kubectl get pods -A -o json` into one component per distinct
/// (image ref, digest). Init and ephemeral containers count. The digest comes
/// from the status `imageID`, else from an `@sha256:` in the image ref, else
/// the component has none.
pub fn parse_pods(json: &str) -> Result<Vec<Component>> {
    let list: PodList = serde_json::from_str(json).map_err(|source| Error::Json {
        what: "kubectl get pods",
        source,
    })?;
    // (image, digest) -> namespaces
    let mut seen: BTreeMap<(String, Option<String>), BTreeSet<String>> = BTreeMap::new();
    for pod in &list.items {
        for key in pod_images(pod) {
            seen.entry(key)
                .or_default()
                .insert(pod.metadata.namespace.clone());
        }
    }
    Ok(seen
        .into_iter()
        .map(|((image, digest), namespaces)| image_component(&image, digest, namespaces))
        .collect())
}

/// A pod that looks helm managed uses an image: the pod's namespace and the
/// `app.kubernetes.io/instance` label (the release name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelmHint {
    /// purl of the image component [`parse_pods`] builds for this image.
    pub image_purl: String,
    pub namespace: String,
    pub release: String,
}

/// Pods with an `app.kubernetes.io/instance` label and either a
/// `helm.sh/chart` label or `app.kubernetes.io/managed-by=Helm`, one hint per
/// image of the pod. Match them to releases with [`attribute_helm`].
pub fn pod_helm_hints(json: &str) -> Result<Vec<HelmHint>> {
    let list: PodList = serde_json::from_str(json).map_err(|source| Error::Json {
        what: "kubectl get pods",
        source,
    })?;
    let mut out = Vec::new();
    for pod in &list.items {
        let l = &pod.metadata.labels;
        let helm = l.contains_key("helm.sh/chart")
            || l.get("app.kubernetes.io/managed-by").map(String::as_str) == Some("Helm");
        let Some(release) = l
            .get("app.kubernetes.io/instance")
            .filter(|r| !r.is_empty())
        else {
            continue;
        };
        if !helm {
            continue;
        }
        for (image, digest) in pod_images(pod) {
            let hint = HelmHint {
                image_purl: image_component(&image, digest, BTreeSet::new()).purl,
                namespace: pod.metadata.namespace.clone(),
                release: release.clone(),
            };
            if !out.contains(&hint) {
                out.push(hint);
            }
        }
    }
    Ok(out)
}

/// Set `infrazeug:helm-release` (`<namespace>/<release>`, comma separated
/// when several) on each image component a hint points at, if `releases` (the
/// components of [`parse_helm_list`]) has that release in that namespace.
pub fn attribute_helm(images: &mut [Component], hints: &[HelmHint], releases: &[Component]) {
    use crate::model::PROP_HELM_RELEASE;
    let known: BTreeSet<(&str, &str)> = releases
        .iter()
        .filter(|r| r.kind == ComponentKind::HelmChart)
        .filter_map(|r| {
            Some((
                r.properties.get("infrazeug:helm:namespace")?.as_str(),
                r.properties.get("infrazeug:helm:release")?.as_str(),
            ))
        })
        .collect();
    for img in images
        .iter_mut()
        .filter(|c| c.kind == ComponentKind::ContainerImage)
    {
        let found: BTreeSet<String> = hints
            .iter()
            .filter(|h| h.image_purl == img.purl)
            .filter(|h| known.contains(&(h.namespace.as_str(), h.release.as_str())))
            .map(|h| format!("{}/{}", h.namespace, h.release))
            .collect();
        if !found.is_empty() {
            img.properties.insert(
                PROP_HELM_RELEASE.to_string(),
                found.into_iter().collect::<Vec<_>>().join(","),
            );
        }
    }
}

fn image_component(image: &str, digest: Option<String>, namespaces: BTreeSet<String>) -> Component {
    let r = ImageRef::parse(image);
    let digest = digest.or_else(|| r.digest.clone());
    let repo_url = format!("{}/{}", r.registry, r.repository);
    let purl = purl::build(
        "oci",
        None,
        r.name(),
        digest.as_deref(),
        &[
            ("repository_url", &repo_url),
            ("tag", r.tag.as_deref().unwrap_or("")),
        ],
    );
    Component {
        kind: ComponentKind::ContainerImage,
        name: repo_url,
        version: r.tag.clone(),
        purl,
        arch: None,
        digest,
        properties: BTreeMap::from([(
            "infrazeug:namespaces".to_string(),
            namespaces.into_iter().collect::<Vec<_>>().join(","),
        )]),
        children: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "sha256:244fd47e07d1004f0aed9c156aa09083c82bf8944eceb67c946ff7430510a77b";

    #[test]
    fn chart_split() {
        assert_eq!(split_chart("nginx-15.1.0"), ("nginx", Some("15.1.0")));
        assert_eq!(
            split_chart("foo-2fa-1.2.3-rc.1"),
            ("foo-2fa", Some("1.2.3-rc.1"))
        );
        assert_eq!(split_chart("weird"), ("weird", None));
    }

    #[test]
    fn helm_fixture() {
        let c = parse_helm_list(include_str!("../tests/fixtures/helm-list.json")).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name, "nginx");
        assert_eq!(c[0].version.as_deref(), Some("15.1.0"));
        assert_eq!(c[0].purl, "pkg:helm/nginx/nginx@15.1.0");
        assert_eq!(c[0].properties["infrazeug:helm:release"], "web");
        assert_eq!(c[0].properties["infrazeug:helm:app-version"], "1.25.1");
        assert_eq!(c[1].properties["infrazeug:helm:namespace"], "monitoring");
        assert!(!c[1].properties.contains_key("infrazeug:helm:app-version"));
    }

    #[test]
    fn helm_empty() {
        assert!(parse_helm_list("[]").unwrap().is_empty());
        assert!(parse_helm_list("null").unwrap().is_empty());
        assert!(parse_helm_list("not json").is_err());
    }

    #[test]
    fn image_refs() {
        let r = ImageRef::parse("nginx:1.25");
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str()),
            ("docker.io", "library/nginx")
        );
        assert_eq!(r.tag.as_deref(), Some("1.25"));
        let r = ImageRef::parse("localhost:5000/team/app");
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str(), r.tag),
            ("localhost:5000", "team/app", None)
        );
        let r = ImageRef::parse(&format!("ghcr.io/o/app:v1@{D}"));
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.digest.as_deref(), Some(D));
        assert_eq!(r.name(), "app");
        assert_eq!(ImageRef::parse("grafana/grafana").registry, "docker.io");
    }

    #[test]
    fn docker_hub_aliases_normalize() {
        let a = image_component("docker.io/nginx:1.25", None, BTreeSet::new());
        let b = image_component("nginx:1.25", None, BTreeSet::new());
        let c = image_component("index.docker.io/nginx:1.25", None, BTreeSet::new());
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_eq!(a.name, "docker.io/library/nginx");
        let user = ImageRef::parse("docker.io/acme/app:1");
        assert_eq!(user.repository, "acme/app");
    }

    #[test]
    fn digest_extraction() {
        assert_eq!(
            extract_digest(&format!("docker-pullable://nginx@{D}")).as_deref(),
            Some(D)
        );
        assert_eq!(extract_digest(D).as_deref(), Some(D));
        assert_eq!(extract_digest("sha256:short"), None);
        assert_eq!(extract_digest(""), None);
    }

    #[test]
    fn pods_fixture() {
        let c = parse_pods(include_str!("../tests/fixtures/kubectl-pods.json")).unwrap();
        let by_name = |n: &str| c.iter().find(|c| c.name == n).unwrap();
        // nginx is shared by two pods in two namespaces: one component.
        let nginx = by_name("docker.io/library/nginx");
        assert_eq!(nginx.digest.as_deref(), Some(D));
        assert_eq!(nginx.properties["infrazeug:namespaces"], "default,prod");
        assert_eq!(
            nginx.purl,
            format!(
                "pkg:oci/nginx@sha256%3A{}?repository_url=docker.io/library/nginx&tag=1.25",
                &D[7..]
            )
        );
        // Init container image is included.
        assert!(c.iter().any(|c| c.name == "registry.k8s.io/pause"));
        // Missing imageID falls back to the digest pinned in the ref.
        let pinned = by_name("ghcr.io/o/pinned");
        assert!(pinned.digest.as_deref().unwrap().starts_with("sha256:aaaa"));
        // Missing imageID and no pin: no digest, purl has no version.
        let nodigest = by_name("docker.io/library/busybox");
        assert_eq!(nodigest.digest, None);
        assert_eq!(
            nodigest.purl,
            "pkg:oci/busybox?repository_url=docker.io/library/busybox&tag=latest"
        );
        assert_eq!(c.len(), 4);
    }

    const PODS_WITH_LABELS: &str = r#"{"items":[
      {"metadata":{"namespace":"web","labels":{"app.kubernetes.io/instance":"shop","helm.sh/chart":"shop-1.2.3"}},
       "spec":{"containers":[{"name":"a","image":"nginx:1.25"}]}},
      {"metadata":{"namespace":"web","labels":{"app.kubernetes.io/instance":"hand","app":"x"}},
       "spec":{"containers":[{"name":"a","image":"redis:7"}]}},
      {"metadata":{"namespace":"ops","labels":{"app.kubernetes.io/instance":"ghost","app.kubernetes.io/managed-by":"Helm"}},
       "spec":{"containers":[{"name":"a","image":"busybox:1"}]}},
      {"metadata":{"namespace":"web"},"spec":{"containers":[{"name":"a","image":"nginx:1.25"}]}}
    ]}"#;

    fn release(name: &str, ns: &str) -> Component {
        let json = format!(
            r#"[{{"name":"{name}","namespace":"{ns}","chart":"shop-1.2.3","app_version":"1"}}]"#
        );
        parse_helm_list(&json).unwrap().remove(0)
    }

    #[test]
    fn pod_labels_attribute_images_to_helm_releases() {
        let mut images = parse_pods(PODS_WITH_LABELS).unwrap();
        let hints = pod_helm_hints(PODS_WITH_LABELS).unwrap();
        // redis has an instance label but nothing marks it as helm managed.
        assert_eq!(hints.len(), 2);
        let releases = [release("shop", "web"), release("other", "web")];
        attribute_helm(&mut images, &hints, &releases);
        let prop = |n: &str| {
            images
                .iter()
                .find(|c| c.name.ends_with(n))
                .and_then(|c| c.properties.get("infrazeug:helm-release").cloned())
        };
        assert_eq!(prop("nginx").as_deref(), Some("web/shop"));
        assert_eq!(prop("redis"), None);
        // `ghost` is not in `helm list`, so busybox stays unattributed.
        assert_eq!(prop("busybox"), None);
    }

    #[test]
    fn labels_do_not_change_pod_components() {
        // The golden fixture has no labels; parsing must be unaffected.
        let plain = parse_pods(include_str!("../tests/fixtures/kubectl-pods.json")).unwrap();
        assert!(plain
            .iter()
            .all(|c| !c.properties.contains_key("infrazeug:helm-release")));
    }

    #[test]
    fn pods_empty() {
        assert!(parse_pods(r#"{"items":[]}"#).unwrap().is_empty());
        assert!(parse_pods("{}").unwrap().is_empty());
    }
}
