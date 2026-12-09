"""CXX interfaces exposed to C++ callers; Rust targets live in each crate."""

load("//rust/service/mysql-service:features.bzl", "FEATURES")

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
    "transactions": {"package": "//rust/transaction/transactions", "bridge": "src/bridge.rs", "headers": ["include/transaction.h"]},
    "table-access": {
        "deps": [":transactions_headers"],
        "package": "//rust/catalog/table-access",
        "bridge": "src/bridge.rs",
        "headers": [
            "include/catalog_bootstrap.h",
            "include/ddl_task.h",
            "include/engine.h",
            "include/timezone.h",
            "include/vector_task.h",
        ],
    },
    "mvt": {"package": "//rust/libraries/mvt", "bridge": "src/bridge.rs"},
    "standby-rpc": {
        "package": "//rust/replication/standby-rpc",
        "bridge": "src/bridge.rs",
        "headers": ["include/service.h"],
        "exclude_platforms": ["emscripten"],
    },
    "logger": {"package": "//rust/runtime/logger", "bridge": "src/bridge.rs"},
    "sql-nio": {
        "package": "//rust/service/mysql-service",
        "bridge": "src/bridge.rs",
        "features": FEATURES,
        "platform_cfgs": _CXX_TARGET_OS,
    },
    "regex-engine": {"package": "//rust/libraries/regex-engine", "bridge": "src/bridge.rs"},
    "crypto": {
        "package": "//rust/libraries/crypto",
        "bridge": "src/bridge.rs",
        "headers": ["include/sdk.h"],
        "deps": ["//rust/libraries/crypto:sdk_headers"],
    },
    "spatial-covering": {"package": "//rust/libraries/spatial-covering", "bridge": "src/bridge.rs"},
    "http-client": {
        "package": "//rust/runtime/http-client",
        "bridge": "src/bridge.rs",
        "headers": ["include/sdk.h"],
        "deps": select({
            "@platforms//os:emscripten": [],
            "//conditions:default": ["//rust/runtime/http-client:sdk_headers"],
        }),
        "exclude_platforms": ["emscripten"],
    },
    "sql-text": {"package": "//rust/sql/sql-engine", "bridge": "src/text/bridge.rs"},
    "sql-binding": {
        "package": "//rust/sql/binding",
        "bridge": "src/bridge.rs",
        "headers": ["include/temporal_converter.h"],
    },
    "native-sql": {
        "package": "//rust/service/sql-session",
        "bridge": "src/native_bridge.rs",
        "headers": ["include/native_catalog.h", "include/native_transaction.h"],
    },
    "uuid-generator": {"package": "//rust/libraries/uuid-generator", "bridge": "src/bridge.rs"},
    "math": {"package": "//rust/libraries/math", "bridge": "src/bridge.rs"},
    "vector-engine": {
        "package": "//rust/retrieval/vector-engine",
        "bridge": "src/bridge.rs",
        "headers": ["include/vsag_backend.h"],
        "deps": ["//rust/retrieval/vector-engine:vsag_backend_headers"],
    },
    "in-process": {
        "package": "//rust/service/in-process",
        "bridge": "src/bridge.rs",
        "headers": ["include/in_process_server.h"],
        "exclude_platforms": ["windows", "emscripten"],
    },
}
