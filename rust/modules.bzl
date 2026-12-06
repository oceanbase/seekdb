"""CXX interfaces exposed to C++ callers; Rust targets live in each crate."""

load("//rust/sql-nio:features.bzl", "FEATURES")
load("//rust/storage-io:features.bzl", IO_FEATURES = "FEATURES")

_CXX_TARGET_OS = {
    "@platforms//os:linux": ['target_os="linux"'],
    "@platforms//os:android": ['target_os="android"'],
    "@platforms//os:emscripten": ['target_os="emscripten"'],
    "@platforms//os:ios": ['target_os="ios"'],
    "@platforms//os:macos": ['target_os="macos"'],
    "@platforms//os:windows": ['target_os="windows"'],
    "//conditions:default": ['target_os="unknown"'],
}

MODULES = {
    "table-access": {
        "bridge": "src/bridge.rs",
        "headers": [
            "include/catalog_bootstrap.h",
            "include/ddl_task.h",
            "include/engine.h",
            "include/timezone.h",
            "include/vector_task.h",
        ],
    },
    "file-io": {"bridge": "src/bridge.rs", "features": IO_FEATURES},
    "storage-io": {
        "bridge": "src/bridge.rs",
        "headers": ["include/callback_adapter.h", "include/maintenance.h", "include/physical_files.h", "include/runtime.h"],
        "deps": [":file_io_headers"],
        "features": IO_FEATURES,
        "platform_cfgs": _CXX_TARGET_OS,
    },
    "tmp-file": {"bridge": "src/bridge.rs"},
    "wal": {"bridge": "src/bridge.rs", "headers": ["include/callbacks.h"]},
    "mvt": {"bridge": "src/bridge.rs"},
    "standby-rpc": {
        "bridge": "src/bridge.rs",
        "headers": ["include/service.h"],
        "exclude_platforms": ["emscripten"],
    },
    "local": {
        "bridge": "src/bridge.rs",
        "headers": ["include/callbacks.h"],
        "deps": [":file_io_headers"],
    },
    "config": {
        "bridge": "generated_config.rs",
        "headers": ["include/check_callback.h", "config_checkers.h"],
        "deps": [":local_headers"],
    },
    "startup-config": {"crate": "config", "bridge": "src/startup_bridge.rs"},
    "logger": {"bridge": "src/bridge.rs"},
    "number-parser": {"bridge": "src/bridge.rs"},
    "sql-nio": {
        "bridge": "src/bridge.rs",
        "headers": ["include/callbacks.h"],
        "deps": [":native_sql_headers"],
        "features": FEATURES,
        "platform_cfgs": _CXX_TARGET_OS,
    },
    "regex-engine": {"bridge": "src/bridge.rs"},
    "xml-parser": {"bridge": "src/bridge.rs", "headers": ["include/callbacks.h"]},
    "compression": {"bridge": "src/bridge.rs"},
    "crypto": {
        "bridge": "src/bridge.rs",
        "headers": ["include/sdk.h"],
        "deps": ["//rust/crypto:sdk_headers"],
    },
    "spatial-covering": {"bridge": "src/bridge.rs"},
    "http-client": {
        "bridge": "src/bridge.rs",
        "headers": ["include/sdk.h"],
        "deps": select({
            "@platforms//os:emscripten": [],
            "//conditions:default": ["//rust/http-client:sdk_headers"],
        }),
        "exclude_platforms": ["emscripten"],
    },
    "json": {"bridge": "src/bridge.rs", "headers": ["include/binary_source.h", "include/schema_pattern.h", "include/read.h"], "deps": ["//rust/json:schema_pattern"]},
    "sql-parser": {"bridge": "src/bridge.rs"},
    "sql-command": {
        "bridge": "src/bridge.rs",
        "headers": ["include/command_services.h"],
        "deps": [":sql_parser_headers"],
    },
    "sql-scalar": {"bridge": "src/bridge.rs"},
    "pl-runtime": {
        "bridge": "src/bridge.rs",
        "headers": ["include/pl_runtime_procedures.h", "include/pl_runtime_system_variables.h", "include/pl_runtime_time_zone.h"],
        "deps": [":sql_parser_headers"],
    },
    "sql-binding": {
        "bridge": "src/bridge.rs",
        "headers": ["include/catalog_reader.h", "include/temporal_converter.h"],
        "deps": [":sql_parser_headers"],
    },
    "native-sql": {
        "crate": "sql-binding",
        "bridge": "src/native_bridge.rs",
        "headers": ["include/native_catalog.h", "include/native_transaction.h"],
    },
    "uuid-generator": {"bridge": "src/bridge.rs"},
    "math": {"bridge": "src/bridge.rs"},
    "vector-kernels": {"bridge": "src/bridge.rs"},
    "path-utils": {"bridge": "src/bridge.rs"},
    "in-process": {
        "bridge": "src/bridge.rs",
        "headers": ["include/in_process_server.h"],
        "exclude_platforms": ["windows", "emscripten"],
    },
}
