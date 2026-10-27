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
}
