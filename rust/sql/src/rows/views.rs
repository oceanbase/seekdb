// Copyright (c) 2025 OceanBase.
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

//! A stored view still exposes the columns it was defined with. Resolve each
//! view's output independently so a rule can consume columns hidden by callers.
use super::{Access, Relation};
use catalog::ResolvedRelation;
use engine::ObjectLockMode::RowExclusive;

pub(super) struct ViewUpdate {
    pub base: Relation,
    pub columns: Vec<(String, u64)>,
    pub actions: Vec<UpdateAction>,
}

#[derive(Clone)]
pub(crate) struct UpdateAction {
    pub target: Relation,
    pub slots: Vec<(usize, usize)>,
}

impl Access<'_> {
    pub(super) fn update_view(
        &self,
        view: ResolvedRelation<'_, '_>,
        depth: usize,
    ) -> error::Result<ViewUpdate> {
        let query = view.view_query()?;
        let [query::RangeTableEntry::Table(source)] = query.relations.as_slice() else {
            return Err(sql_error::unsupported());
        };
        if depth >= 64
            || query.options.distinct
            || query.grouping.is_some()
            || query.limit.is_some()
            || !query.filter.is_empty()
            || !query.having.is_empty()
            || query.set.is_some()
            || !query.common_tables.is_empty()
            || !query.subqueries.is_empty()
        {
            return Err(sql_error::unsupported());
        }
        let name = catalog::TableName {
            schema: std::str::from_utf8(&source.schema)?,
            table: std::str::from_utf8(&source.name)?,
        };
        let (base, inner, mut actions) = self
            .locked_relation(name, RowExclusive, false, |relation| {
                if relation.oid() != source.id || relation.revision()? != source.version {
                    return Err(engine::TransactionError::Outcome(
                        error::transaction::Failure::StaleSchema,
                    )
                    .into());
                }
                if relation.is_view() {
                    let view = self.update_view(relation, depth + 1)?;
                    Ok((view.base, Some(view.columns), view.actions))
                } else if relation.has_ordinary_children() {
                    Err(sql_error::unsupported())
                } else {
                    Ok((relation.open_for_write(self.path)?, None, Vec::new()))
                }
            })?
            .ok_or(catalog::Error::TableNotFound)?;

        let mut columns = Vec::new();
        for ((name, _), target) in view.view_columns()?.into_iter().zip(query.projection) {
            let query::Expr::Column(query::ColumnRef::Column(var)) = target.expression else {
                return Err(sql_error::unsupported());
            };
            let id = var.catalog_id().ok_or(catalog::Error::InvalidCatalog)?.0;
            let id = match &inner {
                None => id,
                Some(fields) => {
                    fields
                        .get(id.checked_sub(1).ok_or(catalog::Error::InvalidCatalog)? as usize)
                        .ok_or(catalog::Error::InvalidCatalog)?
                        .1
                }
            };
            columns.push((name, id));
        }
        if let Some(rule) = view.update_projection()? {
            let name = catalog::TableName {
                schema: &rule.schema,
                table: &rule.name,
            };
            let target = self
                .locked_relation(name, RowExclusive, false, |r| {
                    Ok(r.open_for_write(self.path)?)
                })?
                .filter(|r| r.oid() == rule.target)
                .ok_or(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleSchema,
                ))?;
            let visible = target
                .codec()
                .columns()
                .iter()
                .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible);
            if target.has_triggers()
                || target.is_system()
                || target.oid() == base.oid()
                || rule.columns.len() != visible.count()
                || rule.columns.len() > columns.len()
            {
                return Err(sql_error::unsupported());
            }
            let mut slots = Vec::new();
            for ((_, id), dest) in columns.iter().zip(rule.columns) {
                let slot = |r: &Relation, id| {
                    r.codec()
                        .columns()
                        .iter()
                        .position(|c| c.id == id)
                        .ok_or(catalog::Error::InvalidCatalog)
                };
                slots.push((slot(&base, *id)?, slot(&target, dest.target_id)?));
            }
            actions.push(UpdateAction { target, slots });
        }
        Ok(ViewUpdate {
            base,
            columns,
            actions,
        })
    }
}
