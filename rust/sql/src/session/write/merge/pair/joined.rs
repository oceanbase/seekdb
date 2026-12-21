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
use super::*;
use crate::session::ReadPlan;
use std::num::NonZeroUsize;

pub(in crate::session) struct Joined {
    read: ReadPlan,
    pub(super) count: usize,
    pub(super) selective: bool,
    pub fields: Vec<(usize, query::ColumnIdentity, String)>,
    pub lines: Vec<String>,
    pub cte_slot: Option<usize>,
    pub constants: Option<Vec<String>>,
    pub alias: String,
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
        let mut constants = None;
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
                    constants = Some(
                        child
                            .projection
                            .iter()
                            .map(|t| {
                                if !t.expression.is_immutable()
                                    || t.expression.contains_set_returning_call()
                                {
                                    return None;
                                }
                                resolver.plan_term(None, child, &t.expression, true).ok()
                            })
                            .collect::<Option<Vec<_>>>()?,
                    );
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
        let read = analyzed.plan(resolver).ok()?;
        if count == 1 {
            use executor::plan::PhysicalNode;
            let mut root = read.root();
            while let PhysicalNode::Projection { input, .. } = root {
                root = input;
            }
            match (root, cte_slot) {
                (PhysicalNode::OneRow, None) => {}
                (PhysicalNode::Scan { table, .. }, Some(slot))
                    if table.common_slot() == Some(slot) => {}
                _ => return None,
            }
        }
        let lines = if count > 1 && input.settings.explain_write {
            crate::session::explain::physical_lines(access, &read, None).ok()?
        } else {
            Vec::new()
        };
        Some(Arc::new(Self {
            read,
            count,
            selective,
            cte_slot,
            constants,
            alias,
            fields,
            lines,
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
        eval: scalar::EvalContext<'_>,
        retained: &mut usize,
    ) -> Result<Vec<Keyed>> {
        let mut rows = Vec::new();
        self.read
            .execute(params, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    for row in batch {
                        control.check()?;
                        let key = row
                            .get(key)
                            .ok_or_else(sql_error::invalid_row)?
                            .as_i64()
                            .map_err(scalar::Error::from)?
                            .map(|n| n as i32);
                        control.account_rows(retained, std::slice::from_ref(&row))?;
                        control.account_bytes(retained, std::mem::size_of::<Keyed>())?;
                        rows.push(Keyed {
                            row,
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
