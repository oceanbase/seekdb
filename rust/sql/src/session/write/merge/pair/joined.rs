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

//! A multi-relation USING is a single input to MERGE. Its column numbers
//! are local to the source query, independent of the target's position.
use physical_plan::OperatorKind;
use super::*;
use crate::session::ReadPlan;
use std::num::NonZeroUsize;

pub(in crate::session) struct Joined {
    pub read: ReadPlan,
    pub count: usize,
    pub(super) selective: bool,
    pub fields: Vec<(usize, query::ColumnIdentity, String)>,
    pub origins: Option<Box<crate::session::explain::Origins>>,
    pub cte_slot: Option<usize>,
}

impl Joined {
    pub(in crate::session::write::merge) fn bind(
        access: &Access<'_>,
        input: crate::QuerySource<'_>,
        types: binding::state::Parameters<'_>,
    ) -> Option<Arc<Self>> {
        let resolver = access.resolver().ok()?;
        let analyzed = crate::select::analyze_select(
            resolver,
            b"",
            input,
            crate::select::SelectPurpose::WriteSource(types),
            || Ok(access),
        )
        .ok()?;
        let q = &analyzed.query;
        let count = q.relations.len();
        if count == 0 || !q.subqueries.is_empty() || !q.common_tables.is_empty() {
            return None;
        }
        let mut cte_slot = None;
        let mut alias = String::new();
        if count == 1 {
            let entry = &q.relations[0];
            let query::RangeTableEntry::Derived {
                query: child,
                lateral: false,
                ..
            } = entry
            else {
                return None;
            };
            if !child.order.is_empty()
                || !child.filter.is_empty()
                || child.grouping.is_some()
                || child.options.distinct
                || !child.having.is_empty()
                || child.set.is_some()
                || !child.subqueries.is_empty()
                || !child.common_tables.is_empty()
            {
                return None;
            }
            let ident = |bytes: &[u8]| {
                Some(sql_types::postgres::identifier::quote(
                    std::str::from_utf8(bytes).ok()?.to_owned(),
                ))
            };
            match child.relations.as_slice() {
                [] if child.limit.is_some() => {
                    let limit = child.limit.as_ref()?;
                    if limit.count.is_some()
                        || crate::select::constant_value(&limit.offset.as_ref()?.expression)?
                            .as_i64()
                            .ok()??
                            != 0
                    {
                        return None;
                    }
                    alias = ident(entry.visible_name())?;
                    // Keep the existing eligibility check for a constant
                    // USING input. Its output comes from the executable read.
                    for t in &child.projection {
                        if !t.expression.is_immutable() || t.expression.contains_set_returning_call() {
                            return None;
                        }
                        resolver.result_term(child, &t.expression).ok()?;
                    }
                }
                [source] if child.limit.is_none() => {
                    let table = source.named_table()?;
                    if table.id != catalog::Oid::INVALID {
                        return None;
                    }
                    let slot = usize::try_from(table.version.get() - 1).ok()?;
                    let common = access.common.get(slot)?;
                    if table.name != common.name || common.columns.len() != child.projection.len() ||
                        !child.projection.iter().enumerate().all(|(i,t)| matches!(&t.expression,
                            Expr::Column(ColumnRef::Column(v)) if v.catalog_id().is_some_and(|id| id.0 == i as u64 + 1)))
                    { return None; }
                    alias = ident(source.visible_name())?;
                    cte_slot = Some(slot);
                }
                _ => return None,
            }
        }
        let mut selective = false;
        for (_, node) in &q.sources.nodes {
            let query::Source::Join {
                conditions, kind, ..
            } = node
            else {
                continue;
            };
            for predicate in conditions {
                if !predicate.is_immutable() {
                    return None;
                }
                if let Predicate::Compare { left, right, .. } = predicate {
                    selective |= *kind == query::JoinKind::Inner
                        && left.depends_on_row() != right.depends_on_row();
                }
            }
        }
        let fields = q
            .projection
            .iter()
            .map(|entry| {
                let Expr::Column(ColumnRef::Column(v)) = &entry.expression else {
                    return None;
                };
                let ident = |bytes: &[u8]| {
                    std::str::from_utf8(bytes)
                        .ok()
                        .map(|s| sql_types::postgres::identifier::quote(s.to_string()))
                };
                let name = format!(
                    "{}.{}",
                    if count == 1 {
                        alias.clone()
                    } else {
                        ident(q.relations[v.relation.0].visible_name())?
                    },
                    ident(&entry.display_name)?
                );
                Some((v.relation.0, v.identity, name))
            })
            .collect::<Option<Vec<_>>>()?;
        let (read, origins) = crate::session::explain::Origins::nested(
            resolver,
            analyzed,
            input.settings.explain_write.is_some(),
        )
        .ok()?;
        if count == 1 {
            use physical_plan::Operator;
            let mut root = read.root();
            while let Operator { kind: OperatorKind::Projection { input, .. }, .. } = root {
                root = input;
            }
            match (root, cte_slot) {
                (Operator { kind: OperatorKind::OneRow, .. }, None) => {}
                (Operator { kind: OperatorKind::Scan { table, .. }, .. }, Some(slot))
                    if table.common_slot() == Some(slot) => {}
                _ => return None,
            }
        }
        Some(Arc::new(Self {
            read,
            count,
            selective,
            cte_slot,
            fields,
            origins,
        }))
    }

    pub(super) fn slot(&self, var: &query::Var, offset: usize) -> Option<usize> {
        self.fields
            .iter()
            .position(|(rel, id, _)| *rel + offset == var.relation.0 && *id == var.identity)
    }

    pub(super) fn scan(
        &self,
        key: usize,
        access: &Access<'_>,
        control: ExecContext<'_>,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        retained: &mut executor::Reservation,
    ) -> Result<Vec<Keyed>> {
        let mut rows = Vec::new();
        self.read
            .execute(params, access, control, eval, |mut batches| {
                let mut chunk = column_batch::DataChunk::default();
                while batches.next(NonZeroUsize::new(64).unwrap(), &mut chunk)? {
                    // Sorting or hashing only moves keys and positions.
                    // Each array already holds its own reservation, even if
                    // several probe results reference the same inner batch.
                    if chunk.sparse_for_retention() {
                        chunk = chunk.copy_to(batches.layout(), eval.column_cache())
                            .map_err(physical_expr::Error::from)?.0;
                    }
                    let batch = Arc::new(std::mem::take(&mut chunk));
                    let previous = rows.last().and_then(|item: &Keyed| match &item.row {
                        InputRow::Position(previous, _) => Some(previous.as_ref()),
                        InputRow::Stored(_) => None,
                    });
                    retained.grow(size_of::<column_batch::DataChunk>() + 2 * size_of::<usize>()
                        + batch.retained_metadata_bytes(previous))?;
                    for position in batch.rows().iter(batch.physical_len()) {
                        control.check()?;
                        let key = batch.value(batches.layout(), position, key)
                            .and_then(|value| value.as_i64())
                            .map_err(physical_expr::Error::from)?
                            .map(|n| n as i32);
                        retained.reserve_slot(&mut rows)?;
                        rows.push(Keyed {
                            row: InputRow::Position(batch.clone(), position),
                            key,
                            leaf: catalog::Oid::INVALID,
                        });
                    }
                }
                Ok(())
            })?;
        Ok(rows)
    }
}
