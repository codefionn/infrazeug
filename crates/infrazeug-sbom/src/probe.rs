//! Extra components: declared by hand, found by a probe command, or found by a
//! built-in probe.
//!
//! Everything here is pure. The apply hook runs the argv (see
//! [`crate::commands`]) and hands the stdout text to these functions. A
//! parser that cannot read the output returns an error, which the hook turns
//! into a warning and leaves the component out.
//!
//! Extras become [`ComponentKind::Application`] components. Their OSV
//! mapping and CPE are stored as properties ([`PROP_OSV_ECOSYSTEM`],
//! [`PROP_OSV_NAME`], [`PROP_CPE`]), which is what the audit reads.
//!
//! OSV's Go ecosystem wants versions without a leading `v` and without
//! `+build` metadata (`v1.30.4+k3s1` is queried as `1.30.4`). For a component
//! mapped to Go, `version` holds that form and the text as printed is kept in
//! [`PROP_VERSION_RAW`]. For other ecosystems the version is left as it was.

use std::collections::BTreeMap;

use regex::Regex;

use crate::model::{
    Component, ComponentKind, PROP_BUNDLED_IN, PROP_CPE, PROP_OSV_ECOSYSTEM, PROP_OSV_NAME,
    PROP_VERSION_RAW,
};
use crate::{purl, Error, Result};

/// OSV ecosystem and package name.
pub type OsvMapping = (String, String);

/// A component declared with a fixed version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticExtra {
    pub name: String,
    pub version: String,
    /// Package URL; `pkg:generic/<name>@<version>` when unset.
    pub purl: Option<String>,
    pub osv: Option<OsvMapping>,
    pub cpe: Option<String>,
}

/// A component whose version a read-only command prints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeExtra {
    pub name: String,
    /// Command and arguments. Must not change the machine.
    pub argv: Vec<String>,
    /// Regex with one capture group: the version.
    pub regex: String,
    /// Package URL template; `{version}` is replaced (percent-encoded).
    pub purl: Option<String>,
    pub osv: Option<OsvMapping>,
    /// CPE template; `{version}` is replaced (CPE-escaped).
    pub cpe: Option<String>,
}

/// An extra component for the SBOM of matching machines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Extra {
    Static(StaticExtra),
    Probe(ProbeExtra),
}

impl Extra {
    /// A component with a known version.
    pub fn fixed(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self::Static(StaticExtra {
            name: name.into(),
            version: version.into(),
            purl: None,
            osv: None,
            cpe: None,
        })
    }

    /// A component probed by running `argv` and matching `regex` (one capture
    /// group) against its stdout. The program is only run if it exists.
    pub fn probe<I, S>(name: impl Into<String>, argv: I, regex: impl Into<String>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Probe(ProbeExtra {
            name: name.into(),
            argv: argv.into_iter().map(Into::into).collect(),
            regex: regex.into(),
            purl: None,
            osv: None,
            cpe: None,
        })
    }

    /// Package URL (a template with `{version}` for a probe).
    pub fn purl(mut self, purl: impl Into<String>) -> Self {
        let v = Some(purl.into());
        match &mut self {
            Self::Static(s) => s.purl = v,
            Self::Probe(p) => p.purl = v,
        }
        self
    }

    /// OSV ecosystem and package name used by `sbom audit`.
    pub fn osv(mut self, ecosystem: impl Into<String>, name: impl Into<String>) -> Self {
        let v = Some((ecosystem.into(), name.into()));
        match &mut self {
            Self::Static(s) => s.osv = v,
            Self::Probe(p) => p.osv = v,
        }
        self
    }

    /// CPE 2.3 string (a template with `{version}` for a probe).
    pub fn cpe(mut self, cpe: impl Into<String>) -> Self {
        let v = Some(cpe.into());
        match &mut self {
            Self::Static(s) => s.cpe = v,
            Self::Probe(p) => p.cpe = v,
        }
        self
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Static(s) => &s.name,
            Self::Probe(p) => &p.name,
        }
    }
}

