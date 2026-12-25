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

//! Render stored definitions with names from the very snapshot that restored
//! their OIDs and column identities. Never rebind an original SQL spelling.
mod json_table;
use super::{Class, Error, Oid, Operator, Proc, Resolver, Result};
use query::{
    ColumnIdentity, ColumnRef, Expr, Function, JoinKind, LiteralForm, LogicalOperator, Predicate, Query,
    RangeTableEntry, SetInput, SortKey, Source, SourceId,
};
use sql_types::{postgres::builtins::procedure, query::SetOperator};
use std::collections::BTreeMap;

mod atomic;
mod join;
use join::JoinNames;

impl<'s> Resolver<'s, '_> {
    pub(crate) fn collation_name(self, oid: Oid) -> Result<String> {
        let collation = self.reader.require::<crate::records::Collation>(oid)?;
        collation.validate()?;
        Ok(collation.collname)
    }

    pub fn with_literal_output(mut self, format: &'s dyn super::ILiteralOutput) -> Self {
        self.literal_output = Some(format);
        self
    }

    pub fn interval_style(&self) -> &str {
        self.literal_output.map_or("postgres", |output| output.interval_style())
    }

    pub fn with_date_style(mut self, style: &str) -> Self {
        self.date_style = super::DateStyle::parse(style);
        self
    }

    pub fn rule_update_sql(self, oid: Oid, update: &crate::RuleUpdate, pretty: bool) -> Result<String> {
        use sql_types::postgres::identifier::quote;
        let relation = self.relation_label(oid)?.ok_or(Error::InvalidCatalog)?;
        let range = quote(self.reader.require::<Class>(oid)?.relname);
        let attributes = self.reader.attributes(oid)?;
        let names = attributes.iter().filter(|a| a.attisdropped == 0)
            .map(|a| (a._id as u64, format!("{range}.{}", quote(a.attname.clone())))).collect();
        let (values, _) = crate::expression::load_expressions(&self, oid, &update.expressions)?;
        let mut definition = Definition::new(self, Some(&names));
        definition.pretty = pretty;
        definition.show_operators = true;
        let mut assignments = Vec::new();
        for ((id, path), value) in update.columns.iter().zip(&values) {
            let field = attributes.iter().find(|a| a._id as u64 == *id && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            let suffix = self.resolve_rule_path(field.type_ref(self.reader)?, path)?.suffix;
            let rhs = Self::format_expression(value, definition.expr(value)?, pretty)?;
            assignments.push(format!("{}{suffix} = {rhs}", quote(field.attname.clone())));
        }
        let mut sql = format!("UPDATE {relation} SET {}", assignments.join(", "));
        if let Some(filter) = values.get(update.columns.len()) {
            let predicate = Self::format_expression(filter, definition.expr(filter)?, pretty)?;
            sql.push_str(&format!("\n  WHERE {predicate}"));
        }
        Ok(sql)
    }

    pub fn rule_insert_sql(self, oid: Oid, insert: &crate::RuleUpdate, pretty: bool, returning: bool) -> Result<String> {
        use sql_types::postgres::identifier::quote;
        let relation = self.relation_label(oid)?.ok_or(Error::InvalidCatalog)?;
        let attributes = self.reader.attributes(oid)?;
        let (values, _) = crate::expression::load_expressions(&self, oid, &insert.expressions)?;
        if values.len() != insert.columns.len() { return Err(Error::InvalidCatalog); }
        let mut definition = Definition::new(self, None);
        definition.pretty = pretty;
        definition.show_operators = true;
        let mut columns = Vec::new();
        let mut expressions = Vec::new();
        for ((id, path), value) in insert.columns.iter().zip(&values) {
            let attr = attributes.iter().find(|a| a._id as u64 == *id && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            let suffix = self.resolve_rule_path(attr.type_ref(self.reader)?, path)?.suffix;
            columns.push(format!("{}{suffix}", quote(attr.attname.clone())));
            expressions.push(Self::format_expression(value, definition.expr(value)?, pretty)?);
        }
        let mut sql = format!("INSERT INTO {relation} ({})\n  VALUES ({})", columns.join(", "), expressions.join(", "));
        if returning {
            let range = quote(self.reader.require::<Class>(oid)?.relname);
            let fields = attributes.iter().filter(|a| a.attnum > 0 && a.attisdropped == 0)
                .map(|a| format!("{range}.{}", quote(a.attname.clone()))).collect::<Vec<_>>();
            sql.push_str(&format!("\n  RETURNING {}", fields.join(",\n    ")));
        }
        Ok(sql)
    }

    pub fn rule_column_number(self, table: crate::TableName<'_>, column: &[u8]) -> Result<i64> {
        let id = self.relation(table)?.ok_or(Error::TableNotFound)?.oid();
        self.reader.attributes(id)?.iter()
            .find(|a| a.attnum > 0 && a.attisdropped == 0 && a.attname.as_bytes() == column)
            .map(|a| a.attnum).ok_or(Error::MissingColumn)
    }

    pub fn rule_select_sql(self, id: Oid, num: i64, label: &str) -> Result<String> {
        let table = self.relation_label(id)?.ok_or(Error::TableNotFound)?;
        let column = self.reader.attributes(id)?.into_iter()
            .find(|a| a.attnum == num && a.attisdropped == 0).ok_or(Error::MissingColumn)?;
        use sql_types::postgres::identifier::quote;
        let alias = if label == column.attname { String::new() } else { format!(" AS {}", quote(label.to_owned())) };
        Ok(format!("SELECT {}{alias} FROM {table}", quote(column.attname)))
    }

    pub fn rule_defaults_sql(self, definitions: &[(String, Oid, i64)], target: Oid, output: i64) -> Result<String> {
        use sql_types::postgres::identifier::quote;
        let insert = |id, num| -> Result<String> {
            let table = self.relation_label(id)?.ok_or(Error::TableNotFound)?;
            let column = self.reader.attributes(id)?.into_iter()
                .find(|a| a.attnum == num && a.attisdropped == 0).ok_or(Error::MissingColumn)?;
            Ok(format!("INSERT INTO {table} DEFAULT VALUES RETURNING {}", quote(column.attname)))
        };
        let mut sql = String::new();
        if !definitions.is_empty() {
            let entries = definitions.iter().map(|(name, id, num)| {
                Ok(format!("{} AS ({})", quote(name.clone()), insert(*id, *num)?))
            }).collect::<Result<Vec<_>>>()?;
            sql.push_str(&format!("WITH {} ", entries.join(", ")));
        }
        sql.push_str(&insert(target, output)?);
        Ok(sql)
    }

    pub fn rule_sql(self, oid: Oid, pretty: bool) -> Result<Option<String>> {
        use crate::records::{Namespace, Rewrite};
        use sql_types::postgres::identifier::quote;
        let Some(rule) = self.reader.get::<Rewrite>(oid)? else { return Ok(None) };
        let owner = self.reader.require::<Class>(rule.ev_class)?;
        let target = if pretty {
            self.relation_label(owner.oid)?.ok_or(Error::InvalidCatalog)?
        } else {
            let ns = self.reader.require::<Namespace>(owner.relnamespace)?;
            let schema = if crate::temporary_schema(&ns.nspname) { "pg_temp".into() } else { ns.nspname };
            format!("{}.{}", quote(schema), quote(owner.relname))
        };
        if rule.ev_action.starts_with("STMT ") {
            use crate::StatementAction::*;
            let (action, _) = crate::rule::StoredStatementRule::load(self.reader, &rule)?;
            let event = match rule.ev_type.as_str() { "4" => "DELETE", "2" => "UPDATE", _ => "INSERT" };
            let mut sql = format!("CREATE RULE {} AS\n    ON {event} TO {target}", quote(rule.rulename));
            if let Some((old, expr)) = action.condition {
                let image = if old { "old" } else { "new" };
                let mut names = BTreeMap::new();
                for field in self.reader.attributes(owner.oid)?.iter().filter(|a| a.attisdropped == 0) {
                    names.insert(field._id.try_into()?, format!("{image}.{}", quote(field.attname.clone())));
                }
                let mut definition = Definition::new(self, Some(&names));
                definition.show_operators = true;
                definition.pretty = pretty;
                sql.push_str("\n   WHERE ");
                let text = definition.expr(&expr)?;
                let condition = if pretty && matches!(expr, Expr::Predicate(_)) {
                    text.strip_prefix('(').and_then(|inner| inner.strip_suffix(')')).unwrap_or(&text)
                } else { &text };
                sql.push_str(condition);
            }
            sql.push_str(if action.instead { " DO INSTEAD" } else { " DO" });
            match action.actions.len() {
                0 => sql.push_str(" NOTHING;"),
                1 if matches!(action.actions[0], Update(..) | InsertReturning(..)) => sql.push(' '),
                1 => sql.push('\n'),
                _ => sql.push_str(" ("),
            }
            let relation = |oid| self.relation_label(oid)?.ok_or(Error::InvalidCatalog);
            for item in &action.actions {
                match item {
                    InsertReturning(oid, values) => sql.push_str(&format!(" {};", self.rule_insert_sql(*oid, values, pretty, true)?)),
                    Update(oid, update) => sql.push_str(&format!(" {};", self.rule_update_sql(*oid, update, pretty)?)),
                    DeleteAll(oid) => sql.push_str(&format!(" DELETE FROM {};", relation(*oid)?)),
                    InsertDefaults { definitions, target, output } => sql.push_str(
                        &format!(" {};", self.rule_defaults_sql(definitions, *target, *output)?)),
                    SelectColumn(oid, num, label) => sql.push_str(&format!(" {};", self.rule_select_sql(*oid, *num, label)?)),
                    InsertDefault(oid) => sql.push_str(&format!(" INSERT INTO {} DEFAULT VALUES;", relation(*oid)?)),
                    Notify(channel) => sql.push_str(&format!(" NOTIFY {};", quote(channel.clone()))),
                }
                if action.actions.len() > 1 { sql.push('\n'); }
            }
            if action.actions.len() > 1 { sql.push_str(");"); }
            return Ok(Some(sql));
        }
        if rule.ev_action.starts_with("VIEW ") {
            use crate::{RuleOutput, TriggerEvent};
            let (action, _) = crate::rule::StoredViewRule::load(self.reader, &rule)?;
            let relation = self.relation_label(action.target)?.ok_or(Error::InvalidCatalog)?;
            let source = self.reader.attributes(owner.oid)?;
            let fields = self.reader.attributes(action.target)?;
            let dest = |id: u64| fields.iter().find(|field| field._id as u64 == id)
                .map(|f| quote(f.attname.clone())).ok_or(Error::InvalidCatalog);
            let render = |expr: &Expr, image: &str| {
                let names = source.iter().map(|field| {
                    (if action.target == owner.oid { field._id as u64 } else { field.attnum as u64 }, format!("{image}.{}", quote(field.attname.clone())))
                }).collect();
                let mut definition = Definition::new(self, Some(&names));
                definition.show_operators = true;
                definition.expr(expr)
            };
            let event = match action.event {
                TriggerEvent::Insert => "INSERT", TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE", _ => return Err(Error::InvalidCatalog),
            };
            let mut sql = format!("CREATE RULE {} AS\n    ON {event} TO {target}", quote(rule.rulename));
            if let Some(expr) = &action.condition {
                let image = if matches!(action.event, TriggerEvent::Insert) { "new" } else { "old" };
                sql.push_str(&format!("\n   WHERE {}", render(expr, image)?));
            }
            let rewrite = action.target == owner.oid;
            let image = if rewrite && matches!(action.event, TriggerEvent::Delete) { "old" } else { "new" };
            if let Some(alias) = &action.exists_alias {
                let field = dest(action.key.ok_or(Error::InvalidCatalog)?.0)?;
                let alias = quote(alias.clone());
                sql.push_str(&format!("\n   WHERE EXISTS (SELECT 1 FROM {relation} {alias} WHERE {alias}.{field} = new.{field})"));
            }
            sql.push_str(if action.instead { " DO INSTEAD  " } else { " DO  " });
            let mut names = Vec::new();
            let mut values = Vec::new();
            for (id, expr) in &action.assignments {
                names.push(dest(*id)?);
                values.push(render(expr, image)?);
            }
            match if rewrite { TriggerEvent::Update } else { action.event } {
                TriggerEvent::Insert => sql.push_str(&format!("INSERT INTO {relation} ({})\n  VALUES ({})",
                    names.join(", "), values.join(", "))),
                TriggerEvent::Update => {
                    let set = names.into_iter().zip(values).map(|(name, value)| format!("{name} = {value}"))
                        .collect::<Vec<_>>().join(", ");
                    sql.push_str(&format!("UPDATE {relation} SET {set}"));
                }
                TriggerEvent::Delete => sql.push_str(&format!("DELETE FROM {relation}")),
                _ => return Err(Error::InvalidCatalog),
            }
            let target_fields = fields.as_slice();
            if let RuleOutput::Joined { source: other, key, fields } = &action.output {
                let (id, old) = action.key.ok_or(Error::InvalidCatalog)?;
                let attr = source.iter().find(|a| a.attnum as u64 == old).ok_or(Error::InvalidCatalog)?;
                let input = self.relation_label(*other)?.ok_or(Error::InvalidCatalog)?;
                let input_fields = self.reader.attributes(*other)?;
                let column = |oid: Oid, id: u64| -> Result<(String, String)> {
                    let (range, attrs) = if oid == *other { (&input, input_fields.as_slice()) } else { (&relation, target_fields) };
                    let attr = attrs.iter().find(|a| a._id as u64 == id).ok_or(Error::InvalidCatalog)?;
                    Ok((format!("{range}.{}", quote(attr.attname.clone())), attr.attname.clone()))
                };
                let left = dest(id)?;
                let right = column(*other, *key)?.0;
                sql.push_str(&format!("
   FROM {input}
  WHERE (({relation}.{left} = {right}) AND ({relation}.{left} = old.{}))", quote(attr.attname.clone())));
                let terms = fields.iter().zip(&source).map(|(&(oid, id), output)| {
                    let (mut term, name) = column(oid, id)?;
                    if name != output.attname {
                        term.push_str(&format!(" AS {}", quote(output.attname.clone())));
                    }
                    Ok(term)
                }).collect::<Result<Vec<_>>>()?;
                sql.push_str(&format!("
  RETURNING {};", terms.join(",
    ")));
                return Ok(Some(sql));
            }
            if !action.new_keys.is_empty() {
                let mut terms = Vec::new();
                for &(id, field) in &action.new_keys {
                    let attr = source.iter().find(|a| a.attnum as u64 == field).ok_or(Error::InvalidCatalog)?;
                    terms.push(format!("{}.{} = new.{}", relation, dest(id)?, quote(attr.attname.clone())));
                }
                let predicate = if terms.len() == 1 {
                    terms.remove(0)
                } else {
                    format!("(({}))", terms.join(") AND ("))
                };
                sql.push_str(&format!("\n  WHERE {predicate}"));
            }
            if let Some((id, old)) = action.key {
                let attr = source.iter().find(|a| a.attnum as u64 == old).ok_or(Error::InvalidCatalog)?;
                sql.push_str(&format!("\n  WHERE {relation}.{} = {}.{}", dest(id)?, if rewrite { image } else { "old" }, quote(attr.attname.clone())));
            }
            if action.output != RuleOutput::None {
                let image = match action.output {
                    RuleOutput::Old => "old", RuleOutput::New => "new", _ => relation.as_str(),
                };
                let columns = if let RuleOutput::Columns(ids) = &action.output {
                    ids.iter().map(|id| dest(*id).map(|name| format!("{image}.{name}")))
                        .collect::<Result<Vec<_>>>()?
                } else {
                    fields.iter().filter(|a| a.attisdropped == 0)
                        .map(|a| format!("{image}.{}", quote(a.attname.clone()))).collect()
                };
                sql.push_str(&format!("\n  RETURNING {}", columns.join(",\n    ")));
            }
            sql.push(';');
            return Ok(Some(sql));
        }
        if rule.ev_action.starts_with("ROW ") {
            let (action, _) = crate::rule::StoredRowRule::load(self.reader, &rule)?;
            let event = match rule.ev_type.as_str() { "4" => "DELETE", "2" => "UPDATE", _ => "INSERT" };
            let head = format!("CREATE RULE {} AS\n    ON {event} TO {target}", quote(rule.rulename));
            let fields = self.reader.attributes(owner.oid)?;
            let values = action.fields.iter().map(|(old, expr)| {
                let mut names = BTreeMap::new();
                let image = if *old { "old" } else { "new" };
                for field in fields.iter().filter(|a| a.attisdropped == 0) {
                    names.insert(field._id.try_into()?, format!("{image}.{}", quote(field.attname.clone())));
                }
                let mut definition = Definition::new(self, Some(&names));
                definition.show_operators = true;
                if action.paths.is_empty() {
                    definition.expr(expr)
                } else {
                    let mut value = expr;
                    // Assignment casts are implicit in the destination.
                    while let Expr::Call { function: Function::Cast | Function::CatalogCast { .. }, operands, .. } = value {
                        let [arg] = operands.as_ref() else { break };
                        value = arg;
                    }
                    let text = definition.sql_argument(value)?;
                    Self::format_expression(value, text, pretty)
                }
            }).collect::<Result<Vec<_>>>()?;
            let Some(dest) = action.target else {
                return Ok(Some(format!("{head}\n   WHERE {} DO INSTEAD NOTHING;", values[0])));
            };
            let relation = self.relation_label(dest.oid)?.ok_or(Error::InvalidCatalog)?;
            let fields = self.reader.attributes(dest.oid)?;
            let mut names = dest.columns.iter().map(|&id| fields.iter().find(|a| a._id as u64 == id)
                .map(|a| quote(a.attname.clone())).ok_or(Error::InvalidCatalog)).collect::<Result<Vec<_>>>()?;
            for (name, path) in names.iter_mut().zip(&action.paths) {
                name.push_str(&path.suffix);
            }
            let head = format!("{head} DO{}", if action.instead { " INSTEAD" } else { "" });
            if action.select {
                return Ok(Some(format!("{head}  INSERT INTO {relation} ({})  SELECT {};",
                    names.join(", "), values.join(",\n            "))));
            }
            if values.len() > names.len() {
                let tuples = values.chunks_exact(names.len()).map(|row| format!("({})", row.join(",")))
                    .collect::<Vec<_>>();
                return Ok(Some(format!("{head}  INSERT INTO {relation} ({}) VALUES {};",
                    names.join(", "), tuples.join(", "))));
            }
            if rule.ev_type == "4" {
                return Ok(Some(format!("{head}  DELETE FROM {relation}\n  WHERE ({}.{} = {});",
                    quote(dest.table), names[0], values[0])));
            }
            return Ok(Some(format!("{head}  INSERT INTO {relation} ({})\n  VALUES ({});",
                names.join(", "), values.join(", "))));
        }
        let (event, action) = match rule.ev_type.as_str() {
            "1" => {
                let Some(query) = self.view_sql(owner.oid, true)? else { return Ok(None) };
                ("SELECT", query)
            }
            "2" | "3" => {
                let insert = crate::rule::InsertAction::decode(&rule)?;
                let relation = self.relation_label(insert.target)?.ok_or(Error::InvalidCatalog)?;
                let fields = self.reader.attributes(insert.target)?;
                let columns = insert.attributes.iter().map(|number| {
                    let field = fields.iter().find(|a| a.attnum == *number && a.attisdropped == 0)
                        .ok_or(Error::InvalidCatalog)?;
                    Ok(quote(field.attname.clone()))
                }).collect::<Result<Vec<_>>>()?;
                if rule.ev_type == "2" && insert.values.is_some() {
                    let values = insert.images()?.iter().map(|expr| expr.sql(&target)).collect::<Vec<_>>();
                    ("UPDATE", format!(" INSERT INTO {relation} ({})\n  VALUES ({});", columns.join(", "), values.join(", ")))
                } else if let Some(data) = &insert.values {
                    let (values, _) = crate::expression::load_expressions(&self, owner.oid, data)?;
                    let mut names = BTreeMap::new();
                    for field in self.reader.attributes(owner.oid)? {
                        if field.attisdropped == 0 {
                            names.insert(field._id.try_into()?, format!("new.{}", quote(field.attname)));
                        }
                    }
                    let mut definition = Definition::new(self, Some(&names));
                    definition.show_operators = true;
                    let values = values.iter().map(|expr| definition.expr(expr)).collect::<Result<Vec<_>>>()?;
                    ("INSERT", format!(" INSERT INTO {relation} ({})\n  VALUES ({});", columns.join(", "), values.join(", ")))
                } else {
                    let values = self.reader.attributes(owner.oid)?.into_iter()
                        .filter(|a| a.attisdropped == 0).take(columns.len())
                        .map(|a| format!("new.{}", quote(a.attname))).collect::<Vec<_>>();
                    if rule.ev_type == "2" {
                        ("UPDATE", format!(" INSERT INTO {relation} ({})\n  VALUES ({});", columns.join(", "), values.join(", ")))
                    } else {
                        ("INSERT", format!(" INSERT INTO {relation} ({})  SELECT {};", columns.join(", "), values.join(",\n            ")))
                    }
                }
            }
            _ => return Err(Error::UnsupportedView),
        };
        let instead = if rule.is_instead != 0 { " INSTEAD" } else { "" };
        Ok(Some(format!("CREATE RULE {} AS\n    ON {event} TO {target} DO{instead} {action}", quote(rule.rulename))))
    }

    pub fn view_sql(self, oid: Oid, pretty: bool) -> Result<Option<String>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        if !matches!(class.relkind.as_str(), "v" | "m") || super::SystemView::from_oid(oid).is_some() {
            return Ok(None);
        }
        let (mut query, _) = self.reader.view_definition(&class)?;
        let fields = self.reader.attributes(oid)?;
        if fields.len() != query.projection.len() {
            return Err(Error::InvalidCatalog);
        }
        // A column rename updates pg_attribute, not the stored SELECT list.
        for (target, field) in query.projection.iter_mut().zip(fields) {
            target.display_name = field.attname.into_bytes().into();
        }
        // Plain column projections need no synthetic aliases. Use the
        // same identifier and line layout for both pg_get_viewdef modes,
        // retaining redundant predicate parentheses in the default mode.
        let plain = matches!(query.relations.as_slice(), [RangeTableEntry::Table(_)])
            && query
                .projection
                .iter()
                .all(|t| matches!(t.expression, Expr::Column(_)));
        let recursive = query.common_tables.iter().any(|c| {
            c.query
                .set
                .as_ref()
                .is_some_and(|s| matches!(s.input, SetInput::Recursive(..)))
        });
        let range_source = query.relations.iter().any(|r| {
            matches!(
                r,
                RangeTableEntry::Generator {
                    function_source: true,
                    ..
                }
            )
        });
        if !pretty
            && (plain
                || recursive
                || range_source
                || query.grouping.is_some()
                || query
                    .projection
                    .iter()
                    .any(|t| t.expression.contains_window() || t.expression.contains_aggregate()))
        {
            let mut out = Definition::new(self, None);
            out.pretty = true;
            out.keep_predicate_parens = true;
            return Ok(Some(format!(" {};", out.select(&query, None)?)));
        }
        self.render_view(&query, pretty).map(Some)
    }

    pub(super) fn atomic_select(
        self,
        select: &query::AtomicSelect,
        args: &[sql_types::SqlType],
        describe: bool,
    ) -> Result<String> {
        let mut statements = Vec::new();
        for part in select.preceding.iter().chain(std::iter::once(select)) {
            let mut sql = self.atomic_query(part, args, describe)?;
            if describe && part.returns {
                let value = sql.strip_prefix("SELECT ").ok_or(Error::InvalidCatalog)?;
                sql = format!("RETURN {value}");
            }
            statements.push(sql);
        }
        Ok(statements.join(";\n "))
    }

    fn atomic_query(
        self,
        select: &query::AtomicSelect,
        args: &[sql_types::SqlType],
        describe: bool,
    ) -> Result<String> {
        let (query, _) = query::codec::decode_atomic_select(select, args, &self).map_err(
            |error| match error {
                query::codec::Error::Catalog(error) => error,
                _ => Error::InvalidCatalog,
            },
        )?;
        let parameters = select
            .slots
            .iter()
            .map(|i| format!("${}", i + 1))
            .collect::<Vec<_>>();
        let mut out = Definition::new(self, None);
        out.write_params = Some(&parameters);
        out.pretty = describe;
        out.keep_predicate_parens = true;
        out.select(&query, None)
    }

    pub(crate) fn render_view(self, query: &Query<'_>, pretty: bool) -> Result<String> {
        let mut out = Definition::new(self, None);
        out.pretty = pretty;
        let mut sql = out.select(query, None)?;
        if pretty { sql.insert(0, ' '); }
        sql.push(';');
        Ok(sql)
    }

    /// ALTER rebinds stored expressions against the replacement tuple layout.
    /// Capture the original names before the catalog publishes new attributes.
    pub(crate) fn row_renderer(
        self,
        table: crate::ColumnTarget<'_>,
    ) -> Result<impl FnMut(&Expr) -> Result<String> + use<'s>> {
        self.definition_renderer(table.schema(), name, true)
    }

    pub(crate) fn schema_renderer(
        self,
        schema: &crate::VersionedColumns,
        identifier: fn(&[u8]) -> Result<String>,
    ) -> Result<impl FnMut(&Expr) -> Result<String> + use<'s>> {
        self.definition_renderer(schema, identifier, false)
    }

    fn definition_renderer(
        self,
        schema: &crate::VersionedColumns,
        identifier: fn(&[u8]) -> Result<String>,
        rebind: bool,
    ) -> Result<impl FnMut(&Expr) -> Result<String> + use<'s>> {
        let mut fields = BTreeMap::new();
        for column in &schema.columns {
            let def = &column.definition;
            if def.visible && column.lifetime.contains(schema.generation) {
                fields.insert(def.storage.id, identifier(&def.name)?);
            }
        }
        let resolver = self.reader.resolver();
        Ok(move |expression: &Expr| {
            let mut definition = Definition::new(resolver, Some(&fields));
            definition.rebind = rebind;
            definition.expr(expression)
        })
    }

    /// Bind base columns or the projected expressions of an inline query.
    /// Only EXPLAIN exposes the expanded row.
    pub fn plan_renderer<'q>(
        self, query: &'q Query<'q>, relation: Oid, range: &str, projection: Option<Vec<String>>,
    ) -> Result<impl FnMut(&Expr) -> Result<String> + use<'s, 'q>> {
        let fields = if let Some(outputs) = projection {
            outputs.into_iter().enumerate().map(|(i, s)| (i as u64 + 1, s)).collect()
        } else {
            let mut fields = BTreeMap::new();
            for (id, label) in [
                (crate::TABLE_OID_COLUMN, crate::TABLE_OID_NAME),
                (crate::ROWID_COLUMN, crate::ROWID_NAME),
                (crate::XMIN_COLUMN, crate::XMIN_NAME),
            ] {
                fields.insert(id, format!("{range}.{label}"));
            }
            for attr in self.reader.attributes(relation)? {
                if attr.attisdropped == 0 {
                    let name = super::identifier::quote(attr.attname);
                    fields.insert(attr._id.try_into()?, format!("{range}.{name}"));
                }
            }
            fields
        };
        let resolver = self.reader.resolver();
        Ok(move |expr: &Expr| {
            let mut sql = Definition::new(resolver, Some(&fields));
            sql.scopes.push(query);
            sql.expand_rows = true;
            sql.expr(expr)
        })
    }

    /// A scan filter is bound to the input query, whose columns may be
    /// view attributes or CTE outputs rather than physical scan columns.
    pub fn plan_filter(self, query: &Query<'_>, expr: &Expr) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.expr(expr)
    }

    /// EXPLAIN uses the visible range aliases, including outer references
    /// of a semi join. A scan-local filter can omit the qualifier.
    pub fn plan_term(self, parent: Option<&Query<'_>>, query: &Query<'_>, expr: &Expr, qualified: bool) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.extend(parent);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(qualified);
        sql.expr(expr)
    }

    /// Scan filters qualify parameters from the outer row, but name
    /// columns of the scanned relation directly.
    pub fn local_plan_term(self, query: &Query<'_>, scan: usize, expr: &Expr) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        sql.unqualified_range = Some(scan);
        sql.expr(expr)
    }

    /// A standalone Result has resolved unknown string literals to text.
    pub fn result_term(self, query: &Query<'_>, expr: &Expr) -> Result<String> {
        let mut term = self.plan_term(None, query, expr, true)?;
        if matches!(expr, Expr::Literal(l) if l.form == LiteralForm::Text) {
            term.push_str("::text");
        }
        Ok(term)
    }

    /// Label an expression after a derived relation has been pulled into
    /// the parent plan. Preserve each output's scope while following Vars.
    pub fn expanded_plan_term(self, query: &Query<'_>, expr: &Expr, qualified: bool) -> Result<String> {
        self.expanded_member_term(query, expr, qualified, None)
    }

    /// Supply a member alias for bound Vars of one partitioned input.
    pub fn expanded_member_term(self, query: &Query<'_>, expr: &Expr, qualified: bool, member: Option<&str>) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.target_member = member;
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(qualified);
        sql.expand_outputs = true;
        sql.expr(expr)
    }

    /// Resolve ordinal columns independently for each pulled-up plan input.
    pub fn input_plan_term(self, query: &Query<'_>, inputs: &[Vec<String>], expr: &Expr) -> Result<String> {
        self.scoped_input_term(&[query], inputs, expr)
    }

    /// The outermost query supplies the input labels. Each intervening
    /// correlated scope contributes its own local table aliases.
    pub fn scoped_input_term(self, scopes: &[&Query<'_>], inputs: &[Vec<String>], expr: &Expr) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.extend(scopes.iter().copied());
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        sql.input_labels = Some(inputs);
        sql.expr(expr)
    }

    /// A whole-row alias of a join denotes a record constructed from
    /// the individual columns, including the nullable side of the join.
    pub fn row_plan_term(self, query: &Query<'_>, inputs: &[Vec<String>], expr: &Expr) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        sql.input_labels = Some(inputs);
        sql.expand_rows = true;
        sql.expr(expr)
    }

    /// A pulled-up input has no catalog row of its own. Substitute the
    /// already resolved child outputs for this projection's ordinal Vars.
    pub fn projected_terms(self, query: &Query<'_>, outputs: &[String])
        -> Result<(Vec<String>, String)> {
        let fields = outputs.iter().enumerate().map(|(i, s)| (i as u64 + 1, s.clone())).collect();
        let mut sql = Definition::new(self, Some(&fields));
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        let targets = query.projection.iter().map(|p| sql.expr(&p.expression)).collect::<Result<_>>()?;
        Ok((targets, sql.conditions(&query.filter)?))
    }

    pub fn scan_term(self, parent: &Query<'_>, query: &Query<'_>, expr: &Expr, alias: &str) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.extend([parent, query]);
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        sql.target_member = Some(alias);
        sql.expr(expr)
    }

    /// Resolve materialized WITH columns from their bound output slots.
    /// These relations have no pg_attribute rows.
    pub fn scan_aggregate(self, parents: &[&Query<'_>], query: &Query<'_>, expr: &Expr,
        alias: &str, columns: &[String]) -> Result<(String, String)> {
        self.scan_terms(parents, query, expr, Some(alias), columns)
    }

    pub fn scan_terms(self, parents: &[&Query<'_>], query: &Query<'_>, expr: &Expr,
        alias: Option<&str>, columns: &[String]) -> Result<(String, String)> {
        let mut sql = Definition::new(self, None);
        sql.scopes.extend_from_slice(parents);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(alias.is_some());
        sql.target_member = alias;
        sql.columns.insert(Oid::INVALID, columns.iter().enumerate()
            .map(|(i, name)| (i as u64 + 1, name.clone())).collect());
        Ok((sql.expr(expr)?, sql.conditions(&query.filter)?))
    }

    pub fn returning_term(self, query: &Query<'_>, expr: &Expr, qualify_target: bool, member: Option<&str>) -> Result<String> {
        let mut sql = Definition::new(self, None);
        sql.scopes.push(query);
        sql.show_operators = true;
        sql.plan_aliases = Some(true);
        sql.unqualified_range = (!qualify_target).then_some(0);
        sql.target_member = member;
        sql.expr(expr)
    }

    pub fn plan_attributes(self, id: Oid) -> Result<Vec<String>> {
        Ok(self.reader.attributes(id)?.into_iter()
            .filter(|a| a.attisdropped == 0 && a.attnum > 0)
            .map(|a| super::identifier::quote(a.attname)).collect())
    }

    pub(super) fn render_function_expression(
        self, expr: &Expr, names: &[String], arity: usize,
    ) -> Result<String> {
        let fields = (0..arity).map(|i| {
            let name = match names.get(i).filter(|s| !s.is_empty()) {
                Some(name) => super::identifier::quote(name.clone()),
                None => format!("${}", i + 1),
            };
            (i as u64 + 1, name)
        }).collect();
        let mut out = Definition::new(self, Some(&fields));
        out.routine = true;
        out.expr(expr)
    }

    pub(crate) fn render_domain_check(self, expr: &Expr, pretty: bool) -> Result<String> {
        let fields = BTreeMap::from([(1, "VALUE".into())]);
        let mut definition = Definition::new(self, Some(&fields));
        definition.pretty = pretty;
        definition.show_operators = true;
        Self::format_expression(expr, definition.expr(expr)?, pretty)
    }

    /// A write expression can reference both the physical target and
    /// EXCLUDED (bound as parameters in the mutation's input namespace).
    pub fn write_term(self, range: &str, fields: &BTreeMap<u64, String>, params: &[String], value: &Expr) -> Result<String> {
        let mut out = Definition::new(self, Some(fields));
        out.write_range = Some(range);
        out.write_params = Some(params);
        out.show_operators = true;
        out.expr(value)
    }

    pub fn render_expressions(self, relation: Oid, values: &[Expr]) -> Result<Vec<String>> {
        self.render_row(relation, values, false)
    }

    pub(super) fn render_trigger(self, relation: Oid, condition: &Expr, pretty: bool) -> Result<String> {
        let mut fields = BTreeMap::new();
        for field in self.reader.attributes(relation)? {
            if field.attisdropped == 0 {
                fields.insert(field._id.try_into()?, super::identifier::quote(field.attname));
            }
        }
        fields.insert(crate::TABLE_OID_COLUMN, crate::TABLE_OID_NAME.into());
        let mut out = Definition::new(self, Some(&fields));
        out.pretty = pretty;
        out.show_operators = true;
        out.trigger_type = Some(self.relation_type_oid(relation)?);
        let text = out.expr(condition)?;
        if pretty && matches!(condition, Expr::Predicate(_)) {
            if let Some(inner) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                return Ok(inner.to_owned());
            }
        }
        Ok(text)
    }

    pub(super) fn render_row(self, relation: Oid, values: &[Expr], pretty: bool) -> Result<Vec<String>> {
        let mut fields = BTreeMap::new();
        if values.iter().any(|expr| !matches!(expr, Expr::SignedInteger { .. } | Expr::Null)) {
            for field in self.reader.attributes(relation)? {
                if field.attisdropped == 0 {
                    fields.insert(field._id.try_into()?, super::identifier::quote(field.attname));
                }
            }
        }
        let mut out = Definition::new(self, Some(&fields));
        out.pretty = pretty;
        out.show_operators = true;
        values.iter().map(|value| out.expr(value)).collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyContext {
    Group,
    QueryOrder,
    LocalOrder,
}

fn trigger_image(range: query::RelationIndex) -> Result<&'static str> {
    match range.0 {
        0 => Ok("old"),
        1 => Ok("new"),
        _ => Err(Error::InvalidCatalog),
    }
}

struct Definition<'a, 's, 'p> {
    resolver: Resolver<'s, 'p>,
    scopes: Vec<&'a Query<'a>>,
    joins: Vec<JoinNames>,
    windows: Vec<Vec<(String, String)>>,
    fields: Option<&'a BTreeMap<u64, String>>,
    pretty: bool,
    routine: bool,
    keep_predicate_parens: bool,
    rebind: bool,
    expand_rows: bool,
    show_operators: bool,
    plan_aliases: Option<bool>,
    expand_outputs: bool,
    input_labels: Option<&'a [Vec<String>]>,
    unqualified_range: Option<usize>,
    target_member: Option<&'a str>,
    trigger_type: Option<Oid>,
    write_range: Option<&'a str>,
    write_params: Option<&'a [String]>,
    columns: BTreeMap<Oid, BTreeMap<u64, String>>,
}

fn utf8(b: &[u8]) -> Result<&str> {
    std::str::from_utf8(b).map_err(|_| Error::InvalidCatalog)
}

fn name(b: &[u8]) -> Result<String> {
    Ok(format!("\"{}\"", utf8(b)?.replace('"', "\"\"")))
}

fn display_name(b: &[u8], pretty: bool) -> Result<String> {
    if pretty { Ok(sql_types::postgres::identifier::quote(utf8(b)?.to_owned())) } else { name(b) }
}

fn names<T: AsRef<[u8]>>(items: &[T]) -> Result<String> {
    if items.is_empty() {
        return Ok(String::new());
    }
    let list = items.iter().map(|n| name(n.as_ref())).collect::<Result<Vec<_>>>()?;
    Ok(format!("({})", list.join(", ")))
}

impl<'a, 's, 'p> Definition<'a, 's, 'p> {
    fn new(resolver: Resolver<'s, 'p>, fields: Option<&'a BTreeMap<u64, String>>) -> Self {
        Self {
            resolver,
            fields,
            scopes: Vec::new(),
            joins: Vec::new(),
            windows: Vec::new(),
            columns: BTreeMap::new(),
            pretty: false,
            routine: false,
            keep_predicate_parens: false,
            rebind: false,
            expand_rows: false,
            show_operators: false,
            write_params: None,
            write_range: None,
            trigger_type: None,
            plan_aliases: None,
            expand_outputs: false,
            input_labels: None,
            unqualified_range: None,
            target_member: None,
        }
    }

    fn select(&mut self, q: &'a Query<'a>, labels: Option<&[query::TargetEntry<'_>]>) -> Result<String> {
        self.push_query(q)?;
        self.windows.push(Vec::new());
        let mut sql = String::new();
        if !q.common_tables.is_empty() {
            let recursive = |cte: &query::CommonTableExpr<'_>| cte.query.set.as_ref()
                .is_some_and(|set| matches!(set.input, SetInput::Recursive(..)));
            let keyword = if q.common_tables.iter().any(recursive) { "WITH RECURSIVE" } else { "WITH" };
            let mut definitions = Vec::new();
            for cte in &q.common_tables {
                let mut suffix = String::new();
                if let Some(SetInput::Recursive(terms, Some(spec))) = cte.query.set.as_ref().map(|s| &s.input) {
                    let column = |i| -> Result<String> {
                        let col: &catalog_types::Column = cte.columns.get(i).ok_or(Error::InvalidCatalog)?;
                        display_name(&col.name, true)
                    };
                    let keys = |indices: &[usize]| -> Result<String> {
                        Ok(indices.iter().copied().map(column).collect::<Result<Vec<_>>>()?.join(", "))
                    };
                    let mut offset = terms[0].projection.len();
                    if let Some((slots, breadth)) = &spec.search {
                        let kind = if *breadth { "BREADTH" } else { "DEPTH" };
                        suffix.push_str(&format!(" SEARCH {kind} FIRST BY {} SET {}", keys(slots)?, column(offset)?));
                        offset += 1;
                    }
                    if let Some((slots, [on, off])) = &spec.cycle {
                        suffix.push_str(&format!(" CYCLE {} SET {}", keys(slots)?, column(offset)?));
                        if !matches!((on, off), (Expr::Boolean(true), Expr::Boolean(false))) {
                            suffix.push_str(&format!(" TO {} DEFAULT {}", self.sql_argument(on)?, self.sql_argument(off)?));
                        }
                        suffix.push_str(&format!(" USING {}", column(offset + 1)?));
                    }
                }
                if self.pretty && (recursive(cte) || (cte.query.options.values_list && !cte.materialized)) {
                    let mut label = display_name(&cte.name, true)?;
                    if !cte.column_aliases.is_empty() {
                        let names = cte.column_aliases.iter().map(|c| display_name(c, true)).collect::<Result<Vec<_>>>()?;
                        label.push_str(&format!("({})", names.join(", ")));
                    }
                    let body = self.select(&cte.query, None)?.replace('\n', "\n        ");
                    let materialization = if cte.materialized {
                        " MATERIALIZED"
                    } else {
                        ""
                    };
                    definitions.push(format!(
                        "{label} AS{materialization} (\n         {body}\n        ){suffix}"
                    ));
                    continue;
                }
                definitions.push(format!(
                    "{}{} AS ({}){suffix}",
                    name(&cte.name)?,
                    names(&cte.column_aliases)?,
                    self.select(&cte.query, None)?
                ));
            }
            let sep = if self.pretty && q.common_tables.iter().any(|c| c.materialized || recursive(c) || c.query.options.values_list) { "\n " } else { " " };
            sql.push_str(&format!("{keyword} {}{sep}", definitions.join(", ")));
        }
        if let Some(set) = &q.set {
            let op = match set.operator {
                SetOperator::Union => " UNION ",
                SetOperator::UnionAll => " UNION ALL ",
                SetOperator::IntersectAll => " INTERSECT ALL ",
                SetOperator::ExceptAll => " EXCEPT ALL ",
                SetOperator::Intersect => " INTERSECT ",
                SetOperator::Except => " EXCEPT ",
                _ => return Err(Error::UnsupportedView),
            };
            match &set.input {
                SetInput::Recursive(branches, traversal) => {
                    let [anchor, step] = branches.as_ref();
                    let labels = traversal.as_ref().map(|_| anchor.projection.as_slice());
                    sql.push_str(&self.select(anchor, labels)?);
                    if self.pretty { sql.push_str(&format!("\n{}\n ", op.trim())); }
                    else { sql.push_str(op); }
                    sql.push_str(&self.select(step, None)?);
                }
                SetInput::Compound(branches) => {
                    let mut parts = Vec::new();
                    for (i, branch) in branches.iter().enumerate() {
                        let child = &branch.query;
                        let first = (self.pretty || i == 0).then_some(labels.unwrap_or(&q.projection));
                        let part = self.select(child, first)?;
                        parts.push(if child.set.is_some() || child.limit.is_some() || !child.order.is_empty() {
                            format!("({part})")
                        } else {
                            part
                        });
                    }
                    if self.pretty {
                        sql.push_str(&parts.join(&format!("\n{}\n ", op.trim())));
                    } else {
                        sql.push_str(&parts.join(op));
                    }
                }
                SetInput::Values { rows, .. } if self.pretty && q.options.values_list => {
                    sql.push_str(&self.values(rows, q.projection.len())?);
                }
                SetInput::Values { rows, .. } => {
                    let targets = labels.unwrap_or(&q.projection);
                    if targets.is_empty() {
                        return Err(Error::InvalidCatalog);
                    }
                    let mut parts = Vec::new();
                    for cells in rows.chunks(targets.len()) {
                        let mut fields = Vec::new();
                        for (cell, target) in cells.iter().zip(targets) {
                            fields.push(format!("{} AS {}", self.expr(cell)?, name(&target.display_name)?));
                        }
                        parts.push(format!("SELECT {}", fields.join(", ")));
                    }
                    sql.push_str(&parts.join(op));
                }
            }
        } else if self.pretty && q.options.values_list {
            let cells = q.projection.iter().map(|t| self.values_field(&t.expression, true)).collect::<Result<Vec<_>>>()?;
            sql.push_str(&format!("VALUES ({})", cells.join(",")));
        } else {
            sql.push_str(if q.options.distinct { "SELECT DISTINCT " } else { "SELECT " });
            if q.options.distinct_on > 0 {
                let prefix = q.order.get(..q.options.distinct_on).ok_or(Error::UnsupportedView)?;
                sql.push_str(&format!("ON ({}) ", self.sort_keys(prefix, KeyContext::Group)?));
            }
            let mut columns = Vec::new();
            for (i, target) in q.projection.iter().enumerate() {
                let mut text = if self.pretty && labels.is_some() {
                    self.values_field(&target.expression, false)?
                } else {
                    self.expr(&target.expression)?
                };
                if self.pretty && target.expression.argument_type().oid() == sql_types::Oid::UNKNOWN {
                    if let Some(ty) = &target.sql_type {
                        text.push_str(&format!("::{}", self.resolver.format_type(ty.oid(), Some(ty.typmod()))?));
                    }
                }
                if self.pretty && !self.keep_predicate_parens && (matches!(&target.expression, Expr::Collate { .. }
                    | Expr::Call { function: Function::ArrayMember | Function::ArrayComparison { .. }, .. })
                    || matches!(&target.expression, Expr::Call { function: Function::Procedure(p), .. } if p.operator.is_some())
                    || matches!(&target.expression, Expr::Predicate(p)
                        if matches!(&**p, Predicate::Logical { .. } | Predicate::Compare { .. })
                        && !matches!(&**p, Predicate::Compare { right: Expr::Quantified { .. }, .. })))
                {
                    if let Some(body) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                        text = body.to_owned();
                    }
                }
                let label = labels.and_then(|list| list.get(i)).unwrap_or(target);
                let alias = display_name(&label.display_name, self.pretty)?;
                let repeated = self.pretty && matches!(target.expression, Expr::Column(_))
                    && matches!(q.relations.as_slice(), [RangeTableEntry::CommonTable { .. }])
                    && text == alias;
                let anonymous = self.pretty && labels.is_some() && label.display_name.as_ref() == b"?column?"
                    && matches!(target.expression, Expr::Literal(_) | Expr::Boolean(_) | Expr::Null
                        | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. });
                if anonymous || label.explicit_alias && !repeated || (self.pretty && matches!(target.expression, Expr::Call { function: Function::Field(_), .. }))
                    || (text.rsplit('.').next() != Some(alias.as_str())
                    && !(self.pretty && alias == "\"?column?\"")) {
                    text.push_str(&format!(" AS {alias}"));
                }
                columns.push(text);
            }
            sql.push_str(&columns.join(if self.pretty { ",\n    " } else { ", " }));
            if !q.sources.roots.is_empty() {
                sql.push_str(if self.pretty { "\n   FROM " } else { " FROM " });
                let sources = q.sources.roots.iter().map(|id| self.source(*id)).collect::<Result<Vec<_>>>()?;
                sql.push_str(&sources.join(if self.pretty { ",\n    " } else { ", " }));
            }
            if !q.filter.is_empty() {
                sql.push_str(if self.pretty { "\n  WHERE " } else { " WHERE " });
                sql.push_str(&self.conditions(&q.filter)?);
            }
            if let Some(group) = &q.grouping {
                if group.rollup {
                    return Err(Error::UnsupportedView);
                }
                sql.push_str(if self.pretty { "\n  GROUP BY " } else { " GROUP BY " });
                sql.push_str(&self.sort_keys(&group.keys, KeyContext::Group)?);
            }
            if !q.having.is_empty() {
                sql.push_str(&format!(" HAVING {}", self.conditions(&q.having)?));
            }
        }
        let windows = self.windows.pop().ok_or(Error::InvalidCatalog)?;
        if !windows.is_empty() {
            sql.push_str(if self.pretty { "\n  WINDOW " } else { " WINDOW " });
            let definitions = windows.into_iter().map(|(name, spec)| format!("{name} AS ({spec})"));
            sql.push_str(&definitions.collect::<Vec<_>>().join(", "));
        }
        if !q.order.is_empty() {
            sql.push_str(if self.pretty { "\n  ORDER BY " } else { " ORDER BY " });
            sql.push_str(&self.sort_keys(&q.order, KeyContext::QueryOrder)?);
        }
        if let Some(limit) = &q.limit {
            let separator = if self.pretty { "\n " } else { " " };
            if let Some(offset) = &limit.offset {
                sql.push_str(&format!("{separator}OFFSET {}", self.expr(&offset.expression)?));
            }
            if let Some(count) = &limit.count {
                if limit.with_ties {
                    sql.push_str(&format!("{separator}FETCH FIRST ({}) ROWS WITH TIES", self.expr(&count.expression)?));
                } else if matches!(count.expression, query::Expr::Null) {
                    sql.push_str(&format!("{separator}LIMIT ALL"));
                } else {
                    sql.push_str(&format!("{separator}LIMIT {}", self.expr(&count.expression)?));
                }
            }
        }
        if let Some(lock) = &q.lock {
            use query::QueryLock::*;
            let (strength, wait) = match lock {
                DefaultWait => ("UPDATE", ""),
                WaitMicros(0) => ("UPDATE", " NOWAIT"),
                SkipLocked => ("UPDATE", " SKIP LOCKED"),
                NoKeyUpdate => ("NO KEY UPDATE", ""),
                NoKeyUpdateNoWait => ("NO KEY UPDATE", " NOWAIT"),
                NoKeyUpdateSkipLocked => ("NO KEY UPDATE", " SKIP LOCKED"),
                Share => ("SHARE", ""),
                ShareNoWait => ("SHARE", " NOWAIT"),
                ShareSkipLocked => ("SHARE", " SKIP LOCKED"),
                KeyShare => ("KEY SHARE", ""),
                KeyShareNoWait => ("KEY SHARE", " NOWAIT"),
                KeyShareSkipLocked => ("KEY SHARE", " SKIP LOCKED"),
                _ => return Err(Error::InvalidCatalog),
            };
            let mut targets: Vec<_> = q.lock_targets.iter().map(|i| i.0).collect();
            if targets.is_empty() {
                targets.extend(0..q.relations.len());
            }
            for i in targets {
                let alias = if self.pretty {
                    self.visible_alias(0, i)?
                } else if let Some(alias) = self.alias(0, i)? {
                    alias
                } else {
                    display_name(q.relations[i].visible_name(), false)?
                };
                sql.push_str(if self.pretty { "\n FOR " } else { " FOR " });
                sql.push_str(&format!("{strength} OF {alias}{wait}"));
            }
        }
        self.scopes.pop();
        self.joins.pop();
        Ok(sql)
    }

    fn push_query(&mut self, q: &'a Query<'a>) -> Result<()> {
        let names = if self.pretty && q.sources.nodes.iter().any(|(_, n)| matches!(n, Source::Join { .. })) {
            JoinNames::build(self.resolver, q)?
        } else {
            JoinNames::default()
        };
        self.joins.push(names);
        self.scopes.push(q);
        Ok(())
    }

    fn join_names(&self, levels: usize) -> Result<&JoinNames> {
        self.joins.iter().rev().nth(levels).ok_or(Error::InvalidCatalog)
    }

    fn outer_scope_depth(&self, mut levels: usize) -> Result<usize> {
        let mut depth = 0;
        while levels != 0 {
            let child = self.scope(depth)?;
            depth += 1;
            let parent = self.scope(depth)?;
            if !parent.relations.iter().any(|entry| {
                matches!(entry, RangeTableEntry::Derived { query, lateral: false, .. }
                    if std::ptr::eq(query.as_ref(), child))
            }) {
                levels -= 1;
            }
        }
        Ok(depth)
    }

    fn scope(&self, levels: usize) -> Result<&'a Query<'a>> {
        self.scopes.iter().rev().nth(levels).copied().ok_or(Error::InvalidCatalog)
    }

    fn values(&mut self, rows: &'a [Expr], width: usize) -> Result<String> {
        if width == 0 {
            return Err(Error::InvalidCatalog);
        }
        let mut tuples = Vec::new();
        for cells in rows.chunks(width) {
            let tuple = if self.pretty {
                cells.iter().map(|cell| self.values_field(cell, true)).collect::<Result<Vec<_>>>()?.join(",")
            } else {
                self.args(cells)?
            };
            tuples.push(format!("({tuple})"));
        }
        Ok(format!("VALUES {}", tuples.join(", ")))
    }

    fn values_field(&mut self, mut cell: &'a Expr, typed: bool) -> Result<String> {
        // VALUES resolves a common result type. Retain typmods on the
        // original inputs even when the common type has no modifier.
        while let Expr::Call { function: Function::Cast | Function::CatalogCast { .. },
            operands, return_type, .. } = cell
        {
            let [arg] = operands.as_ref() else { break };
            if return_type.typmod() < 0 && arg.sql_type().is_some_and(|ty| ty.oid() == return_type.oid()) {
                cell = arg;
            } else if matches!(return_type.oid(), sql_types::Oid::NUMERIC | sql_types::Oid::INT8)
                && matches!(arg, Expr::SignedInteger { .. }) {
                cell = arg;
            } else {
                break;
            }
        }
        let mut field = self.row_field(cell)?;
        if typed && matches!(cell, Expr::Literal(literal)
            if literal.form == query::LiteralForm::Text)
        {
            field.push_str("::text");
        }
        Ok(field)
    }

    fn row_field(&mut self, cell: &'a Expr) -> Result<String> {
        let field = self.expr(cell)?;
        if self.pretty {
            if let Expr::Call { function: Function::WholeRow(..), return_type, .. } = cell {
                return Ok(format!("{field}::{}", self.resolver.format_type(return_type.oid(), None)?));
            }
        }
        Ok(field)
    }

    fn range_function(&mut self, value: &'a Expr) -> Result<String> {
        let mut text = self.expr(value)?;
        if let Expr::Call {
            sql: Some(def),
            return_type,
            ..
        } = value
        {
            if matches!(&def.body, query::FunctionBody::SqlQuery { outputs, .. } if outputs.is_empty())
            {
                if let Some(fields) = return_type.record_fields() {
                    let labels = fields
                        .iter()
                        .map(|(name, ty)| {
                            let label = display_name(name.as_bytes(), self.pretty)?;
                            let sql_type =
                                self.resolver.format_type(ty.oid(), Some(ty.typmod()))?;
                            Ok(format!("{label} {sql_type}"))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    text.push_str(&format!(" AS ({})", labels.join(", ")));
                }
            }
        }
        Ok(text)
    }

    fn range_source(&mut self, value: &'a Expr) -> Result<String> {
        let Expr::Row(members) = value else {
            let call = self.range_function(value)?;
            return Ok(
                if matches!(value, Expr::Call {sql:Some(_), return_type, ..} if return_type.record_fields().is_some())
                {
                    format!("ROWS FROM({call})")
                } else {
                    call
                },
            );
        };
        if members.iter().all(|item| {
            matches!(item, Expr::Call {
            function:Function::Procedure(p), ..} if p.oid==procedure::UNNEST)
        }) {
            let mut args = Vec::new();
            for member in members {
                let Expr::Call { operands, .. } = member else {
                    return Err(Error::InvalidCatalog);
                };
                args.push(self.args(operands)?);
            }
            return Ok(format!("UNNEST({})", args.join(", ")));
        }
        let calls = members
            .iter()
            .map(|item| self.range_function(item))
            .collect::<Result<Vec<_>>>()?;
        Ok(format!("ROWS FROM({})", calls.join(", ")))
    }

    fn source(&mut self, id: SourceId) -> Result<String> {
        let q = self.scope(0)?;
        match q.sources.get(id).ok_or(Error::InvalidCatalog)? {
            Source::Table(index) => {
                let entry = q.relations.get(index.0).ok_or(Error::InvalidCatalog)?;
                let mut joined_columns = None;
                let mut sql = match entry {
                    RangeTableEntry::Table(t) if self.pretty => {
                        let mut sql = self.resolver.relation_label(t.id)?.ok_or(Error::InvalidCatalog)?;
                        if t.only { sql.insert_str(0, "ONLY "); }
                        let alias = self.visible_alias(0, index.0)?;
                        let columns = self.join_names(0)?.table_aliases(index.0)?;
                        if columns.is_some() || t.alias.is_some() || alias != display_name(&t.name, true)? {
                            sql.push(' ');
                            sql.push_str(&alias);
                        }
                        if let Some(columns) = columns {
                            sql.push_str(&columns);
                        }
                        sql
                    }
                    RangeTableEntry::Table(t) => format!("{}{}.{}", if t.only { "ONLY " } else { "" }, name(&t.schema)?, name(&t.name)?),
                    RangeTableEntry::WorkingTable { name: n, .. } => display_name(n, self.pretty)?,
                    RangeTableEntry::CommonTable { name: n, .. } if self.pretty => display_name(n, true)?,
                    RangeTableEntry::CommonTable { name: n, .. } => name(n)?,
                    RangeTableEntry::Derived { query, joined: true, column_aliases, .. } if self.pretty => {
                        self.push_query(query)?;
                        joined_columns = self.join_names(0)?.output_aliases(query, column_aliases)?;
                        let body = self.source(query.sources.root_id().ok_or(Error::InvalidCatalog)?)?;
                        self.scopes.pop();
                        self.joins.pop();
                        format!("({body})")
                    }
                    RangeTableEntry::Derived { query, lateral, .. } if self.pretty => {
                        let body = self.select(query, None)?.replace('\n', "\n        ");
                        let prefix = if *lateral { "LATERAL " } else { "" };
                        format!("{prefix}( {body})")
                    }
                    RangeTableEntry::Derived { query, .. } => format!("({})", self.select(query, None)?),
                    RangeTableEntry::Generator { argument, cast, ordinality, columns, .. } => {
                        let mut text = self.range_source(argument)?;
                        if matches!(argument, Expr::Call{ function:Function::SqlJson(sql_types::postgres::sql_json::SqlJson::Table(_)),..}){
                            if self.pretty && argument.any_child(json_table::references_column) {text.insert_str(0,"LATERAL ");}
                            if entry.visible_name()!=b"json_table" {
                                text.push(' ');
                                text.push_str(&self.visible_alias(0,index.0)?);
                            }
                            return Ok(text);
                        }
                        if *cast {
                            let ty = argument.sql_type().ok_or(Error::InvalidCatalog)?;
                            let target = self.resolver.format_type(ty.oid(), Some(ty.typmod()))?;
                            if let Expr::Call { function: Function::Procedure(p), .. } = argument {
                                if p.operator.is_some() {
                                    text = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&text).to_owned();
                                }
                            }
                            text = format!("CAST({text} AS {target})");
                        }
                        if *ordinality { text.push_str(" WITH ORDINALITY"); }
                        let names = columns.iter().map(|n| display_name(n, self.pretty)).collect::<Result<Vec<_>>>()?;
                        joined_columns = Some(format!("({})", names.join(", ")));
                        text
                    }
                    RangeTableEntry::Values { column_types, cells, .. } => {
                        format!("({})", self.values(cells, column_types.len())?)
                    }
                    _ => return Err(Error::UnsupportedView),
                };
                if self.pretty {
                    if !matches!(entry, RangeTableEntry::Table(_) | RangeTableEntry::CommonTable { alias: None, .. })
                        && (!entry.visible_name().is_empty() || matches!(entry, RangeTableEntry::Derived { .. })) {
                        sql.push(' ');
                        sql.push_str(&self.visible_alias(0, index.0)?);
                    }
                } else if let Some(alias) = self.alias(0, index.0)? {
                    sql.push_str(&format!(" AS {alias}"));
                }
                if let Some(columns) = joined_columns {
                    sql.push_str(&columns);
                } else if let RangeTableEntry::Derived { column_aliases, .. } = entry {
                    if self.pretty && !column_aliases.is_empty() {
                        let labels = column_aliases.iter().map(|n| display_name(n, true)).collect::<Result<Vec<_>>>()?;
                        sql.push_str(&format!("({})", labels.join(", ")));
                    } else {
                        sql.push_str(&names(column_aliases)?);
                    }
                }
                Ok(sql)
            }
            Source::Join { kind, left, right, conditions, keys, using_alias } => {
                let left = self.source(*left)?;
                let right_sql = self.source(*right)?;
                // Non-pretty view definitions parenthesize every join.
                // Pretty output only needs parentheses around a right subtree.
                let wrap = self.pretty && self.keep_predicate_parens;
                let right = if !wrap && matches!(q.sources.get(*right), Some(Source::Join { .. })) {
                    format!("({right_sql})")
                } else {
                    right_sql
                };
                let op = match kind {
                    JoinKind::Left => "LEFT JOIN",
                    JoinKind::Right => "RIGHT JOIN",
                    JoinKind::Full => "FULL JOIN",
                    JoinKind::Anti => return Err(Error::UnsupportedView),
                    _ if conditions.is_empty() && keys.is_empty() => "CROSS JOIN",
                    _ => "JOIN",
                };
                let separator = if self.pretty { "\n     " } else { " " };
                let mut sql = format!("{left}{separator}{op} {right}");
                if self.pretty && !keys.is_empty() {
                    let names = self.join_names(0)?.keys(id)?;
                    sql.push_str(&format!(" USING ({})", names.join(", ")));
                    if let Some(alias) = using_alias {
                        sql.push_str(&format!(" AS {}", display_name(alias, true)?));
                    }
                    return Ok(if wrap { format!("({sql})") } else { sql });
                }
                // Bound predicates survive a rename of only one side of USING.
                if !conditions.is_empty() {
                    let clause = self.conditions(conditions)?;
                    if wrap {
                        sql.push_str(&format!(" ON ({clause})"));
                    } else {
                        sql.push_str(&format!(" ON {clause}"));
                    }
                } else if matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
                    sql.push_str(" ON TRUE");
                }
                Ok(if wrap { format!("({sql})") } else { sql })
            }
        }
    }

    // Reserve outer names first. A renamed inner table may now shadow a
    // correlated reference even if its original alias was unambiguous.
    fn visible_alias(&self, levels: usize, index: usize) -> Result<String> {
        let depth = self.scopes.len().checked_sub(levels).ok_or(Error::InvalidCatalog)?;
        let mut used = std::collections::BTreeSet::new();
        for (level, query) in self.scopes.iter().take(depth).enumerate() {
            for (i, entry) in query.relations.iter().enumerate() {
                let base = match entry {
                    RangeTableEntry::Derived { alias, .. } if alias.is_empty() => "unnamed_subquery",
                    _ => utf8(entry.visible_name())?,
                };
                let candidate = sql_types::postgres::identifier::unique(base, &mut used);
                if level + 1 == depth && i == index {
                    return display_name(candidate.as_bytes(), true);
                }
            }
        }
        Err(Error::InvalidCatalog)
    }

    // Give multi-relation and correlated scopes stable, unambiguous aliases
    // even when a rename introduces a name shared by two different tables.
    fn alias(&self, levels: usize, index: usize) -> Result<Option<String>> {
        let q = self.scope(levels)?;
        if index == 0 && levels == 0 {
            if let Some(member) = self.target_member.filter(|_| !self.keep_predicate_parens || self.scopes.len() == 1) { return Ok(Some(member.to_owned())); }
        }
        if self.unqualified_range == Some(index) && levels == 0 && self.scopes.len() == 1 { return Ok(None); }
        if let Some(qualified) = self.plan_aliases {
            return (qualified || levels > 0).then(|| display_name(q.relations[index].visible_name(), true)).transpose();
        }
        if self.pretty {
            return (q.relations.len() > 1 || self.scopes.len() > 1
                || matches!(q.relations[index], RangeTableEntry::Derived { joined: true, .. }))
                .then(|| self.visible_alias(levels, index)).transpose();
        }
        if self.show_operators && self.scopes.len() - levels == 1 && q.relations.len() == 1 {
            return Ok(None);
        }
        if q.relations.len() > 1
            || self.scopes.len() - levels > 1
            || !q.subqueries.is_empty()
            || !matches!(q.relations[index], RangeTableEntry::Table(_))
        {
            Ok(Some(format!("r{}_{}", self.scopes.len() - levels, index + 1)))
        } else {
            Ok(None)
        }
    }

    fn column(&mut self, c: &ColumnRef, levels: usize) -> Result<String> {
        if let (Some(inputs), ColumnRef::Column(var)) = (self.input_labels, c) {
            if let ColumnIdentity::Output(slot) = var.identity {
                if self.scopes.len() == levels + 1 {
                    return inputs.get(var.relation.0).and_then(|row| row.get(slot.0))
                        .cloned().ok_or(Error::InvalidCatalog);
                }
            }
        }
        // Projected names describe the outer row only. Nested SELECTs
        // resolve local columns in their own range tables.
        if let Some(fields) = self.fields.filter(|_| self.scopes.len() <= levels + 1) {
            let ColumnRef::Column(var) = c else { return Err(Error::InvalidCatalog) };
            if let ColumnIdentity::Output(slot) = var.identity {
                return fields.get(&(slot.0 as u64 + 1)).cloned().ok_or(Error::InvalidCatalog);
            }
            let ColumnIdentity::Catalog(id) = var.identity else { return Err(Error::InvalidCatalog) };
            if id.0 == crate::TABLE_OID_COLUMN && !fields.contains_key(&id.0) {
                return Ok(crate::TABLE_OID_NAME.into());
            }
            let name = fields.get(&id.0).ok_or(Error::InvalidCatalog)?;
            return if self.trigger_type.is_some() {
                Ok(format!("{}.{name}", trigger_image(var.relation)?))
            } else { Ok(name.clone()) };
        }
        let q = self.scope(levels)?;
        let var = match c {
            ColumnRef::Column(var) => var,
            // A FULL JOIN USING column belongs to the join, not to either input alias.
            ColumnRef::Coalesced { index, .. } => {
                for (_, node) in &q.sources.nodes {
                    if let Source::Join { keys, .. } = node {
                        if let Some(key) =
                            keys.iter().find(|k| k.coalesced.as_ref().is_some_and(|c| c.index == *index))
                        {
                            if self.pretty {
                                return self.join_names(levels)?.merged(*index);
                            }
                            let column = key.coalesced.as_ref().ok_or(Error::InvalidCatalog)?;
                            return Ok(format!("COALESCE({}, {})", self.column(&column.left, levels)?, self.column(&column.right, levels)?));
                        }
                    }
                }
                return Err(Error::InvalidCatalog);
            }
        };
        let index = var.relation.0;
        let entry = q.relations.get(index).ok_or(Error::InvalidCatalog)?;
        let quote_minimally = self.pretty || self.show_operators;
        let column = match (entry, var.identity) {
            (RangeTableEntry::Table(_), ColumnIdentity::Catalog(id)) if id.0 == crate::XMIN_COLUMN => {
                display_name(crate::XMIN_NAME.as_bytes(), quote_minimally)?
            }
            (RangeTableEntry::Table(_), ColumnIdentity::Catalog(id)) if id.0 == crate::TABLE_OID_COLUMN => {
                display_name(crate::TABLE_OID_NAME.as_bytes(), quote_minimally)?
            }
            (RangeTableEntry::Table(_), ColumnIdentity::Catalog(id))
                if self.pretty && self.join_names(levels)?.column(index, id.0).is_some() => {
                let label = self.join_names(levels)?.column(index, id.0).ok_or(Error::InvalidCatalog)?;
                display_name(label.as_bytes(), true)?
            }
            (RangeTableEntry::View { table, .. }, ColumnIdentity::Catalog(id)) => {
                let number = i64::try_from(id.0)?;
                let field = self.resolver.reader.attributes(table.id)?.into_iter()
                    .find(|a| a.attnum == number && a.attisdropped == 0).ok_or(Error::InvalidCatalog)?;
                display_name(field.attname.as_bytes(), quote_minimally)?
            }
            (RangeTableEntry::Table(table), ColumnIdentity::Catalog(id)) => {
                if let std::collections::btree_map::Entry::Vacant(slot) = self.columns.entry(table.id) {
                    let mut columns = BTreeMap::new();
                    for attr in self.resolver.reader.attributes(table.id)? {
                        if attr.attisdropped == 0 {
                            columns.insert(attr._id.try_into()?, display_name(attr.attname.as_bytes(), quote_minimally)?);
                        }
                    }
                    // A view uses its attnum as ID, including 1. A real
                    // column must take precedence over the hidden key.
                    if !columns.contains_key(&crate::ROWID_COLUMN) && table.id >= Oid(crate::FIRST) {
                        let class = self.resolver.reader.require::<crate::records::Class>(table.id)?;
                        if self.resolver.reader.family_has_rowid(&class)? {
                            columns.insert(crate::ROWID_COLUMN, display_name(crate::ROWID_NAME.as_bytes(), quote_minimally)?);
                        }
                    }
                    slot.insert(columns);
                }
                self.columns[&table.id].get(&id.0).ok_or(Error::InvalidCatalog)?.clone()
            }
            (RangeTableEntry::Derived { query, .. }, ColumnIdentity::Output(i)) if self.expand_outputs && levels == 0 => {
                let output = &query.projection.get(i.0).ok_or(Error::InvalidCatalog)?.expression;
                self.scopes.push(query);
                let label = self.expr(output)?;
                self.scopes.pop();
                return Ok(if matches!(output, Expr::Column(_)) { label } else { format!("({label})") });
            }
            (RangeTableEntry::Derived { query, column_aliases, .. }, ColumnIdentity::Output(i)) => {
                let label = column_aliases
                    .get(i.0)
                    .or_else(|| query.projection.get(i.0).map(|t| &t.display_name))
                    .ok_or(Error::InvalidCatalog)?;
                display_name(label, quote_minimally)?
            }
            (RangeTableEntry::WorkingTable { name, .. }, identity) => {
                let id = match identity {
                    ColumnIdentity::Output(i) => i.0 as u64 + 1,
                    ColumnIdentity::Catalog(id) => id.0,
                    _ => return Err(Error::InvalidCatalog),
                };
                if let Some(cte) = self.scopes.iter().rev().flat_map(|q| &q.common_tables)
                    .find(|c| &*c.name == name.as_slice() && c.query.set.as_ref()
                        .is_some_and(|set| matches!(set.input, SetInput::Recursive(..)))) {
                    let index = usize::try_from(id)?.checked_sub(1).ok_or(Error::InvalidCatalog)?;
                    display_name(&cte.columns.get(index).ok_or(Error::InvalidCatalog)?.name, quote_minimally)?
                } else {
                    self.columns.get(&Oid::INVALID).and_then(|columns| columns.get(&id))
                        .ok_or(Error::InvalidCatalog)?.clone()
                }
            }
            (RangeTableEntry::CommonTable { reference, .. }, ColumnIdentity::Output(i)) => {
                let cte = self
                    .scopes
                    .iter()
                    .rev()
                    .skip(levels)
                    .filter(|q| !q.common_tables.is_empty())
                    .nth(reference.levels)
                    .and_then(|q| q.common_tables.get(reference.index))
                    .ok_or(Error::InvalidCatalog)?;
                display_name(&cte.columns.get(i.0).ok_or(Error::InvalidCatalog)?.name, quote_minimally)?
            }
            (RangeTableEntry::Values { .. }, ColumnIdentity::Output(i)) => format!("column{}", i.0 + 1),
            (RangeTableEntry::Generator { .. }, ColumnIdentity::Stale { current: None, .. }) =>
                "\"?dropped?column?\"".into(),
            (RangeTableEntry::Generator { columns, argument, .. }, ColumnIdentity::Stale { number, .. }) => {
                let oid = argument.sql_type().ok_or(Error::InvalidCatalog)?.oid();
                let slots = self.resolver.composite_slots(oid)?;
                let i = slots.iter().take(number as usize - 1).flatten().count();
                display_name(columns.get(i).ok_or(Error::InvalidCatalog)?, quote_minimally)?
            }
            (RangeTableEntry::Generator { columns, .. }, ColumnIdentity::Output(i)) =>
                display_name(columns.get(i.0).ok_or(Error::InvalidCatalog)?, quote_minimally)?,
            _ => return Err(Error::InvalidCatalog),
        };
        Ok(match self.alias(levels, index)? {
            Some(prefix) => format!("{prefix}.{column}"),
            None => column,
        })
    }

    fn procedure_args(&mut self, oid: Oid, args: &'a [Expr]) -> Result<String> {
        if self.expand_outputs || (self.pretty && procedure::ordered_set(oid).is_some()) {
            let signature = procedure::signature(oid);
            let mut terms = Vec::with_capacity(args.len());
            for (index, arg) in args.iter().enumerate() {
                let mut text = self.expr(arg)?;
                if let Expr::Literal(literal) = arg {
                    if literal.form == LiteralForm::Text {
                        let target = signature.and_then(|s| s.args().get(index)).copied()
                            .filter(|oid| oid.category() != "P").unwrap_or_else(|| arg.sql_type().map_or(literal.return_type.oid(), |t| t.oid()));
                        let ty = self.resolver.format_type(target, None)?;
                        text.push_str("::");
                        text.push_str(&ty);
                    }
                }
                terms.push(text);
            }
            return Ok(terms.join(", "));
        }
        self.args(args)
    }

    fn args(&mut self, args: &'a [Expr]) -> Result<String> {
        self.list(args, ", ")
    }

    fn list(&mut self, args: &'a [Expr], separator: &str) -> Result<String> {
        Ok(args.iter().map(|a| self.expr(a)).collect::<Result<Vec<_>>>()?.join(separator))
    }

    fn order_expression(&mut self, key: &'a Expr) -> Result<String> {
        let query = self.scope(0)?;
        // A set operation orders its own outputs, not either branch.
        if query.set.is_some() {
            return self.expr(key);
        }
        let expr = if let Expr::OutputRef { index, .. } = key {
            &query.projection.get(index.0).ok_or(Error::InvalidCatalog)?.expression
        } else {
            key
        };
        // Re-emitting an integer constant as ORDER BY n would turn its
        // value into an ordinal. Keep the original output reference.
        if matches!(expr, Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } | Expr::Literal(_) | Expr::Null | Expr::Boolean(_)) {
            return self.expr(key);
        }
        let text = self.expr(expr)?;
        if let Expr::Column(ColumnRef::Column(var)) = expr {
            // ORDER BY prefers output names. Qualify an input column if a
            // different expression now bears its name after a view rename.
            if self.alias(0, var.relation.0)?.is_none() {
                for output in &query.projection {
                    if output.expression != *expr && display_name(&output.display_name, true)? == text {
                        let table = &query.relations[var.relation.0];
                        return Ok(format!("{}.{text}", display_name(table.visible_name(), true)?));
                    }
                }
            }
        }
        Ok(text)
    }

    fn sort_keys(&mut self, keys: &'a [SortKey], context: KeyContext) -> Result<String> {
        let mut parts = Vec::new();
        for key in keys {
            let mut text = if context == KeyContext::QueryOrder && self.pretty {
                self.order_expression(&key.expression)?
            } else {
                self.expr(&key.expression)?
            };
            if context == KeyContext::LocalOrder && self.pretty {
                if let Expr::Call { function: Function::Cast | Function::CatalogCast { .. }, operands, return_type, .. } = &key.expression {
                    if let [column @ Expr::Column(_)] = operands.as_ref() {
                        text = if column.sql_type().is_some_and(|t| t.oid() == return_type.oid()) {
                            self.expr(column)?
                        } else { format!("({text})") };
                    }
                }
            }
            if context != KeyContext::Group {
                use sql_types::query::SortComparison;
                let operator = match (key.comparison, key.descending) {
                    (SortComparison::TextPattern, false) => " USING ~<~",
                    (SortComparison::TextPattern, true) => " USING ~>~",
                    (SortComparison::RecordImage, false) => " USING *<",
                    (SortComparison::RecordImage, true) => " USING *>",
                    (SortComparison::Default, true) => " DESC",
                    (SortComparison::Default, false) => "",
                };
                text.push_str(operator);
                if key.comparison != SortComparison::Default || key.nulls_first != key.descending {
                    text.push_str(if key.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
                }
            }
            parts.push(text);
        }
        Ok(parts.join(", "))
    }

    fn conditions(&mut self, filters: &'a [Predicate]) -> Result<String> {
        let mut terms = Vec::with_capacity(filters.len());
        for filter in filters {
            let text = self.predicate(filter)?;
            if self.pretty && !self.keep_predicate_parens && matches!(filter, Predicate::Compare { .. } | Predicate::NullTest { .. })
                && !matches!(filter, Predicate::Compare { right: Expr::Quantified { .. }, .. })
            {
                if let Some(body) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                    terms.push(body.to_owned());
                    continue;
                }
            }
            terms.push(text);
        }
        Ok(terms.join(" AND "))
    }

    // The binder keeps binary-compatible arguments unwrapped for index
    // matching. Restore their SQL comparison types when displaying a rule.
    fn comparison_arg(&mut self, value: &'a Expr, other: &'a Expr) -> Result<String> {
        use sql_types::postgres::Oid;
        let text = self.expr(value)?;
        if self.pretty && matches!(value, Expr::Call { function: Function::Procedure(p), .. }
            if matches!(p.oid, procedure::XML_IS_DOCUMENT)) {
            return Ok(format!("({text})"));
        }
        let peer = other.sql_type().and_then(|t| t.builtin());
        if matches!(value, Expr::Literal(l) if l.form == LiteralForm::Text) {
            match peer {
                Some(Oid::BPCHAR) => return Ok(format!("{text}::bpchar")),
                Some(Oid::VARCHAR | Oid::TEXT) if self.pretty || self.show_operators =>
                    return Ok(format!("{text}::text")),
                _ => {}
            }
        }
        if (self.pretty || self.show_operators)
            && value.sql_type().and_then(|t| t.builtin()) == Some(Oid::VARCHAR)
            && (matches!(peer, Some(Oid::TEXT | Oid::VARCHAR))
                || matches!(other, Expr::Literal(l) if l.form == LiteralForm::Text))
        {
            return Ok(if self.pretty && matches!(value, Expr::Column(_) | Expr::OuterColumn { .. }) {
                format!("{text}::text")
            } else {
                format!("({text})::text")
            });
        }
        Ok(text)
    }

    fn comparison_symbol(&self, operator: query::ComparisonOperator) -> Result<String> {
        match operator {
            query::ComparisonOperator::UserComparison(_) | query::ComparisonOperator::HashedMembership { .. } => Ok("=".into()),
            query::ComparisonOperator::NamedComparison { operator, .. } => self.resolver.operator_symbol(operator),
            query::ComparisonOperator::Native(operation) => Ok(operation.symbol().into()),
            query::ComparisonOperator::Catalog(procedure) => {
                let oid = procedure.operator.ok_or(Error::InvalidCatalog)?;
                Ok(self.resolver.reader.require::<Operator>(oid)?.oprname)
            }
        }
    }

    fn predicate(&mut self, p: &'a Predicate) -> Result<String> {
        use Predicate::*;
        let not = |negated: bool| if negated { "NOT " } else { "" };
        // PostgreSQL represents the positive test as a negated null-safe
        // equality. Neither form can be deparsed using the MySQL operator.
        let (comparison, distinct) = match p {
            Not(Expr::Predicate(inner)) => (&**inner, true),
            _ => (p, false),
        };
        if let Compare { left, right, operator: query::ComparisonOperator::Native(
            sql_types::postgres::Comparison::NullSafeEq), .. } = comparison {
            if let Expr::Boolean(expected) = right {
                let value = if *expected { "TRUE" } else { "FALSE" };
                return Ok(format!("({} IS {}{value})", self.expr(left)?, not(distinct)));
            }
            let lhs = self.comparison_arg(left, right)?;
            let rhs = self.comparison_arg(right, left)?;
            let test = format!("{lhs} IS DISTINCT FROM {rhs}");
            return Ok(if distinct { format!("({test})") }
                else if self.pretty { format!("NOT {test}") }
                else { format!("(NOT ({test}))") });
        }
        Ok(match p {
            Truth(e) => self.expr(e)?,
            Not(Expr::Predicate(p)) if self.pretty && matches!(&**p, Compare { .. } | NullTest { .. }) => {
                let inner = self.predicate(p)?;
                format!("NOT {}", inner.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&inner))
            }
            Not(e) if self.write_params.is_some() => format!("(NOT {})", self.expr(e)?),
            Not(e) => format!("NOT ({})", self.expr(e)?),
            Compare { left, right, operator, .. } => {
                let lhs = self.comparison_arg(left, right)?;
                let mut rhs = self.comparison_arg(right, left)?;
                if self.pretty && matches!(right, Expr::Predicate(p)
                    if matches!(&**p, Compare { right: Expr::Quantified { .. }, .. }))
                {
                    rhs = format!("({rhs})");
                }
                let op = self.comparison_symbol(*operator)?;
                if self.pretty && op == "=" && matches!(right, Expr::Quantified { any: true, .. }) {
                    format!("({lhs} IN {})", rhs.strip_prefix("ANY ").ok_or(Error::InvalidCatalog)?)
                } else {
                    format!("({lhs} {op} {rhs})")
                }
            }
            NullTest {
                operand:
                    Expr::Call {
                        function: query::Function::WholeRow(..),
                        operands,
                        ..
                    },
                negated,
                ..
            } if self.expand_rows && self.plan_aliases.is_some() && !operands.is_empty() => {
                let tests = operands
                    .iter()
                    .map(|v| Ok(format!("({} IS {}NULL)", self.expr(v)?, not(*negated))))
                    .collect::<Result<Vec<_>>>()?;
                format!("({})", tests.join(" AND "))
            }
            NullTest {
                operand: input @ Expr::Subquery { .. },
                negated,
                ..
            } if self.pretty => {
                format!("(({}) IS {}NULL)", self.expr(input)?, not(*negated))
            }
            NullTest { operand, negated, .. } => format!("({} IS {}NULL)", self.expr(operand)?, not(*negated)),
            Exists { query, negated } if self.pretty => format!("{}(EXISTS {})", not(*negated), self.expr(query)?),
            Exists { query, negated } => format!("{}EXISTS {}", not(*negated), self.expr(query)?),
            Logical { operator, operands } => {
                let separator = match operator {
                    LogicalOperator::And => " AND ",
                    LogicalOperator::Or => " OR ",
                    _ => return Err(Error::UnsupportedView),
                };
                let mut terms = Vec::with_capacity(operands.len());
                for operand in operands {
                    let text = self.expr(operand)?;
                    let simple = matches!(operand, Expr::Predicate(p)
                        if matches!(p.as_ref(), Compare { .. } | NullTest { .. }
                            | Logical { operator: LogicalOperator::And, .. })
                            || matches!(p.as_ref(), Logical { operator: op, .. } if op == operator));
                    if self.pretty && simple {
                        if let Some(inner) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                            terms.push(inner.to_owned());
                            continue;
                        }
                    }
                    terms.push(text);
                }
                format!("({})", terms.join(separator))
            }
            Between { subject, lower, upper, negated, operators, .. } => {
                let subject = self.expr(subject)?;
                let low = format!("{subject} {} {}", self.comparison_symbol(operators[0].operator)?, self.expr(lower)?);
                let high = format!("{subject} {} {}", self.comparison_symbol(operators[1].operator)?, self.expr(upper)?);
                // NOT BETWEEN already carries the strict < and > operators.
                let join = if *negated { "OR" } else { "AND" };
                if self.pretty { format!("({low} {join} {high})") }
                    else { format!("(({low}) {join} ({high}))") }
            }
            Membership { subject, values, negated, .. } => {
                format!("({} {}IN ({}))", self.expr(subject)?, not(*negated), self.args(values)?)
            }
            Like { operands: [left, right, escape], insensitive } => {
                if self.show_operators && (matches!(escape, Expr::Null)
                    || matches!(escape, Expr::Literal(l) if l.bytes.as_ref() == b"\\"))
                {
                    let cast = if matches!(right, Expr::Literal(l) if matches!(l.form, LiteralForm::Text)) {
                        "::text"
                    } else { "" };
                    let op = if *insensitive { "~~*" } else { "~~" };
                    return Ok(format!("({} {op} {}{cast})", self.expr(left)?, self.expr(right)?));
                }
                let keyword = if *insensitive { "ILIKE" } else { "LIKE" };
                let mut sql = format!("{} {keyword} {}", self.expr(left)?, self.expr(right)?);
                if !matches!(escape, Expr::Null) {
                    sql.push_str(&format!(" ESCAPE {}", self.expr(escape)?));
                }
                format!("({sql})")
            }
            _ => return Err(Error::UnsupportedView),
        })
    }

    fn infix_operand(&mut self, arg: &'a Expr, parent: &str, right: bool) -> Result<String> {
        let text = self.expr(arg)?;
        if self.expand_outputs && arg.returns_set() {
            return Ok(format!("({text})"));
        }
        if !self.pretty {
            return Ok(text);
        }
        let precedence = |symbol: &str| match symbol {
            "+" | "-" => 1,
            "*" | "/" | "%" => 2,
            "^" => 3,
            _ => 0,
        };
        if let Expr::Call { function: Function::Procedure(p), operands, .. } = arg {
            if let Some(oid) = p.operator.filter(|_| operands.len() == 2) {
                let op = self.resolver.reader.require::<Operator>(oid)?.oprname;
                let child = precedence(&op);
                let outer = precedence(parent);
                if child > 0 && outer > 0 && (child > outer || (!right && child == outer)) {
                    return Ok(text.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(&text).to_owned());
                }
            }
        }
        if parent == "||" && matches!(arg, Expr::Literal(l) if l.form == LiteralForm::Text) {
            return Ok(format!("{text}::text"));
        }
        if parent == "#" {
            if let Expr::Call { function: Function::CatalogCast { .. }, operands, return_type, .. } = arg {
                if let [input] = operands.as_ref() {
                    if return_type.oid() == sql_types::Oid::INT8 && input.sql_type().is_some_and(|ty| ty.oid() == sql_types::Oid::INT4) {
                        return self.expr(input);
                    }
                }
            }
        }
        Ok(text)
    }

    fn sql_argument(&mut self, value: &'a Expr) -> Result<String> {
        let mut s = self.expr(value)?;
        if matches!(value, Expr::Literal(l) if l.form == LiteralForm::Text) {
            s.push_str("::text");
        }
        Ok(s)
    }

    fn special_syntax(&mut self, name: &str, args: &'a [Expr]) -> Result<Option<String>> {
        let keyword = |value: &Expr| -> Result<String> {
            let Expr::Literal(l) = value else { return Err(Error::UnsupportedView) };
            Ok(utf8(&l.bytes)?.to_owned())
        };
        Ok(Some(match (name, args) {
            ("xml_is_document", [value]) => format!("{} IS DOCUMENT", self.expr(value)?),
            ("timezone", [zone, value]) => format!("({} AT TIME ZONE {})", self.expr(value)?, self.sql_argument(zone)?),
            ("extract", [field @ Expr::Literal(_), value]) => {
                let unit = keyword(field)?;
                if !unit.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { return Ok(None); }
                format!("EXTRACT({unit} FROM {})", self.expr(value)?)
            }
            ("overlaps", [a,b,c,d]) => format!("(({}, {}) OVERLAPS ({}, {}))",
                self.expr(a)?, self.expr(b)?, self.expr(c)?, self.expr(d)?),
            ("normalize" | "is_normalized", [value, form @ ..]) => {
                let form = match form {
                    [] => String::new(),
                    [arg @ Expr::Literal(_)] => {
                        let form = keyword(arg)?.to_ascii_uppercase();
                        if !matches!(form.as_str(), "NFC" | "NFD" | "NFKC" | "NFKD") { return Ok(None); }
                        format!("{} {form}", if name == "normalize" { "," } else { "" })
                    }
                    _ => return Ok(None),
                };
                let input = self.sql_argument(value)?;
                if name == "normalize" { format!("NORMALIZE({input}{form})") }
                else { format!("({input} IS{form} NORMALIZED)") }
            }
            ("overlay", [s, sub, start, rest @ ..]) => {
                let size = if let [n] = rest { format!(" FOR {}", self.expr(n)?) } else { String::new() };
                format!("OVERLAY({} PLACING {} FROM {}{size})", self.sql_argument(s)?, self.sql_argument(sub)?, self.expr(start)?)
            }
            ("position", [s, sub]) => format!("POSITION(({}) IN ({}))", self.sql_argument(sub)?, self.sql_argument(s)?),
            ("substring", [s, n, rest @ ..]) => {
                let input = self.sql_argument(s)?;
                let pos = self.sql_argument(n)?;
                match (n.sql_type().map(|ty| ty.oid()), rest) {
                    (Some(Oid::INT4), []) => format!("SUBSTRING({input} FROM {pos})"),
                    (Some(Oid::INT4), [len]) => format!("SUBSTRING({input} FROM {pos} FOR {})", self.expr(len)?),
                    (_, [escape]) => format!("SUBSTRING({input} SIMILAR {pos} ESCAPE {})", self.sql_argument(escape)?),
                    _ => format!("\"substring\"({input}, {pos})"),
                }
            }
            ("btrim" | "ltrim" | "rtrim", [input, set @ ..]) => {
                let side = match name { "ltrim" => "LEADING", "rtrim" => "TRAILING", _ => "BOTH" };
                let trim = if let [s] = set { format!(" {}", self.sql_argument(s)?) } else { String::new() };
                format!("TRIM({side}{trim} FROM {})", self.sql_argument(input)?)
            }
            _ => return Ok(None),
        }))
    }

    fn expr(&mut self, e: &'a Expr) -> Result<String> {
        Ok(match e {
            Expr::Null => "NULL".into(),
            Expr::Boolean(b) => b.to_string(),
            // A negative constant needs a cast to round-trip as a single
            // typed value rather than a unary minus applied to a literal.
            Expr::SignedInteger { value, .. } if *value < 0 && self.plan_aliases.is_some() => {
                let ty = e.sql_type().ok_or(Error::InvalidCatalog)?;
                format!("'{value}'::{}", self.resolver.format_type(ty.oid(), None)?)
            }
            Expr::SignedInteger { value, .. } => value.to_string(),
            Expr::UnsignedInteger { value, .. } => value.to_string(),
            Expr::Literal(literal) if literal.form == LiteralForm::Temporal => temporal(literal)?,
            Expr::Literal(literal) if literal.form == LiteralForm::EnumArray => {
                let ty = &literal.return_type;
                let text = ty.enum_array_text(utf8(&literal.bytes)?).ok_or(Error::InvalidCatalog)?;
                let name = self.resolver.format_type(ty.oid(), None)?;
                format!("'{}'::{name}", text.replace("'", "''"))
            }
            Expr::Literal(literal) if matches!(literal.form, LiteralForm::EnumMember(_)) => {
                let LiteralForm::EnumMember(member) = literal.form else { unreachable!() };
                let ty = &literal.return_type;
                let label = ty.enum_members().and_then(|m| m.label(member)).ok_or(Error::InvalidCatalog)?;
                let name = self.resolver.format_type(ty.oid(), None)?;
                format!("'{}'::{name}", label.replace("'", "''"))
            }
            Expr::Literal(literal) => {
                let raw = utf8(&literal.bytes)?;
                match literal.form {
                    LiteralForm::Text if self.routine => {
                        format!("'{}'::text", raw.replace('\'', "''"))
                    }
                    LiteralForm::Text => format!("'{}'", raw.replace('\'', "''")),
                    LiteralForm::Hex => format!("X'{raw}'"),
                    LiteralForm::Bit => format!("'{raw}'::\"bit\""),
                    _ => raw.into(),
                }
            }

            Expr::StatementTimestamp { with_zone: true, keyword: false, .. } if self.pretty || self.show_operators => "now()".into(),
            Expr::StatementTimestamp { with_zone, precision, explicit_precision, .. } => {
                let keyword = if *with_zone { "CURRENT_TIMESTAMP" } else { "LOCALTIMESTAMP" };
                if self.pretty && !explicit_precision { keyword.into() } else { format!("{keyword}({})", precision.digits()) }
            }
            Expr::Parameter(query::BoundParameter::Prepare { index, .. } | query::BoundParameter::Value { index, .. })
                if self.write_params.is_some() || self.plan_aliases.is_some() =>
                    self.write_params.and_then(|p| p.get(*index)).cloned()
                    .unwrap_or_else(|| format!("${}", index + 1)),
            Expr::Column(c) => self.column(c, 0)?,
            Expr::OuterColumn { value, levels } => {
                self.column(value, self.outer_scope_depth(*levels)?)?
            }
            Expr::OutputRef { index, .. } => (index.0 + 1).to_string(),
            Expr::Predicate(p) => self.predicate(p)?,
            Expr::Collate { value, target } => {
                let collation = self.resolver.collation_name(target.collation_oid())?;
                let mut input = self.expr(value)?;
                if matches!(value.as_ref(), Expr::Literal(l) if l.form == LiteralForm::Text) {
                    input.push_str("::text");
                }
                format!("({input} COLLATE {})", super::identifier::quote(collation))
            }
            Expr::Row(values) => format!("({})", self.args(values)?),
            Expr::Subquery { index, kind, .. } => {
                let q = self.scope(0)?.subqueries.get(*index).ok_or(Error::InvalidCatalog)?;
                let mut body = self.select(q, None)?;
                if self.pretty {
                    body = format!(" {}", body.replace('\n', "\n        "));
                }
                let prefix = if *kind == query::SubqueryKind::Array { "ARRAY" } else { "" };
                format!("{prefix}({body})")
            }
            Expr::Quantified { query, any } => {
                format!("{} {}", if *any { "ANY" } else { "ALL" }, self.expr(query)?)
            }
            Expr::Case(c) => {
                let mut sql = String::from("CASE");
                if let Some(arg) = &c.operand {
                    sql.push_str(&format!(" {}", self.expr(arg)?));
                }
                for (index, [test, value]) in c.arms.iter().enumerate() {
                    // A binary-compatible int4 argument may retain its input
                    // representation even though the equality takes an OID.
                    let oid_argument = self.plan_aliases.is_some()
                        && c.comparisons.get(index).is_some_and(|cmp| matches!(cmp.operator,
                            query::ComparisonOperator::Catalog(p) if procedure::signature(p.oid)
                                .is_some_and(|s| s.args().get(1) == Some(&Oid::OID))));
                    let label = match test {
                        Expr::SignedInteger { value, .. } if oid_argument => format!("'{}'::oid", *value as u32),
                        _ => self.expr(test)?,
                    };
                    let pad = if self.routine { "\n             " } else { " " };
                    sql.push_str(&format!("{pad}WHEN {label} THEN {}", self.expr(value)?));
                }
                let otherwise = self.expr(&c.otherwise)?;
                if self.routine {
                    format!("{sql}\n             ELSE {otherwise}\n         END")
                } else {
                    format!("{sql} ELSE {otherwise} END")
                }
            }
            Expr::Call {
                function,
                operands,
                return_type: result,
                ..
            } => match function {
                Function::RangeConstructor(oid) => format!(
                    "{}({})",
                    self.resolver.format_type(*oid, None)?,
                    self.args(operands)?
                ),
                Function::ViewPredicate(_) => return Err(Error::UnsupportedView),
                Function::Sql { operator: Some(oid), .. } => {
                    let [left, right] = operands.as_ref() else { return Err(Error::InvalidCatalog) };
                    let op = self.resolver.reader.require::<Operator>(*oid)?.oprname;
                    format!("({} {op} {})", self.expr(left)?, self.expr(right)?)
                }
                Function::Sql { oid, supplied, .. } => format!("{}({})", self.resolver.function_label(*oid)?,
                    self.args(operands.get(..*supplied).ok_or(Error::InvalidCatalog)?)?),
                Function::SqlJson(sql_types::postgres::sql_json::SqlJson::ArrayQuery { formatted }) => {
                    let Some(Expr::Subquery { index, .. }) = operands.first() else { return Err(Error::InvalidCatalog) };
                    let wrapper = self.scope(0)?.subqueries.get(*index).ok_or(Error::InvalidCatalog)?;
                    let [query::RangeTableEntry::Derived { query, .. }] = wrapper.relations.as_slice() else { return Err(Error::InvalidCatalog) };
                    let body = self.select(query, None)?.replace('\n', "\n        ");
                    let fmt = if *formatted { " FORMAT JSON" } else { "" };
                    format!("JSON_ARRAY( {body}{fmt} RETURNING {})", result.oid().display_name())
                }
                Function::SqlJson(op @ sql_types::postgres::sql_json::SqlJson::Aggregate { .. })
                    if matches!(operands.first(), Some(Expr::Aggregate(_))) => {
                    let Expr::Aggregate(a) = &operands[0] else { return Err(Error::InvalidCatalog) };
                    let fields = a.arguments.iter().map(|arg| self.expr(arg)).collect::<Result<Vec<_>>>()?;
                    let order = if a.order.is_empty() { String::new() }
                        else { format!(" ORDER BY {}", self.sort_keys(&a.order, KeyContext::LocalOrder)?) };
                    let mut call = op.render_aggregate(&fields,&order,result.oid()).ok_or(Error::InvalidCatalog)?;
                    if let Some(test) = &a.filter {
                        let condition = match test {
                            Expr::Predicate(p) => self.conditions(std::slice::from_ref(p))?,
                            _ => self.expr(test)?,
                        };
                        call.push_str(&format!(" FILTER (WHERE {condition})"));
                    }
                    call
                }
                Function::SqlJson(sql_types::postgres::sql_json::SqlJson::Table(_)) =>
                    self.json_table(e, 12, &mut 0)?,
                Function::SqlJson(op) => {
                    use sql_types::postgres::sql_json::SqlJson;
                    let mut fields = operands.iter().map(|field| self.expr(field)).collect::<Result<Vec<_>>>()?;
                    if let SqlJson::Path(spec) = op {
                        for (i, (value, text)) in operands.iter().zip(&mut fields).enumerate() {
                            if let Expr::Call { function: Function::Cast | Function::CatalogCast { .. }, operands, .. } = value {
                                if let [v @ Expr::Literal(l)] = operands.as_ref() {
                                    if i == 1 || (i >= 2 && i < spec.inputs() && i % 2 == 0) {
                                        *text = self.expr(v)?;
                                    } else if i >= spec.inputs() && result.oid() == Oid::INT4 {
                                        if let Ok(n) = utf8(&l.bytes)?.parse::<i32>() { *text = n.to_string(); }
                                    }
                                }
                            }
                            if self.pretty && i >= 2 && i < spec.inputs() && i % 2 == 1
                                && matches!(value, Expr::Call { function: Function::Procedure(p), .. } if p.operator.is_some()) {
                                if let Some(s) = text.strip_prefix('(').and_then(|s|s.strip_suffix(')')) { *text = s.to_owned(); }
                            }
                        }
                        let ty = self.resolver.format_type(result.oid(), Some(result.typmod()))?;
                        op.render_typed(&fields, &ty, self.plan_aliases.is_some()).ok_or(Error::InvalidCatalog)?
                    } else {
                        let parens = matches!(op,SqlJson::Is { .. }) && !self.pretty;
                        op.render(&fields, result.oid(), parens || self.plan_aliases.is_some()).ok_or(Error::InvalidCatalog)?
                    }
                }
                Function::JsonArray { absent, returning } => {
                    let ty = match *returning {
                        Oid::JSON => "json", Oid::JSONB => "jsonb", Oid::TEXT => "text", Oid::BYTEA => "bytea",
                        _ => return Err(Error::InvalidCatalog),
                    };
                    let nulls = if *absent { "" } else { " NULL ON NULL" };
                    format!("JSON_ARRAY({}{nulls} RETURNING {ty})", self.args(operands)?)
                }
                Function::JsonRecord { pretty } => format!("row_to_json({})",
                    self.args(operands.get(..1 + usize::from(*pretty)).ok_or(Error::InvalidCatalog)?)?),
                Function::ArrayConstructor if self.pretty => {
                    let args=operands.iter().map(|arg| {
                        let mut value = self.expr(arg)?;
                        if matches!(arg,Expr::Literal(literal) if literal.form==LiteralForm::Text) && !self.routine {
                            value.push_str("::text");
                        }
                        Ok(value)
                    }).collect::<Result<Vec<_>>>()?;
                    format!("ARRAY[{}]", args.join(", "))
                }
                Function::ArrayConstructor => format!("ARRAY[{}]", self.args(operands)?),
                Function::ArrayComparison { procedure, all } => {
                    let [value, array] = operands.as_ref() else { return Err(Error::InvalidCatalog) };
                    let oid = procedure.operator.ok_or(Error::InvalidCatalog)?;
                    let op = self.resolver.reader.require::<Operator>(oid)?.oprname;
                    let quantifier = if *all { "ALL" } else { "ANY" };
                    format!("({} {op} {quantifier} ({}))", self.expr(value)?, self.expr(array)?)
                }
                Function::ArraySubscript(spec) => {
                    use sql_types::postgres::ArrayAxis;
                    let (array, keys) = operands.split_first().ok_or(Error::InvalidCatalog)?;
                    let mut out = self.expr(array)?;
                    if self.routine {
                        out = format!("({out})");
                    }
                    let mut keys = keys.iter();
                    for axis in spec.axes() {
                        out.push('[');
                        if let ArrayAxis::Slice { lower, .. } = axis {
                            if *lower { out.push_str(&self.expr(keys.next().ok_or(Error::InvalidCatalog)?)?); }
                            out.push(':');
                        }
                        if !matches!(axis, ArrayAxis::Slice { upper: false, .. }) {
                            out.push_str(&self.expr(keys.next().ok_or(Error::InvalidCatalog)?)?);
                        }
                        out.push(']');
                    }
                    out
                }
                Function::ArrayElement | Function::ArrayMember => {
                    let [array, key] = operands.as_ref() else { return Err(Error::InvalidCatalog) };
                    // Without the explicit array cast, ANY (SELECT ...)
                    // compares the scalar with each row of the subquery.
                    let array = if self.pretty && matches!(function, Function::ArrayMember)
                        && matches!(array, Expr::Subquery { .. })
                    {
                        let ty = array.sql_type().ok_or(Error::InvalidCatalog)?;
                        format!("({})::{}", self.expr(array)?, self.resolver.format_type(ty.oid(), None)?)
                    } else {
                        self.expr(array)?
                    };
                    let key = self.expr(key)?;
                    if matches!(function, Function::ArrayMember) {
                        format!("({key} = ANY ({array}))")
                    } else {
                        if self.routine {
                            format!("({array})[{key}]")
                        } else {
                            format!("{array}[{key}]")
                        }
                    }
                }
                Function::Field(slot) => {
                    let [value] = operands.as_ref() else { return Err(Error::InvalidCatalog) };
                    let ty = value.sql_type().ok_or(Error::InvalidCatalog)?;
                    if let Some(fields) = ty.record_fields() {
                        let (name, _) = fields.get(*slot).ok_or(Error::InvalidCatalog)?;
                        return Ok(format!("({}).{}", self.expr(value)?, super::identifier::quote(name.clone())));
                    }
                    let (field, _) = self.resolver.composite_fields(ty.base_type().oid())?.into_iter()
                        .nth(*slot).ok_or(Error::InvalidCatalog)?;
                    let field = super::identifier::quote(field);
                    let input = self.expr(value)?;
                    if matches!(value, Expr::Call { function: Function::ArrayElement | Function::ArraySubscript(_), .. }) {
                        format!("{input}.{field}")
                    } else {
                        format!("({input}).{field}")
                    }
                }
                Function::NullExtend => self.expr(operands.get(1).ok_or(Error::InvalidCatalog)?)?,
                Function::Range => format!("{}({})", self.resolver.format_type(result.oid(), None)?, self.args(operands)?),
                Function::Record if result.record_fields().is_some() => format!("ROW({})", self.args(operands)?),
                Function::Record | Function::RecordLiteral => {
                    let fields = operands.iter().map(|field| self.row_field(field)).collect::<Result<Vec<_>>>()?;
                    format!("ROW({})::{}", fields.join(", "), self.resolver.format_type(result.oid(), None)?)
                }
                Function::WholeRow(relation, 0) if self.trigger_type.is_some() => {
                    let name = trigger_image(*relation)?;
                    if self.trigger_type == Some(result.oid()) {
                        format!("{name}.*")
                    } else {
                        format!("({name}.*)::{}", self.resolver.format_type(result.oid(), None)?)
                    }
                }
                Function::WholeRow(..) if self.write_range.is_some_and(|s| !s.is_empty()) =>
                    format!("{}.*", self.write_range.unwrap()),
                Function::WholeRow(..) if self.expand_rows => format!("ROW({})", self.args(operands)?),
                Function::WholeRow(relation, levels) if result.record_fields().is_some() => {
                    if self.columns.contains_key(&Oid::INVALID) && self.plan_aliases.is_some()
                        && self.scope(*levels)?.relations.get(relation.0)
                            .and_then(|r| r.named_table()).is_some_and(|t| t.id == Oid::INVALID)
                    {
                        if let Some(alias) = self.alias(*levels, relation.0)? {
                            return Ok(format!("{alias}.*"));
                        }
                    }
                    format!("{}.*::record", self.visible_alias(*levels, relation.0)?)
                }
                Function::WholeRow(relation, levels) => {
                    // Partition and index expressions have a row descriptor,
                    // but no query scope or range-table aliases.
                    if self.fields.is_none() {
                        if let Some(alias) = self.alias(*levels, relation.0)? {
                            return Ok(format!("{alias}.*"));
                        }
                        if self.pretty {
                            if let Some(RangeTableEntry::Table(table)) = self.scope(*levels)?.relations.get(relation.0) {
                                if let Some(alias) = &table.alias {
                                    return Ok(format!("{}.*", display_name(alias, true)?));
                                }
                            }
                        }
                    }
                    let ty = self.resolver.reader.require::<super::TypeDefinition>(result.oid())?;
                    let table = self.resolver.reader.require::<Class>(ty.typrelid)?;
                    let name = super::identifier::quote(table.relname);
                    if self.rebind { name } else { format!("{name}.*") }
                }
                Function::RegprocLiteral => {
                    let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
                        return Err(Error::InvalidCatalog);
                    };
                    let name = self.resolver.procedure_label(Oid::try_from(*value)?)?;
                    format!("'{}'::regproc", name.replace('\'', "''"))
                }
                Function::RegclassLiteral => {
                    let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
                        return Err(Error::InvalidCatalog);
                    };
                    let oid = Oid::try_from(*value)?;
                    let name = self.resolver.relation_label(oid)?.ok_or(Error::InvalidCatalog)?;
                    format!("'{}'::regclass", name.replace('\'', "''"))
                }
                Function::AssignmentCast | Function::CatalogCast { context: ::sql_types::postgres::routines::Coercion::Assignment, .. } => {
                    let arg = operands.first().ok_or(Error::InvalidCatalog)?;
                    let text = self.expr(arg)?;
                    if matches!(result.oid(), Oid::BIT | Oid::VARBIT)
                        && matches!(arg, Expr::Literal(l) if l.form == LiteralForm::Text)
                    {
                        let ty = self.resolver.format_type(result.oid(), Some(-1))?;
                        format!("{text}::{ty}")
                    } else {
                        text
                    }
                }
                Function::DomainCast(..) | Function::EnumCast(_) | Function::RecordInput(_) | Function::Cast | Function::CatalogCast { .. } => {
                    let render = self.pretty || self.plan_aliases.is_some()
                        || (self.show_operators && matches!(result.oid(), Oid::TIMESTAMP | Oid::TIMESTAMPTZ));
                    if let (true, Some(output), [Expr::Literal(l)]) = (render, self.resolver.literal_output, operands.as_ref()) {
                        if let Some(s) = output.literal_output(result.oid(), result.typmod(), utf8(&l.bytes)?) {
                            let ty = self.resolver.format_type(result.oid(), Some(result.typmod()))?;
                            return Ok(format!("'{s}'::{ty}"));
                        }
                    }
                    if result.builtin() == Some(sql_types::postgres::Oid::DATE) {
                        if let [Expr::Literal(literal)] = operands.as_ref() {
                            if let Some(text) = date_literal(self.resolver.date_style, &literal.bytes) {
                                return Ok(format!("'{text}'::date"));
                            }
                        }
                    }
                    let ty = self.resolver.format_type(result.oid(), Some(result.typmod()))?;
                    let input = operands.first().ok_or(Error::InvalidCatalog)?;
                    if result.oid() == Oid::BPCHAR {
                        if let Expr::Collate { value, target } = input {
                            if matches!(value.as_ref(), Expr::Literal(l) if l.form == LiteralForm::Text) {
                                let collation = self.resolver.collation_name(target.collation_oid())?;
                                return Ok(format!("({}::{ty} COLLATE {})", self.expr(value)?, super::identifier::quote(collation)));
                            }
                        }
                    }
                    if self.pretty && matches!(function,Function::DomainCast(..)) {
                        if let Expr::Call { function: Function::Cast | Function::CatalogCast { .. },
                            operands: args, return_type, .. } = input {
                            if let [column @ Expr::Column(_)] = args.as_ref() {
                                if return_type == result.base_type() { return Ok(format!("{}::{ty}", self.expr(column)?)); }
                            }
                        }
                    }
                    if self.pretty && result.typmod() >= 0 {
                        if let Expr::Call { function: Function::Cast | Function::CatalogCast { .. },
                            operands, return_type, .. } = input {
                            if return_type.oid() == result.oid() && return_type.typmod() < 0 {
                                if let [literal @ Expr::Literal(_)] = operands.as_ref() {
                                    return Ok(format!("{}::{ty}", self.expr(literal)?));
                                }
                            }
                        }
                    }
                    // Render a folded literal directly in its destination
                    // type. A negative integer on its own already has a cast.
                    let text = match input {
                        Expr::SignedInteger { value, .. } if self.plan_aliases.is_some()
                            && matches!(result.oid(), Oid::INT2 | Oid::INT8 | Oid::NUMERIC | Oid::OID | Oid::FLOAT8)
                            => value.to_string(),
                        _ => self.expr(input)?,
                    };
                    if self.plan_aliases.is_some()
                        && matches!(result.oid(), Oid::INT2 | Oid::INT8 | Oid::NUMERIC | Oid::OID)
                        && matches!(input, Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
                    {
                        return Ok(format!("'{text}'::{ty}"));
                    }
                    if self.plan_aliases.is_some() && result.oid() == Oid::FLOAT8
                        && (matches!(input, Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
                            || matches!(input, Expr::Literal(l) if matches!(l.form, LiteralForm::Decimal | LiteralForm::Double)))
                    {
                        if let Ok(value) = text.parse::<f64>() {
                            return Ok(format!("'{}'::{ty}", sql_types::postgres::FloatText(value)));
                        }
                    }
                    match input {
                        Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }
                            if self.write_range.is_some() && matches!(result.builtin(), Some(sql_types::Oid::FLOAT8 | sql_types::Oid::NUMERIC)) =>
                            format!("'{text}'::{ty}"),
                        Expr::Null => format!("NULL::{ty}"),
                        Expr::Literal(l) if (self.plan_aliases.is_some() || result.oid() == Oid::JSONB) && l.form == LiteralForm::Text =>
                            format!("{text}::{ty}"),
                        Expr::Column(ColumnRef::Coalesced { .. }) if self.keep_predicate_parens => format!("({text})::{ty}"),
                        Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }
                        | Expr::Literal(_) | Expr::Boolean(_) if self.pretty && !text.starts_with('-')
                            && !(self.keep_predicate_parens && matches!(input, Expr::Literal(l) if l.form == LiteralForm::Decimal)) => format!("{text}::{ty}"),
                        Expr::Call { .. } if self.expand_outputs && input.returns_set() => format!("(({text}))::{ty}"),
                        Expr::Call { function: Function::Sql { .. }, .. } => format!("{text}::{ty}"),
                        Expr::Call { function: Function::Procedure(p), .. } if p.operator.is_none() && (self.pretty || !self.show_operators) => format!("{text}::{ty}"),
                        Expr::Call { function: Function::Procedure(p), .. } if self.pretty && p.operator.is_some() => format!("{text}::{ty}"),
                        _ => format!("({text})::{ty}"),
                    }
                }
                Function::MinMax { greatest } => {
                    let name = if *greatest { "GREATEST" } else { "LEAST" };
                    format!("{name}({})", self.args(operands)?)
                }
                Function::NullIf(_) => format!("NULLIF({})", self.args(operands)?),
                Function::Procedure(p) => {
                    if let Some(oid) = p.operator {
                        let op = self.resolver.reader.require::<Operator>(oid)?.oprname;
                        match operands.as_ref() {
                            [a] if self.plan_aliases.is_some() => format!("({op} {})", self.expr(a)?),
                            [a] => format!("({op}{})", self.expr(a)?),
                            [a, b] if (self.plan_aliases.is_some() || self.write_range.is_some()) && matches!(p.oid,
                                procedure::ANYTEXTCAT | procedure::TEXTANYCAT | procedure::TEXTCAT) => {
                                // The polymorphic concatenation functions convert their
                                // non-text operand before calling the text operator.
                                let left = if p.oid == procedure::ANYTEXTCAT {
                                    format!("({})::text", self.expr(a)?)
                                } else {
                                    self.sql_argument(a)?
                                };
                                let right = if p.oid == procedure::TEXTANYCAT {
                                    format!("({})::text", self.expr(b)?)
                                } else {
                                    self.sql_argument(b)?
                                };
                                format!("({left} {op} {right})")
                            }
                            [a, b] if self.show_operators && matches!(p.oid,
                                procedure::JSONB_OBJECT_FIELD | procedure::JSONB_OBJECT_FIELD_TEXT) => {
                                format!("({} {op} {})", self.infix_operand(a, &op, false)?, self.sql_argument(b)?)
                            }
                            [a, b] => format!("({} {op} {})", self.infix_operand(a, &op, false)?, self.infix_operand(b, &op, true)?),
                            _ => return Err(Error::InvalidCatalog),
                        }
                    } else {
                        let proc = self.resolver.reader.require::<Proc>(p.oid)?;
                        if p.at_local {
                            let [value] = operands.as_ref() else { return Err(Error::InvalidCatalog) };
                            return Ok(format!("({} AT LOCAL)", self.expr(value)?));
                        }
                        if self.pretty || (self.show_operators && proc.proname == "timezone")
                            || self.plan_aliases.is_some() && matches!(p.oid,
                                procedure::EXTRACT_TEXT_TIME | procedure::EXTRACT_TEXT_TIMETZ
                                | procedure::EXTRACT_TEXT_DATE | procedure::EXTRACT_TEXT_TIMESTAMP
                                | procedure::EXTRACT_TEXT_TIMESTAMPTZ | procedure::EXTRACT_TEXT_INTERVAL)
                        {
                            if let Some(syntax) = self.special_syntax(&proc.proname, operands)? {
                                return Ok(syntax);
                            }
                        }
                        match proc.proname.as_str() {
                            "current_user" | "session_user" | "user" | "system_user" | "current_role"
                            | "current_catalog" | "current_schema" | "current_date" | "current_time" | "localtime"
                                if (self.pretty || self.plan_aliases.is_some()) && operands.is_empty() => proc.proname.to_ascii_uppercase(),
                            "current_time" | "localtime" => format!("{}({})", proc.proname.to_ascii_uppercase(), self.args(operands)?),
                            "pg_collation_for" => format!("COLLATION FOR ({})", self.args(operands)?),
                            "current_user" | "session_user" => proc.proname,
                            "substring" => match operands.as_ref() {
                                [s, start] => format!("SUBSTRING({} FROM {})", self.expr(s)?, self.expr(start)?),
                                [s, start, len] => format!("SUBSTRING({} FROM {} FOR {})", self.expr(s)?, self.expr(start)?, self.expr(len)?),
                                _ => return Err(Error::InvalidCatalog),
                            },
                            n => {
                                let prefix = if self.fields.is_some() || self.pretty || self.show_operators { "" } else { "pg_catalog." };
                                let name = super::identifier::quote(n.into());
                                let args = if p.variadic_array {
                                    let (last, fixed) = operands.split_last().ok_or(Error::InvalidCatalog)?;
                                    let mut args = fixed.iter().map(|arg| self.sql_argument(arg))
                                        .collect::<Result<Vec<_>>>()?.join(", ");
                                    if !fixed.is_empty() { args.push_str(", "); }
                                    args.push_str("VARIADIC ");
                                    args.push_str(&self.expr(last)?);
                                    args
                                } else if self.pretty {
                                    operands.iter().map(|arg| self.sql_argument(arg))
                                        .collect::<Result<Vec<_>>>()?.join(", ")
                                } else {
                                    self.procedure_args(p.oid, operands)?
                                };
                                format!("{prefix}{name}({args})")
                            }
                        }
                    }
                }
            },
            Expr::Aggregate(a) => {
                let n = match a.function { Some(f) => self.resolver.function_label(a.ordered_alias.unwrap_or(f.oid))?, None => "GROUPING".into() };
                let ordered = a.function.is_some_and(|f| procedure::ordered_set(f.oid).is_some());
                let mut args = if self.plan_aliases.is_some() && matches!(a.arguments.as_slice(), [Expr::Null])
                    && a.function.and_then(|p| procedure::signature(p.oid)).is_some_and(|s| s.args() == [Oid::ANY]) {
                    "NULL::unknown".into()
                } else if !ordered && a.arguments.is_empty() { "*".into() } else if let Some(f) = a.function {
                    self.procedure_args(f.oid, &a.arguments)?
                } else { self.args(&a.arguments)? };
                if !a.order.is_empty() {
                    if ordered { args.push_str(") WITHIN GROUP ("); }
                    else { args.push(' '); }
                    args.push_str(&format!("ORDER BY {}", self.sort_keys(&a.order, KeyContext::LocalOrder)?));
                }
                let mut call = format!("{n}({}{args})", if a.distinct { "DISTINCT " } else { "" });
                if let Some(test) = &a.filter {
                    let condition = match test {
                        Expr::Predicate(p) => self.conditions(std::slice::from_ref(p))?,
                        _ => self.expr(test)?,
                    };
                    call.push_str(&format!(" FILTER (WHERE {condition})"));
                }
                call
            }
            Expr::Window(w) => {
                let n = self.resolver.function_label(w.alias.unwrap_or(w.function.oid))?;
                let mut parts = Vec::new();
                if !w.specification.partition.is_empty() {
                    parts.push(format!("PARTITION BY {}", self.args(&w.specification.partition)?));
                }
                if !w.specification.order.is_empty() {
                    parts.push(format!("ORDER BY {}", self.sort_keys(&w.specification.order, KeyContext::LocalOrder)?));
                }
                if w.frame_written {
                    use sql_types::query::{FrameBound, FrameUnit};
                    let unit = match w.frame.unit {
                        FrameUnit::Rows => "ROWS",
                        FrameUnit::Range => "RANGE",
                        FrameUnit::Groups => "GROUPS",
                    };
                    let mut bound = |kind, slot: usize| -> Result<String> {
                        Ok(match kind {
                            FrameBound::CurrentRow => "CURRENT ROW".into(),
                            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
                            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
                            FrameBound::Preceding | FrameBound::Following => {
                                let offset = w.frame_offsets[slot].as_ref().ok_or(Error::InvalidCatalog)?;
                                if offset.interval_unit.is_some() {
                                    return Err(Error::UnsupportedView);
                                }
                                let direction =
                                    if kind == FrameBound::Preceding { "PRECEDING" } else { "FOLLOWING" };
                                let value = match &offset.value {
                                    Expr::Call { function: Function::Cast | Function::CatalogCast { .. }, operands, .. }
                                        if offset.implicit_cast && operands.len() == 1 => &operands[0],
                                    value => value,
                                };
                                format!("{} {direction}", self.expr(value)?)
                            }
                        })
                    };
                    parts.push(format!(
                        "{unit} BETWEEN {} AND {}",
                        bound(w.frame.start, 0)?,
                        bound(w.frame.end, 1)?
                    ));
                    use sql_types::query::FrameExclusion;
                    match w.frame.exclusion {
                        FrameExclusion::NoOthers => {}
                        FrameExclusion::CurrentRow => parts.push("EXCLUDE CURRENT ROW".into()),
                        FrameExclusion::Group => parts.push("EXCLUDE GROUP".into()),
                        FrameExclusion::Ties => parts.push("EXCLUDE TIES".into()),
                    }
                }
                let args = if w.arguments.is_empty()
                    && w.function.oid == procedure::COUNT_STAR
                {
                    "*".into()
                } else {
                    self.args(&w.arguments)?
                };
                let nulls = if w.ignore_nulls { " IGNORE NULLS" } else { "" };
                let spec = parts.join(" ");
                let over = if let (Some(reference), Some(windows)) = (&w.reference, self.windows.last_mut()) {
                    let name = display_name(reference, self.pretty)?;
                    if !windows.iter().any(|(key, _)| *key == name) {
                        windows.push((name.clone(), spec));
                    }
                    name
                } else {
                    format!("({spec})")
                };
                format!("{n}({args}){nulls} OVER {over}")
            }
            Expr::Coalesce { operands, return_type: ty, .. } if ty.builtin() == Some(Oid::TEXT) => {
                let args = operands.iter().map(|arg| {
                    match arg {
                        Expr::Call { function: Function::CatalogCast { .. } | Function::Cast, operands, return_type, .. }
                            if operands.len() == 1 && matches!(&operands[0], Expr::Column(_))
                                && return_type.builtin() == Some(Oid::TEXT)
                                && operands[0].sql_type().and_then(|ty| ty.builtin()) == Some(Oid::TEXT) => self.expr(&operands[0]),
                        Expr::Literal(l) if matches!(l.form, LiteralForm::Text) => Ok(format!("{}::text", self.expr(arg)?)),
                        _ => self.expr(arg),
                    }
                }).collect::<Result<Vec<_>>>()?;
                format!("COALESCE({})", args.join(", "))
            }
            Expr::Coalesce { operands, .. } => {
                format!("COALESCE({})", self.args(operands)?)
            }
            _ => return Err(Error::UnsupportedView),
        })
    }
}

