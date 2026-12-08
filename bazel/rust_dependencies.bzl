"""Check the Cargo workspace's direct local dependencies during a Bazel build."""

def _rust_workspace_repository_impl(ctx):
    manifest = ctx.path(ctx.attr.manifest)
    sdk = ctx.path(ctx.attr.cargo_sdk).dirname
    cargo = sdk.get_child("bin").get_child("cargo.exe" if ctx.os.name.startswith("windows") else "cargo")
    ctx.watch(cargo)
    ctx.watch(manifest)
    ctx.watch(ctx.path(ctx.attr.lockfile))
    result = ctx.execute([
        cargo,
        "metadata",
        "--no-deps",
        "--locked",
        "--offline",
        "--format-version=1",
        "--manifest-path",
        manifest,
    ])
    if result.return_code:
        fail("Could not read Cargo workspace dependencies:\n" + result.stderr)

    metadata = json.decode(result.stdout)
    package_paths = {}
    for package in metadata["packages"]:
        package_manifest = ctx.path(package["manifest_path"])
        ctx.watch(package_manifest)
        package_paths[str(package_manifest.dirname)] = package["name"]

    graph = {}
    for package in metadata["packages"]:
        dependencies = {}
        for dependency in package["dependencies"]:
            path = dependency.get("path")
            name = package_paths.get(str(ctx.path(path))) if path else None
            if name:
                kind = dependency["kind"]
                key = kind + "/" + name if kind else name
                dependencies[key] = True
        graph[package["name"]] = sorted(dependencies)

    ctx.file("dependencies.json", json.encode(graph))
    ctx.file("BUILD.bazel", 'exports_files(["dependencies.json"])\n')

rust_workspace_repository = repository_rule(
    implementation = _rust_workspace_repository_impl,
    attrs = {
        "cargo_sdk": attr.label(mandatory = True),
        "lockfile": attr.label(mandatory = True),
        "manifest": attr.label(mandatory = True),
    },
)

def _rust_dependency_check_impl(ctx):
    stamp = ctx.actions.declare_file(ctx.label.name + ".stamp")
    ctx.actions.run(
        executable = ctx.file._python,
        inputs = [ctx.file._checker, ctx.file.graph, ctx.file.policy],
        outputs = [stamp],
        arguments = [ctx.file._checker.path, ctx.file.graph.path, ctx.file.policy.path, stamp.path],
        mnemonic = "RustDependencyCheck",
    )
    return [DefaultInfo(files = depset([stamp]))]

rust_dependency_check = rule(
    implementation = _rust_dependency_check_impl,
    attrs = {
        "graph": attr.label(allow_single_file = True, mandatory = True),
        "policy": attr.label(allow_single_file = True, mandatory = True),
        "_checker": attr.label(default = "//bazel:rust_dependency_check.py", allow_single_file = True),
        "_python": attr.label(default = "@host_tools//:python", allow_single_file = True, cfg = "exec"),
    },
)
