use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=frame.fbs");
    let status = Command::new("flatc")
        .args(["--rust", "-o"])
        .arg(std::env::var_os("OUT_DIR").unwrap())
        .arg("frame.fbs")
        .status()
        .expect("install flatc 25.2.10 and add it to PATH");
    assert!(status.success());
}
