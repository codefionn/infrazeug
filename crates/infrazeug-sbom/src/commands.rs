//! Read-only argv the apply hook runs on a machine after the plan finished.
//!
//! Each returns a plain `Vec<String>` so the caller can lower it to a
//! `ShellOp::Run` on any transport. None of them mutate the host.

use crate::model::PackageManager;

/// Print the OS identity, falling back to the usr location.
pub fn os_release() -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        "cat /etc/os-release 2>/dev/null || cat /usr/lib/os-release".into(),
    ]
}

/// List installed host packages in the format the matching parser expects.
pub fn os_packages(pm: PackageManager) -> Vec<String> {
    let v: &[&str] = match pm {
        PackageManager::Dpkg => &[
            "dpkg-query",
            "-W",
            "-f",
            "${Package}\\t${Version}\\t${Architecture}\\t${db:Status-Abbrev}\\t${source:Package}\\t${source:Version}\\n",
        ],
        PackageManager::Apk => &["cat", "/lib/apk/db/installed"],
        PackageManager::Rpm => &[
            "rpm",
            "-qa",
            "--queryformat",
            "%{NAME}\\t%{EPOCH}\\t%{VERSION}\\t%{RELEASE}\\t%{ARCH}\\n",
        ],
    };
    v.iter().map(|s| s.to_string()).collect()
}

/// `helm list -A -o json`. `helm` is the command prefix, e.g. `["helm"]`.
pub fn helm_list(helm: &[String]) -> Vec<String> {
    let mut a = helm.to_vec();
    a.extend(["list", "-A", "--max", "100000", "-o", "json"].map(String::from));
    a
}

/// `kubectl get pods -A -o json`. `kubectl` is the prefix, e.g. `["k3s", "kubectl"]`.
pub fn kubectl_pods(kubectl: &[String]) -> Vec<String> {
    let mut a = kubectl.to_vec();
    a.extend(["get", "pods", "-A", "-o", "json"].map(String::from));
    a
}

/// Run `argv` only if its program exists: `command -v` first, exit 127 when
/// it does not, so the caller can tell "not installed" (silent) from "failed".
/// The program and arguments are passed as positional parameters, never
/// spliced into the script, so no quoting is needed.
pub fn if_installed(argv: &[String]) -> Vec<String> {
    let mut a: Vec<String> = [
        "sh",
        "-c",
        r#"command -v "$1" >/dev/null 2>&1 || exit 127; exec "$@""#,
        "sh",
    ]
    .map(String::from)
    .to_vec();
    a.extend(argv.iter().cloned());
    a
}

/// Exit status [`if_installed`] uses for a missing program.
pub const NOT_INSTALLED: i32 = 127;

fn words(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `k3s --version`.
pub fn k3s_version() -> Vec<String> {
    words(&["k3s", "--version"])
}

/// `k3s ctr version`: client and server version of the bundled containerd.
/// The server half needs access to the containerd socket (usually root).
pub fn k3s_ctr_version() -> Vec<String> {
    words(&["k3s", "ctr", "version"])
}

/// `rke2 --version`.
pub fn rke2_version() -> Vec<String> {
    words(&["rke2", "--version"])
}

/// `helm version` printing only the version.
pub fn helm_version() -> Vec<String> {
    words(&["helm", "version", "--template", "{{.Version}}"])
}

/// `kubectl version --client -o json`.
pub fn kubectl_version() -> Vec<String> {
    words(&["kubectl", "version", "--client", "-o", "json"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpkg_format_matches_parser() {
        let a = os_packages(PackageManager::Dpkg);
        assert_eq!(a[0], "dpkg-query");
        assert!(a[3].starts_with("${Package}\\t${Version}\\t${Architecture}"));
        assert!(a[3].contains("\\t${source:Package}\\t${source:Version}"));
    }

    #[test]
    fn rpm_format_matches_parser() {
        let a = os_packages(PackageManager::Rpm);
        assert_eq!(a[..3], ["rpm", "-qa", "--queryformat"]);
        assert!(a[3].contains("%{EPOCH}"));
    }

    #[test]
    fn apk_reads_db() {
        assert_eq!(
            os_packages(PackageManager::Apk),
            ["cat", "/lib/apk/db/installed"]
        );
    }

    #[test]
    fn k8s_prefixes_are_kept() {
        let k = kubectl_pods(&["k3s".into(), "kubectl".into()]).join(" ");
        assert_eq!(k, "k3s kubectl get pods -A -o json");
        let h = helm_list(&["helm".into()]).join(" ");
        assert!(h.starts_with("helm list -A") && h.ends_with("-o json"));
    }

    #[test]
    fn probe_argv_is_guarded_and_read_only() {
        let a = if_installed(&k3s_version());
        assert_eq!(&a[..2], ["sh", "-c"]);
        assert!(a[2].contains("command -v \"$1\""));
        assert_eq!(&a[3..], ["sh", "k3s", "--version"]);
        assert_eq!(
            helm_version(),
            ["helm", "version", "--template", "{{.Version}}"]
        );
        assert_eq!(kubectl_version().last().map(String::as_str), Some("json"));
    }
}
