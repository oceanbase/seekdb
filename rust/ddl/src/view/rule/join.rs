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

//! Bind both inputs of an UPDATE FROM action. OLD and NEW refer to the
//! view, whereas unqualified RETURNING columns belong to the action.
use super::{Ddl, Expressions};
use catalog::{Oid, TableName};
use catalog_types::Column;
use error::Result;
use parser::{BinaryOperator, Node};

fn compatible(a: &Column, b: &Column) -> bool {
    let (a, b) = (&a.column_type.sql_type, &b.column_type.sql_type);
    a.oid() == b.oid() && a.typmod() == b.typmod()
}

struct Inputs<'a> {
    relations: [(Oid, &'a [u8], &'a [Column]); 2],
}

impl<'a> Inputs<'a> {
    fn column(&self, node: &Node) -> Result<(Oid, &'a Column)> {
        let path = node.column_path().ok_or_else(sql_error::unsupported)?;
        let (range, field) = match path {
            [field] => (None, field.as_text()),
            [range, field] => (Some(range.as_text()), field.as_text()),
            _ => return Err(sql_error::unsupported()),
        };
        let mut matches = self
            .relations
            .iter()
            .filter(|(_, name, _)| range.is_none_or(|r| r == *name))
            .filter_map(|(oid, _, columns)| columns.iter().find(|c| c.name == field).map(|c| (*oid, c)));
        let first = matches.next().ok_or_else(|| sql_error::undefined_column(field))?;
        if matches.next().is_some() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::AMBIGUOUS_COLUMN,
                format!(r#"column reference "{}" is ambiguous"#, std::str::from_utf8(field)?),
            )
            .into());
        }
        Ok(first)
    }

    fn output(&self, items: &[Node]) -> Result<Vec<(Oid, &'a Column)>> {
        let mut output = Vec::new();
        for node in items {
            if let Some(path) = node.wildcard_path() {
                let before = output.len();
                for &(oid, name, columns) in &self.relations {
                    if path.is_empty() || matches!(path, [r] if r.as_text() == name) {
                        output.extend(columns.iter().map(|c| (oid, c)));
                    }
                }
                if output.len() == before {
                    return Err(sql_error::unsupported());
                }
            } else {
                output.push(self.column(node)?);
            }
        }
        Ok(output)
    }
}

pub(super) fn create_join_rule(
    runtime: &impl Expressions,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: catalog::Resolver<'_, '_>,
    rule: parser::ViewRuleSyntax<'_>,
    view: TableName<'_>,
) -> Result<()> {
    let owner = resolver.relation(view)?.ok_or(catalog::Error::TableNotFound)?;
    if !owner.is_view() || !rule.instead || rule.table_update || rule.condition.is_some() {
        return Err(sql_error::unsupported());
    }
    let schema = binding::catalog::view_metadata(&owner)?;
    let update = rule.action.joined_update().ok_or_else(sql_error::unsupported)?;
    let target = rule.action.joined_write_target().ok_or_else(sql_error::unsupported)?;
    let [from] = rule.action.write_sources() else { return Err(sql_error::unsupported()) };
    let from = from.as_named_table().ok_or_else(sql_error::unsupported)?;
    let dest = ddl.lookup_name((&target).into())?;
    let source = ddl.lookup_name((&from).into())?;
    let left = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?.open()?.metadata();
    let right = resolver.relation(source)?.ok_or(catalog::Error::TableNotFound)?.open()?.metadata();
    if left.id == right.id || target.only || from.only || from.sampling.is_some() || from.snapshot.is_some() {
        return Err(sql_error::unsupported());
    }
    let inputs = Inputs {
        relations: [
            (left.id, target.alias.unwrap_or(target.name).as_text(), &left.columns),
            (right.id, from.alias.unwrap_or(from.name).as_text(), &right.columns),
        ],
    };
    let Some((BinaryOperator::LogicalAnd, a, b)) = update.filter().and_then(|p| p.as_node().binary_expression())
    else {
        return Err(sql_error::unsupported());
    };
    let mut link = None;
    let mut join = None;
    for pred in [a, b] {
        let Some((BinaryOperator::Equal, mut x, mut y)) = pred.binary_expression() else {
            return Err(sql_error::unsupported());
        };
        let old = |n: &Node| matches!(n.column_path(), Some([r, _]) if r.as_text() == b"old");
        if old(x) {
            std::mem::swap(&mut x, &mut y);
        }
        let (oid, field) = inputs.column(x)?;
        if old(y) {
            let name = y.column_path().unwrap()[1].as_text();
            let col =
                schema.columns.iter().find(|c| c.name == name).ok_or_else(|| sql_error::undefined_column(name))?;
            if oid != left.id || !compatible(col, field) {
                return Err(sql_error::unsupported());
            }
            link = Some((field.id, col.id));
        } else {
            let (peer, other) = inputs.column(y)?;
            if peer == oid || !compatible(field, other) {
                return Err(sql_error::unsupported());
            }
            join = Some(if oid == left.id { (field.id, other.id) } else { (other.id, field.id) });
        }
    }
    let (key, old) = link.ok_or_else(sql_error::unsupported)?;
    let (_, foreign) = join.filter(|(id, _)| *id == key).ok_or_else(sql_error::unsupported)?;
    let output = inputs.output(rule.output)?;
    if output.len() != schema.columns.len()
        || output.iter().zip(&schema.columns).any(|((_, field), col)| !compatible(field, col))
    {
        return Err(sql_error::unsupported());
    }
    let fields = output.into_iter().map(|(oid, c)| (oid, c.id)).collect();
    let mut assignments = Vec::new();
    for (name, expr) in update.assignments() {
        let [name] = name.column_path().ok_or_else(sql_error::unsupported)? else {
            return Err(sql_error::unsupported());
        };
        let field = left
            .columns
            .iter()
            .find(|c| c.name == name.as_text())
            .ok_or_else(|| sql_error::undefined_column(name.as_text()))?;
        if field.generated || assignments.iter().any(|(id, _)| *id == field.id) {
            return Err(sql_error::unsupported());
        }
        let value = crate::expressions::bind_row(
            runtime,
            TableName { schema: view.schema, table: "new" },
            resolver,
            schema.clone(),
            expr,
            crate::ExpressionUse::Assignment(field.column_type.sql_type.clone()),
        )?;
        assignments.push((field.id, value));
    }
    ddl.create_view_rule(
        view,
        std::str::from_utf8(rule.name)?,
        dest,
        rule.replace,
        catalog::ViewRule {
            event: catalog::TriggerEvent::Update,
            target: left.id,
            instead: true,
            key: Some((key, old)),
            new_keys: Vec::new(),
            assignments,
            condition: None,
            exists_alias: None,
            output: catalog::RuleOutput::Joined { source: right.id, key: foreign, fields },
        },
    )
}
