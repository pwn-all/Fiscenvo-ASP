//! The binary refuses to start without its configuration, naming what is missing (and never prints secrets).

#[test]
fn refuses_to_start_without_configuration() {
    // Nothing of the test's environment but what coverage measurement needs.
    let keep = std::env::vars().filter(|(k, _)| k.starts_with("LLVM_") || k.starts_with("CARGO_LLVM_COV"));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_asp-worker")).env_clear().envs(keep).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("PEPPOL_STAGE is required"), "{err}");
}
