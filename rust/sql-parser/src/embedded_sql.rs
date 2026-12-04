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

use std::collections::HashMap;

use crate::bridge::ffi::{
    AliasForm, EmbeddedSql, SqlReference, SqlReferenceKind as Role, SqlSymbol, SqlSymbolBinding,
};
use crate::inspect::{embedded_sql_references, syntax_literals};
use crate::node::{Kind, Node};
use crate::query::{
    name_is_wildcard, name_parts, projection_alias_form, projection_expression,
    trigger_field_reference,
};

pub fn embedded_sql_symbols<'a>(statement: &'a Node, sql: &[u8]) -> Vec<SqlSymbol<'a>> {
    let mut symbols = Vec::new();
    for reference in embedded_sql_references(statement) {
        let node = reference.node;
        if reference.kind == Role::Column && !name_is_wildcard(node) {
            let names = name_parts(node);
            if names.len() == 1 {
                symbols.push(SqlSymbol {
                    node,
                    name: names[0].text.as_bytes().to_vec(),
                });
            }
        } else if reference.kind == Role::Projection
            && projection_alias_form(node) == AliasForm::Absent
        {
            let expression = projection_expression(node);
            if expression.kind == Kind::Column && !name_is_wildcard(expression) {
                symbols.push(SqlSymbol {
                    node,
                    name: sql[node.start..node.end].to_vec(),
                });
            }
        }
    }
    symbols
}

enum Replacement<'a> {
    Parameter(&'a Node, i64),
    TriggerColumn(&'a Node),
    Alias(&'a Node),
    Into,
}

#[derive(Clone, Copy)]
enum ParameterStyle {
    SymbolSlot,
    Occurrence { preserve_route: bool },
    QuestionMark,
}

pub fn rewrite_embedded_sql<'a>(
    statement: &'a Node,
    sql: &[u8],
    symbols: &[SqlSymbolBinding<'_>],
    origin: &'a Node,
) -> EmbeddedSql<'a> {
    rewrite_sql_region(statement, sql, symbols, origin, 0..sql.len(), ParameterStyle::SymbolSlot)
}

/// Return the procedural destinations for a supported embedded statement.
pub fn routine_sql_targets(body_statement: &Node) -> Option<&[Node]> {
    if body_statement.kind != Kind::PlSql {
        return None;
    }
    let statement = crate::routine::routine_sql_statement(body_statement);
    match statement.kind {
        Kind::Select => {
            let into = crate::query::into(statement);
            // Keep misplaced INTO in set operands available for SQL diagnostics.
            let misplaced_into = embedded_sql_references(statement).into_iter().any(|reference| {
                reference.kind == Role::Into
                    && into.is_none_or(|target| !std::ptr::eq(reference.node, target))
            });
            let targets = crate::query::query_into_variables(statement);
            (!misplaced_into && (!targets.is_empty() || into.is_none())).then_some(targets)
        }
        Kind::Insert | Kind::Replace | Kind::Update | Kind::Delete
        | Kind::Begin | Kind::Commit | Kind::Rollback | Kind::Savepoint
        | Kind::ReleaseSavepoint | Kind::RollbackSavepoint | Kind::Diagnostics
        | Kind::Prepare | Kind::Execute | Kind::Deallocate
        | Kind::Explain | Kind::ShowTables | Kind::ShowColumns | Kind::ShowVariables
        | Kind::ShowWarnings | Kind::ShowErrors => Some(&[]),
        _ => None,
    }
}

/// The diagnostic area read by an embedded GET DIAGNOSTICS statement.
pub fn routine_diagnostics_stacked(body_statement: &Node) -> Option<bool> {
    if body_statement.kind != Kind::PlSql {
        return None;
    }
    let statement = crate::routine::routine_sql_statement(body_statement);
    (statement.kind == Kind::Diagnostics).then(|| crate::command::diagnostics_stacked(statement))
}

/// Rewrite an embedded SQL statement directly in the parser's expanded routine source.
pub fn rewrite_routine_sql<'a>(
    body_statement: &'a Node,
    source: &[u8],
    symbols: &[SqlSymbolBinding<'_>],
) -> Option<EmbeddedSql<'a>> {
    routine_sql_targets(body_statement)?;
    let statement = crate::routine::routine_sql_statement(body_statement);
    let range = body_statement.start..body_statement.end;
    source.get(range.clone())?;
    let style = if statement.kind == Kind::Diagnostics {
        // The diagnostic executor uses the slot number to alias reads and writes.
        ParameterStyle::SymbolSlot
    } else {
        ParameterStyle::Occurrence { preserve_route: true }
    };
    Some(rewrite_sql_region(statement, source, symbols, statement, range, style))
}

