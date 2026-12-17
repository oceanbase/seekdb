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

use crate::{grammar, node::{Kind, Node}, prefix::{normalized_sql_length, classify_statement}, ParseMode, SqlMode};
use crate::ast::ParseErrorKind;
use crate::{budget::Budget, ParseFailure, Span, StackBounds};
use crate::diagnostic::Diagnostics;

pub struct Parsed {
    root: Node,
    expanded_sql: Vec<u8>,
    source_prefix: usize,
    parameters: Parameters,
    pl: bool,
}

struct Parameters {
    count: usize,
    ordinal: bool,
    named: bool,
}

impl Parsed {
    /// Restrict an inline SQL function to one projection. Positional
    /// parameters and named arguments then share the same binding scope.
    pub fn sql_function_body(&mut self, names: &[String]) -> Option<&Node> {
        fn rewrite(node: &mut Node, names: &[String]) -> Option<()> {
            if node.kind == Kind::Parameter {
                if !node.as_text().starts_with(b"$") { return None; }
                let name = crate::node::Name {
                    text: names.get(node.value as usize)?.clone(),
                    quoted: true, start: node.start, end: node.end,
                };
                *node = Node::column(vec![name], false, node.start, node.end).ok()?;
            } else {
                for child in &mut node.children {
                    rewrite(child, names)?;
                }
            }
            Some(())
        }
        let query = self.root.as_query()?;
        if !query.has_only_projection_source_filter() || !query.sources().is_empty() || query.filter().is_some() {
            return None;
        }
        rewrite(&mut self.root, names)?;
        let [item] = crate::query::query_projection(&self.root) else { return None };
        Some(crate::query::projection_expression(item))
    }

    /// Turn references to local variables into bind slots. Values never
    /// become SQL source, even when a variable contains a quoted command.
    pub fn bind_locals(&mut self, names: &[String]) -> Vec<usize> {
        fn bind(node: &mut Node, names: &[String], used: &mut Vec<usize>) {
            let Some(slot) = local_slot(node, names) else {
                for child in &mut node.children {
                    bind(child, names, used);
                }
                return;
            };
            let index = used.iter().position(|&i| i == slot).unwrap_or_else(|| {
                used.push(slot);
                used.len() - 1
            });
            node.kind = Kind::Parameter;
            node.children.clear();
            node.value = index as u64;
            node.text = format!("${}", index + 1).into();
        }
        fn local_slot(node: &Node, names: &[String]) -> Option<usize> {
            if let Some([name]) = node.column_path() {
                return names.iter().position(|s| s.as_bytes() == name.as_text());
            }
            // A trigger argument is a zero-based PL/pgSQL array element.
            // Resolve constant subscripts before descending into the array.
            if node.kind != Kind::Function || !names.iter().any(|s| s.ends_with(']')) {
                return None;
            }
            let [call, args] = node.children.as_slice() else { return None };
            let [function] = call.children.as_slice() else { return None };
            let [value, index] = args.children.as_slice() else { return None };
            let [name] = value.column_path()? else { return None };
            let index = index.literal()?;
            if function.as_text() != b"element_at" || index.kind != crate::ast::LiteralKind::Integer {
                return None;
            }
            let label = format!("{}[{}]", std::str::from_utf8(name.as_text()).ok()?, index.integer);
            names.iter().position(|s| s == &label)
        }
        let mut used = Vec::new();
        bind(&mut self.root, names, &mut used);
        self.parameters.count = used.len();
        self.parameters.ordinal = !used.is_empty();
        used
    }

