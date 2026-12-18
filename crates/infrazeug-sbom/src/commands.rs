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
        PackageManager::Pacman => &["pacman", "-Q"],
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

/// Exit status of [`image_scan`] when neither `k3s` nor `ctr` exists.
pub const SCAN_NO_CONTAINERD: i32 = 127;
/// Exit status of [`image_scan`] when none of the refs is in containerd's
/// `k8s.io` namespace on this node.
pub const SCAN_IMAGE_ABSENT: i32 = 3;
/// Exit status of [`image_scan`] when `ctr images ls` fails (containerd
/// unreachable, permission denied). Reported once per machine.
pub const SCAN_CONTAINERD_UNREACHABLE: i32 = 6;

/// Largest file the image scan reads, in bytes.
pub const SCAN_MAX_FILE: u64 = 20 * 1024 * 1024;

/// Shell script behind [`image_scan`].
///
/// Positional parameters: the section nonce, then candidate image refs. It
/// mounts the first ref containerd knows read-only (`images mount` without
/// `--rw`) in a `mktemp -d` directory, prints delimited sections, and unmounts
/// and removes the directory from an `EXIT` trap, so cleanup also runs on
/// errors and signals. Files are only read when their fully resolved path is a
/// regular file inside the mount, so an absolute symlink in an image cannot
/// pull in host files. The directory is removed with `rmdir`, never `rm -rf`.
pub const IMAGE_SCAN_SCRIPT: &str = r#"nonce=$1; shift
M="@@infrazeug:$nonce"
emit() { printf '%s:%s@@\n' "$M" "$1"; }
if command -v k3s >/dev/null 2>&1; then
  ctr="k3s ctr"; cri="k3s crictl"
elif command -v ctr >/dev/null 2>&1; then
  ctr="ctr"; cri=""; if command -v crictl >/dev/null 2>&1; then cri="crictl"; fi
else
  exit 127
fi
ref=
list=$($ctr -n k8s.io images ls -q 2>&1) || { printf '%s\n' "$list" >&2; exit 6; }
for r in "$@"; do
  if printf '%s\n' "$list" | grep -Fxq -- "$r"; then ref=$r; break; fi
done
[ -n "$ref" ] || exit 3
mounted=
dir=
cleanup() {
  if [ -n "$mounted" ]; then
    $ctr -n k8s.io images unmount --rm "$dir" >/dev/null 2>&1 || umount "$dir" >/dev/null 2>&1
  fi
  if [ -n "$dir" ]; then rmdir "$dir" 2>/dev/null; fi
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM
dir=$(mktemp -d) || exit 4
real=$(readlink -f -- "$dir") && dir=$real
mounted=1
$ctr -n k8s.io images mount "$ref" "$dir" >/dev/null || exit 5
safe() {
  r=$(readlink -f -- "$dir/$1" 2>/dev/null) || return 1
  case "$r" in "$dir"/*) ;; *) return 1 ;; esac
  [ -f "$r" ] || return 1
  [ "$(wc -c <"$r")" -le 20971520 ] || return 1
  printf '%s' "$r"
}
dump() {
  p=$(safe "$2") || return 1
  emit "$1"; cat -- "$p"; printf '\n'
}
dump os-release etc/os-release || dump os-release usr/lib/os-release
dump dpkg-status var/lib/dpkg/status
for f in "$dir"/var/lib/dpkg/status.d/*; do
  case "$f" in *.md5sums) continue ;; esac
  dump dpkg-status "${f#"$dir"/}"
done
dump apk lib/apk/db/installed
if [ -d "$dir/var/lib/rpm" ] || [ -d "$dir/usr/lib/sysimage/rpm" ]; then
  if command -v rpm >/dev/null 2>&1; then
    if rpmout=$(rpm --root "$dir" -qa --queryformat '%{NAME}\t%{EPOCH}\t%{VERSION}\t%{RELEASE}\t%{ARCH}\n' 2>/dev/null); then
      emit rpm; printf '%s\n' "$rpmout"
    else
      emit rpm-failed
    fi
  else
    emit rpm-unchecked
  fi
fi
if [ -n "$cri" ]; then
  if crijson=$($cri inspecti -o json "$ref" 2>/dev/null); then
    emit crictl; printf '%s\n' "$crijson"
  else
    emit crictl-failed
  fi
else
  emit crictl-missing
fi
for root in app var/www/html srv usr/src/app var/www; do
  r=$(readlink -f -- "$dir/$root" 2>/dev/null) || continue
  case "$r" in "$dir"/*) ;; *) continue ;; esac
  [ -d "$r" ] || continue
  find -P "$r" -maxdepth 3 -name node_modules -prune -o -type f \( -name composer.lock -o -name package-lock.json \) -print 2>/dev/null
done | sort -u | while IFS= read -r f; do
  rel=${f#"$dir"/}
  dump "lock:/$rel" "$rel"
done
emit done
"#;

/// Scan one container image on the node, read-only, in a single round trip.
///
/// `nonce` makes the section delimiters unguessable for image content;
/// `refs` are candidate names of the image in containerd (tag ref, digest
/// ref). Run it behind the same `sudo`/`env` wrapper as the cluster commands.
/// Exit [`SCAN_NO_CONTAINERD`] and [`SCAN_IMAGE_ABSENT`] are not failures.
pub fn image_scan(nonce: &str, refs: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["sh", "-c", IMAGE_SCAN_SCRIPT, "sh", nonce]
        .map(String::from)
        .to_vec();
    a.extend(refs.iter().cloned());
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
    fn pacman_lists_name_and_version() {
        assert_eq!(os_packages(PackageManager::Pacman), ["pacman", "-Q"]);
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

    #[test]
    fn image_scan_mounts_read_only_and_always_cleans_up() {
        let a = image_scan("n0nce", &["docker.io/library/php:8.2".into()]);
        assert_eq!(&a[..2], ["sh", "-c"]);
        assert_eq!(&a[3..], ["sh", "n0nce", "docker.io/library/php:8.2"]);
        let s = &a[2];
        assert!(s.contains("images mount \"$ref\" \"$dir\""));
        assert!(!s.contains("--rw"), "mount must stay read-only");
        assert!(s.contains("trap cleanup EXIT"));
        assert!(s.contains("images unmount") && s.contains("rmdir"));
        assert!(!s.contains("rm -rf"));
        assert!(s.contains("k3s ctr") && s.contains("k3s crictl"));
        assert!(s.contains("mktemp -d"));
        // Refs are positional parameters, never spliced into the script.
        assert!(!s.contains("php:8.2"));
    }
}
