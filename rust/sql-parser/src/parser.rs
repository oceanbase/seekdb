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
use crate::bridge::ffi::ParseErrorKind;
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
    pub fn root(&self) -> &Node { &self.root }
    pub fn expanded_sql(&self) -> &[u8] { &self.expanded_sql }
    pub fn original_span(&self, node: &Node) -> crate::bridge::ffi::Span {
        crate::bridge::ffi::Span {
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
            || (parse_mode == ParseMode::Sql && classify_statement(text, mode).pl != crate::bridge::ffi::PlPrefix::None);
        match parse_mode {
        ParseMode::Routine => grammar::sql::routine_body(text, mode, pl, budget, diagnostics),
        ParseMode::Trigger => grammar::sql::trigger(text, mode, pl, budget, diagnostics),
        ParseMode::Statistics => grammar::sql::statistics_options(text, mode, pl, budget, diagnostics),
        ParseMode::Expression | ParseMode::PlExpression => grammar::sql::expression(text, mode, pl, budget, diagnostics),
        ParseMode::Sql | ParseMode::RoutineDefinition | ParseMode::PlSql => grammar::sql::query(text, mode, pl, budget, diagnostics),
        _ => unreachable!("unknown parser entry point"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_test_sql(sql: &str) -> Parsed {
        parse(sql.as_bytes(), SqlMode::default(), ParseMode::Sql,
              StackBounds { low: 0, high: usize::MAX }).unwrap_or_else(|_| panic!("failed to parse {sql}"))
    }

    #[test]
    fn parses_ai_column_statements() {
        let create = parse_test_sql("create table t (body text, summary text AI COLUMN (ai_complete('m',body)) with (max_retries=5))");
        let definition = crate::ddl::table_definition(create.root());
        let parts = crate::ddl::ai_column_parts(&definition.elements[1]);
        assert_eq!(parts.len(), 2);
        assert_eq!(crate::expression::call_name(&parts[0]), "ai_complete");
        for sql in ["alter table t add column v vector(4) ai column (ai_embed('m',body,4))",
                    "alter table t modify column v text ai column (ai_complete('m',body))",
                    "alter table t retry ai column v where id=1"] {
            assert!(parse_test_sql(sql).root().kind == Kind::AlterTable);
        }
        assert!(parse_test_sql("show ai columns from t from db like 'v'").root().kind == Kind::ShowAiColumns);
    }

    #[test]
    fn parses_file_relations_and_copy() {
        for reader in ["read_csv", "read_csv_auto", "read_json", "read_json_auto", "read_ndjson",
                       "read_ndjson_auto", "read_parquet", "parquet_scan", "glob"] {
            let query = parse_test_sql(&format!("select * from {reader}('file') as f"));
            let source = crate::query::table_source(&crate::query::query_sources(query.root())[0]);
            assert!(source.kind == if reader == "glob" { Kind::FileGlobTable } else { Kind::FileReaderTable });
        }
        for sql in ["copy t to 'out.csv'", "copy t (id, name) to 'out.csv' (header false)",
                    "copy (select * from read_csv('file', header=true, sample_size=-1)) to 'out.csv' with (format csv, header)"] {
            let query = parse_test_sql(sql);
            assert!(crate::select_into::file_output_definition(query.root()).is_copy);
        }
        let described = parse_test_sql("describe select * from read_csv('file')");
        assert!(crate::query::table_source(&crate::query::query_sources(described.root())[0]).kind == Kind::FileSchemaTable);
        for sql in ["desc select * from t", "explain select * from read_csv('file')",
                    "describe select id from read_csv('file')"] {
            assert!(parse_test_sql(sql).root().kind == Kind::Explain);
        }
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
