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

//! Requirements for an integer equality probe served from an index alone.

use super::access::{matching_keys, search_keys};
use query::{ColumnRef, Comparison, Expr, Predicate, TargetEntry};

pub struct CoveringPoint {
    pub column: u64,
    pub value: i64,
    pub required: Vec<u64>,
}

/// The catalog must confirm that the index stores every required column.
/// A signed index may also supply the primary key from its row locator.
pub fn covering_point(
    filter: &[Predicate],
    projection: &[TargetEntry<'_>],
    primary: Option<u64>,
) -> Option<CoveringPoint> {
    let [Predicate::Compare { left, right, .. }] = filter else {
        return None;
    };
    let column = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { .. })
        | (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) => v,
        _ => return None,
    };
    let id = column.catalog_id()?.0;
    let keys = search_keys(filter);
    let (_, Expr::SignedInteger { value, .. }) = matching_keys(&keys, id, Comparison::Eq).next()?
    else {
        return None;
    };
    let ty = &column.column_type.sql_type;
    if !ty.is_signed_integer() || !ty.accepts_signed(*value) {
        return None;
    }
    let mut required = vec![id];
    for item in projection {
        match &item.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation == column.relation => {
                let projected = v.catalog_id()?.0;
                if projected != id {
                    if Some(projected) != primary {
                        return None;
                    }
                    if required.len() == 1 {
                        required.push(projected);
                    }
                }
            }
            Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Null => {}
            _ => return None,
        }
    }
    Some(CoveringPoint {
        column: id,
        value: *value,
        required,
    })
}
