"""Reserve labels still referenced by archived C++ build definitions."""

load(":defs.bzl", "cc_library")

def retired_bridge_labels(modules):
    labels = ["bridges", "cxx_headers"]
    for module in modules:
        labels.extend([module, module + "_bridge", module + "_headers"])
    for label in labels:
        cc_library(
            name = label,
            target_compatible_with = ["@platforms//:incompatible"],
            visibility = ["//visibility:public"],
        )
