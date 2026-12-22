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
    fn postgres_rejects_mysql_infix_operators_without_changing_function_calls() {
        use crate::BinaryOperator::{BitXor, IntegerDivide, LogicalXor, Modulo};
        let expression = |sql: &str, postgres| parse(
            sql.as_bytes(), SqlMode { postgres, ..SqlMode::default() },
            ParseMode::Expression, StackBounds { low: 0, high: usize::MAX },
        );
        for (sql, expected) in [
            ("2 ^ 3", BitXor),
            ("5 DIV 2", IntegerDivide),
            ("5 mod 2", Modulo),
            ("true XoR false", LogicalXor),
        ] {
            let error = expression(sql, true).err().expect(sql);
            assert_eq!(error.kind, ParseErrorKind::Syntax, "{sql}");
            assert_eq!(error.diagnostic.span.start, sql.find(' ').unwrap() + 1, "{sql}");
            let parsed = expression(sql, false).unwrap();
            assert_eq!(parsed.root().binary_expression().unwrap().0, expected, "{sql}");
        }
        let modulo = expression("MOD(5, 2)", true).unwrap();
        let call = modulo.root().function_syntax().unwrap();
        assert_eq!(call.name, "mod");
        assert_eq!(call.arguments.len(), 2);
        let remainder = expression("5 % 2", true).unwrap();
        assert_eq!(remainder.root().binary_expression().unwrap().0, Modulo);
    }

    #[test]
    fn postgres_does_not_treat_hash_as_a_comment() {
        let sql = b"UPDATE t SET n = 1 # 2 WHERE id = 3";
        let postgres = SqlMode { postgres: true, ..SqlMode::default() };
        let statement = |sql: &[u8], mode| {
            parse(sql, mode, ParseMode::Sql, StackBounds { low: 0, high: usize::MAX })
        };
        let error = statement(sql, postgres).err().expect("WHERE must not be discarded");
        assert_eq!(error.kind, ParseErrorKind::Syntax);
        assert_eq!(sql[error.diagnostic.span.start], b'#');
        assert!(statement(b"SELECT 1 # comment", SqlMode::default()).is_ok());
        let prefix = b"# comment\nSELECT 1";
        assert_eq!(classify_statement(prefix, postgres).kind, crate::StatementClass::Other);
        assert_eq!(classify_statement(prefix, SqlMode::default()).kind, crate::StatementClass::Select);
        for mode in [postgres, SqlMode::default()] {
            assert!(statement(b"SELECT '# ^ DIV MOD XOR' /* # */ -- #", mode).is_ok());
        }
        let scan = crate::scan_sql(sql, crate::ScanOptions {
            mode: postgres, parameterize: true, filter_hints: false, format: false,
            batch_statement: false, preserve_case: true,
        });
        assert!(scan.error.is_empty());
        assert_eq!(scan.sql, b"UPDATE t SET n = ? # ? WHERE id = ?");
    }

    #[test]
    fn convert_using_is_distinct_from_ordinary_calls_and_casts() {
        let expression = |sql: &str| parse(
            sql.as_bytes(), SqlMode { postgres: true, ansi_quotes: true, ..SqlMode::default() },
            ParseMode::Expression, StackBounds { low: 0, high: usize::MAX },
        );
        for sql in ["CONVERT('abc' USING utf8)", "convert('abc' USING 'utf8')"] {
            let parsed = expression(sql).unwrap();
            let (value, charset) = parsed.root().convert_charset().unwrap();
            assert_eq!(value.literal().unwrap().text, b"abc");
            assert_eq!(charset, b"utf8");
        }
        for sql in [r#""convert"('abc', 'utf8')"#, "s.convert('abc', 'utf8')", "convert('abc', char)"] {
            let parsed = expression(sql).unwrap();
            assert!(parsed.root().convert_charset().is_none(), "{sql}");
        }
    }

    #[test]
    fn load_assignments_keep_file_variable_references_and_expression_order() {
        use crate::BinaryOperator::{Add, LogicalAnd};
        let source = b"LOAD DATA INFILE 'in.csv' INTO TABLE t (@field) SET \
                       a = CAST(@field AS CHAR(1)), \
                       b = CASE WHEN @field IN (10, NULL) AND NOT @skip THEN @field + 1 END, \
                       c = @field NOT BETWEEN 10 AND @limit";
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let mut assignments = parsed.root().load_data_assignments().unwrap();
        assert_eq!(assignments.len(), 3);
        let (_, cast) = assignments.next().unwrap();
        assert_eq!(cast.cast_parts().unwrap().0.user_variable_reference().unwrap(), b"field");
        let (_, case) = assignments.next().unwrap();
        let case = case.case_expression().unwrap();
        assert!(case.otherwise().is_none());
        let (condition, value) = case.arms().next().unwrap();
        let (operator, left, right) = condition.binary_expression().unwrap();
        assert_eq!(operator, LogicalAnd);
        let (subject, values, negated) = left.membership_list().unwrap();
        assert!(!negated);
        assert_eq!(subject.user_variable_reference().unwrap(), b"field");
        assert_eq!(values[0].literal().unwrap().integer, 10);
        assert_eq!(values[1].kind(), Kind::Null);
        assert_eq!(right.logical_negation().unwrap().user_variable_reference().unwrap(), b"skip");
        let (operator, left, _) = value.binary_expression().unwrap();
        assert_eq!(operator, Add);
        assert_eq!(left.user_variable_reference().unwrap(), b"field");
        let (_, range) = assignments.next().unwrap();
        let (subject, low, high, negated) = range.between_expression().unwrap();
        assert!(negated);
        assert_eq!(subject.user_variable_reference().unwrap(), b"field");
        assert_eq!(low.literal().unwrap().integer, 10);
        assert_eq!(high.user_variable_reference().unwrap(), b"limit");
    }

    #[test]
    fn substr_is_an_ordinary_postgres_function() {
        let parse_expression = |sql: &str, postgres| {
            parse(
                sql.as_bytes(),
                SqlMode { postgres, ansi_quotes: postgres, ..SqlMode::default() },
                ParseMode::Expression,
                StackBounds { low: 0, high: usize::MAX },
            )
        };
        let call = parse_expression("SUBSTR('abc', 2) OVER ()", true).unwrap();
        let syntax = call.root().function_syntax().unwrap();
        assert_eq!(syntax.name, "substr");
        assert!(syntax.window.is_some());

        for name in ["substr", "substring"] {
            let sql = format!("{name}('abc' FROM 2 FOR 1)");
            let legacy = parse_expression(&sql, false).unwrap();
            assert_eq!(legacy.root().function_syntax().unwrap().name, "substr");
        }
        for sql in ["substr('abc' FROM 2)", "substr('abc' FROM 2 FOR 1)"] {
            let error = parse_expression(sql, true).err().expect("unexpected SUBSTR syntax");
            assert_eq!(error.kind, ParseErrorKind::Syntax);
        }
    }

    #[test]
    fn postgres_statement_time_accepts_explicit_precision() {
        for (sql, local, precision) in [
            ("now()", false, 6),
            ("current_timestamp(0)", false, 0),
            ("localtimestamp(3)", true, 3),
        ] {
            let parsed = parse(
                sql.as_bytes(),
                SqlMode { postgres: true, ..SqlMode::default() },
                ParseMode::Expression,
                StackBounds { low: 0, high: usize::MAX },
            ).unwrap();
            let value = parsed.root();
            assert_eq!(value.timestamp_with_default_precision(6), Some((false, precision)));
            assert_eq!(value.is_local_timestamp(), local);
        }
    }

    #[test]
    fn routine_calls_retain_arguments_and_window_syntax_for_binding() {
        use crate::AggregateQuantifier::{All, Default, Distinct};

        let parse_call = |sql: &str, postgres| {
            parse(
                sql.as_bytes(),
                SqlMode { postgres, ..SqlMode::default() },
                ParseMode::Expression,
                StackBounds { low: 0, high: usize::MAX },
            )
        };
        for postgres in [true, false] {
            for (sql, name, quantifier, arity, window) in [
                ("count(*)", "count", Default, 1, false),
                ("sum(DISTINCT amount)", "sum", Distinct, 1, false),
                ("avg(ALL amount)", "avg", All, 1, false),
                ("row_number() OVER (ORDER BY amount)", "row_number", Default, 0, true),
                ("lag(amount) OVER w", "lag", Default, 1, true),
                ("charset(amount)", "charset", Default, 1, false),
                ("collation(amount)", "collation", Default, 1, false),
            ] {
                let parsed = parse_call(sql, postgres).unwrap_or_else(|_| panic!("{sql}"));
                let syntax = parsed.root().function_syntax().unwrap_or_else(|| panic!("{sql}"));
                assert_eq!(syntax.name, name);
                assert!(syntax.quantifier == quantifier);
                assert_eq!(syntax.arguments.len(), arity);
                assert_eq!(syntax.window.is_some(), window);
            }
        }
        for name in ["array_agg", "group_concat", "listagg", "percentile_cont"] {
            let sql = format!("{name}(amount)");
            let parsed = parse_call(&sql, true).unwrap_or_else(|_| panic!("{sql}"));
            let syntax = parsed.root().function_syntax().unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(syntax.name, name);
            assert_eq!(syntax.arguments.len(), 1);
        }
        for sql in ["array_agg(x ORDER BY y)", "group_concat(x SEPARATOR ',')"] {
            for postgres in [true, false] {
                assert!(parse_call(sql, postgres).is_ok(), "{sql}");
            }
        }
        for sql in ["count(DISTINCT *)", "sum(*)", "row_number()", "rank() OVER"] {
            assert!(parse_call(sql, false).is_err(), "{sql}");
        }
        for sql in [
            "first_value(x) RESPECT NULLS OVER ()",
            "lag(x IGNORE NULLS, 2) OVER w",
            "nth_value(x, 2) FROM LAST OVER ()",
        ] {
            let parsed = parse_call(sql, false).unwrap_or_else(|_| panic!("{sql}"));
            assert!(parsed.root().function_syntax().unwrap().window.is_some(), "{sql}");
        }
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

    #[test]
    fn postgres_escape_continuations_and_scanners_stay_in_sync() {
        let pg = SqlMode {
            postgres: true,
            ansi_quotes: true,
            no_backslash_escapes: true,
            ..SqlMode::default()
        };
        let ok = parse(
            b"SELECT E'a'\n'\\n', E'\\xC3'--nospace\n '\\xA9', 'x'\n'y', 1 /*!99999 + 1 */, \
              U&'\\0061\\+01D11E', U&'!0061\\' UESCAPE E'!', U&'\\D834'\n'\\DD1E', \
              $tag$a;$$b$tag$, /* outer /* inner ; */ still outer */ 1--2\n, \
              1 AS U&\"\\0041\", 2 AS U&\"!0042\" UESCAPE '!' FROM (SELECT 1 AS c) t WHERE U&\"\\0074\".c = 1",
            SqlMode { postgres: true, ..SqlMode::default() },
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap();
        let items = crate::query::query_projection(ok.root());
        assert_eq!(items.len(), 11);
        assert_eq!(crate::query::projection_expression(&items[0]).literal().unwrap().text, b"a\n");
        assert_eq!(crate::query::projection_expression(&items[1]).literal().unwrap().text, "é".as_bytes());
        assert_eq!(crate::query::projection_expression(&items[2]).literal().unwrap().text, b"xy");
        assert_eq!(crate::query::projection_expression(&items[3]).literal().unwrap().integer, 1);
        assert_eq!(crate::query::projection_expression(&items[4]).literal().unwrap().text, "a𝄞".as_bytes());
        assert_eq!(crate::query::projection_expression(&items[5]).literal().unwrap().text, b"a\\");
        assert_eq!(crate::query::projection_expression(&items[6]).literal().unwrap().text, "𝄞".as_bytes());
        assert_eq!(crate::query::projection_expression(&items[7]).literal().unwrap().text, b"a;$$b");
        assert_eq!(crate::query::projection_expression(&items[8]).literal().unwrap().integer, 1);
        assert_eq!(crate::query::projection_alias(&items[9]).as_text(), b"A");
        assert_eq!(crate::query::projection_alias(&items[10]).as_text(), b"B");

        let plain_backslash = parse(
            b"SELECT 'a\\nb\\%\\_\\Z'",
            SqlMode { postgres: true, ..SqlMode::default() },
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap();
        assert_eq!(
            crate::query::projection_expression(&crate::query::query_projection(plain_backslash.root())[0])
                .literal()
                .unwrap()
                .text,
            b"a\\nb\\%\\_\\Z"
        );

        let default_comment = parse(
            b"SELECT 1--2",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap();
        assert!(crate::query::projection_expression(&crate::query::query_projection(default_comment.root())[0])
            .binary_expression()
            .is_some());

        for (bad, expected) in [
            (&b"SELECT 'a' 'b'"[..], ParseErrorKind::Syntax),
            (b"SELECT E'a' 'b'", ParseErrorKind::Syntax),
            (b"SELECT upper('a' 'b')", ParseErrorKind::Syntax),
            (b"SELECT upper(E'a' 'b')", ParseErrorKind::Syntax),
            (b"SELECT E'\\uD834'\n'\\uDD1E'", ParseErrorKind::Syntax),
            (b"SELECT E'\\uD834\\u0041'", ParseErrorKind::Syntax),
            (b"SELECT E'\\uD834\\u12'", ParseErrorKind::InvalidEscape),
            (b"SELECT E'abc\\'", ParseErrorKind::Syntax),
            (b"SELECT U&'abc", ParseErrorKind::Syntax),
            (b"SELECT $tag$abc", ParseErrorKind::Syntax),
            (b"SELECT 1 /* a /* b */", ParseErrorKind::Syntax),
            (b"SELECT U&'\\12'", ParseErrorKind::Syntax),
            (b"SELECT U&'a' UESCAPE '+'", ParseErrorKind::Syntax),
            (b"SELECT U&'a' UESCAPE 'ab'", ParseErrorKind::Syntax),
            (b"SELECT U&'a' UESCAPE U&'!'", ParseErrorKind::Syntax),
            (b"SELECT $bad", ParseErrorKind::Syntax),
            (b"SELECT \"\"", ParseErrorKind::Syntax),
            (b"SELECT 1 AS \"\"", ParseErrorKind::Syntax),
            (b"SELECT 1 AS U&\"\"", ParseErrorKind::Syntax),
            (b"SELECT `a`", ParseErrorKind::Syntax),
            (b"SELECT 123abc", ParseErrorKind::Syntax),
            (b"SELECT N'abc", ParseErrorKind::Syntax),
            (b"SELECT U&\"abc", ParseErrorKind::Syntax),
            (b"SELECT 1 -- \xff\n+ 2", ParseErrorKind::InvalidEncoding),
            (b"SELECT 1 /* \xff */ + 2", ParseErrorKind::InvalidEncoding),
            (b"SELECT \"\xff\"", ParseErrorKind::InvalidEncoding),
            (b"SELECT 1\0 + 2", ParseErrorKind::InvalidEncoding),
            (b"SELECT 1\0 ", ParseErrorKind::InvalidEncoding),
            (b"SELECT 1\0\0", ParseErrorKind::InvalidEncoding),
        ] {
            let err = parse(bad, pg, ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).err().unwrap();
            assert_eq!(err.kind, expected, "{}", String::from_utf8_lossy(bad));
        }
        assert!(parse(b"SELECT 1\0", pg, ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).is_ok());
        assert_eq!(crate::postgres_object_name("2"), Some((None, "2".into())));
        assert_eq!(crate::postgres_object_name("ns.2"), Some((Some("ns".into()), "2".into())));
        assert_eq!(crate::postgres_object_name("\"\""), None);
        assert!(parse(b"SELECT 'a' 'b', upper('a' 'b'), DATE \"2026-03-15\", `a`, 123abc, _utf8'x'", SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).is_ok());
        assert!(parse(b"SELECT 1\0 ", SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).is_ok());
        assert!(parse(b"SELECT 1\0", SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).is_ok());
        assert!(parse(b"SELECT 1::national character varying(5)", SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).is_err());
        let non_pg_dec = parse(b"SELECT 1::dec(5,2)", SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).unwrap();
        assert_eq!(crate::query::projection_expression(&crate::query::query_projection(non_pg_dec.root())[0]).named_cast().unwrap().2, "dec");
        let pg_dec = parse(b"SELECT 1::national character varying(5), 1::dec(5,2)", pg, ParseMode::Sql, StackBounds { low: 0, high: usize::MAX }).unwrap();
        assert_eq!(crate::query::projection_expression(&crate::query::query_projection(pg_dec.root())[1]).named_cast().unwrap().2, "numeric");
        assert_eq!(classify_statement(b"-- x\rSELECT 1", SqlMode::default()).kind, crate::StatementClass::Other);
        assert_eq!(classify_statement(b"-- x\rSELECT 1", pg).kind, crate::StatementClass::Select);
        let non_pg_eof_dash = crate::scan_sql(b"SELECT 1--", crate::ScanOptions {
            mode: SqlMode::default(),
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: false,
            preserve_case: true,
        });
        assert_eq!(non_pg_eof_dash.sql, b"SELECT ?--");

        let prefix = b"--nospace\n/* a /* b ; */ c */ SELECT 1";
        assert_eq!(classify_statement(prefix, pg).kind, crate::StatementClass::Select);

        let batch = b"SELECT E'\\'', U&'!003B' UESCAPE '!', $t$a;$$b$t$, DATE E'2026-03-15', $1 AS U&\"!0061\" UESCAPE '!' /* a /* ; */ b */;--c\nSELECT 1";
        let splits = crate::split_sql(batch, pg, false, StackBounds { low: 0, high: usize::MAX });
        assert!(!splits.failed);
        assert_eq!(splits.ends.len(), 2);
        let scan = crate::scan_sql(batch, crate::ScanOptions {
            mode: pg,
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: true,
            preserve_case: true,
        });
        assert!(scan.error.is_empty(), "{}", scan.error);
        assert_eq!(scan.sql, b"SELECT ?, ?, ?, ?, $1 AS U&\"!0061\" UESCAPE '!'");
        assert_eq!(scan.literals[3].kind, crate::LiteralKind::Date);

        let bad_utf8_split = crate::split_sql(b"SELECT 1; -- \xff\nSELECT 2", pg, false, StackBounds { low: 0, high: usize::MAX });
        assert!(bad_utf8_split.failed);
        assert_eq!(bad_utf8_split.error_kind, ParseErrorKind::InvalidEncoding);
        let bad_utf8_scan = crate::scan_sql(b"SELECT 1 -- \xff", crate::ScanOptions {
            mode: pg,
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: false,
            preserve_case: true,
        });
        assert!(!bad_utf8_scan.error.is_empty());

        for nul_input in [&b"SELECT 1\0 "[..], b"SELECT 1\0\0"] {
            let s = crate::split_sql(nul_input, pg, false, StackBounds { low: 0, high: usize::MAX });
            assert!(s.failed);
            assert_eq!(s.error_kind, ParseErrorKind::InvalidEncoding);
            let sc = crate::scan_sql(nul_input, crate::ScanOptions {
                mode: pg,
                parameterize: true,
                filter_hints: false,
                format: false,
                batch_statement: false,
                preserve_case: true,
            });
            assert!(!sc.error.is_empty());
        }
        assert!(!crate::split_sql(b"SELECT 1\0", pg, false, StackBounds { low: 0, high: usize::MAX }).failed);
        let cstr_scan = crate::scan_sql(b"SELECT 1\0", crate::ScanOptions {
            mode: pg,
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: false,
            preserve_case: true,
        });
        assert!(cstr_scan.error.is_empty());
        assert_eq!(cstr_scan.sql, b"SELECT ?");

        let qual_uident = b"SELECT t.U&\"!0061\" UESCAPE '!', s.t.U&\"!0062\" UESCAPE '!', U&\"!0073\" UESCAPE '!'.U&\"!0074\" UESCAPE '!'.U&\"!0063\" UESCAPE '!' FROM t";
        let qual_scan = crate::scan_sql(qual_uident, crate::ScanOptions {
            mode: pg,
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: false,
            preserve_case: true,
        });
        assert!(qual_scan.error.is_empty(), "{}", qual_scan.error);
        assert!(qual_scan.literals.is_empty());
        assert_eq!(qual_scan.sql, qual_uident);

        let date_ident_scan = crate::scan_sql(b"SELECT DATE \"2026-03-15\"", crate::ScanOptions {
            mode: pg,
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: false,
            preserve_case: true,
        });
        assert!(date_ident_scan.error.is_empty());
        assert!(date_ident_scan.literals.is_empty());
    }
}

fn stack_failure(offset: usize) -> ParseFailure {
    ParseFailure::at(ParseErrorKind::StackLimit, "parser stack limit exceeded", Span { start:offset,end:offset })
}

pub fn parse(sql: &[u8], mode: SqlMode, parse_mode: ParseMode, bounds: StackBounds) -> Result<Parsed, ParseFailure> {
    let budget = &Budget::new(bounds);
    budget.checkpoint(0).map_err(|_| stack_failure(0))?;
    if mode.postgres {
        let raw = sql.strip_suffix(&[0]).unwrap_or(sql);
        if let Some(offset) = crate::lex::postgres_utf8_error_offset(raw) {
            return Err(ParseFailure::at(
                ParseErrorKind::InvalidEncoding,
                "invalid byte sequence for encoding UTF8",
                Span { start: offset, end: offset },
            ));
        }
    }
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
    if let Some(failure) = diagnostics.lexical_failure() { return Err(failure); }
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
