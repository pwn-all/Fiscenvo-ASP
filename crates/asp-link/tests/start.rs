//! The binary refuses to start without its certificates, naming what is missing.

#[test]
fn refuses_to_start_without_certificates() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_asp-link")).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "asp-link: --ca is required\n");
}
