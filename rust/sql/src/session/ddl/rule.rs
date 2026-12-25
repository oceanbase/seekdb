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

//! Bind OLD and NEW in stored rule definitions.

pub(super) fn image_expression(node: &parser::Node) -> Option<catalog::ImageExpression> {
    use parser::BinaryOperator::*;
    use sql_types::postgres::Comparison;
    let image = |value: &parser::Node| match value.column_path()? {
        [name] if name.as_text() == b"old" => Some(true),
        [name] if name.as_text() == b"new" => Some(false),
        _ => None,
    };
    if let Some(old) = image(node) {
        return Some(catalog::ImageExpression::Row { old });
    }
    let (op, left, right) = node.binary_expression()?;
    let op = match op {
        Equal => Comparison::Eq,
        NotEqual => Comparison::Ne,
        Less => Comparison::Lt,
        LessEqual => Comparison::Le,
        Greater => Comparison::Gt,
        GreaterEqual => Comparison::Ge,
        _ => return None,
    };
    let (a, b) = (left.row_expression()?, right.row_expression()?);
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let pairs = a
        .iter()
        .zip(b)
        .map(|(x, y)| Some((image(x)?, image(y)?)))
        .collect::<Option<_>>()?;
    Some(catalog::ImageExpression::Compare { op, pairs })
}

/// A VALUES action may produce several target rows for each NEW image.
/// Resolve each target once and bind every row to the same leaf types.
pub(super) fn insert_action(
    resolver: catalog::Resolver<'_, '_>,
    dest: &catalog_types::Table,
    rule: &parser::ViewRuleSyntax<'_>,
    mut bind: impl FnMut(&parser::Node, sql_types::SqlType) -> error::Result<query::Expr>,
) -> error::Result<(catalog::RuleInsert, Vec<(bool, query::Expr)>)> {
    let (_, targets) = rule.action.simple_insert_target().ok_or_else(sql_error::unsupported)?;
    let rows = rule.action.insert_value_rows().ok_or_else(sql_error::unsupported)?;
    let mut columns = Vec::new();
    let mut types = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for node in targets {
        let (id, path, ty) = assignment_target(resolver, dest, node)?;
        if seen.insert(id, path.is_empty()).is_some_and(|whole| whole || path.is_empty()) {
            return Err(sql_error::syntax());
        }
        columns.push((id, path));
        types.push(ty);
    }
    let mut fields = Vec::new();
    for row in rows {
        if columns.is_empty() && targets.is_empty() {
            for column in dest.columns.iter().take(row.len()) {
                columns.push((column.id, Vec::new()));
                types.push(column.column_type.sql_type.clone());
            }
        }
        if rule.instead && (!fields.is_empty() || !rule.table_update && !row.iter().any(|expr|
            expr.find_row_reference(b"new", |_| true).is_some())) {
            return Err(sql_error::unsupported());
        }
        if row.len() != types.len() || row.is_empty() { return Err(sql_error::syntax()); }
        for (expr, ty) in row.iter().zip(&types) {
            fields.push((false, bind(expr, ty.clone())?));
        }
    }
    Ok((catalog::RuleInsert { select: rule.select, instead: rule.instead, replace: rule.replace, columns }, fields))
}

fn assignment_target(
    resolver: catalog::Resolver<'_, '_>, dest: &catalog_types::Table, node: &parser::Node,
) -> error::Result<(u64, Vec<catalog::RuleStep>, sql_types::SqlType)> {
    let (column, tail) = node.array_assignment_target().unwrap_or((node, &[]));
    let (name, fields) = column.column_path().and_then(|path| path.split_first())
        .ok_or_else(sql_error::unsupported)?;
    let col = dest.columns.iter().find(|c| c.name == name.as_text())
        .ok_or_else(|| sql_error::undefined_column(name.as_text()))?;
    let mut ty = col.column_type.sql_type.clone();
    let mut path = Vec::new();
    for part in fields.iter().chain(tail) {
        let step = if part.kind() == parser::NodeKind::Ident {
            let attr = resolver.composite_slots(ty.base_type().oid())?.iter()
                .position(|field| field.as_ref().is_some_and(|(n, _)| n.as_bytes() == part.as_text()))
                .ok_or_else(|| sql_error::undefined_column(part.as_text()))?;
            catalog::RuleStep::Field(attr)
        } else {
            let literal = part.literal().filter(|l| l.kind == parser::LiteralKind::Integer)
                .ok_or_else(sql_error::unsupported)?;
            catalog::RuleStep::Index(literal.integer.try_into()?)
        };
        ty = resolver.resolve_rule_path(ty, std::slice::from_ref(&step))?.assignment.target;
        path.push(step);
    }
    if col.generated { return Err(sql_error::unsupported()); }
    Ok((col.id, path, ty))
}

