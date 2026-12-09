"""CXX interfaces exposed to C++ callers; Rust targets live in each crate."""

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
    "regex-engine": {"package": "//rust/libraries/regex-engine", "bridge": "src/bridge.rs"},
    "crypto": {
        "package": "//rust/libraries/crypto",
        "bridge": "src/bridge.rs",
        "headers": ["include/sdk.h"],
        "deps": ["//rust/libraries/crypto:sdk_headers"],
    },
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
