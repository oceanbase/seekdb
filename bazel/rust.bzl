"""Expose headers for archived C++ callers without enabling their old link targets."""

load(":cxx.bzl", "cxx_bridge", "cxx_generate")
load(":defs.bzl", "cc_library")

def _platform_label(platform):
    return "//conditions:default" if platform == "default" else "@platforms//os:" + platform

def rust_modules(modules, generated_headers = [], retired_modules = []):
    """Paths in each module are relative to its crate directory.

    features and platform_cfgs configure the CXX generator.
    The crate declares its Rust features and cfgs independently.
    Bridge headers preserve source references for the retired C++ callers.
    The linked bridge libraries are incompatible with supported builds.
    """
    native.alias(
        name = "cxxbridge",
        actual = "@cxxbridge_source//:cxxbridge",
        visibility = ["//visibility:public"],
    )
    cxx_generate(name = "_cxx_header", header = "cxx.h")
    cc_library(
        name = "cxx_headers",
        hdrs = ["cxx.h"],
        visibility = ["//visibility:public"],
    )

    headers = ["cxx.h"] + generated_headers
    for interface, module in modules.items():
        package = module["package"]
        name = interface.replace("-", "_")
        cxx_bridge(
            name = name,
            src = package + ":" + module["bridge"],
            hdrs = [package + ":" + header for header in module.get("headers", [])],
            deps = module.get("deps", []),
            cfgs = select({
                platform: ['feature="%s"' % feature for feature in features]
                for platform, features in module.get("features", {"//conditions:default": []}).items()
            }) + select(module.get("platform_cfgs", {"//conditions:default": []})),
        )
        headers.append(name + ".h")
        cc_library(
            name = name,
            deps = [":" + name + "_bridge"],
            target_compatible_with = ["@platforms//:incompatible"],
            visibility = ["//visibility:public"],
        )

    # Preserve the old labels as incompatible while archived C++ BUILD files refer to them.
    for name in retired_modules:
        for suffix in ["", "_bridge", "_headers"]:
            cc_library(
                name = name + suffix,
                target_compatible_with = ["@platforms//:incompatible"],
                visibility = ["//visibility:public"],
            )

    native.filegroup(
        name = "generated_headers",
        srcs = headers,
        visibility = ["//visibility:public"],
    )
    cc_library(
        name = "bridges",
        target_compatible_with = ["@platforms//:incompatible"],
        visibility = ["//visibility:public"],
    )
