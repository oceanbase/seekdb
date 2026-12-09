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

//! Native SQL connection, statement orchestration and engine adapters.

pub mod native_transaction;
mod native_principal;
pub mod native_catalog;
mod native_bridge;
mod native_session_variables;
mod native_time_zone;
mod native_connection;
mod statement_adapter;
mod native_auth;
mod connection_id;
mod core_history;
mod runtime_settings;
/// Native command inputs and outputs shared with the MySQL service.
pub mod native_client {
    pub use sql_engine::{QueryBatches, SelectColumn};
    pub use sql_engine::{StackBounds, StatementTime};
    pub use sql_engine::kill_query_target;
    pub use crate::connection_id::ConnectionId;
    #[cfg(not(target_os = "emscripten"))]
    pub use crate::native_auth::fresh_challenge;
    pub use crate::native_auth::{open_authenticated_connection, LoginRequest};
    pub use crate::native_bridge::ffi::{
        NativeColumnType, NativeConnectionCode, NativeConnectionResult,
        NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult, NativeTextRow,
    };
    pub use crate::native_connection::{NativeConnection, QueryResultSink, StatementReply, QUERY_INTERRUPTED};
    pub use crate::native_session_variables::{SessionDefaults, SessionOverrides, MYSQL_COMPATIBILITY_VERSION};
}
