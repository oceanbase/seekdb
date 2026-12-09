"""Build the Rust implementation without enabling its CXX adapters."""

load("@rules_rust//rust:defs.bzl", "rust_library")

def native_rust_library(crate_name, deps):
    rust_library(
        name = crate_name,
        crate_name = crate_name,
        crate_root = "src/lib.rs",
        srcs = native.glob(
            ["src/**/*.rs"],
            exclude = ["src/**/bridge.rs", "src/**/bridge/**/*.rs", "src/**/rank_bridge.rs"],
        ),
        edition = "2021",
        deps = deps,
    )
