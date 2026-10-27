//! Minimal binary for the real-process exit code tests: it runs the same
//! `infrazeug_api::run` dispatch as a playbook binary, without any infra.

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let res = rt.block_on(infrazeug_api::run(
        std::env::args(),
        infrazeug_api::RunConfig::new("sbom-probe"),
        |_| panic!("sbom-probe has no infra"),
    ));
    if let Err(e) = res {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
