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

//! Restore both the callable SQL statement and pg_get_functiondef from
//! the bound ranges. Re-evaluate visibility and names on every load.
use super::{Definition, Error, RangeTableEntry, Resolver, Result, display_name, utf8};
use query::AtomicUpdate;
use sql_types::postgres::identifier::{quote, unique};

impl Resolver<'_, '_> {
    pub fn assignment_attributes(
        self,
        relation: sql_types::Oid,
        names: &[&[u8]],
    ) -> Result<Vec<i16>> {
        let attrs = self.reader.attributes(relation)?;
        names
            .iter()
            .map(|name| {
                let attr = attrs
                    .iter()
                    .find(|a| a.attnum > 0 && a.attisdropped == 0 && a.attname.as_bytes() == *name)
                    .ok_or(Error::MissingColumn)?;
                attr.attnum.try_into().map_err(|_| Error::InvalidCatalog)
            })
            .collect()
    }

    pub(in crate::resolve) fn atomic_insert(
        self,
        insert: &query::AtomicInsert,
        args: &[sql_types::SqlType],
        routine: Option<(&str, &[String])>,
    ) -> Result<String> {
        let label = self
            .relation_label(insert.relation)?
            .ok_or(Error::InvalidCatalog)?;
        let attrs = self.reader.attributes(insert.relation)?;
        let mut columns = Vec::new();
        for &num in &insert.columns {
            let attr = attrs
                .iter()
                .find(|a| a.attnum == i64::from(num) && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            columns.push(quote(attr.attname.clone()));
        }
        let slots = insert.select.as_ref().map_or(&insert.slots, |s| &s.slots);
        let params = slots
            .iter()
            .map(|&i| {
                if let Some((name, names)) = routine {
                    if let Some(arg) = names.get(i).filter(|s| !s.is_empty()) {
                        return format!("{}.{}", quote(name.to_owned()), quote(arg.clone()));
                    }
                }
                format!("${}", i + 1)
            })
            .collect::<Vec<_>>();
        let mut sql = Definition::new(self, None);
        sql.write_params = Some(&params);
        sql.rebind = routine.is_none();
        if let Some(select) = &insert.select {
            let (tree, _) = query::codec::decode_atomic_select(select, args, &self)
                .map_err(|_| Error::InvalidCatalog)?;
            sql.pretty = routine.is_some();
            sql.keep_predicate_parens = true;
            let source = sql.select(&tree, None)?;
            return Ok(format!(
                " INSERT INTO {label} ({})  {source}",
                columns.join(", ")
            ));
        }
        let mut rows = Vec::new();
        for row in &insert.rows {
            let values = row
                .iter()
                .map(|expr| sql.expr(expr))
                .collect::<Result<Vec<_>>>()?;
            rows.push(format!("({})", values.join(", ")));
        }
        Ok(format!(
            " INSERT INTO {label} ({})\n   VALUES {}",
            columns.join(", "),
            rows.join(", ")
        ))
    }

    fn atomic_merge(
        self,
        statement: &AtomicUpdate,
        tree: &query::Query<'_>,
        split: usize,
        rebind: bool,
    ) -> Result<String> {
        let [RangeTableEntry::Table(target), RangeTableEntry::Table(source)] =
            tree.relations.as_slice()
        else {
            return Err(Error::InvalidCatalog);
        };
        let label = |oid| self.relation_label(oid)?.ok_or(Error::InvalidCatalog);
        let mut text = format!(
            " MERGE INTO {}{}",
            if target.only { "ONLY " } else { "" },
            label(target.id)?
        );
        if let Some(alias) = &target.alias {
            text.push_str(&format!(" AS {}", display_name(alias, true)?));
        }
        text.push_str(&format!("\n    USING {}", label(source.id)?));
        if let Some(alias) = &source.alias {
            text.push_str(&format!(" {}", display_name(alias, true)?));
        }
        let mut sql = Definition::new(self, None);
        sql.pretty = true;
        sql.rebind = rebind;
        sql.keep_predicate_parens = true;
        sql.push_query(tree)?;
        text.push_str(&format!("\n    ON {}", sql.conditions(&tree.filter)?));
        let attrs = self.reader.attributes(target.id)?;
        let mut set = Vec::new();
        let mut names = Vec::new();
        let mut values = Vec::new();
        for (i, (&num, item)) in statement.columns.iter().zip(&tree.projection).enumerate() {
            let attr = attrs
                .iter()
                .find(|a| a.attnum == i64::from(num) && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            let name = quote(attr.attname.clone());
            let expression = sql.expr(&item.expression)?;
            if i < split {
                set.push(format!("{name} = {expression}"));
            } else {
                names.push(name);
                values.push(expression);
            }
        }
        text.push_str(&format!("\n    WHEN MATCHED\n     THEN UPDATE SET {}\n    WHEN NOT MATCHED\n     THEN INSERT ({})\n      VALUES ({})",set.join(", "),names.join(", "),values.join(", ")));
        Ok(text)
    }

    pub(in crate::resolve) fn atomic_statement(self, updates: &[AtomicUpdate], rebind: bool) -> Result<String> {
        let (statement, ctes) = updates.split_last().ok_or(Error::InvalidCatalog)?;
        let main = query::codec::decode(statement.query.as_bytes(), &self).map_err(|_| Error::InvalidCatalog)?;
        if let Some(split) = statement.merge_insert_start {
            return self.atomic_merge(statement, &main, split, rebind);
        }
        let mut prefix = Vec::new();
        let reserved = main
            .relations
            .iter()
            .map(|r| utf8(r.visible_name()).map(str::to_owned))
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        for update in ctes {
            let name = quote(update.cte.clone().ok_or(Error::InvalidCatalog)?);
            let mut tree = query::codec::decode(update.query.as_bytes(), &self).map_err(|_| Error::InvalidCatalog)?;
            let Some(RangeTableEntry::Table(target)) = tree.relations.first_mut() else {
                return Err(Error::InvalidCatalog);
            };
            let base = utf8(target.alias.as_deref().unwrap_or(&target.name))?;
            let alias = unique(base, &mut reserved.clone());
            if alias != base {
                target.alias = Some(alias.into_bytes().into());
            }
            let body = self.atomic_update(update, &tree, rebind)?.replace('\n', "\n        ");
            prefix.push(format!("{name} AS (\n         {body}\n         )"));
        }
        let body = self.atomic_update(statement, &main, rebind)?;
        if prefix.is_empty() {
            Ok(body)
        } else {
            Ok(format!(" WITH {}\n {body}", prefix.join(", ")))
        }
    }

    fn atomic_update(self, update: &AtomicUpdate, tree: &query::Query<'_>, rebind: bool) -> Result<String> {
        let Some(RangeTableEntry::Table(target)) = tree.relations.first() else {
            return Err(Error::InvalidCatalog);
        };
        let label = self.relation_label(target.id)?.ok_or(Error::InvalidCatalog)?;
        let only = if target.only { "ONLY " } else { "" };
        let mut text = format!(" UPDATE {only}{label}");
        let alias = display_name(target.alias.as_deref().unwrap_or(&target.name), true)?;
        if target.alias.is_some() {
            text.push_str(&format!(" AS {alias}"));
        }
        let attrs = self.reader.attributes(target.id)?;
        let mut sql = Definition::new(self, None);
        sql.pretty = true;
        sql.rebind = rebind;
        sql.keep_predicate_parens = true;
        sql.push_query(tree)?;
        sql.target_member = Some(&alias);
        let mut assignments = Vec::new();
        for (&num, value) in update.columns.iter().zip(&tree.projection) {
            let col = attrs
                .iter()
                .find(|a| a.attnum == i64::from(num) && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            assignments.push(format!(
                "{} = {}",
                quote(col.attname.clone()),
                sql.expr(&value.expression)?
            ));
        }
        text.push_str(&format!(" SET {}", assignments.join(", ")));
        if !tree.filter.is_empty() {
            text.push_str(&format!("\n   WHERE {}", sql.conditions(&tree.filter)?));
        }
        if tree.projection.len() > update.columns.len() {
            text.push_str("\n   RETURNING ");
            if !update.aliases.is_empty() {
                let aliases = update
                    .aliases
                    .iter()
                    .map(|(new, name)| format!("{} AS {}", if *new { "NEW" } else { "OLD" }, quote(name.clone())))
                    .collect::<Vec<_>>();
                text.push_str(&format!("WITH ({}) ", aliases.join(", ")));
            }
            let mut list = Vec::new();
            for entry in &tree.projection[update.columns.len()..] {
                let mut value = sql.row_field(&entry.expression)?.replace('\n', "\n ");
                let label = display_name(&entry.display_name, true)?;
                if label != "\"?column?\"" && value.rsplit('.').next() != Some(&label) {
                    value.push_str(&format!(" AS {label}"));
                }
                list.push(value);
            }
            text.push_str(&list.join(",\n     "));
        }
        Ok(text)
    }
}
