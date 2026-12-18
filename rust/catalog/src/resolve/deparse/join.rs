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

//! Preserve USING semantics across column renames and additions. Assign
//! merged keys before naming ordinary columns, including newly added ones.
use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct JoinNames {
    keys: BTreeMap<usize, Vec<String>>,
    merged: BTreeMap<usize, String>,
    columns: BTreeMap<usize, Vec<(u64, String)>>,
    renamed: BTreeSet<usize>,
}

fn unique(base: &str, taken: &mut BTreeSet<String>) -> String {
    let mut name = base.to_owned();
    let mut suffix = 0;
    while !taken.insert(name.clone()) {
        suffix += 1;
        let tail = format!("_{suffix}");
        let mut limit = base.len().min(63 - tail.len());
        while !base.is_char_boundary(limit) {
            limit -= 1;
        }
        name = format!("{}{tail}", &base[..limit]);
    }
    name
}

fn variable(mut expr: &Expr) -> Option<&query::Var> {
    while let Expr::Call {
        function: Function::Cast | Function::CatalogCast { .. },
        operands,
        ..
    } = expr
    {
        let [arg] = operands.as_ref() else {
            return None;
        };
        expr = arg;
    }
    match expr {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}

impl JoinNames {
    pub(super) fn build(resolver: Resolver<'_, '_>, q: &Query<'_>) -> Result<Self> {
        let mut out = Self::default();
        let mut global = BTreeSet::new();
        let mut reserved = BTreeMap::<usize, BTreeSet<String>>::new();
        let mut forced = BTreeMap::new();
        // A full join's output cannot be qualified with either input name.
        // Keep those names unique across all FROM items in this scope.
        let unqualified = q.sources.nodes.iter().any(|(_, node)| {
            matches!(node, Source::Join { keys, .. } if keys.iter().any(|key| key.coalesced.is_some()))
        });
        for &root in &q.sources.roots {
            let mut names = BTreeMap::new();
            let mut leaves = Vec::new();
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                match q.sources.get(id).ok_or(Error::InvalidCatalog)? {
                    Source::Table(index) => leaves.push(index.0),
                    Source::Join {
                        left,
                        right,
                        keys,
                        conditions,
                        ..
                    } => {
                        stack.extend([*right, *left]);
                        let mut assigned = Vec::new();
                        for (key, predicate) in keys.iter().zip(conditions) {
                            let base = utf8(&key.name)?;
                            let name = names.entry(base.to_owned()).or_insert_with(|| {
                                if unqualified {
                                    unique(base, &mut global)
                                } else {
                                    base.to_owned()
                                }
                            });
                            if let Some(merged) = &key.coalesced {
                                out.merged.insert(merged.index, name.clone());
                            }
                            if let Predicate::Compare { left, right, .. } = predicate {
                                for var in [left, right].into_iter().filter_map(variable) {
                                    if let Some(column) = var.catalog_id() {
                                        forced.insert((var.relation.0, column.0), name.clone());
                                    }
                                }
                            }
                            assigned.push(name.clone());
                        }
                        out.keys.insert(id.0, assigned);
                    }
                }
            }
            for index in leaves {
                reserved
                    .entry(index)
                    .or_default()
                    .extend(names.values().cloned());
            }
        }
        for (i, entry) in q.relations.iter().enumerate() {
            let RangeTableEntry::Table(table) = entry else {
                continue;
            };
            let mut used = reserved.remove(&i).unwrap_or_default();
            used.extend(global.iter().cloned());
            let mut columns = Vec::new();
            for field in resolver
                .reader
                .attributes(table.id)?
                .into_iter()
                .filter(|a| a.attisdropped == 0)
            {
                let id = field._id.try_into()?;
                let name = forced
                    .remove(&(i, id))
                    .unwrap_or_else(|| unique(&field.attname, &mut used));
                if name != field.attname {
                    out.renamed.insert(i);
                }
                columns.push((id, name));
            }
            out.columns.insert(i, columns);
        }
        Ok(out)
    }

    pub(super) fn keys(&self, id: SourceId) -> Result<Vec<String>> {
        self.keys
            .get(&id.0)
            .ok_or(Error::InvalidCatalog)?
            .iter()
            .map(|n| display_name(n.as_bytes(), true))
            .collect()
    }

    pub(super) fn merged(&self, index: usize) -> Result<String> {
        let name = self.merged.get(&index).ok_or(Error::InvalidCatalog)?;
        display_name(name.as_bytes(), true)
    }

    pub(super) fn column(&self, table: usize, id: u64) -> Option<&str> {
        self.columns
            .get(&table)?
            .iter()
            .find(|c| c.0 == id)
            .map(|c| c.1.as_str())
    }

    pub(super) fn table_aliases(&self, table: usize) -> Result<Option<String>> {
        if !self.renamed.contains(&table) {
            return Ok(None);
        }
        let names = self.columns[&table]
            .iter()
            .map(|(_, n)| display_name(n.as_bytes(), true))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(format!("({})", names.join(", "))))
    }
}

impl JoinNames {
    /// An aliased join's column list is positional. Columns added to a
    /// left input precede existing outputs from the right input.
    pub(super) fn output_aliases(
        &self,
        query: &Query<'_>,
        aliases: &[std::borrow::Cow<'_, [u8]>],
    ) -> Result<Option<String>> {
        let mut original = BTreeMap::new();
        let mut used = BTreeSet::new();
        for (i, target) in query.projection.iter().enumerate() {
            let Some(var) = variable(&target.expression) else {
                return Ok(None);
            };
            let Some(column) = var.catalog_id() else {
                return Ok(None);
            };
            let name = utf8(aliases.get(i).unwrap_or(&target.display_name))?.to_owned();
            used.insert(name.clone());
            original.insert((var.relation.0, column.0), name);
        }
        let mut changed = !aliases.is_empty();
        let mut result = Vec::new();
        let mut emitted = BTreeSet::new();
        let mut stack = vec![query.sources.root_id().ok_or(Error::InvalidCatalog)?];
        while let Some(id) = stack.pop() {
            match query.sources.get(id).ok_or(Error::InvalidCatalog)? {
                Source::Join { left, right, .. } => {
                    stack.extend([*right, *left]);
                    for key in self.keys.get(&id.0).ok_or(Error::InvalidCatalog)? {
                        if emitted.insert(key.clone()) {
                            let alias = aliases
                                .get(result.len())
                                .map(|n| utf8(n))
                                .transpose()?
                                .unwrap_or(key);
                            result.push(display_name(alias.as_bytes(), true)?);
                        }
                    }
                }
                Source::Table(index) => {
                    let Some(columns) = self.columns.get(&index.0) else {
                        return Ok(None);
                    };
                    for (col, name) in columns {
                        if emitted.contains(name) {
                            continue;
                        }
                        let label = original
                            .remove(&(index.0, *col))
                            .unwrap_or_else(|| unique(name, &mut used));
                        changed |= label != *name;
                        result.push(display_name(label.as_bytes(), true)?);
                    }
                }
            }
        }
        Ok(changed.then(|| format!("({})", result.join(", "))))
    }
}
