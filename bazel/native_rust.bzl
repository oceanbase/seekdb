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

def _rust_executable_link(ctx):
    binary = ctx.attr.binary[DefaultInfo]
    output = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = output, target_file = binary.files_to_run.executable, is_executable = True)
    return [DefaultInfo(executable = output, runfiles = binary.default_runfiles)]

rust_executable_link = rule(
    implementation = _rust_executable_link,
    attrs = {"binary": attr.label(executable = True, cfg = "target", mandatory = True)},
    executable = True,
)