fn cursor_select(body: &Node) -> Option<&Node> {
    if body.kind != Kind::PlSql {
        return None;
    }
    let query = crate::routine::routine_sql_statement(body);
    (query.kind == Kind::Select && crate::query::into(query).is_none()).then_some(query)
}

pub fn is_supported_cursor_query(body: &Node) -> bool {
    cursor_select(body).is_some()
}

pub fn rewrite_cursor_query<'a>(
    body: &'a Node,
    source: &[u8],
    symbols: &[SqlSymbolBinding<'_>],
) -> Option<EmbeddedSql<'a>> {
    let query = cursor_select(body)?;
    let range = body.start..body.end;
    source.get(range.clone())?;
    Some(rewrite_sql_region(query, source, symbols, query, range, ParameterStyle::Occurrence { preserve_route: true }))
}

/// A PL scalar expression whose evaluation requires the SQL host.
pub struct PlSqlExpression<'a> {
    expression: &'a Node,
    is_query: bool,
    requires_function: bool,
    complete_scalar: bool,
}

impl<'a> PlSqlExpression<'a> {
    pub fn subquery(expression: &'a Node) -> Option<Self> {
        // PL also wraps scalar expressions reading user variables in a SELECT projection.
        let synthetic = expression.kind == Kind::PlSubquery;
        let expression = if synthetic {
            synthetic_scalar_projection(expression)?
        } else {
            expression
        };
        (is_pl_scalar_query(expression)
            || synthetic && pl_scalar_syntax(expression, false, PlScalarScope::CompleteRoutine, scalar_session_function)
                .is_some_and(|syntax| syntax.reads_session))
            .then_some(Self { expression, is_query: true, requires_function: false, complete_scalar: false })
    }

    pub fn new(expression: &'a Node) -> Option<Self> {
        let is_query = is_pl_scalar_query(expression);
        (is_query || pl_scalar_reads_session(expression) == Some(true))
            .then_some(Self { expression, is_query, requires_function: false, complete_scalar: false })
    }

    /// An expression whose names will be bound to local PL slots.
    pub fn local_scalar(expression: &'a Node) -> Option<Self> {
        (pl_scalar_reads_session(expression) == Some(false))
            .then_some(Self { expression, is_query: false, requires_function: false, complete_scalar: false })
    }

    /// A local scalar whose SQL type must be checked before installing the body.
    pub fn validated_local_scalar(expression: &'a Node) -> Option<Self> {
        Self::local_scalar(expression).map(|expression| Self { complete_scalar: true, ..expression })
    }

    /// Bind hosts that consume the result type of the complete scalar expression.
    pub fn complete_scalar(expression: &'a Node) -> Option<Self> {
        let mut requires_function = false;
        let syntax = pl_scalar_syntax(expression, true, PlScalarScope::CompleteRoutine, |_, _| {
            requires_function = true;
            true
        })?;
        syntax.requires_complete_expression
            .then_some(Self { expression, is_query: false, requires_function, complete_scalar: true })
    }

    /// A single OLD or NEW field to bind against the trigger row.
    pub fn trigger_field(expression: &'a Node) -> Option<Self> {
        trigger_field_reference(expression)
            .map(|_| Self { expression, is_query: false, requires_function: false, complete_scalar: false })
    }

    /// Function expressions that need validation in the SQL host.
    pub fn function(expression: &'a Node) -> Option<Self> {
        Self::scoped_function(expression, PlScalarScope::Routine)
    }

    pub fn trigger_function(expression: &'a Node) -> Option<Self> {
        Self::scoped_function(expression, PlScalarScope::Trigger)
    }