    pub fn root(&self) -> &Node { &self.root }
    pub fn expanded_sql(&self) -> &[u8] { &self.expanded_sql }
    pub fn original_span(&self, node: &Node) -> crate::ast::Span {
        crate::ast::Span {
            start: node.start.saturating_sub(self.source_prefix),
            end: node.end.saturating_sub(self.source_prefix),
        }
    }
    pub fn parameters(&self) -> usize { self.parameters.count }
    pub fn has_ordinal_parameters(&self) -> bool { self.parameters.ordinal }
    pub fn named_parameters(&self) -> bool { self.parameters.named }
    pub fn is_pl(&self) -> bool { self.pl }
    pub fn contains_sensitive_routine_call(&self) -> bool {
        (self.pl || self.root.kind == Kind::PlCall)
            && crate::routine::contains_sensitive_routine_call(&self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_returns_operator_tree_or_diagnostic_span() {
        let parse_expression = |sql: &[u8]| {
            parse(sql, SqlMode::default(), ParseMode::Expression, StackBounds { low: 0, high: usize::MAX })
        };
        let parsed = parse_expression(b"1 + 2 * 3").unwrap();
        let (add, left, right) = parsed.root().binary_expression().unwrap();
        assert_eq!(add, crate::BinaryOperator::Add);
        assert_eq!(left.span().end, 1);
        assert_eq!(right.binary_expression().unwrap().0, crate::BinaryOperator::Multiply);
        let failure = parse_expression(b"1 +").err().expect("missing right operand");
        assert_eq!(failure.kind, ParseErrorKind::Syntax);
        assert_eq!(failure.diagnostic.span.start, 3);
        assert!(!failure.diagnostic.expected.is_empty());
    }

    #[test]
    fn stored_trigger_spans_cover_only_the_table_identifier_and_body() {
        let source = br#"TRIGGER t BEFORE INSERT ON "sc"."a""b" FOR EACH ROW SET NEW.x = 2"#;
        let parsed = parse(
            source,
            SqlMode { ansi_quotes: true, ..SqlMode::default() },
            ParseMode::Trigger,
            StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let (table, body) = parsed.root().stored_trigger_spans().unwrap();
        assert_eq!(&source[table.start..table.end], br#""a""b""#);
        assert_eq!(&source[body.start..body.end], b"SET NEW.x = 2");
    }

    #[test]
    fn classifies_sensitive_routine_calls() {
        for (sql, sensitive) in [
            ("CALL DBMS_AI_SERVICE.CREATE_AI_MODEL_ENDPOINT('endpoint', '{}')", true),
            ("CALL `DBMS_AI_SERVICE`.`Alter_AI_Model_Endpoint`('endpoint', '{}')", true),
            ("CREATE PROCEDURE p() BEGIN IF 1 THEN CALL DBMS_AI_SERVICE.ALTER_AI_MODEL_ENDPOINT('endpoint', '{}'); END IF; END", true),
            ("CALL DBMS_AI_SERVICE.DROP_AI_MODEL_ENDPOINT('endpoint')", false),
            ("SELECT 'ALTER_AI_MODEL_ENDPOINT'", false),
        ] {
            let parsed = parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX },
            ).unwrap_or_else(|_| panic!("failed to parse {sql}"));
            assert_eq!(parsed.contains_sensitive_routine_call(), sensitive, "{sql}");
        }
    }
}

fn stack_failure(offset: usize) -> ParseFailure {
    ParseFailure::at(ParseErrorKind::StackLimit, "parser stack limit exceeded", Span { start:offset,end:offset })
}

pub fn parse(sql: &[u8], mode: SqlMode, parse_mode: ParseMode, bounds: StackBounds) -> Result<Parsed, ParseFailure> {
    let budget = &Budget::new(bounds);
    budget.checkpoint(0).map_err(|_| stack_failure(0))?;
    let sql = &sql[..normalized_sql_length(sql)];
    let source = if parse_mode == ParseMode::RoutineDefinition {
        let mut source = Vec::with_capacity(b"CREATE\n".len() + sql.len());
        source.extend_from_slice(b"CREATE\n");
        source.extend_from_slice(sql);
        std::borrow::Cow::Owned(source)
    } else {
        std::borrow::Cow::Borrowed(sql)
    };
    let source_prefix = source.len() - sql.len();
    parse_source(source, source_prefix, mode, parse_mode, budget)
        .map_err(|error| error.remove_source_prefix(source_prefix))
}

fn parse_source(source: std::borrow::Cow<'_, [u8]>, source_prefix: usize,
                mode: SqlMode, parse_mode: ParseMode, budget: &Budget) -> Result<Parsed, ParseFailure> {
    let sql = source.as_ref();
    let diagnostics = &Diagnostics::default();
    let entry = |text: &[u8]| {
        diagnostics.clear();
        let pl = matches!(parse_mode, ParseMode::Routine | ParseMode::Trigger | ParseMode::RoutineDefinition
            | ParseMode::PlSql | ParseMode::PlExpression)
            || (parse_mode == ParseMode::Sql && classify_statement(text, mode).pl != crate::ast::PlPrefix::None);
        match parse_mode {
        ParseMode::Routine => grammar::sql::routine_body(text, mode, pl, budget, diagnostics),
        ParseMode::Trigger => grammar::sql::trigger(text, mode, pl, budget, diagnostics),
        ParseMode::Statistics => grammar::sql::statistics_options(text, mode, pl, budget, diagnostics),
        ParseMode::ExpressionList => grammar::sql::expression_list(text, mode, pl, budget, diagnostics),
        ParseMode::Expression | ParseMode::PlExpression => grammar::sql::expression(text, mode, pl, budget, diagnostics),
        ParseMode::Sql | ParseMode::RoutineDefinition | ParseMode::PlSql => grammar::sql::query(text, mode, pl, budget, diagnostics),
        }.map(|root| (root, pl))
    };
    let mut expanded_sql = Vec::new();
    let parsed = grammar::executable_sql(sql, mode, true).and_then(|mut text| {
        let mut parsed = entry(&text);
        if budget.failure().is_none() && parsed.is_err() && matches!(text, std::borrow::Cow::Owned(_)) {
            text = grammar::executable_sql(sql, mode, false)?;
            parsed = entry(&text);
        }
        if let std::borrow::Cow::Owned(text) = text {
            expanded_sql = text;
        }
        parsed
    });
    if let Some(offset) = budget.failure() { return Err(stack_failure(offset)); }
    let parsed = parsed.map_err(|error| ParseFailure::syntax(
        if expanded_sql.is_empty() { sql } else { &expanded_sql }, mode, error, diagnostics,
    )).and_then(|(query, pl)| {
        if parse_mode == ParseMode::RoutineDefinition
            && !matches!(query.kind, Kind::CreateProcedure | Kind::CreateFunction) {
            Err(ParseFailure::at(ParseErrorKind::Syntax, "expected procedure or function definition",
                Span { start:query.start,end:query.end }))
        } else {
            Ok((query, pl))
        }
    });
    if expanded_sql.is_empty() {
        if let std::borrow::Cow::Owned(source) = source {
            expanded_sql = source;
        }
    }
    let (mut root, pl) = parsed.map_err(|mut error| {
        error.expanded_sql = std::mem::take(&mut expanded_sql);
        error
    })?;
    let parameters = number_parameters(&mut root);
    Ok(Parsed { root, expanded_sql, source_prefix, parameters, pl })
}

fn number_parameters(node: &mut Node) -> Parameters {
    let mut bindings = Parameters { count: 0, ordinal: false, named: false };
    let mut names: Vec<(String, usize)> = Vec::new();
    let mut parameters = Vec::new();
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if node.kind == Kind::Parameter {
            parameters.push(node);
        } else {
            pending.extend(node.children.iter_mut().rev());
        }
    }
    if parameters.iter().any(|parameter| parameter.text.as_str().starts_with('$')) {
        bindings.ordinal = true;
        for parameter in parameters {
            if parameter.text.as_str().starts_with('$') {
                bindings.count = bindings.count.max(parameter.value as usize + 1);
            } else {
                bindings.named = true;
            }
        }
        return bindings;
    }
    parameters.sort_by_key(|parameter| parameter.start);
    for node in parameters {
        if node.text.is_empty() {
            bindings.ordinal = true;
            node.value = bindings.count as u64;
            bindings.count += 1;
        } else {
            if !node.text.as_bytes()[1].is_ascii_digit() {
                bindings.named = true;
            }
            let index = names
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(node.text.as_str()))
                .map(|(_, index)| *index);
            node.value = index.unwrap_or_else(|| {
                let index = bindings.count;
                names.push((node.text.as_str().to_owned(), index));
                bindings.count += 1;
                index
            }) as u64;
        }
    }
    bindings
}
