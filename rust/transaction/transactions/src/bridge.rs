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

use crate::snapshot_pin::{minimum_storage_snapshot, reserve_storage_snapshot, SnapshotPin};

#[cxx::bridge(namespace = "oceanbase::table_access")]
pub(crate) mod ffi {
    unsafe extern "C++" {
        include!("rust/transaction/transactions/include/transaction.h");

        type EngineTransaction;
        type StatementHandle;
        #[namespace = "oceanbase::data_plane"]
        type ILocalTransaction;

        fn begin_transaction(
            read_only: bool,
            deadline: i64,
            code: &mut i32,
        ) -> UniquePtr<EngineTransaction>;
        fn begin_connected_transaction(
            connection_id: u32,
            timeout_us: i64,
            code: &mut i32,
        ) -> UniquePtr<EngineTransaction>;
        fn statement(self: Pin<&mut EngineTransaction>) -> Pin<&mut StatementHandle>;
        fn refresh_statement(self: Pin<&mut EngineTransaction>) -> i32;
        fn start_savepoint_statement(self: Pin<&mut EngineTransaction>, deadline: i64) -> i32;
        fn finish_savepoint_statement(self: Pin<&mut EngineTransaction>, succeeded: bool) -> i32;
        fn finish(self: Pin<&mut EngineTransaction>, commit: bool) -> i32;
        fn descriptor(self: &EngineTransaction) -> *mut ILocalTransaction;
    }
    extern "Rust" {
        type SnapshotPin;
        fn reserve_storage_snapshot() -> Box<SnapshotPin>;
        fn set_snapshot(self: &mut SnapshotPin, scn: i64);
        fn minimum_storage_snapshot() -> i64;
    }
}