    fn scoped_function(expression: &'a Node, scope: PlScalarScope<'_>) -> Option<Self> {
        let mut has_function = false;
        pl_scalar_syntax(expression, true, scope, |_, _| {
            has_function = true;
            true
        })?;
        has_function.then_some(Self { expression, is_query: false, requires_function: true, complete_scalar: false })
    }

    /// Classify a package default that needs no PL scope.
    pub fn parameter_default_expression(
        expression: &Node,
        system_variable_exists: &dyn Fn(&str) -> bool,
        package_name_exists: &dyn Fn(&str) -> bool,
    ) -> Option<ParameterDefaultExpression> {
        use crate::expression::call_qualifiers;

        let root = expression.unparenthesized();
        if !matches!(root.kind, Kind::Binary | Kind::Unary | Kind::Case | Kind::If | Kind::IsNull
            | Kind::GetUserVariable | Kind::SystemVariable
            | Kind::CurrentTimestamp | Kind::CurrentTime | Kind::CurrentDate
            | Kind::Cast | Kind::Is | Kind::In | Kind::Between | Kind::Function)
        {
            return None;
        }
        let mut stored_function_count = 0;
        let syntax = pl_scalar_syntax(
            root, false, PlScalarScope::ParameterDefault(system_variable_exists), |node, _| {
                if let Some((name, arguments)) = node.unqualified_call() {
                    if package_name_exists(name) {
                        return false;
                    }
                    if let Some(arity) = scalar_call_arity(name) {
                        return arity.contains(&arguments.len());
                    }
                } else {
                    match call_qualifiers(node) {
                        [first, rest @ ..] if first.value == 0
                            && !package_name_exists(first.text.as_str())
                            && rest.iter().all(|qualifier| qualifier.value == 0) => {}
                        _ => return false,
                    }
                }
                // The host must resolve every candidate as an external stored function.
                stored_function_count += 1;
                true
            },
        )?;
        match (stored_function_count, syntax.reads_session) {
            (0, true) => Some(ParameterDefaultExpression::Variable),
            (0, false) if root.kind != Kind::Unary => Some(ParameterDefaultExpression::Scalar),
            (0, false) => None,
            (count, reads_variables) => Some(ParameterDefaultExpression::StoredFunction { count, reads_variables }),
        }
    }

