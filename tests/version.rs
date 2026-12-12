//! `ckvm --version` names the package version: a release asset is checked against it.

use std::process::Command;

#[test]
fn version_flag_prints_the_package_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_ckvm"))
        .arg("--version")
        .output()
        .expect("run ckvm --version");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("ckvm {}", env!("CARGO_PKG_VERSION"))
    );
}
