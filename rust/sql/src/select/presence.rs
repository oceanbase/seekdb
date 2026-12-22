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
    project_row: bool,
}
type Scope = Vec<Option<Witness>>;

fn wrap(e: &mut Expr, scopes: &mut [Scope]) {
    // JsonRecord pairs a whole row with its bound field names. Null
    // extension guards the conversion itself, never its field list.
    let json_row = match &*e {
        Expr::Call { function: Function::JsonRecord { .. }, operands, .. } => operands.first(),
        _ => None,
    };
    if let Expr::Call {
        function: Function::WholeRow(range, levels),
        return_type,
        ..
    } = json_row.unwrap_or(&*e)
    {
        let Some(Some(witness)) = scopes
            .iter_mut()
            .rev()
            .nth(*levels)
            .and_then(|s| s.get_mut(range.0))
        else {
            return;
        };
        // A join alias backed by direct columns can construct the entire
        // record once, below null extension. A lateral reference can then
        // share that slot across every arm without rebuilding the row.
        if !witness.used && witness.project_row {
            witness.var.column_type.sql_type = return_type.clone();
        }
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
        if witness.project_row && json_row.is_none() {
            *e = marker;
            return;
        }
        let ty = if json_row.is_some() { Oid::JSON.sql_type() } else { return_type.clone() };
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
    let has_lateral = q
        .relations
        .iter()
        .any(|r| matches!(r, RangeTableEntry::Derived { lateral: true, .. }));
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
                // Views and derived tables both finalize their visible row
                // before the join. The extra slot belongs only to that plan.
                RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => (
                    ColumnIdentity::Output(query::OutputOrdinal(query.projection.len())),
                    Oid::BOOL.sql_type(),
                ),
                _ => return None,
            };
            Some(Witness {
                used: false,
                project_row: has_lateral && matches!(entry, RangeTableEntry::Derived { joined:true, query, lateral:false, .. }
                    if query.set.is_none() && !query.projection.is_empty()
                    && query.projection.iter().all(|p|matches!(p.expression,Expr::Column(ColumnRef::Column(_))))),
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
        let (RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. }) = entry else {
            continue;
        };
        let Some(witness) = witness.filter(|w| w.used) else {
            query.options.row_presence = false;
            continue;
        };
        if !witness.project_row {
            query.options.row_presence = true;
            continue;
        }
        let ty = witness.var.column_type.sql_type;
        let fields = query
            .projection
            .iter()
            .map(|p| p.expression.clone())
            .collect();
        query.projection.push(query::TargetEntry {
            sql_type: Some(ty.clone()),
            expression: Expr::Call {
                function: Function::Record,
                nullable: false,
                operands: fields,
                return_type: ty,
                sql: None,
            },
            source_name: Vec::new().into(),
            display_name: Vec::new().into(),
            original_name: None,
            from_star: false,
            explicit_alias: false,
            parameter_template: None,
        });
    }
}

pub(super) fn guard<T>(q: &mut Query<'_>, tables: &[ReadTable<T>]) {
    block(q, tables, &mut Vec::new());
}
