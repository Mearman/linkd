//! The program says which version it is.

use std::process::Command;

#[test]
fn the_version_is_the_one_in_the_manifest() {
    let output = Command::new(env!("CARGO_BIN_EXE_linkctl"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        concat!("linkctl ", env!("CARGO_PKG_VERSION"))
    );
}
