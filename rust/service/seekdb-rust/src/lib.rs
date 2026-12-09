// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! One static library (and one Rust runtime/allocator) for all seekdb components.
pub use compression;
pub use config as parameter_config;
pub use crypto;
#[cfg(feature = "native-http")]
pub use http_client;
pub use file_io;
pub use fulltext;
pub use fulltext_analysis;
pub use in_process;
pub use json;
pub use local as local_storage;
pub use logger::*;
pub use math;
pub use micro_block;
pub use mvt;
pub use number_parser;
pub use path_utils;
pub use pl_runtime;
pub use regex_engine;
pub use spatial_covering;
pub use mysql_service as network;
#[cfg(not(target_family = "wasm"))]
pub use standby_rpc;
pub use fulltext_query;
pub use parser;
pub use scalar;
pub use binding;
pub use storage_io;
pub use id_allocator;
pub use table_access;
pub use uuid_generator;
pub use vector_engine;
pub use vector_kernels;
pub use tmp_file;
pub use transaction;
pub use tablet_storage;
pub use wal;
pub use xml_parser;
