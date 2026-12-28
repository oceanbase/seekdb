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

//! Bitmap access for a strict anti lookup or an outer join with ON probes.
use crate::{LogicalOperator, ScalarProbe, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

#[derive(Clone)]
pub enum Bitmap {
    Exclude {
        index: Oid,
        value: i64,
        direct: bool,
    },
    Probes {
        outer: Option<Oid>,
        inner: Option<Oid>,
        queries: Vec<(usize, Oid)>,
    },
}

fn full<C: Statistics>(
    catalog: &mut C,
    mut node: &LogicalOperator<'_>,
) -> Result<Option<Oid>, C::Error> {
    use LogicalOperator::*;
    while let Project { input, .. } | Filter { input, .. } | Inline { input, .. } = node {
        node = input
    }
    let Scan { table, .. } = node else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    catalog.full_bitmap(table)
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    rows: Option<f32>,
) -> Result<Option<Bitmap>, C::Error> {
    use LogicalOperator::*;
    let Join {
        left,
        right,
        conditions: on,
        kind: query::JoinKind::Left,
        on_probes,
        ..
    } = node
    else {
        return Ok(None);
    };
    if matches!(left.as_ref(), Join { .. }) || matches!(right.as_ref(), Join { .. }) {
        return Ok(None);
    }
    if !on_probes.is_empty() {
        if catalog.index_scans_enabled() {
            return Ok(None);
        }
        let outer = full(catalog, left)?;
        let inner = full(catalog, right)?;
        let mut queries = Vec::new();
        for (id, probe) in on_probes {
            let input = match probe {
                ScalarProbe::Rows(rows) => &rows.input,
                ScalarProbe::RowTest { input, .. } | ScalarProbe::Query { input, .. } => {
                    input.as_ref()
                }
            };
            if let Some(index) = full(catalog, input)? {
                queries.push((*id, index));
            }
        }
        return Ok(Some(Bitmap::Probes {
            outer,
            inner,
            queries,
        }));
    }
    let Scan {
        table, relation, ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let relation = *relation;
    let (
        [
            Predicate::NullTest {
                row_width: None,
                operand: Expr::Column(ColumnRef::Column(v)),
                negated: false,
            },
        ],
        [
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            },
        ],
    ) = (filters, on.as_slice())
    else {
        return Ok(None);
    };
    if v.relation != relation
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !v.column_type.sql_type.is_signed_integer()
    {
        return Ok(None);
    }
    let (Expr::Column(ColumnRef::Column(field)), Expr::SignedInteger { value, .. }) =
        (if matches!(left, Expr::Column(_)) {
            (left, right)
        } else {
            (right, left)
        })
    else {
        return Ok(None);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(None);
    };
    if field.relation != relation || field.catalog_id() != Some(id) {
        return Ok(None);
    }

    catalog.prepare_access(table, &[])?;
    if catalog.index_scans_enabled() && rows.is_some_and(|n| n <= 4.) {
        if let Some(index) = catalog.bitmap_path(table, id.0, true)? {
            return Ok(Some(Bitmap::Exclude {
                index,
                value: *value,
                direct: true,
            }));
        }
    }
    Ok(catalog
        .bitmap_path(table, id.0, false)?
        .map(|index| Bitmap::Exclude {
            index,
            value: *value,
            direct: false,
        }))
}

#[derive(Clone, Copy)]
pub struct Range {
    pub column: u64,
    pub index: Oid,
    pub comparison: Comparison,
    pub value: i64,
}

/// Two restricted inputs with a correlated endpoint in the build key.
pub(in crate::physical_planner::join) fn endpoint<C: Statistics>(
    catalog: &mut C,
    left: &LogicalOperator<'_>,
    right: &LogicalOperator<'_>,
    early: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<[Range; 2]>, C::Error> {
    let (LogicalOperator::Scan { table: a, .. }, LogicalOperator::Scan { table: b, .. }) =
        (left, right)
    else {
        return Ok(None);
    };
    if filters.len() != 1 || early.len() != 1 {
        return Ok(None);
    }
    let mut indexed = [None, None];
    for test in early.iter().chain(filters) {
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(key)),
            right: Expr::SignedInteger { value, .. },
            ..
        } = test
        else {
            return Ok(None);
        };
        let Some(column) = key.catalog_id() else {
            return Ok(None);
        };
        let Some(comparison) = access::key_comparison(*operator) else {
            return Ok(None);
        };
        if !matches!(
            comparison,
            Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
        ) {
            return Ok(None);
        }
        let Some(source) = [a, b].get(key.relation.0).copied() else {
            return Ok(None);
        };
        catalog.prepare_access(source, &[])?;
        let Some(index) = catalog.bitmap_path(source, column.0, true)? else {
            return Ok(None);
        };
        indexed[key.relation.0] = Some(Range {
            column: column.0,
            index,
            comparison,
            value: *value,
        });
    }
    Ok(match indexed {
        [Some(l), Some(r)] => Some([l, r]),
        _ => None,
    })
}
