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

/// A composite's system attributes may be named explicitly but do not
/// participate in expansion of its visible fields.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LocalName<'a> {
    Value(&'a str),
    Record(&'a str),
    Field(&'a str, &'a str),
    System(&'a str, &'a str),
}

impl LocalName<'_> {
    fn matches(self, name: &[u8], field: Option<&[u8]>) -> bool {
        match self {
            Self::Value(s) | Self::Record(s) => s.as_bytes() == name && field.is_none(),
            Self::Field(s, f) | Self::System(s, f) => s.as_bytes() == name && Some(f.as_bytes()) == field,
        }
    }
}

/// A qualified name resolved to a local record, but its layout has
/// no such field. It must not fall through to a SQL relation alias.
#[derive(Debug)]
pub struct MissingRecordField {
    pub record: String,
    pub field: String,
}

pub struct Parsed {
    root: Node,
    expanded_sql: Vec<u8>,
    source_prefix: usize,
    parameters: Parameters,
    truncated: Vec<(usize, String)>,
    precision_warnings: Vec<String>,
    pl: bool,
}

struct Parameters {
    count: usize,
    ordinal: bool,
    named: bool,
}

impl Parsed {
    pub fn take_current_of(&mut self) -> Option<String> {
        let write = if self.root.kind == Kind::Returning {
            self.root.children.first_mut()?
        } else {
            &mut self.root
        };
        if !matches!(write.kind, Kind::Update | Kind::Delete) {
            return None;
        }
        let index = write.children.iter().position(|node| {
            node.kind == Kind::Where && matches!(node.children.as_slice(), [expr] if expr.kind == Kind::PgCurrentOf)
        })?;
        let condition = write.children.remove(index);
        Some(String::from_utf8_lossy(condition.children[0].as_text()).into_owned())
    }

    /// Restrict an inline SQL function to one projection. Positional
    /// parameters and named arguments then share the same binding scope.
    pub fn sql_function_body(&mut self, names: &[String]) -> Option<&Node> {
        let mut fields = self.sql_function_projection(names)?;
        (fields.len() == 1).then(|| fields.next()).flatten()
    }

