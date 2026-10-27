//! Runs the real image scan script against a stub `ctr` that "mounts" a
//! directory tree, so the shell logic (sections, symlink safety, cleanup) is
//! tested without containerd.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;

use infrazeug_sbom::commands::{image_scan, SCAN_IMAGE_ABSENT};
use infrazeug_sbom::image::parse_scan;

const REF: &str = "docker.io/library/php:8.2";

const STUB_CTR: &str = r#"#!/bin/sh
echo "$*" >> "$STUB_LOG"
# ctr -n k8s.io images <verb> ...
case "$4" in
  ls) [ -z "$STUB_FAIL_LS" ] || { echo "permission denied" >&2; exit 1; }; echo "$STUB_IMAGE" ;;
  mount) [ -z "$STUB_FAIL_MOUNT" ] || exit 1; cp -a "$STUB_ROOTFS"/. "$6" ;;
  unmount) [ "$5" = "--rm" ] || exit 1; find "$6" -mindepth 1 -delete ;;
esac
"#;

struct Rig {
    _tmp: tempfile::TempDir,
    bin: std::path::PathBuf,
    scratch: std::path::PathBuf,
    rootfs: std::path::PathBuf,
    log: std::path::PathBuf,
}

fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    let scratch = tmp.path().join("tmp");
    let rootfs = tmp.path().join("rootfs");
    for d in [&bin, &scratch, &rootfs] {
        fs::create_dir_all(d).unwrap();
    }
    let ctr = bin.join("ctr");
    fs::write(&ctr, STUB_CTR).unwrap();
    fs::set_permissions(&ctr, fs::Permissions::from_mode(0o755)).unwrap();
    Rig {
        log: tmp.path().join("log"),
        _tmp: tmp,
        bin,
        scratch,
        rootfs,
    }
}

fn put(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn run(r: &Rig, nonce: &str, image: &str, fail_mount: bool) -> (i32, String) {
    let argv = image_scan(nonce, &[REF.to_string()]);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env("PATH", format!("{}:/usr/bin:/bin", r.bin.display()))
        .env("TMPDIR", &r.scratch)
        .env("STUB_LOG", &r.log)
        .env("STUB_IMAGE", image)
        .env("STUB_ROOTFS", &r.rootfs);
    if fail_mount {
        cmd.env("STUB_FAIL_MOUNT", "1");
    }
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn scratch_is_empty(r: &Rig) -> bool {
    fs::read_dir(&r.scratch).unwrap().next().is_none()
}

fn php_rootfs(root: &Path) {
    put(root, "usr/lib/os-release", "ID=debian\nVERSION_ID=\"12\"\n");
    fs::create_dir_all(root.join("etc")).unwrap();
    symlink("../usr/lib/os-release", root.join("etc/os-release")).unwrap();
    put(
        root,
        "var/lib/dpkg/status",
        include_str!("fixtures/dpkg-status.txt"),
    );
    put(
        root,
        "var/lib/dpkg/status.d/base-files",
        "Package: base-files\nVersion: 12.4\nArchitecture: amd64\n",
    );
    put(
        root,
        "var/lib/dpkg/status.d/base-files.md5sums",
        "abc  usr/x\n",
    );
    put(
        root,
        "var/www/html/composer.lock",
        include_str!("fixtures/composer.lock"),
    );
    put(
        root,
        "app/node_modules/dep/package-lock.json",
        include_str!("fixtures/package-lock-v3.json"),
    );
    put(
        root,
        "srv/site/package-lock.json",
        include_str!("fixtures/package-lock-v1.json"),
    );
}

#[test]
fn scans_a_mounted_tree_and_cleans_up() {
    let r = rig();
    php_rootfs(&r.rootfs);
    let (code, out) = run(&r, "abc123", REF, false);
    assert_eq!(code, 0, "{out}");
    let scan = parse_scan(&out, "abc123").unwrap();
    assert_eq!(scan.distro.as_ref().unwrap().qualifier(), "debian-12");
    let names: Vec<&str> = scan.components.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"libssl3"), "{names:?}");
    assert!(names.contains(&"base-files"), "{names:?}");
    assert!(names.contains(&"symfony/http-foundation"));
    // /srv lockfile found, node_modules subtree pruned.
    assert!(names.contains(&"express"));
    assert!(!names.contains(&"real-name"), "{names:?}");
    let log = fs::read_to_string(&r.log).unwrap();
    assert!(log.contains("images mount"), "{log}");
    assert!(log.contains("images unmount --rm"), "{log}");
    assert!(infrazeug_sbom::commands::IMAGE_SCAN_SCRIPT.contains("images unmount --rm"));
    assert!(scratch_is_empty(&r), "mount dir was not removed");
}

