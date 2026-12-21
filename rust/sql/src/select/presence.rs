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

//! A matching row with all NULL fields is still a composite datum.
//! Distinguish it from a missing outer-join input before constructing
//! the record. Keep the marker out of the exposed record descriptor.
use super::ReadTable;
use query::{ColumnIdentity, ColumnRef, Expr, Function, Query, RangeTableEntry, Source, Var};
use sql_types::{ColumnDesc, Oid};

struct Witness {
    var: Var,
    used: bool,
}
type Scope = Vec<Option<Witness>>;

fn wrap(e: &mut Expr, scopes: &mut [Scope]) {
    if let Expr::Call {
        function: Function::WholeRow(range, levels),
        return_type,
        ..
    } = e
    {
        let Some(Some(witness)) = scopes
            .iter_mut()
            .rev()
            .nth(*levels)
            .and_then(|s| s.get_mut(range.0))
        else {
            return;
        };
        witness.used = true;
        let value = ColumnRef::Column(witness.var.clone());
        let marker = if *levels == 0 {
            Expr::Column(value)
        } else {
            Expr::OuterColumn {
                levels: *levels,
                value,
            }
        };
        let ty = return_type.clone();
        let row = std::mem::replace(e, Expr::Null);
        *e = Expr::Call {
            function: Function::NullExtend,
            return_type: ty,
            nullable: true,
            sql: None,
            operands: Box::new([marker, row]),
        };
    } else {
        e.for_each_child_mut(|v| wrap(v, scopes));
    }
}

fn block<T>(q: &mut Query<'_>, tables: &[ReadTable<T>], scopes: &mut Vec<Scope>) {
    let nullable = rewrite::nullable_inputs(q);
    let witnesses = q
        .relations
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            if !nullable.contains(&i) {
                return None;
            }
            let (identity, ty) = match entry {
                RangeTableEntry::Table(r) if !r.returning_image => {
                    let t = tables
                        .iter()
                        .find(|t| t.columns.id == r.id && t.columns.version == r.version)?;
                    let c = t
                        .columns
                        .columns
                        .iter()
                        .find(|c| Some(c.id) == t.primary_key)
                        .or_else(|| {
                            t.columns
                                .columns
                                .iter()
                                .find(|c| c.id == catalog::TABLE_OID_COLUMN)
                        })?;
                    (
                        ColumnIdentity::Catalog(query::CatalogColumnId(c.id)),
                        c.column_type.sql_type.clone(),
                    )
                }
                RangeTableEntry::Derived { query, .. } => (
                    ColumnIdentity::Output(query::OutputOrdinal(query.projection.len())),
                    Oid::BOOL.sql_type(),
                ),
                _ => return None,
            };
            Some(Witness {
                used: false,
                var: Var {
                    relation: query::RelationIndex(i),
                    identity,
                    column_type: ColumnDesc::new(ty, true),
                    generated: false,
                    width: catalog_types::ColumnWidth::Default,
                },
            })
        })
        .collect();
    // Mirror the binder's parent chain. A non-lateral FROM item, CTE
    // or set operand inherits the parent without seeing this block's
    // own ranges. Only lateral children add the local FROM namespace.
    for entry in &mut q.relations {
        if let RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        }
        | RangeTableEntry::View { query, .. } = entry
        {
            block(query, tables, scopes);
        }
    }
    for cte in &mut q.common_tables {
        block(&mut cte.query, tables, scopes);
    }
    if let Some(set) = &mut q.set {
        match &mut set.input {
            query::SetInput::Compound(branches) => {
                for branch in branches {
                    block(&mut branch.query, tables, scopes);
                }
            }
            query::SetInput::Recursive(branches, _) => {
                for branch in branches.iter_mut() {
                    block(branch, tables, scopes);
                }
            }
            query::SetInput::Values { .. } => {}
        }
    }
    scopes.push(witnesses);
    for target in &mut q.projection {
        wrap(&mut target.expression, scopes);
    }
    for k in q
        .order
        .iter_mut()
        .chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys))
    {
        wrap(&mut k.expression, scopes);
    }
    for p in q.filter.iter_mut().chain(&mut q.having) {
        p.for_each_child_mut(|e| wrap(e, scopes));
    }
    for (_, s) in &mut q.sources.nodes {
        if let Source::Join { conditions, .. } = s {
            for p in conditions {
                p.for_each_child_mut(|e| wrap(e, scopes));
            }
        }
    }
    for entry in &mut q.relations {
        match entry {
            RangeTableEntry::Derived {
                query,
                lateral: true,
                ..
            } => block(query, tables, scopes),
            RangeTableEntry::Generator { argument, .. } => wrap(argument, scopes),
            _ => (),
        }
    }
    for sub in &mut q.subqueries {
        block(sub, tables, scopes);
    }
    if let Some(query::SetInput::Values { rows, .. }) = q.set.as_mut().map(|set| &mut set.input) {
        for cell in rows {
            wrap(cell, scopes);
        }
    }
    let scope = scopes.pop().unwrap();
    for (entry, witness) in q.relations.iter_mut().zip(scope) {
        let RangeTableEntry::Derived { query, .. } = entry else {
            continue;
        };
        query.options.row_presence = witness.is_some_and(|w| w.used);
    }
}

pub(super) fn guard<T>(q: &mut Query<'_>, tables: &[ReadTable<T>]) {
    block(q, tables, &mut Vec::new());
}
