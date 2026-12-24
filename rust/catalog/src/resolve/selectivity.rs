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

//! Privilege checks precede access to sampled values. An expression index
//! has no single attribute whose column ACL can authorize its statistics.
use super::*;
use query::{ColumnRef, Expr};
use sql_types::postgres::{acl::Privileges, builtins::procedure};

impl Resolver<'_, '_> {
    /// A range expression key must match the bound tree, not its printed label.
    pub fn range_index(&self, table: Oid, expr: &Expr) -> Result<Option<Oid>> {
        for entry in self.reader.children::<IndexEntry>(Oid(2678), table)? {
            if entry.indisvalid == 0 || entry.indpred.is_some()
                || entry.indisexclusion != 0 {
                continue;
            }
            let method = self.reader.require::<Class>(entry.indexrelid)?.relam;
            if !matches!(method, crate::opclass::SPGIST | crate::opclass::GIST)
                || !matches!(self.reader.index_access(method, &entry)?, IndexAccess::SpgistRange | IndexAccess::GistRange)
            {
                continue;
            }
            let keys = self.reader.index_parts(&entry)?;
            let matches = match (keys.parts.as_slice(), expr) {
                ([IndexPart::Expression(key, _)], _) => &key.value == expr,
                ([IndexPart::Column(column, _)], Expr::Column(ColumnRef::Column(var))) =>
                    var.catalog_id().is_some_and(|id| id.0 == *column),
                _ => false,
            };
            if matches { return Ok(Some(entry.indexrelid)); }
        }
        Ok(None)
    }

    pub fn has_probe_index(self, table: Oid, column: u64) -> Result<bool> {
        let class = self.reader.require::<Class>(table)?;
        if class.relkind != "r" || class.relhassubclass != 0 {
            return Ok(false);
        }
        Ok(self.reader.open(&class)?.indexes.iter().any(|index| {
            index.access == IndexAccess::Btree
                && index.column == column
                && index.predicate.is_none()
        }))
    }

    pub fn security_barrier(self, view: Oid) -> Result<bool> {
        Ok(self
            .reader
            .require::<Class>(view)?
            .enabled_option("security_barrier"))
    }

    pub fn analyzed_rows(self, table: Oid) -> Result<f64> {
        Ok(f64::from(
            self.reader.require::<Class>(table)?.reltuples.value(),
        ))
    }

    pub fn scalar_selectivity(
        self,
        table: &query::RelationRef<'_>,
        via: Option<Oid>,
        operator: Oid,
        expression: &Expr,
        limit: i64,
    ) -> Result<Option<f64>> {
        let op = self.reader.require::<Operator>(operator)?;
        let less = match op.oprrest {
            procedure::SCALARLTSEL => true,
            procedure::SCALARGTSEL => false,
            _ => return Ok(None),
        };
        let relation = self.stored_relation(table)?;
        let acl = relation.column_access(self.current_role()?, via, Privileges::default(), true)?;
        let key = match expression {
            Expr::Column(ColumnRef::Column(var)) => {
                let Some(id) = var.catalog_id() else {
                    return Ok(None);
                };
                if acl.is_some_and(|a| !a.allows(id.0, Privileges::SELECT)) {
                    return Ok(None);
                }
                id.0 as i64
            }
            _ if acl.is_some() => return Ok(None),
            _ => {
                let mut matched = None;
                for index in self.reader.children::<IndexEntry>(Oid(2678), table.id)? {
                    if index.indexprs.is_none() || index.indpred.is_some() || index.indisvalid == 0
                    {
                        continue;
                    }
                    let parts = self.reader.index_parts(&index)?.parts;
                    if matches!(parts.as_slice(), [IndexPart::Expression(e, _)] if &e.value == expression)
                    {
                        matched = Some(-i64::from(index.indexrelid));
                        break;
                    }
                }
                let Some(id) = matched else { return Ok(None) };
                id
            }
        };
        let class = self.reader.require::<Class>(table.id)?;
        if class._ranges.is_empty() {
            return Ok(None);
        }
        let ranges: std::collections::BTreeMap<i64, (i64, i64)> =
            serde_json::from_slice(&class._ranges).map_err(|_| Error::InvalidCatalog)?;
        let Some(&(low, high)) = ranges.get(&key) else {
            return Ok(None);
        };
        let width = i128::from(high) - i128::from(low) + 1;
        let matching = if less {
            i128::from(limit) - i128::from(low)
        } else {
            i128::from(high) - i128::from(limit)
        };
        Ok(Some(matching.clamp(0, width) as f64 / width as f64))
    }
}