/// OSV's Go version form: no leading `v`, no `+build` metadata.
pub fn osv_go_version(raw: &str) -> String {
    let v = raw.trim();
    let v = v.strip_prefix('v').unwrap_or(v);
    v.split('+').next().unwrap_or(v).to_string()
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Escape a value for a CPE 2.3 formatted string.
pub fn cpe_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `cpe:2.3:a:<vendor>:<product>:<version>:*:*:*:*:*:*:*`.
pub fn cpe_application(vendor: &str, product: &str, version: &str) -> String {
    format!(
        "cpe:2.3:a:{vendor}:{product}:{}:*:*:*:*:*:*:*",
        cpe_escape(version)
    )
}

fn application(
    name: &str,
    raw_version: &str,
    purl: String,
    osv: Option<&OsvMapping>,
    cpe: Option<String>,
) -> Component {
    let mut properties = BTreeMap::new();
    let mut version = raw_version.to_string();
    if let Some((eco, pkg)) = osv {
        if eco == "Go" {
            version = osv_go_version(raw_version);
        }
        properties.insert(PROP_OSV_ECOSYSTEM.to_string(), eco.clone());
        properties.insert(PROP_OSV_NAME.to_string(), pkg.clone());
    }
    if version != raw_version {
        properties.insert(PROP_VERSION_RAW.to_string(), raw_version.to_string());
    }
    if let Some(c) = cpe {
        properties.insert(PROP_CPE.to_string(), c);
    }
    Component {
        kind: ComponentKind::Application,
        name: name.to_string(),
        version: Some(version),
        purl,
        arch: None,
        digest: None,
        properties,
        children: Vec::new(),
    }
}

/// The component for a static extra.
pub fn static_component(s: &StaticExtra) -> Component {
    let purl = s
        .purl
        .clone()
        .unwrap_or_else(|| purl::build("generic", None, &s.name, Some(&s.version), &[]));
    application(&s.name, &s.version, purl, s.osv.as_ref(), s.cpe.clone())
}

/// Check a probe definition without running it: the regex must compile and
/// have a capture group.
pub fn validate_probe(p: &ProbeExtra) -> Result<()> {
    compile(p).map(|_| ())
}

fn compile(p: &ProbeExtra) -> Result<Regex> {
    let re = Regex::new(&p.regex)
        .map_err(|e| Error::Config(format!("probe {}: bad regex: {e}", p.name)))?;
    if re.captures_len() < 2 {
        return Err(Error::Config(format!(
            "probe {}: regex needs one capture group for the version",
            p.name
        )));
    }
    Ok(re)
}

/// The component for a probe, from the stdout of its command.
pub fn probe_component(p: &ProbeExtra, stdout: &str) -> Result<Component> {
    let re = compile(p)?;
    let version = re
        .captures(stdout)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            Error::Config(format!(
                "probe {}: output does not match /{}/",
                p.name, p.regex
            ))
        })?;
    let purl = match &p.purl {
        Some(t) => t.replace("{version}", &encode(&version)),
        None => purl::build("generic", None, &p.name, Some(&version), &[]),
    };
    let cpe = p
        .cpe
        .as_ref()
        .map(|t| t.replace("{version}", &cpe_escape(&version)));
    Ok(application(&p.name, &version, purl, p.osv.as_ref(), cpe))
}

fn bad(what: &str, why: &str) -> Error {
    Error::Config(format!("{what}: {why}"))
}

fn go(pkg: &str) -> OsvMapping {
    ("Go".to_string(), pkg.to_string())
}

/// The version after the first `<prefix> version ` on any line, e.g. the
/// `v1.30.4+k3s1` of `k3s version v1.30.4+k3s1 (98262b5d)`.
fn version_line(text: &str, program: &str) -> Result<String> {
    let want = format!("{program} version ");
    text.lines()
        .find_map(|l| l.trim().strip_prefix(want.as_str()))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_string)
        .ok_or_else(|| bad(program, "no version line in output"))
}

