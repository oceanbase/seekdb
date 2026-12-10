"""Build the service with Cargo and publish its artifacts through Bazel."""

def _cargo_binary_impl(ctx):
    binary = ctx.actions.declare_file(ctx.label.name)
    messages = ctx.actions.declare_file(ctx.label.name + ".cargo.jsonl")
    cargo = ctx.toolchains["@rules_rust//cargo:toolchain_type"].cargo
    rust = ctx.toolchains["@rules_rust//rust:toolchain_type"]
    profile = "ci" if ctx.var["COMPILATION_MODE"] == "fastbuild" else "release"

    ctx.actions.run(
        executable = ctx.file._python,
        arguments = [
            ctx.file._driver.path,
            ctx.file._manifest.path,
            cargo.path,
            rust.rustc.path,
            rust.target_flag_value,
            profile,
            "yes" if ctx.attr.line_tables_only else "no",
            binary.path,
            messages.path,
        ],
        inputs = [ctx.file._driver, ctx.file._manifest, ctx.file._lockfile],
        tools = [cargo, rust.rustc],
        outputs = [binary, messages],
        mnemonic = "CargoBuild",
        progress_message = "Building %{label} with Cargo",
        use_default_shell_env = True,
        # Cargo tracks the workspace sources, registry and compiler cache.
        # The launcher supplies an invocation ID in the action environment
        # so Cargo can check workspace changes on every service build.
        execution_requirements = {"local": "1", "no-cache": "1"},
    )
    return [
        DefaultInfo(executable = binary),
        OutputGroupInfo(cargo_messages = depset([messages])),
    ]

cargo_binary = rule(
    implementation = _cargo_binary_impl,
    executable = True,
    attrs = {
        "line_tables_only": attr.bool(),
        "_driver": attr.label(default = "//bazel:cargo_binary.py", allow_single_file = True),
        "_manifest": attr.label(default = "//:Cargo.toml", allow_single_file = True),
        "_lockfile": attr.label(default = "//:Cargo.lock", allow_single_file = True),
        "_python": attr.label(default = "@host_tools//:python", allow_single_file = True, cfg = "exec"),
    },
    toolchains = ["@rules_rust//cargo:toolchain_type", "@rules_rust//rust:toolchain_type"],
)
