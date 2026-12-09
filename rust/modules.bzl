"""CXX interfaces exposed to C++ callers; Rust targets live in each crate."""

load("//rust/service/mysql-service:features.bzl", "FEATURES")
load("//rust/storage/storage-io:features.bzl", IO_FEATURES = "FEATURES")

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
    "fulltext-query": {"package": "//rust/retrieval/fulltext-query", "bridge": "src/bridge.rs"},
    "file-io": {"package": "//rust/storage/file-io", "bridge": "src/bridge.rs", "features": IO_FEATURES},
    "storage-io": {
        "package": "//rust/storage/storage-io",
        "bridge": "src/bridge.rs",
        "headers": ["include/callback_adapter.h", "include/maintenance.h", "include/physical_files.h", "include/runtime.h"],
        "deps": [":file_io_headers", ":local_headers"],
        "features": IO_FEATURES,
    },
    "tmp-file": {"package": "//rust/storage/tmp-file", "bridge": "src/bridge.rs"},
    "wal": {"package": "//rust/replication/wal", "bridge": "src/bridge.rs", "headers": ["include/callbacks.h"]},
    "mvt": {"package": "//rust/libraries/mvt", "bridge": "src/bridge.rs"},
    "fulltext-analysis": {
        "package": "//rust/retrieval/fulltext-analysis",
        "bridge": "src/bridge.rs",
        "headers": ["include/charset.h"],
    },
    "fulltext": {"package": "//rust/retrieval/fulltext", "bridge": "src/bridge.rs"},
    "transaction": {
        "package": "//rust/transaction/transaction",
        "bridge": "src/bridge.rs",
        "headers": ["include/commit_notification.h"],
        "deps": [":wal_headers"],
    },
    "tablet-storage": {
        "package": "//rust/storage/tablet-storage",
        "bridge": "src/bridge.rs",
        "headers": ["include/index_range_reader.h", "include/tablet_image_stream.h"],
        "deps": [":transaction_headers"],
    },
    "fulltext-ranking": {
        "package": "//rust/retrieval/fulltext",
        "bridge": "src/rank_bridge.rs",
        "headers": ["include/posting_source.h"],
        "deps": [":fulltext_headers"],
    },
    "micro-block": {
        "package": "//rust/storage/micro-block",
        "bridge": "src/bridge.rs",
        "headers": ["include/rowkey_callbacks.h"],
    },
    "standby-rpc": {
        "package": "//rust/replication/standby-rpc",
        "bridge": "src/bridge.rs",
        "headers": ["include/service.h"],
        "exclude_platforms": ["emscripten"],
    },
    "local": {
        "package": "//rust/runtime/local",
        "bridge": "src/bridge.rs",
        "headers": ["include/callbacks.h"],
        "deps": [":file_io_headers"],
    },
    "config": {
        "package": "//rust/runtime/config",
        "bridge": "generated_config.rs",
        "headers": ["include/check_callback.h", "config_checkers.h"],
        "deps": [":local_headers"],
    },
    "startup-config": {"package": "//rust/runtime/config", "bridge": "src/startup_bridge.rs"},
    "id-allocator": {
        "package": "//rust/runtime/id-allocator",
        "bridge": "src/bridge.rs",
        "headers": ["include/reservation_log.h"],
    },
    "logger": {"package": "//rust/runtime/logger", "bridge": "src/bridge.rs"},
    "number-parser": {"package": "//rust/libraries/number-parser", "bridge": "src/bridge.rs"},
    "sql-nio": {
        "package": "//rust/service/mysql-service",
        "bridge": "src/bridge.rs",
        "features": FEATURES,
        "platform_cfgs": _CXX_TARGET_OS,
    },
    "regex-engine": {"package": "//rust/libraries/regex-engine", "bridge": "src/bridge.rs"},
    "xml-parser": {"package": "//rust/libraries/xml-parser", "bridge": "src/bridge.rs", "headers": ["include/callbacks.h"]},
    "compression": {"package": "//rust/libraries/compression", "bridge": "src/bridge.rs"},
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
    "json": {"package": "//rust/libraries/json", "bridge": "src/bridge.rs", "headers": ["include/binary_source.h", "include/schema_pattern.h", "include/read.h"], "deps": ["//rust/libraries/json:schema_pattern"]},
    "sql-text": {"package": "//rust/sql/sql-engine", "bridge": "src/text/bridge.rs"},
    "sql-scalar": {"package": "//rust/sql/scalar", "bridge": "src/bridge.rs"},
    "pl-runtime": {
        "package": "//rust/sql/pl-runtime",
        "bridge": "src/bridge.rs",
        "headers": ["include/pl_runtime_time_zone.h"],
    },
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
    "vector-kernels": {"package": "//rust/libraries/vector-kernels", "bridge": "src/bridge.rs"},
    "vector-engine": {
        "package": "//rust/retrieval/vector-engine",
        "bridge": "src/bridge.rs",
        "headers": ["include/vsag_backend.h"],
        "deps": ["//rust/retrieval/vector-engine:vsag_backend_headers"],
    },
    "path-utils": {"package": "//rust/runtime/path-utils", "bridge": "src/bridge.rs"},
    "in-process": {
        "package": "//rust/service/in-process",
        "bridge": "src/bridge.rs",
        "headers": ["include/in_process_server.h"],
        "exclude_platforms": ["windows", "emscripten"],
    },
}