/// An independent UPDATE has its own target namespace. OLD and NEW
/// references instead need the row-correlated rule machinery.
pub(super) fn update_action(
    resolver: catalog::Resolver<'_, '_>, dest: &catalog_types::Table, action: &parser::Node,
    mut bind: impl FnMut(&parser::Node, ddl::ExpressionUse) -> error::Result<query::Expr>,
) -> error::Result<catalog::RuleUpdate> {
    let update = action.as_update().ok_or_else(sql_error::unsupported)?;
    let mut seen = std::collections::HashMap::new();
    let mut columns = Vec::new();
    let mut expressions = Vec::new();
    for (node, value) in update.assignments() {
        let (id, path, ty) = assignment_target(resolver, dest, node)?;
        if seen.insert(id, path.is_empty()).is_some_and(|whole| whole || path.is_empty()) {
            return Err(sql_error::syntax());
        }
        columns.push((id, path));
        expressions.push(bind(value, ddl::ExpressionUse::Assignment(ty))?);
    }
    if let Some(filter) = update.filter() {
        expressions.push(bind(filter.as_node(), ddl::ExpressionUse::Filter)?);
    }
    Ok(resolver.rule_update(dest.id, columns, expressions)?)
}

impl super::Session {
    pub(super) fn create_dml_rule(
        &self, ddl: &super::Ddl<'_>, syntax: parser::StatementRuleSyntax<'_>, sql: &[u8],
    ) -> error::Result<()> {
        use binding::{DmlRuleScope, StatementContext, state::{Binder, Parameters}};
        use query::{dml_rule::Action, DmlRule, WriteKind};
        let event = match syntax.event {
            parser::NodeKind::Insert => WriteKind::Insert,
            parser::NodeKind::Update => WriteKind::Update,
            parser::NodeKind::Delete => WriteKind::Delete,
            _ => return Err(sql_error::syntax()),
        };
        let tx = ddl.storage().transaction();
        let access = self.access_for(Some(tx), None)?;
        let resolver = access.resolver()?;
        let owner = self.lookup_name(tx, crate::TableReference {
            schema: syntax.relation.schema.map(parser::Node::as_text), name: syntax.relation.table.as_text(),
        })?;
        let relation = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?;
        let source = if relation.is_view() {
            crate::rows::view_metadata(&relation)?
        } else {
            relation.open()?.metadata()
        };
        let snapshot = Binder::new(resolver, Parameters::Simple);
        let settings = self.compile_settings();
        let context = settings.binding(owner.schema.as_bytes(), false);
        let scope = DmlRuleScope::new(&source, event, context)?;
        let condition = syntax.condition.map(|node| scope.qualification(node, context, &snapshot)).transpose()?;
        let mut actions = Vec::new();
        let expanded = syntax.actions.iter().map(|node| scope.expand_insert(node)).collect::<error::Result<Vec<_>>>()?;
        for (input, (expanded, filter)) in syntax.actions.iter().zip(&expanded) {
            let filter = filter.map(|node| scope.action_filter(node, context, &snapshot)).transpose()?;
            let node = expanded.as_ref().unwrap_or(input);
            let target = binding::write_target(node).ok_or_else(sql_error::unsupported)?;
            if node.identity_override().is_some() || node.on_conflict_do_nothing() {
                return Err(sql_error::unsupported());
            }
            let name = self.lookup_name(tx, (&target.source).into())?;
            let dest = resolver.relation(name)?.ok_or(catalog::Error::TableNotFound)?;
            let only = target.source.only;
            if only && dest.is_partitioned_table() {
                return Err(sql_error::unsupported());
            }
            let table = dest.open()?.metadata();
            let context = StatementContext {
                target: Some(&table), query: scope.context(settings.binding(&table.schema, false)), safe_updates: false,
            };
            let statement = target.bind(node, sql, context, &snapshot)?.ok_or_else(sql_error::unsupported)?;
            crate::write::validate_assignments(&table, &statement)?;
            actions.push((dest.name(), Action { target: table.id, only, filter, statement }));
        }
        ddl.create_dml_rule(owner, std::str::from_utf8(syntax.name)?, syntax.replace, catalog::RuleDefinition {
            owner: source.id, event, body: DmlRule { instead: syntax.instead, condition, actions },
        })
    }
}