    /// Return positional result fields of a single, source-free SELECT.
    pub fn sql_function_projection(&mut self, names: &[String]) -> Option<impl ExactSizeIterator<Item = &Node>> {
        fn rewrite(node: &mut Node, names: &[String]) -> Option<()> {
            if node.kind == Kind::Parameter {
                if !node.as_text().starts_with(b"$") { return None; }
                let name = crate::node::Name {
                    text: names.get(node.value as usize)?.clone(),
                    quoted: true, start: node.start, end: node.end,
                };
                *node = Node::column(vec![name], false, node.start, node.end).ok()?;
            } else if node.kind == Kind::Column && node.children.len() == 2
                && names.iter().any(|name| name.as_bytes() == node.children[0].as_text())
            {
                // There is no FROM namespace in a scalar SQL body. A
                // qualified argument reference selects a composite field.
                let field = node.children.pop()?;
                let value = Node::new(Kind::Column, std::mem::take(&mut node.children))
                    .expression(node.start, field.start).ok()?;
                *node = Node::new(Kind::FieldSelect, vec![value, field])
                    .expression(node.start, node.end).ok()?;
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
        Some(crate::query::query_projection(&self.root).iter().map(crate::query::projection_expression))
    }

    /// Turn references to local variables into bind slots. Values never
    /// become SQL source, even when a variable contains a quoted command.
    pub fn bind_locals(&mut self, names: &[LocalName<'_>]) -> Result<Vec<usize>, MissingRecordField> {
        fn parameter(node: &mut Node, slot: usize, used: &mut Vec<usize>) {
            let index = used.iter().position(|&i| i == slot).unwrap_or_else(|| {
                used.push(slot);
                used.len() - 1
            });
            node.kind = Kind::Parameter;
            node.children.clear();
            node.value = index as u64;
            node.text = format!("${}", index + 1).into();
        }
        fn reference(node: &Node) -> Option<(&[u8], Option<&[u8]>)> {
            let (name, field) = if node.kind == Kind::Parameter {
                (node.as_text(), None)
            } else if node.kind == Kind::FieldSelect && node.children[0].kind == Kind::Parameter {
                (node.children[0].as_text(), Some(node.children[1].as_text()))
            } else {
                match node.column_path().or_else(|| node.wildcard_path())? {
                    [name] => (name.as_text(), None),
                    [record, field] => (record.as_text(), Some(field.as_text())),
                    _ => return None,
                }
            };
            Some((name, field))
        }
        fn bind(node: &mut Node, names: &[LocalName<'_>], used: &mut Vec<usize>) -> Result<(), MissingRecordField> {
            if let Some((name, field)) = reference(node) {
                if let Some(slot) = names.iter().position(|local| local.matches(name, field)) {
                    parameter(node, slot, used);
                    return Ok(());
                }
                if let Some(field) = field {
                    if names.iter().any(|local| matches!(local,
                        LocalName::Record(record) | LocalName::Field(record, _) if record.as_bytes() == name))
                    {
                        return Err(MissingRecordField {
                            record: String::from_utf8_lossy(name).into_owned(),
                            field: String::from_utf8_lossy(field).into_owned(),
                        });
                    }
                }
            }
            // ROW(r.*) is a list of independent fields. In a scalar
            // expression r.* denotes the whole composite instead.
            if matches!(node.kind, Kind::ExprList | Kind::ValueVector)
                && node.children.iter().any(|child| child.wildcard_path().is_some()) {
                for mut child in std::mem::take(&mut node.children) {
                    if let Some([row]) = child.wildcard_path() {
                        let name = row.as_text();
                        if names.iter().any(|n| matches!(n, LocalName::Record(s) | LocalName::Field(s, _) if s.as_bytes() == name)) {
                            for (slot, local) in names.iter().enumerate() {
                                if matches!(local, LocalName::Field(s, _) if s.as_bytes() == name) {
                                    let mut field = Node::new(Kind::Parameter, vec![]).at(child.start, child.end);
                                    parameter(&mut field, slot, used);
                                    node.children.push(field);
                                }
                            }
                            continue;
                        }
                    }
                    bind(&mut child, names, used)?;
                    node.children.push(child);
                }
            } else {
                for (index, child) in node.children.iter_mut().enumerate() {
                    // INSERT columns and SET destinations name table fields.
                    // Only an array subscript within a destination is SQL.
                    if node.kind == Kind::InsertColumns || (node.kind == Kind::Assignment && index == 0) {
                        if child.kind == Kind::ArrayTarget {
                            for key in &mut child.children[1..] {
                                if key.kind != Kind::Ident { bind(key, names, used)?; }
                            }
                        }
                    } else {
                        bind(child, names, used)?;
                    }
                }
            }
            Ok(())
        }
        let mut used = Vec::new();
        bind(&mut self.root, names, &mut used)?;
        self.parameters.count = used.len();
        self.parameters.ordinal = !used.is_empty();
        Ok(used)
    }

    /// Expand qualified wildcards only in lists that consume separate fields.
    /// Preserve the column path for the usual parameter conflict checks.
    pub fn expand_record_stars(&mut self, mut fields: impl FnMut(&str) -> Option<Vec<String>>) {
        let mut pending = vec![&mut self.root];
        while let Some(node) = pending.pop() {
            if matches!(node.kind, Kind::ExprList | Kind::ValueVector)
                && node.children.iter().any(|item| item.wildcard_path().is_some())
            {
                for child in std::mem::take(&mut node.children) {
                    if let Some([row]) = child.wildcard_path() {
                        if let Some(names) = std::str::from_utf8(row.as_text()).ok().and_then(&mut fields) {
                            for name in names {
                                let field = Node::new(Kind::Ident, vec![]).text(name.into())
                                    .value(1).at(child.start, child.end);
                                let qualifier = Node::new(Kind::Ident, vec![]).text(row.text.as_str().to_owned())
                                    .value(row.value).at(row.start, row.end);
                                node.children.push(Node::new(Kind::Column, vec![qualifier, field])
                                    .at(child.start, child.end));
                            }
                            continue;
                        }
                    }
                    node.children.push(child);
                }
            }
            pending.extend(node.children.iter_mut());
        }
    }

    /// Turn external references into bind slots. Values never
    /// become SQL source, even when a variable contains a quoted command.
    pub fn bind_external_parameters<T: PartialEq>(
        &mut self,
        mode: crate::NameConflict<'_>,
        mut lookup: impl FnMut(&[&str]) -> Option<T>,
    ) -> Result<Vec<T>, (String, usize)> {
        fn bind<T: PartialEq>(
            node: &mut Node,
            mode: crate::NameConflict<'_>,
            lookup: &mut impl FnMut(&[&str]) -> Option<T>,
            used: &mut Vec<T>,
            sort_key: bool,
        ) -> Result<(), (String, usize)> {
            let Some(slot) = external(node, lookup) else {
                if node.kind == Kind::Parameter {
                    return Err((String::from_utf8_lossy(node.as_text()).into_owned(), node.start));
                }
                for (index, child) in node.children.iter_mut().enumerate() {
                    match (node.kind, index) {
                        (Kind::InsertColumns, _) | (Kind::Assignment, 0)
                            if child.kind != Kind::ArrayTarget => continue,
                        (Kind::ArrayTarget, 0) => continue,
                        _ => {}
                    }
                    bind(child, mode, lookup, used, node.kind == Kind::SortKey && index == 0)?;
                }
                return Ok(());
            };
            let index = used.iter().position(|i| *i == slot).unwrap_or_else(|| {
                used.push(slot);
                used.len() - 1
            });
            let mut parameter = Node::new(Kind::Parameter, Vec::new()).value(index as u64);
            parameter.text = format!("${}", index + 1).into();
            parameter.start = node.start;
            parameter.end = node.end;
            if node.column_path().is_some_and(|path| {
                mode != crate::NameConflict::PreferParameter || (sort_key && path.len() == 1)
            }) {
                let column = std::mem::replace(node, Node::new(Kind::Missing, Vec::new()));
                *node = Node::parameter_candidate(column, parameter, mode);
            } else {
                *node = parameter;
            }
            Ok(())
        }

        fn external<T>(
            node: &Node,
            lookup: &mut impl FnMut(&[&str]) -> Option<T>,
        ) -> Option<T> {
            if node.kind == Kind::Parameter && node.as_text().starts_with(b"$") {
                return lookup(&[std::str::from_utf8(node.as_text()).ok()?]);
            }
            let path = node.column_path()?;
            let mut parts = [""; 3];
            let parts = parts.get_mut(..path.len())?;
            for (part, node) in parts.iter_mut().zip(path) {
                *part = std::str::from_utf8(node.as_text()).ok()?;
            }
            lookup(parts)
        }

        let mut used = Vec::new();
        if matches!(
            self.root.kind,
            Kind::Select | Kind::Returning | Kind::Insert | Kind::Update | Kind::Delete | Kind::Merge | Kind::Explain
        ) {
            bind(&mut self.root, mode, &mut lookup, &mut used, false)?;
        }
        self.parameters.count = used.len();
        self.parameters.ordinal = !used.is_empty();
        Ok(used)
    }

    pub fn root(&self) -> &Node { &self.root }
    pub fn expanded_sql(&self) -> &[u8] { &self.expanded_sql }
    pub fn original_span(&self, node: &Node) -> crate::ast::Span {
        crate::ast::Span {
            start: node.start.saturating_sub(self.source_prefix),
            end: node.end.saturating_sub(self.source_prefix),
        }
    }
    pub fn truncated_identifiers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.truncated.iter().map(|(_, name)| (name.as_str(), sql_types::postgres::identifier::clip(name, 0)))
    }
    pub fn precision_warnings(&self) -> &[String] { &self.precision_warnings }
    pub fn parameters(&self) -> usize { self.parameters.count }
    pub fn first_unbound_parameter(&self, supplied: usize) -> Option<(usize, usize)> {
        let mut pending = vec![&self.root];
        let mut first = None;
        while let Some(node) = pending.pop() {
            if node.kind == Kind::Parameter && node.value as usize >= supplied
                && first.is_none_or(|(_, offset)| node.start < offset)
            {
                first = Some((node.value as usize + 1, node.start));
            }
            pending.extend(&node.children);
        }
        first
    }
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
    fn pl_parameters_share_slots_and_reject_unknown_ordinals() {
        let statement = |sql: &[u8]| parse(
            sql, SqlMode { postgres: true, ..Default::default() },
            ParseMode::Sql, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let lookup = |path: &[&str]| match path {
            ["$2" | "v"] | ["f", "v"] => Some(7),
            ["b", "v"] => Some(3),
            ["b", "r", "v"] => Some(8),
            _ => None,
        };
        let mut query = statement(b"SELECT $2, v, f.v, b.v, t.v, b.r.v FROM t");
        assert_eq!(query.bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap(), [7, 3, 8]);
        assert_eq!(query.parameters(), 3);
        for sql in [b"INSERT INTO t(v) VALUES (1)".as_slice(), b"UPDATE t SET v = 1"] {
            assert!(statement(sql).bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap().is_empty());
        }
        assert_eq!(statement(b"UPDATE t SET v[b.v] = v").bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap(), [3, 7]);
        assert_eq!(statement(b"SELECT v,$1").bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap_err(), ("$1".into(), 9));
    }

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
        for (postgres, expected) in [(true, crate::BinaryOperator::Power), (false, BitXor)] {
            let parsed = expression("2 ^ 3", postgres).unwrap();
            assert_eq!(parsed.root().binary_expression().unwrap().0, expected);
        }
        for (sql, expected) in [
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
        let parsed = statement(sql, postgres).unwrap();
        let update = parsed.root().as_update().unwrap();
        assert!(update.filter().is_some(), "WHERE must not be discarded");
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
    let mut truncated = Vec::new();
    let mut precision_warnings = Vec::new();
    let parameters = prepare_tokens(&mut root, mode.postgres, &mut truncated, &mut precision_warnings)?;
    truncated.sort_unstable_by_key(|t| t.0);
    truncated.dedup();
    Ok(Parsed { root, expanded_sql, source_prefix, parameters, truncated, precision_warnings, pl })
}

// Normalize SQL clock keywords once, before binding. Even an empty scan
// reports an excessive precision, and a scan of many rows reports it once.
fn clock_precision(node: &mut Node, warnings: &mut Vec<String>) {
    let [name, args] = node.children.as_mut_slice() else { return };
    if name.kind != Kind::CallName || args.kind != Kind::CallArguments { return; }
    let ([name], [p]) = (name.children.as_slice(), args.children.as_mut_slice()) else { return };
    if name.value != 0 || p.kind != Kind::Int || p.value <= 6 { return; }
    let (ty, zone) = match (node.kind, name.text.as_str()) {
        (Kind::CurrentTimestamp, "localtimestamp") => ("TIMESTAMP", ""),
        (Kind::CurrentTimestamp, "current_timestamp") => ("TIMESTAMP", " WITH TIME ZONE"),
        (Kind::Function, "localtime") => ("TIME", ""),
        (Kind::Function, "current_time") => ("TIME", " WITH TIME ZONE"),
        _ => return,
    };
    warnings.push(format!("{ty}({}){zone} precision reduced to maximum allowed, 6", p.value));
    p.value = 6;
    p.text = "6".into();
}

fn prepare_tokens(
    node: &mut Node, postgres: bool, truncated: &mut Vec<(usize, String)>, precision_warnings: &mut Vec<String>,
) -> Result<Parameters, ParseFailure> {
    let view = node.kind == Kind::CreateView;
    let mut bindings = Parameters { count: 0, ordinal: false, named: false };
    let mut names: Vec<(String, usize)> = Vec::new();
    let mut parameters = Vec::new();
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        // select_statement already transformed a top-level destination to CTAS.
        if node.kind == Kind::PgIntoTable {
            let reason = if view { "views must not contain SELECT INTO" } else { "SELECT ... INTO is not allowed here" };
            return Err(ParseFailure::at(ParseErrorKind::Syntax, reason, node.span()));
        }
        if postgres && matches!(node.kind, Kind::CurrentTimestamp | Kind::Function) {
            clock_precision(node, precision_warnings);
        }
        if postgres && node.kind == Kind::Ident && node.as_text().len() > 63 {
            if let Ok(name) = std::str::from_utf8(node.as_text()) {
                let clipped = sql_types::postgres::identifier::clip(name, 0).to_owned();
                truncated.push((node.start, name.to_owned()));
                node.text = match &node.text {
                    crate::node::NodeText::Text(_) => clipped.into(),
                    crate::node::NodeText::Bytes(_) => crate::node::NodeText::Bytes(clipped.into_bytes()),
                };
            }
        }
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
        return Ok(bindings);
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
    Ok(bindings)
}
