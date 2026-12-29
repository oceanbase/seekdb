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

//! Repeated keys, independent restrictions and probes into UNION ALL.
use crate::{LogicalOperator, ScanBinding, Statistics, access};
use query::{ColumnRef, Expr};
use sql_types::Oid;
#[derive(Clone)]
pub struct Lateral {
    pub repeated: bool,
    pub restriction: Option<Restriction>,
    pub append: Option<Append>,
}
#[derive(Clone)]
pub struct Append {
    pub column: u64,
    pub index: Oid,
}
pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: usize,
    independent: bool,
) -> Result<Option<Lateral>, C::Error> {
    let repeated = filters == 0 && repeated(node, catalog)?;
    let nested = independent && catalog.join_methods().nested_loop;
    let restriction = if nested && filters == 1 {
        restrict(node, catalog)?
    } else {
        None
    };
    let append = if nested && filters == 0 && catalog.index_scans_enabled() {
        append(node, catalog)?
    } else {
        None
    };
    Ok(
        (repeated || restriction.is_some() || append.is_some()).then_some(Lateral {
            repeated,
            restriction,
            append,
        }),
    )
}

fn append<C: Statistics>(
    node: &LogicalOperator<'_>,
    catalog: &mut C,
) -> Result<Option<Append>, C::Error> {
    let Some((source, column)) = append_source(node) else {
        return Ok(None);
    };
    if !catalog.strict_join_key(source, column)? {
        return Ok(None);
    }
    catalog.prepare_access(source, &[])?;
    if !catalog.required_column(source, column)? {
        return Ok(None);
    }
    Ok(catalog
        .strict_point_access(source, column)?
        .map(|index| Append { index, column }))
}
pub fn append_source<'a, 's>(mut n: &'a LogicalOperator<'s>) -> Option<(&'a ScanBinding<'s>, u64)> {
    let LogicalOperator::Join {
        left,
        right,
        lock: None,
        ..
    } = n
    else {
        return None;
    };
    if !matches!(**right, LogicalOperator::Inline { lateral: true, .. }) {
        return None;
    }
    n = left;
    loop {
        match n {
            LogicalOperator::Join {
                left, lock: None, ..
            } => n = left,
            LogicalOperator::Inline {
                input,
                lateral: false,
                ..
            }
            | LogicalOperator::Project { input, .. }
            | LogicalOperator::Filter { input, .. } => n = input,
            LogicalOperator::Set {
                operator: sql_types::query::SetOperator::UnionAll,
                branches,
                values: false,
                ..
            } => {
                let (
                    LogicalOperator::Project { input, columns, .. },
                    crate::SetBranchExecution::Read,
                ) = branches.first()?
                else {
                    return None;
                };
                let [entry] = columns.as_slice() else {
                    return None;
                };
                let Expr::Column(ColumnRef::Column(v)) = &entry.expression else {
                    return None;
                };
                let LogicalOperator::Scan {
                    table, lock: None, ..
                } = &**input
                else {
                    return None;
                };
                if table.sampling.is_some()
                    || table.index_hints.is_some()
                    || !v.column_type.sql_type.is_signed_integer()
                {
                    return None;
                }
                return Some((table, v.catalog_id()?.0));
            }
            _ => return None,
        }
    }
}
#[derive(Clone)]
pub struct Restriction {
    pub width: usize,
    pub single_driver: bool,
}

fn restrict<C: Statistics>(
    node: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<Option<Restriction>, C::Error> {
    let Some((source, driver)) = inputs(node) else {
        return Ok(None);
    };
    let Some(width) = catalog.scan_width(source) else {
        return Ok(None);
    };
    let single_driver = catalog.estimated_rows(driver)?.is_some_and(|n| n <= 1.0);
    Ok(Some(Restriction {
        width,
        single_driver,
    }))
}

fn inputs<'a, 's>(
    node: &'a LogicalOperator<'s>,
) -> Option<(&'a query::RelationRef<'s>, &'a query::RelationRef<'s>)> {
    let mut n = node;
    if let LogicalOperator::Join { left, right, .. } = n {
        if matches!(**right, LogicalOperator::FunctionScan { .. }) {
            n = left;
        }
    }
    let LogicalOperator::Join {
        left,
        right,
        lock: None,
        ..
    } = n
    else {
        return None;
    };
    if !matches!(**right, LogicalOperator::Inline { lateral: true, .. }) {
        return None;
    }
    let LogicalOperator::Join {
        right, lock: None, ..
    } = &**left
    else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalOperator::Project { input, .. } = &**input else {
        return None;
    };
    let mut first = &**input;
    let mut side = None;
    while let LogicalOperator::Join {
        left,
        right,
        lock: None,
        ..
    } = first
    {
        side = Some(&**right);
        first = left;
    }
    let mut other = side?;
    while let LogicalOperator::Join {
        left, lock: None, ..
    } = other
    {
        other = left;
    }
    let LogicalOperator::Scan {
        table: driver,
        lock: None,
        ..
    } = other
    else {
        return None;
    };
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = first
    else {
        return None;
    };
    Some((table, driver))
}

/// Repeated equality keys in the preserved scan can emit the same
/// matching tuple many times. A plain probe can reuse the whole projected
/// row as its binary key, covering both scan and post-join conditions.
fn repeated<C: Statistics>(node: &LogicalOperator<'_>, catalog: &C) -> Result<bool, C::Error> {
    let LogicalOperator::Join { left, right, .. } = node else {
        return Ok(false);
    };
    if !matches!(**right, LogicalOperator::Inline { lateral: true, .. })
        || !catalog.memoize_enabled()
    {
        return Ok(false);
    }
    let LogicalOperator::Join { right, .. } = left.as_ref() else {
        return Ok(false);
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = right.as_ref()
    else {
        return Ok(false);
    };
    let LogicalOperator::Project { input, .. } = input.as_ref() else {
        return Ok(false);
    };
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        kind: query::JoinKind::Left,
        ..
    } = input.as_ref()
    else {
        return Ok(false);
    };
    let (
        LogicalOperator::Scan {
            table, relation: a, ..
        },
        LogicalOperator::Scan { relation: b, .. },
        [test],
    ) = (left.as_ref(), right.as_ref(), conditions.as_slice())
    else {
        return Ok(false);
    };
    let Some((var, _)) = access::hash_equality(test, *b) else {
        return Ok(false);
    };
    let Some(column) = var.catalog_id().filter(|_| var.relation == *a) else {
        return Ok(false);
    };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_groups(table,column.0)?),
        (Some(rows),Some(groups)) if groups>0.0 && groups<rows),
    )
}