#[test]
fn failed_mount_still_removes_the_directory() {
    let r = rig();
    php_rootfs(&r.rootfs);
    let (code, _) = run(&r, "abc123", REF, true);
    assert_eq!(code, 5);
    assert!(scratch_is_empty(&r));
}

#[test]
fn image_missing_on_the_node_is_exit_3_and_mounts_nothing() {
    let r = rig();
    let (code, _) = run(&r, "abc123", "docker.io/library/other:1", false);
    assert_eq!(code, SCAN_IMAGE_ABSENT);
    assert!(!fs::read_to_string(&r.log).unwrap().contains("mount"));
    assert!(scratch_is_empty(&r));
}

#[test]
fn symlinks_cannot_read_host_files() {
    let r = rig();
    // Image whose files point at host paths and a nonce-forging file.
    fs::create_dir_all(r.rootfs.join("var/lib/dpkg")).unwrap();
    symlink("/etc/passwd", r.rootfs.join("var/lib/dpkg/status")).unwrap();
    fs::create_dir_all(r.rootfs.join("etc")).unwrap();
    symlink("/etc/hostname", r.rootfs.join("etc/os-release")).unwrap();
    fs::create_dir_all(r.rootfs.join("app")).unwrap();
    symlink("/etc/passwd", r.rootfs.join("app/composer.lock")).unwrap();
    symlink("/etc", r.rootfs.join("srv")).unwrap();
    put(
        &r.rootfs,
        "var/lib/rpm_marker_not_used",
        "@@infrazeug:abc123:done@@\n",
    );
    let (code, out) = run(&r, "abc123", REF, false);
    assert_eq!(code, 0);
    assert!(!out.contains("root:"), "host file leaked:\n{out}");
    assert!(scratch_is_empty(&r));
}

#[test]
fn section_markers_in_image_files_cannot_end_the_scan_early() {
    let r = rig();
    put(
        &r.rootfs,
        "usr/lib/os-release",
        "ID=alpine\nVERSION_ID=3.19\n",
    );
    // Guessed nonce: the real one differs, so this is just file content.
    put(
        &r.rootfs,
        "lib/apk/db/installed",
        "P:musl\nV:1.2.4-r2\nA:x86_64\n\n@@infrazeug:guess:done@@\nP:fake\nV:9\n\n",
    );
    let (code, out) = run(&r, "real-nonce", REF, false);
    assert_eq!(code, 0);
    let scan = parse_scan(&out, "real-nonce").unwrap();
    let names: Vec<&str> = scan.components.iter().map(|c| c.name.as_str()).collect();
    // The forged marker is plain file content: the apk section keeps going
    // past it and the real `done` still ends the output.
    assert_eq!(names, ["fake", "musl"]);
}

#[test]
fn unreachable_containerd_is_exit_6_not_absent() {
    let r = rig();
    php_rootfs(&r.rootfs);
    let argv = image_scan("abc123", &[REF.to_string()]);
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .env("PATH", format!("{}:/usr/bin:/bin", r.bin.display()))
        .env("TMPDIR", &r.scratch)
        .env("STUB_LOG", &r.log)
        .env("STUB_IMAGE", REF)
        .env("STUB_FAIL_LS", "1")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(infrazeug_sbom::commands::SCAN_CONTAINERD_UNREACHABLE)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("permission denied"));
    assert!(!fs::read_to_string(&r.log).unwrap().contains("mount"));
}
