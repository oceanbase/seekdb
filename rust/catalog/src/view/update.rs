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

//! Structural updatability of a stored SELECT, independent of the caller's ACL.
use super::*;
use query::{ColumnRef, Expr, Function, RangeTableEntry, RelationRef};
use std::collections::BTreeMap;

pub struct ViewMapping {
    pub source: RelationRef<'static>,
    pub columns: Vec<ViewColumn>,
    pub filter: Vec<query::Predicate>,
}

pub struct ViewColumn {
    pub expression: Expr,
    /// Catalog ID in the immediate source, or the reason this slot is read-only.
    pub target: std::result::Result<u64, &'static str>,
}

impl ViewMapping {
    pub const NO_SOURCE: &'static str =
        "Views that do not select from a single table or view are not automatically updatable.";

    pub fn analyze(mut query: Query<'static>) -> std::result::Result<Self, &'static str> {
        if query.options.distinct {
            return Err("Views containing DISTINCT are not automatically updatable.");
        }
        if query.grouping.is_some() {
            return Err("Views containing GROUP BY are not automatically updatable.");
        }
        if !query.having.is_empty() {
            return Err("Views containing HAVING are not automatically updatable.");
        }
        if query.set.is_some() {
            return Err(
                "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.",
            );
        }
        if !query.common_tables.is_empty() {
            return Err("Views containing WITH are not automatically updatable.");
        }
        if query.limit.is_some() {
            return Err("Views containing LIMIT or OFFSET are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_aggregate())
        {
            return Err("Views that return aggregate functions are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_window())
        {
            return Err("Views that return window functions are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
        {
            return Err(
                "Views that return set-returning functions are not automatically updatable.",
            );
        }
        if query.relations.len() != 1 || !query.subqueries.is_empty() {
            return Err(Self::NO_SOURCE);
        }
        let Some(RangeTableEntry::Table(source)) = query.relations.pop() else {
            return Err(Self::NO_SOURCE);
        };
        let columns = query.projection.into_iter().map(|entry| {
            let expression = entry.expression;
            let target = match &expression {
                Expr::Column(ColumnRef::Column(var)) if var.relation.0 == 0 => match var.catalog_id() {
                    Some(query::CatalogColumnId(TABLE_OID_COLUMN)) => Err("View columns that refer to system columns are not updatable."),
                    Some(id) => Ok(id.0),
                    None => Err("View columns that are not columns of their base relation are not updatable."),
                },
                Expr::Call { function: Function::WholeRow(_), .. } =>
                    Err("View columns that return whole-row references are not updatable."),
                _ => Err("View columns that are not columns of their base relation are not updatable."),
            };
            ViewColumn { expression, target }
        }).collect();
        Ok(Self {
            source,
            columns,
            filter: query.filter,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ColumnWrites {
    pub insert: bool,
    pub update: bool,
}

/// Scoped to one metadata scan. Memoize each view in a chain once and
/// preserve separate capabilities for aliases of different source columns.
#[derive(Default)]
pub(crate) struct WriteCapabilities {
    views: BTreeMap<Oid, Vec<ColumnWrites>>,
}

impl WriteCapabilities {
    pub(crate) fn columns(
        &mut self,
        reader: Reader<'_>,
        class: &Class,
    ) -> Result<Option<&[ColumnWrites]>> {
        if matches!(class.relkind.as_str(), "r" | "p") {
            return Ok(None);
        }
        self.resolve(reader, class, 0)?;
        Ok(Some(&self.views[&class.oid]))
    }

    fn resolve(&mut self, reader: Reader<'_>, class: &Class, depth: usize) -> Result<()> {
        if self.views.contains_key(&class.oid) {
            return Ok(());
        }
        if depth >= 64 {
            return Err(Error::InvalidCatalog);
        }
        let mut fields = Vec::new();
        if class.relkind == "v" && SystemView::from_oid(class.oid).is_none() {
            let (query, _) = reader.view_definition(class)?;
            let width = query.projection.len();
            if let Ok(mapping) = ViewMapping::analyze(query) {
                let base = reader.require::<Class>(mapping.source.id)?;
                let table = matches!(base.relkind.as_str(), "r" | "p");
                if !table {
                    self.resolve(reader, &base, depth + 1)?;
                }
                for field in mapping.columns {
                    fields.push(match field.target {
                        Err(_) => ColumnWrites::default(),
                        Ok(_) if table => ColumnWrites {
                            insert: true,
                            update: true,
                        },
                        Ok(id) => id
                            .checked_sub(1)
                            .and_then(|slot| self.views[&base.oid].get(slot as usize))
                            .copied()
                            .unwrap_or_default(),
                    });
                }
            }
            // An unconditional INSTEAD rule consumes NEW even when the
            // defining SELECT has no automatically writable columns.
            if reader
                .children::<Rewrite>(Oid(2693), class.oid)?
                .iter()
                .any(|r| r.ev_type == "3" && r.is_instead != 0 && r.ev_qual == "<>")
            {
                fields.resize(width, ColumnWrites::default());
                for f in &mut fields {
                    f.insert = true;
                }
            }
        }
        self.views.insert(class.oid, fields);
        Ok(())
    }
}
