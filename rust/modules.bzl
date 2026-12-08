"""CXX interfaces exposed to C++ callers; Rust targets live in each crate."""

load("//rust/sql-nio:features.bzl", "FEATURES")
load("//rust/storage-io:features.bzl", IO_FEATURES = "FEATURES")

MODULES = {
    "file-io": {"bridge": "src/bridge.rs", "features": IO_FEATURES},
    "storage-io": {
        "bridge": "src/bridge.rs",
        "headers": ["include/callback_adapter.h"],
        "deps": [":file_io_headers"],
        "features": IO_FEATURES,
    },
    "tmp-file": {"bridge": "src/bridge.rs"},
    "fulltext-analysis": {"bridge": "src/bridge.rs", "headers": ["include/charset.h"]},
    "wal": {"bridge": "src/bridge.rs", "headers": ["include/callbacks.h"]},
    "transaction": {
        "bridge": "src/bridge.rs",
        "headers": ["include/commit_notification.h"],
        "deps": [":wal_headers"],
    },
    "tablet-storage": {
        "bridge": "src/bridge.rs",
        "headers": ["include/index_range_reader.h", "include/tablet_image_stream.h"],
        "deps": [":transaction_headers"],
    },
    "mvt": {"bridge": "src/bridge.rs"},
    "fulltext": {"bridge": "src/bridge.rs"},
    "fulltext-ranking": {
        "crate_dir": "fulltext",
        "bridge": "src/rank_bridge.rs",
        "headers": ["include/posting_source.h"],
        "deps": [":fulltext_headers"],
    },
    "micro-block": {
        "bridge": "src/bridge.rs",
        "headers": ["include/rowkey_callbacks.h"],
    },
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
    "logger": {"bridge": "src/bridge.rs"},
    "number-parser": {"bridge": "src/bridge.rs"},
    "sql-nio": {
        "bridge": "src/bridge.rs",
        "headers": ["include/callbacks.h"],
        "features": FEATURES,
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