fn date_literal(style: super::DateStyle, bytes: &[u8]) -> Option<String> {
    use values::{DateRepresentation, FractionalSecondsMode, Temporal};
    let day = Temporal::parse_canonical_literal(bytes, sql_types::TemporalType::Date,
        DateRepresentation::Epoch, FractionalSecondsMode::Truncate)?.iso_text()?;
    Some(style.format(day))
}

fn temporal(literal: &query::Literal) -> Result<String> {
    let value = i64::from_le_bytes(literal.bytes.as_ref().try_into().map_err(|_| Error::InvalidCatalog)?);
    let scale = literal.return_type.typmod().max(0) as usize;
    let micros = match literal.return_type.oid() {
        Oid::DATE => value.checked_mul(86_400_000_000).ok_or(Error::InvalidCatalog)?,
        Oid::TIMESTAMP => value.checked_add(sql_types::postgres::timestamp::UNIX_OFFSET).ok_or(Error::InvalidCatalog)?,
        _ => return Err(Error::UnsupportedView),
    };
    let t = values::CalendarDateTime::from_epoch(Some(micros)).ok_or(Error::InvalidCatalog)?;
    let day = format!("{:04}-{:02}-{:02}", t.date.year, t.date.month, t.date.day);
    if literal.return_type.oid() == Oid::DATE {
        return Ok(format!("DATE '{day}'"));
    }
    let mut time = format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
    if scale > 0 {
        let fraction = format!("{:06}", t.microsecond);
        time.push('.');
        time.push_str(fraction.get(..scale as usize).ok_or(Error::InvalidCatalog)?);
    }
    Ok(format!("TIMESTAMP '{day} {time}'"))
}
