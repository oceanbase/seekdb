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

//! SQL text operations over caller-provided modes and stack limits.

mod bridge;
mod digest;
mod identifier;
mod outline;

struct DdlPrefix {
    length: Option<usize>,
    stack_limit: bool,
}

fn ddl_prefix(sql: &[u8], mode: parser::SqlMode, bounds: parser::StackBounds) -> DdlPrefix {
    if parser::is_single_statement(sql) {
        return DdlPrefix {
            length: Some(sql.len()),
            stack_limit: false,
        };
    }
    let split = parser::split_sql(sql, mode, true, bounds);
    DdlPrefix {
        length: split.ends.first().copied(),
        stack_limit: split.failed && split.error_kind == parser::ParseErrorKind::StackLimit,
    }
}