    pub fn expression(&self) -> &'a Node {
        self.expression
    }

    pub fn is_query(&self) -> bool {
        self.is_query
    }

    pub fn requires_function(&self) -> bool {
        self.requires_function
    }

    pub fn requires_validation(&self) -> bool {
        self.requires_function || self.complete_scalar
    }

    pub fn rewrite(&self, source: &[u8], symbols: &[SqlSymbolBinding<'_>]) -> Option<EmbeddedSql<'a>> {
        let expression = self.expression;
        let range = expression.start..expression.end;
        source.get(range.clone())?;
        let style = if self.is_query { ParameterStyle::Occurrence { preserve_route: false } } else { ParameterStyle::QuestionMark };
        let mut rewritten = rewrite_sql_region(expression, source, symbols, expression, range, style);
        if self.is_query {
            let mut sql = b"SELECT ".to_vec();
            sql.append(&mut rewritten.sql);
            sql.extend_from_slice(b" AS 'subquery'");
            rewritten.sql = sql;
        }
        Some(rewritten)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParameterDefaultExpression {
    Scalar,
    Variable,
    StoredFunction { count: usize, reads_variables: bool },
}

pub fn uses_arithmetic_operands(expression: &Node, matches_operand: impl Fn(&Node) -> bool) -> bool {
    use crate::BinaryOperator;

    let mut pending = vec![expression];
    let mut found = false;
    while let Some(node) = pending.pop() {
        if let Some(binary) = node.as_binary().filter(|binary| matches!(binary.operator(),
            BinaryOperator::Add | BinaryOperator::Subtract | BinaryOperator::Multiply
            | BinaryOperator::Divide | BinaryOperator::IntegerDivide | BinaryOperator::Modulo))
        {
            for operand in [binary.left(), binary.right()] {
                if matches_operand(operand.unparenthesized()) {
                    found = true;
                } else {
                    pending.push(operand);
                }
            }
        } else {
            if matches_operand(node) {
                return false;
            }
            pending.extend(&node.children);
        }
    }
    found
}

pub fn uses_arithmetic_parameters(expression: &Node, parameters: &[usize]) -> bool {
    uses_arithmetic_operands(expression, |node| {
        node.kind() == Kind::Parameter && parameters.contains(&crate::expression::placeholder_index(node))
    })
}

fn synthetic_scalar_projection(expression: &Node) -> Option<&Node> {
    let [projection] = crate::query::query_projection(expression) else { return None };
    Some(projection_expression(projection))
}

fn scalar_session_function(node: &Node, name: &str) -> bool {
    crate::expression::call_qualifiers(node).is_empty() && is_scalar_call_function(name)
}

fn pl_scalar_reads_session(expression: &Node) -> Option<bool> {
    pl_scalar_syntax(expression, false, PlScalarScope::Routine, scalar_session_function)
        .map(|syntax| syntax.reads_session)
}

#[derive(Clone, Copy)]
enum PlScalarScope<'a> {
    Routine,
    Trigger,
    CompleteRoutine,
    ParameterDefault(&'a dyn Fn(&str) -> bool),
}

struct PlScalarSyntax {
    reads_session: bool,
    requires_complete_expression: bool,
}

fn pl_scalar_syntax(
    expression: &Node,
    explicit_collation: bool,
    scope: PlScalarScope<'_>,
    mut accepts_function: impl FnMut(&Node, &str) -> bool,
) -> Option<PlScalarSyntax> {
    use crate::bridge::ffi::BinaryOperator;
    use crate::expression::{call_arguments, call_name, call_qualifiers, is_literal};

    let root = expression.unparenthesized();
    let mut pending = vec![root];
    let mut syntax = PlScalarSyntax { reads_session: false, requires_complete_expression: false };
    let in_routine = !matches!(scope, PlScalarScope::ParameterDefault(_));
    let complete_routine = matches!(scope, PlScalarScope::CompleteRoutine);
    while let Some(node) = pending.pop() {
        match node.kind {
            Kind::GetUserVariable => syntax.reads_session = true,
            Kind::UserVariable if in_routine => syntax.reads_session = true,
            Kind::SystemVariable => match scope {
                PlScalarScope::ParameterDefault(exists)
                    if !exists(crate::expression::variable_name(node)) => return None,
                _ => syntax.reads_session = true,
            },
            Kind::Column if in_routine && !name_is_wildcard(node) && name_parts(node).len() == 1 => {}
            Kind::Column if matches!(scope, PlScalarScope::Trigger) && trigger_field_reference(node).is_some() => {}
            Kind::Parenthesized | Kind::Unary | Kind::Between | Kind::In | Kind::Is
            | Kind::ExprList | Kind::Case | Kind::WhenList | Kind::When => {
                pending.extend(&node.children);
            }
            Kind::Missing => {}
            Kind::SetCollation if explicit_collation => pending.push(node.explicit_collation()?.0),
            Kind::Binary if node.as_binary().is_some_and(|binary| binary.operator() == BinaryOperator::Divide) => {
                // Nested operands need the type of the complete SQL expression.
                if in_routine && !std::ptr::eq(node, root) {
                    if !complete_routine {
                        return None;
                    }
                    syntax.requires_complete_expression = true;
                }
                pending.extend(&node.children);
            }
            Kind::Binary if node.as_binary().is_some_and(|binary| matches!(
                binary.operator(),
                BinaryOperator::Add | BinaryOperator::Subtract | BinaryOperator::Multiply
                | BinaryOperator::IntegerDivide | BinaryOperator::Modulo
                | BinaryOperator::Equal | BinaryOperator::NotEqual | BinaryOperator::NullSafeEqual
                | BinaryOperator::Less | BinaryOperator::LessEqual | BinaryOperator::Greater
                | BinaryOperator::GreaterEqual | BinaryOperator::LogicalAnd
                | BinaryOperator::LogicalOr | BinaryOperator::LogicalXor
            )) => pending.extend(&node.children),
            Kind::Cast => {
                let decimal = complete_routine.then(|| node.decimal_cast_argument()).flatten();
                syntax.requires_complete_expression |= decimal.is_some();
                let argument = node.integer_cast().map(|(operand, _)| operand)
                    .or_else(|| node.temporal_cast().map(|(operand, _)| operand))
                    .or(decimal)?;
                pending.push(argument);
            }
            Kind::If | Kind::IsNull => pending.extend(call_arguments(node)),
            Kind::CurrentDate if !in_routine && call_arguments(node).is_empty() => {}
            Kind::CurrentTimestamp | Kind::CurrentTime if !in_routine => match call_arguments(node) {
                [] => {}
                [precision] if precision.as_literal().is_some_and(|literal| {
                    literal.kind == crate::LiteralKind::Integer && literal.integer <= 6
                }) => {}
                _ => return None,
            },
            Kind::Function => {
                let (name, arguments) = if node.children.len() == 2 && matches!(call_qualifiers(node).len(), 1 | 2) {
                    (call_name(node), call_arguments(node))
                } else {
                    node.unqualified_call()?
                };
                if !accepts_function(node, name) {
                    return None;
                }
                pending.extend(arguments);
            }
            _ if is_literal(node) && node.kind != Kind::Parameter => {}
            _ => return None,
        }
    }
    Some(syntax)
}

fn is_scalar_call_function(name: &str) -> bool {
    scalar_call_arity(name).is_some()
}

fn scalar_call_arity(name: &str) -> Option<std::ops::RangeInclusive<usize>> {
    [
        ("concat", 1, usize::MAX), ("concat_ws", 2, usize::MAX), ("coalesce", 1, usize::MAX),
        ("ifnull", 2, 2), ("nullif", 2, 2), ("abs", 1, 1), ("mod", 2, 2),
        ("round", 1, 2), ("floor", 1, 1), ("ceil", 1, 1), ("ceiling", 1, 1),
        ("lower", 1, 1), ("upper", 1, 1), ("length", 1, 1), ("char_length", 1, 1),
    ]
    .into_iter()
    .find(|(function, _, _)| name.eq_ignore_ascii_case(function))
    .map(|(_, min, max)| min..=max)
}

fn is_pl_scalar_query(expression: &Node) -> bool {
    use crate::expression::{call_arguments, call_name, call_qualifiers, cast_argument, is_literal};

    let mut pending = vec![(expression, false)];
    let mut has_query = false;
    while let Some((node, in_query)) = pending.pop() {
        if node.kind == Kind::Select {
            if crate::query::into(node).is_some() {
                return false;
            }
            has_query = true;
            pending.extend(node.children.iter().map(|child| (child, true)));
        } else if in_query {
            pending.extend(node.children.iter().map(|child| (child, true)));
        } else {
            match node.kind {
                Kind::Column | Kind::GetUserVariable | Kind::UserVariable
                | Kind::SystemVariable | Kind::Missing => {}
                Kind::Parenthesized | Kind::Binary | Kind::Unary | Kind::Between | Kind::In
                | Kind::Is | Kind::Exists | Kind::Any | Kind::All | Kind::ExprList
                | Kind::Case | Kind::WhenList | Kind::When => {
                    pending.extend(node.children.iter().map(|child| (child, false)));
                }
                Kind::Cast => pending.push((cast_argument(node), false)),
                Kind::If | Kind::IsNull => {
                    pending.extend(call_arguments(node).iter().map(|child| (child, false)));
                }
                // The PL resolver rejects outer aggregates and windows before forming
                // a projection. Only known scalar functions can bypass that check.
                Kind::Function if call_qualifiers(node).is_empty()
                    && is_scalar_call_function(call_name(node)) =>
                {
                    pending.extend(call_arguments(node).iter().map(|child| (child, false)));
                }
                _ if is_literal(node) => {}
                _ => return false,
            }
        }
    }
    has_query
}

fn rewrite_sql_region<'a>(
    statement: &'a Node,
    sql: &[u8],
    symbols: &[SqlSymbolBinding<'_>],
    origin: &'a Node,
    region: std::ops::Range<usize>,
    parameter_style: ParameterStyle,
) -> EmbeddedSql<'a> {
    fn placeholders(node: &Node) -> Vec<&Node> {
        let mut nodes: Vec<_> = syntax_literals(node).into_iter()
            .map(|literal| literal.node)
            .filter(|node| node.kind == Kind::Parameter)
            .collect();
        nodes.sort_by_key(|node| node.start);
        nodes
    }
    let parsed_parameters = placeholders(statement);
    let original_parameters = placeholders(origin);
    if parsed_parameters.len() != original_parameters.len() {
        return EmbeddedSql { parameters_match: false, sql: Vec::new(), route_sql: Vec::new(), bindings: Vec::new() };
    }
    let original_parameters: HashMap<*const Node, &Node> = parsed_parameters.into_iter()
        .zip(original_parameters)
        .map(|(parsed, original)| (parsed as *const Node, original))
        .collect();
    let parameters: HashMap<*const Node, i64> = symbols
        .iter()
        .map(|binding| (binding.node as *const Node, binding.parameter))
        .collect();
    let mut replacements = Vec::new();
    for reference in embedded_sql_references(statement) {
        let node = reference.node;
        match reference.kind {
            Role::Parameter => {
                let original = original_parameters[&(node as *const Node)];
                replacements.push((node.start, node.end,
                    Replacement::Parameter(original, crate::expression::placeholder_index(original) as i64)));
            }
            Role::Into => replacements.push((node.start, node.end, Replacement::Into)),
            Role::Column if !name_is_wildcard(node) => {
                if let Some(&index) = parameters.get(&(node as *const Node)) {
                    replacements.push((node.start, node.end, Replacement::Parameter(node, index)));
                } else if trigger_field_reference(node).is_some() {
                    replacements.push((node.start, node.end, Replacement::TriggerColumn(node)));
                }
            }
            Role::Projection if projection_alias_form(node) == AliasForm::Absent => {
                let expression = projection_expression(node);
                let alias = match expression.kind {
                    Kind::String | Kind::Star => false,
                    Kind::Column => parameters.contains_key(&(node as *const Node)),
                    _ => true,
                };
                if alias {
                    replacements.push((node.end, node.end, Replacement::Alias(node)));
                }
            }
            _ => {}
        }
    }
    replacements.sort_by_key(|replacement| replacement.0);
    let mut output = Vec::with_capacity(region.len());
    let mut bindings = Vec::new();
    let mut route_markers = Vec::new();
    let mut offset = region.start;
    for (start, end, replacement) in replacements {
        output.extend_from_slice(&sql[offset..start]);
        match replacement {
            Replacement::Parameter(node, index) => {
                match parameter_style {
                    ParameterStyle::SymbolSlot => {
                        output.push(b':');
                        output.extend_from_slice(index.to_string().as_bytes());
                    }
                    ParameterStyle::Occurrence { preserve_route } => {
                        // The Rust SPI request supplies one value per occurrence.
                        // The SQL parser shares a parameter index for equal named markers.
                        output.push(b':');
                        let marker_start = output.len();
                        let occurrence = bindings.len();
                        output.extend_from_slice(occurrence.to_string().as_bytes());
                        if preserve_route && index != occurrence as i64 {
                            route_markers.push((marker_start..output.len(), index));
                        }
                    }
                    ParameterStyle::QuestionMark => output.push(b'?'),
                }
                bindings.push(SqlReference {
                    kind: if node.kind == Kind::Parameter { Role::Parameter } else { Role::Column },
                    node,
                });
            }
            Replacement::TriggerColumn(node) => {
                let names = name_parts(node);
                output.push(b':');
                output.extend_from_slice(names[0].text.as_bytes());
                output.push(b'.');
                output.extend_from_slice(names[1].text.as_bytes());
                bindings.push(SqlReference {
                    kind: Role::Column,
                    node,
                });
            }
            Replacement::Alias(node) => {
                output.extend_from_slice(b" AS `");
                for &byte in &sql[node.start..node.end] {
                    output.push(byte);
                    if byte == b'`' {
                        output.push(b'`');
                    }
                }
                output.extend_from_slice(b"` ");
            }
            Replacement::Into => {}
        }
        offset = end;
    }
    output.extend_from_slice(&sql[offset..region.end]);
    let mut route_sql = Vec::new();
    if !route_markers.is_empty() {
        // The ROUTE_SQL catalog template uses routine symbol slots.
        route_sql.reserve(output.len());
        let mut offset = 0;
        for (marker, slot) in route_markers {
            route_sql.extend_from_slice(&output[offset..marker.start]);
            route_sql.extend_from_slice(slot.to_string().as_bytes());
            offset = marker.end;
        }
        route_sql.extend_from_slice(&output[offset..]);
    }
    EmbeddedSql {
        parameters_match: true,
        sql: output,
        route_sql,
        bindings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, routine, ParseMode, SqlMode, StackBounds};

    #[test]
    fn rewrites_select_into_at_its_original_routine_offset() {
        let source = b"PROCEDURE p(IN threshold DECIMAL(5,2)) BEGIN
            DECLARE picked DECIMAL(5,2);
            SELECT t.amount INTO picked FROM figures t WHERE t.amount > threshold;
        END";
        let parsed = parse(
            source,
            SqlMode::default(),
            ParseMode::Routine,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("procedure should parse"));
        let [sql] = routine::block_statements(parsed.root()) else {
            panic!("expected one embedded statement");
        };
        let symbols = embedded_sql_symbols(routine::routine_sql_statement(sql), source);
        let bindings: Vec<_> = symbols
            .iter()
            .filter(|symbol| symbol.name.eq_ignore_ascii_case(b"threshold"))
            .map(|symbol| SqlSymbolBinding {
                node: symbol.node,
                parameter: 0,
            })
            .collect();
        let rewritten = rewrite_routine_sql(sql, source, &bindings)
            .expect("SELECT INTO should be rewritten");
        assert!(rewritten.parameters_match);
        assert_eq!(rewritten.bindings.len(), 1);
        assert_eq!(
            std::str::from_utf8(&rewritten.sql).unwrap(),
            "SELECT t.amount FROM figures t WHERE t.amount > :0",
        );
    }

    #[test]
    fn repeated_trigger_field_keeps_one_host_parameter_per_occurrence() {
        let source = b"PROCEDURE p() BEGIN
            UPDATE destination SET id=NEW.id, label=CONCAT(NEW.label,NEW.label) WHERE id=OLD.id;
        END";
        let stack = StackBounds { low: 0, high: usize::MAX };
        let parsed = parse(source, SqlMode::default(), ParseMode::Routine, stack)
            .unwrap_or_else(|_| panic!("procedure should parse"));
        let [sql] = routine::block_statements(parsed.root()) else {
            panic!("expected one embedded statement");
        };
        let bindings = crate::query::trigger_field_references(sql).into_iter()
            .map(|(node, row, name)| SqlSymbolBinding {
                node,
                parameter: match (row, name) {
                    (crate::query::TriggerRow::New, b"id") => 4,
                    (crate::query::TriggerRow::New, b"label") => 5,
                    (crate::query::TriggerRow::Old, b"id") => 6,
                    _ => panic!("unexpected row field"),
                },
            })
            .collect::<Vec<_>>();
        let rewritten = rewrite_routine_sql(sql, source, &bindings).expect("rewrite UPDATE");
        assert!(rewritten.parameters_match);
        assert_eq!(rewritten.bindings.len(), 4);
        assert_eq!(
            std::str::from_utf8(&rewritten.sql).unwrap(),
            "UPDATE destination SET id=:0, label=CONCAT(:1,:2) WHERE id=:3",
        );
        assert_eq!(
            std::str::from_utf8(&rewritten.route_sql).unwrap(),
            "UPDATE destination SET id=:4, label=CONCAT(:5,:5) WHERE id=:6",
        );
        let parsed = parse(&rewritten.sql, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX })
            .unwrap_or_else(|_| panic!("rewritten UPDATE should parse"));
        assert_eq!(parsed.parameters(), rewritten.bindings.len());
    }
}
