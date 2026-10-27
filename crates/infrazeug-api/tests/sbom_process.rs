//! Real-process exit codes for `sbom`: the in-process tests cannot see
//! `process::exit`.

use std::process::Command;

fn probe() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sbom-probe"))
}

#[test]
fn unknown_machine_exits_2() {
    let d = tempfile::tempdir().unwrap();
    let out = probe()
        .args(["sbom", "show", "nosuch", "--store"])
        .arg(d.path())
        .output()
        .expect("spawn sbom-probe");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown machine `nosuch`"), "{err}");
}

#[test]
fn bad_timestamp_exits_2_and_list_exits_0() {
    let d = tempfile::tempdir().unwrap();
    let st = infrazeug_sbom::Store::new(d.path());
    let sbom = infrazeug_sbom::Sbom {
        machine: "m1".into(),
        generated_at: None,
        distro: None,
        components: Vec::new(),
    };
    st.save("m1", &infrazeug_sbom::cyclonedx::render(&sbom, false))
        .unwrap();
    let bad = probe()
        .args(["sbom", "show", "m1", "--at", "yesterday", "--store"])
        .arg(d.path())
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let ok = probe()
        .args(["sbom", "list", "--store"])
        .arg(d.path())
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
}
