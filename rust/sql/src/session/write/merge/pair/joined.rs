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
        if count < 2 || !q.subqueries.is_empty() || !q.common_tables.is_empty() {
            return None;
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
                    ident(q.relations[v.relation.0].visible_name())?,
                    ident(&entry.display_name)?
                );
                Some((v.relation.0, v.identity, name))
            })
            .collect::<Option<Vec<_>>>()?;
        let read = analyzed.plan(resolver).ok()?;
        let lines = if input.settings.explain_write {
            crate::session::explain::physical_lines(access, &read, None).ok()?
        } else {
            Vec::new()
        };
        Some(Arc::new(Self {
            read,
            count,
            selective,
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