fn github(owner: &str, repo: &str, tag: &str) -> String {
    purl::build("github", Some(owner), repo, Some(tag), &[])
}

/// `k3s --version` plus, if known, `k3s ctr version`. Returns k3s with the
/// bundled Kubernetes (from the `+k3s` version string) and, when `ctr_out` is
/// given and readable, containerd nested below it.
pub fn parse_k3s(version_out: &str, ctr_out: Option<&str>) -> Result<Component> {
    let raw = version_line(version_out, "k3s")?;
    let mut k3s = application(
        "k3s",
        &raw,
        github("k3s-io", "k3s", &raw),
        Some(&go("github.com/k3s-io/k3s")),
        None,
    );
    let k8s = osv_go_version(&raw);
    if !k8s.is_empty() {
        let mut c = application(
            "kubernetes",
            &format!("v{k8s}"),
            github("kubernetes", "kubernetes", &format!("v{k8s}")),
            Some(&go("k8s.io/kubernetes")),
            Some(cpe_application("kubernetes", "kubernetes", &k8s)),
        );
        c.properties
            .insert(PROP_BUNDLED_IN.to_string(), "k3s".to_string());
        k3s.children.push(c);
    }
    if let Some(out) = ctr_out {
        let raw = parse_ctr_version(out)?;
        let mut c = application(
            "containerd",
            &raw,
            github("containerd", "containerd", &raw),
            Some(&go("github.com/containerd/containerd")),
            Some(cpe_application(
                "linuxfoundation",
                "containerd",
                &osv_go_version(&raw),
            )),
        );
        c.properties
            .insert(PROP_BUNDLED_IN.to_string(), "k3s".to_string());
        k3s.children.push(c);
    }
    Ok(k3s)
}

/// Server version of `ctr version`, else the client version.
pub fn parse_ctr_version(text: &str) -> Result<String> {
    let mut section = "";
    let (mut client, mut server) = (None, None);
    for l in text.lines() {
        let t = l.trim();
        if let Some(s) = t.strip_suffix(':') {
            section = if s == "Client" {
                "client"
            } else if s == "Server" {
                "server"
            } else {
                ""
            };
        } else if let Some(v) = t.strip_prefix("Version:") {
            let v = v.trim().to_string();
            match section {
                "client" if client.is_none() => client = Some(v),
                "server" if server.is_none() => server = Some(v),
                _ => {}
            }
        }
    }
    server
        .or(client)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| bad("ctr version", "no Version line in output"))
}

/// `rke2 --version`.
pub fn parse_rke2(out: &str) -> Result<Component> {
    let raw = version_line(out, "rke2")?;
    Ok(application(
        "rke2",
        &raw,
        github("rancher", "rke2", &raw),
        Some(&go("github.com/rancher/rke2")),
        None,
    ))
}

/// `helm version --template '{{.Version}}'`.
pub fn parse_helm(out: &str) -> Result<Component> {
    let raw = out.trim();
    let valid = raw
        .strip_prefix('v')
        .unwrap_or(raw)
        .starts_with(|c: char| c.is_ascii_digit());
    if !valid || raw.contains(char::is_whitespace) {
        return Err(bad("helm", "unexpected version output"));
    }
    Ok(application(
        "helm",
        raw,
        github("helm", "helm", raw),
        Some(&go("helm.sh/helm/v3")),
        Some(cpe_application("helm", "helm", &osv_go_version(raw))),
    ))
}

/// `kubectl version --client -o json`.
pub fn parse_kubectl(out: &str) -> Result<Component> {
    #[derive(serde::Deserialize)]
    struct V {
        #[serde(rename = "clientVersion")]
        client: Option<C>,
    }
    #[derive(serde::Deserialize)]
    struct C {
        #[serde(rename = "gitVersion")]
        git: Option<String>,
    }
    let v: V = serde_json::from_str(out).map_err(|source| Error::Json {
        what: "kubectl version",
        source,
    })?;
    let raw = v
        .client
        .and_then(|c| c.git)
        .filter(|g| !g.is_empty())
        .ok_or_else(|| bad("kubectl", "no clientVersion.gitVersion in output"))?;
    Ok(application(
        "kubectl",
        &raw,
        github("kubernetes", "kubernetes", &raw),
        Some(&go("k8s.io/kubernetes")),
        Some(cpe_application(
            "kubernetes",
            "kubectl",
            &osv_go_version(&raw),
        )),
    ))
}

