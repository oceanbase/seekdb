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

//! Process-local persistent storage. KV owns durability and concurrency;
//! records add typed fields, ordered keys and streaming selection, without SQL.
pub mod checkpoint;
pub mod records;
pub mod retention;
pub mod tablet_root;
pub mod telemetry;

pub use kv_api::{Backend, RecordStore, RecordWrite};
