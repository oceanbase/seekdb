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

use crate::{bind_query, Expression, QueryContext};

#[cxx::bridge(namespace = "oceanbase::sql::binding")]
mod ffi {
    enum ConstantKind {
        Null,
        SignedInteger,
        UnsignedInteger,
    }

    enum BindStatus {
        Bound,
        Unsupported,
        InvalidSourceSpan,
    }

    struct ProjectionBinding {
        status: BindStatus,
        projection: Vec<Projection>,
    }

    struct Projection {
        kind: ConstantKind,
        integer: u64,
        length: i16,
        precision: i16,
        source_name: Vec<u8>,
        display_name: Vec<u8>,
        explicit_alias: bool,
    }

    unsafe extern "C++" {
        include!("rust/sql_parser.h");
        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;
    }

    extern "Rust" {
        fn bind_projection_query(
            syntax: &Node,
            original_sql: &[u8],
            decimal_integers: bool,
        ) -> ProjectionBinding;
    }
}

fn bind_projection_query(
    syntax: &sql_parser::Node,
    original_sql: &[u8],
    decimal_integers: bool,
) -> ffi::ProjectionBinding {
    use ffi::BindStatus;
    let query = match bind_query(syntax, original_sql, QueryContext { decimal_integers }) {
        Ok(Some(query)) => query,
        result => {
            return ffi::ProjectionBinding {
                status: match result {
                    Ok(_) => BindStatus::Unsupported,
                    Err(crate::BindError::InvalidSourceSpan) => BindStatus::InvalidSourceSpan,
                },
                projection: Vec::new(),
            };
        }
    };
    let projection = query
        .projection
        .into_iter()
        .map(|column| {
            let (kind, integer, length, precision) = match column.expression {
                Expression::Null => (ffi::ConstantKind::Null, 0, 0, 0),
                Expression::SignedInteger {
                    value,
                    length,
                    precision,
                } => (
                    ffi::ConstantKind::SignedInteger,
                    value as u64,
                    length,
                    precision,
                ),
                Expression::UnsignedInteger {
                    value,
                    length,
                    precision,
                } => (ffi::ConstantKind::UnsignedInteger, value, length, precision),
            };
            ffi::Projection {
                kind,
                integer,
                length,
                precision,
                source_name: column.source_name.to_vec(),
                display_name: column.display_name.to_vec(),
                explicit_alias: column.explicit_alias,
            }
        })
        .collect();
    ffi::ProjectionBinding {
        status: BindStatus::Bound,
        projection,
    }
}