/// A built-in probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    K3s,
    Rke2,
    Helm,
    Kubectl,
}

impl Builtin {
    pub const ALL: [Builtin; 4] = [Self::K3s, Self::Rke2, Self::Helm, Self::Kubectl];

    /// The program that must exist for the probe to run.
    pub fn program(self) -> &'static str {
        match self {
            Self::K3s => "k3s",
            Self::Rke2 => "rke2",
            Self::Helm => "helm",
            Self::Kubectl => "kubectl",
        }
    }

    /// Main version command.
    pub fn argv(self) -> Vec<String> {
        use crate::commands as c;
        match self {
            Self::K3s => c::k3s_version(),
            Self::Rke2 => c::rke2_version(),
            Self::Helm => c::helm_version(),
            Self::Kubectl => c::kubectl_version(),
        }
    }

    /// Parse the main command's stdout (k3s: without containerd, see
    /// [`parse_k3s`]).
    pub fn parse(self, out: &str) -> Result<Component> {
        match self {
            Self::K3s => parse_k3s(out, None),
            Self::Rke2 => parse_rke2(out),
            Self::Helm => parse_helm(out),
            Self::Kubectl => parse_kubectl(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K3S: &str = include_str!("../tests/fixtures/k3s-version.txt");
    const CTR: &str = include_str!("../tests/fixtures/k3s-ctr-version.txt");
    const RKE2: &str = include_str!("../tests/fixtures/rke2-version.txt");
    const KUBECTL: &str = include_str!("../tests/fixtures/kubectl-version.json");

    fn prop<'a>(c: &'a Component, k: &str) -> &'a str {
        c.properties.get(k).map_or("", String::as_str)
    }

    #[test]
    fn k3s_with_bundled_kubernetes_and_containerd() {
        let k3s = parse_k3s(K3S, Some(CTR)).unwrap();
        assert_eq!(k3s.kind, ComponentKind::Application);
        assert_eq!(k3s.version.as_deref(), Some("1.30.4"));
        assert_eq!(prop(&k3s, PROP_VERSION_RAW), "v1.30.4+k3s1");
        assert_eq!(prop(&k3s, PROP_OSV_ECOSYSTEM), "Go");
        assert_eq!(prop(&k3s, PROP_OSV_NAME), "github.com/k3s-io/k3s");
        assert_eq!(k3s.purl, "pkg:github/k3s-io/k3s@v1.30.4%2Bk3s1");
        assert_eq!(k3s.children.len(), 2);
        let k8s = &k3s.children[0];
        assert_eq!(k8s.name, "kubernetes");
        assert_eq!(k8s.version.as_deref(), Some("1.30.4"));
        assert_eq!(prop(k8s, PROP_OSV_NAME), "k8s.io/kubernetes");
        assert_eq!(prop(k8s, PROP_BUNDLED_IN), "k3s");
        assert_eq!(
            prop(k8s, PROP_CPE),
            "cpe:2.3:a:kubernetes:kubernetes:1.30.4:*:*:*:*:*:*:*"
        );
        let ctrd = &k3s.children[1];
        assert_eq!(ctrd.name, "containerd");
        // Server version wins over the client's.
        assert_eq!(ctrd.version.as_deref(), Some("1.7.17-k3s1"));
        assert_eq!(prop(ctrd, PROP_OSV_ECOSYSTEM), "Go");
        assert_eq!(
            prop(ctrd, PROP_OSV_NAME),
            "github.com/containerd/containerd"
        );
        assert_eq!(prop(ctrd, PROP_BUNDLED_IN), "k3s");
    }

    #[test]
    fn k3s_without_ctr_has_only_kubernetes() {
        let k3s = parse_k3s(K3S, None).unwrap();
        assert_eq!(k3s.children.len(), 1);
        assert!(parse_k3s("nonsense", None).is_err());
        assert!(parse_k3s(K3S, Some("no versions here")).is_err());
    }

    #[test]
    fn ctr_falls_back_to_client() {
        let only_client = "Client:\n  Version:  v1.7.2\n  Revision: x\n";
        assert_eq!(parse_ctr_version(only_client).unwrap(), "v1.7.2");
    }

    #[test]
    fn rke2_helm_kubectl() {
        let r = parse_rke2(RKE2).unwrap();
        assert_eq!(r.version.as_deref(), Some("1.30.4"));
        assert_eq!(prop(&r, PROP_OSV_NAME), "github.com/rancher/rke2");
        assert_eq!(prop(&r, PROP_VERSION_RAW), "v1.30.4+rke2r1");
        let h = parse_helm("v3.15.3").unwrap();
        assert_eq!(h.version.as_deref(), Some("3.15.3"));
        assert_eq!(prop(&h, PROP_OSV_NAME), "helm.sh/helm/v3");
        assert_eq!(h.purl, "pkg:github/helm/helm@v3.15.3");
        assert!(parse_helm("Error: unknown flag").is_err());
        assert!(parse_helm("").is_err());
        let k = parse_kubectl(KUBECTL).unwrap();
        assert_eq!(k.version.as_deref(), Some("1.30.4"));
        assert_eq!(prop(&k, PROP_OSV_NAME), "k8s.io/kubernetes");
        assert!(parse_kubectl("{\"items\":[]}").is_err());
        assert!(parse_kubectl("not json").is_err());
    }

    #[test]
    fn go_versions_follow_osv() {
        assert_eq!(osv_go_version("v1.30.4+k3s1"), "1.30.4");
        assert_eq!(osv_go_version("1.2.3"), "1.2.3");
        assert_eq!(osv_go_version("v1.7.17-k3s1"), "1.7.17-k3s1");
    }

    #[test]
    fn static_extra() {
        let e = Extra::fixed("vault", "1.2.3")
            .osv("Go", "github.com/hashicorp/vault")
            .cpe("cpe:2.3:a:hashicorp:vault:1.2.3:*:*:*:*:*:*:*");
        let Extra::Static(s) = e else { panic!() };
        let c = static_component(&s);
        assert_eq!(c.kind, ComponentKind::Application);
        assert_eq!(c.purl, "pkg:generic/vault@1.2.3");
        assert_eq!(prop(&c, PROP_OSV_NAME), "github.com/hashicorp/vault");
        assert!(!c.properties.contains_key(PROP_VERSION_RAW));
    }

    #[test]
    fn probe_extra_templates() {
        let Extra::Probe(p) = Extra::probe("php", ["php", "-v"], r"PHP (\d+\.\d+\.\d+)")
            .purl("pkg:generic/php@{version}")
            .cpe("cpe:2.3:a:php:php:{version}:*:*:*:*:*:*:*")
        else {
            panic!()
        };
        let c = probe_component(&p, "PHP 8.3.9 (cli) (built: Jul 2024)\n").unwrap();
        assert_eq!(c.version.as_deref(), Some("8.3.9"));
        assert_eq!(c.purl, "pkg:generic/php@8.3.9");
        assert_eq!(prop(&c, PROP_CPE), "cpe:2.3:a:php:php:8.3.9:*:*:*:*:*:*:*");
        assert!(probe_component(&p, "no php here").is_err());
        let mut bad_re = p.clone();
        bad_re.regex = "PHP \\d+".into();
        assert!(validate_probe(&bad_re).is_err());
        bad_re.regex = "(".into();
        assert!(validate_probe(&bad_re).is_err());
    }
}
