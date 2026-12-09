use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var_os("CARGO_FEATURE_LEGACY").is_none() {
        return;
    }
    for input in ["generate.py", "parameters.yaml", "internal_state.yaml"] {
        println!("cargo:rerun-if-changed={input}");
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"))
        .join("generated_config.rs");
    let status = Command::new("python3")
        .args([
            "generate.py",
            "--parameters",
            "parameters.yaml",
            "--internal-state",
            "internal_state.yaml",
            "--rust-output",
        ])
        .arg(&output)
        .status()
        .expect("run the configuration generator with python3");
    assert!(status.success(), "configuration generator failed: {status}");
    println!("cargo:rustc-env=CONFIG_RS={}", output.display());
}
