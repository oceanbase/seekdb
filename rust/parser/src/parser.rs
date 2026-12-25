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

use crate::{grammar, node::{Kind, Node}, prefix::normalized_sql_length, ParseMode, SqlMode};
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
    parameters: usize,
    truncated: Vec<(usize, String)>,
    precision_warnings: Vec<String>,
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
                    if let Some([row]) = star_target(&child).wildcard_path() {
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
        self.parameters = used.len();
        Ok(used)
    }

    /// Expand qualified wildcards only in lists that consume separate fields.
    /// Preserve the column path for the usual parameter conflict checks.
    pub fn routine_record_arguments(&mut self, routine: &str, records: &[(String, Vec<String>)]) {
        fn rewrite(node: &mut Node, routine: &str, records: &[(String, Vec<String>)]) {
            let lookup = |node: &Node| {
                let path = node.wildcard_path()?;
                let arg = match path {
                    [arg] => arg,
                    [owner, arg] if owner.as_text() == routine.as_bytes() => arg,
                    _ => return None,
                };
                records.iter().find(|(n, _)| n.as_bytes() == arg.as_text())
            };
            let column = |name: &str, start, end| {
                let id = Node::new(Kind::Ident, vec![])
                    .text(name.to_owned().into())
                    .value(1)
                    .at(start, end);
                Node::new(Kind::Column, vec![id]).at(start, end)
            };
            if let Some((name, _)) = lookup(node) {
                *node = column(name, node.start, node.end);
                return;
            }
            if matches!(node.kind, Kind::ValueVector | Kind::ProjectList) {
                for child in std::mem::take(&mut node.children) {
                    if let Some((name, fields)) = lookup(star_target(&child)) {
                        for field in fields {
                            let value = column(name, child.start, child.end);
                            let field = Node::new(Kind::Ident, vec![])
                                .text(field.clone())
                                .value(1)
                                .at(child.start, child.end);
                            let field = Node::new(Kind::FieldSelect, vec![value, field])
                                .at(child.start, child.end);
                            node.children.push(star_field(&child, field));
                        }
                    } else {
                        node.children.push(child);
                    }
                }
            }
            for child in &mut node.children {
                rewrite(child, routine, records);
            }
        }
        rewrite(&mut self.root, routine, records);
    }

    pub fn expand_record_stars(&mut self, mut fields: impl FnMut(&str) -> Option<Vec<String>>) {
        let mut pending = vec![&mut self.root];
        while let Some(node) = pending.pop() {
            if let Some([row]) = node.wildcard_path() {
                if std::str::from_utf8(row.as_text())
                    .ok()
                    .and_then(&mut fields)
                    .is_some()
                {
                    let qualifier = Node::new(Kind::Ident, vec![])
                        .text(row.text.as_str().to_owned())
                        .value(row.value)
                        .at(row.start, row.end);
                    *node = Node::new(Kind::Column, vec![qualifier]).at(node.start, node.end);
                    continue;
                }
            }
            if matches!(node.kind, Kind::ExprList | Kind::ValueVector | Kind::ProjectList)
                && node.children.iter().any(|item| star_target(item).wildcard_path().is_some())
            {
                for child in std::mem::take(&mut node.children) {
                    if let Some([row]) = star_target(&child).wildcard_path() {
                        if let Some(names) = std::str::from_utf8(row.as_text()).ok().and_then(&mut fields) {
                            for name in names {
                                let field = Node::new(Kind::Ident, vec![])
                                    .text(name)
                                    .value(1)
                                    .at(child.start, child.end);
                                let qualifier = Node::new(Kind::Ident, vec![])
                                    .text(row.text.as_str().to_owned())
                                    .value(row.value)
                                    .at(row.start, row.end);
                                let field = Node::new(Kind::Column, vec![qualifier, field])
                                    .at(child.start, child.end);
                                node.children.push(star_field(&child, field));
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
            | Kind::PgCall | Kind::PgDeclareCursor
        ) {
            bind(&mut self.root, mode, &mut lookup, &mut used, false)?;
        }
        self.parameters = used.len();
        Ok(used)
    }

    pub fn root(&self) -> &Node { &self.root }
    pub fn truncated_identifiers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.truncated.iter().map(|(_, name)| (name.as_str(), sql_types::postgres::identifier::clip(name, 0)))
    }
    pub fn precision_warnings(&self) -> &[String] { &self.precision_warnings }
    pub fn parameters(&self) -> usize { self.parameters }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_explain(sql: &str) -> Parsed {
        parse(
            sql.as_bytes(),
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("failed to parse {sql}"))
    }

    #[test]
    fn postgres_explain_defaults_follow_the_final_format() {
        use crate::query::{ExplainFormat, PgExplainOptions};
        let options = |sql| {
            parse_explain(sql)
                .root()
                .explained_select()
                .unwrap()
                .1
        };
        let text = PgExplainOptions {
            costs: true,
            ..Default::default()
        };
        let analyzed = PgExplainOptions {
            analyze: true,
            buffers: true,
            timing: true,
            summary: true,
            ..text
        };
        assert_eq!(options("EXPLAIN SELECT 1"), ExplainFormat::Postgres(text));
        assert_eq!(
            options("EXPLAIN VERBOSE SELECT 1"),
            ExplainFormat::Postgres(PgExplainOptions {
                verbose: true,
                ..text
            })
        );
        assert_eq!(
            options("EXPLAIN ANALYZE SELECT 1"),
            ExplainFormat::Postgres(analyzed)
        );
        assert_eq!(
            options("EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF) SELECT 1"),
            ExplainFormat::Postgres(PgExplainOptions {
                costs: false,
                buffers: false,
                ..analyzed
            })
        );
        assert_eq!(
            options("EXPLAIN (COSTS OFF, COSTS ON, BUFFERS) DELETE FROM t"),
            ExplainFormat::Postgres(PgExplainOptions {
                buffers: true,
                ..text
            })
        );
        let json = PgExplainOptions {
            output: crate::query::PgExplainOutput::Json,
            analyze: true,
            ..Default::default()
        };
        assert_eq!(
            options("EXPLAIN (FORMAT TEXT, ANALYZE, FORMAT JSON) SELECT 1"),
            ExplainFormat::Postgres(json)
        );
        let unsupported = parse_explain("EXPLAIN (ANALYZE, FORMAT JSON, COSTS ON) SELECT 1");
        assert!(matches!(
            unsupported.root().explain_option_error(),
            Some(crate::query::ExplainOptionError::UnsupportedFormat)
        ));
        assert_eq!(
            options("EXPLAIN (ANALYZE, FORMAT JSON, COSTS ON, COSTS OFF) SELECT 1"),
            ExplainFormat::Postgres(json)
        );
        assert_eq!(
            options("EXPLAIN (FORMAT JSON, COSTS ON, FORMAT TEXT) SELECT 1"),
            ExplainFormat::Postgres(text)
        );
    }

    #[test]
    fn postgres_explain_serialization_and_io() {
        use crate::query::{ExplainFormat, PgExplainOutput, PgSerialize};
        fn options(sql: &str) -> crate::query::PgExplainOptions {
            let parsed = parse_explain(sql);
            assert!(parsed.root().explain_option_error().is_none(), "{sql}");
            let (_, ExplainFormat::Postgres(options)) = parsed.root().explained_select().unwrap()
            else {
                panic!("{sql}")
            };
            options
        }
        let yaml = options("EXPLAIN (ANALYZE, SERIALIZE, BUFFERS, IO, FORMAT YAML) SELECT 1");
        assert_eq!(yaml.output, PgExplainOutput::Yaml);
        assert_eq!(yaml.serialize, Some(PgSerialize::Text));
        assert!(yaml.io && yaml.buffers && yaml.timing && yaml.summary);
        let binary = options("EXPLAIN (ANALYZE, SERIALIZE TEXT, SERIALIZE BINARY, TIMING OFF, FORMAT JSON) SELECT 1");
        assert_eq!(binary.serialize, Some(PgSerialize::Binary));
        assert!(binary.costs && binary.buffers && binary.summary && !binary.timing && !binary.io);
        for value in ["ON", "TRUE", "1", "+01", "0x01", "'TrUe'"] {
            let json = options(&format!("EXPLAIN (ANALYZE, FORMAT JSON, IO {value}) SELECT 1"));
            assert!(json.io && json.timing && json.summary && json.buffers && json.costs);
        }
        for value in ["NONE", "OFF"] {
            let off = options(&format!("EXPLAIN (SERIALIZE, SERIALIZE {value}, IO, IO 0) SELECT 1"));
            assert_eq!(off, options("EXPLAIN SELECT 1"));
        }
        let creation = parse_explain(
            "EXPLAIN (ANALYZE, BUFFERS OFF, SERIALIZE) CREATE TEMP TABLE t AS SELECT 1 AS i",
        );
        let (_, options) = creation.root().explained_creation().unwrap();
        assert_eq!(options.serialize, Some(PgSerialize::Text));
        assert!(!options.buffers);
    }

    #[test]
    fn postgres_explain_reports_invalid_arguments_before_option_conflicts() {
        use crate::query::ExplainOptionError;
        for value in ["ON", "TRUE", "FALSE", "1", "0", "'TEXT'"] {
            let sql = format!("EXPLAIN (SERIALIZE {value}, SERIALIZE OFF, IO) SELECT 1");
            let parsed = parse_explain(&sql);
            assert!(matches!(
                parsed.root().explain_option_error(),
                Some(ExplainOptionError::InvalidSerialize { offset: 9, .. })
            ));
        }
        for value in ["'1'", "yes", "2", "-1"] {
            let sql = format!("EXPLAIN (IO {value}, IO OFF, SERIALIZE bogus) SELECT 1");
            let parsed = parse_explain(&sql);
            assert!(matches!(
                parsed.root().explain_option_error(),
                Some(ExplainOptionError::InvalidIo)
            ));
        }
        let io = parse_explain("EXPLAIN (SERIALIZE, IO) EXECUTE p");
        assert!(matches!(
            io.root().explain_option_error(),
            Some(ExplainOptionError::IoRequiresAnalyze)
        ));
        let serialize = parse_explain("EXPLAIN (SERIALIZE BINARY, IO FALSE) SELECT 1");
        assert!(matches!(
            serialize.root().explain_option_error(),
            Some(ExplainOptionError::SerializeRequiresAnalyze)
        ));
    }

    #[test]
    fn postgres_explain_normalizes_options_before_dispatch() {
        use crate::query::{ExplainFormat, ExplainOptionError};
        let cursor = parse_explain(
            "EXPLAIN ANALYZE VERBOSE DECLARE c CURSOR FOR SELECT 1",
        );
        let (target, ExplainFormat::Postgres(options)) = cursor.root().explained_select().unwrap()
        else {
            panic!()
        };
        assert_eq!(target.kind(), Kind::PgDeclareCursor);
        assert!(options.analyze && options.verbose && options.buffers && options.costs);
        let creation = parse_explain(
            "EXPLAIN ANALYZE VERBOSE CREATE TABLE t AS SELECT 1 AS i",
        );
        assert_eq!(creation.root().explained_creation().unwrap().1, options);
        let execution = parse_explain("EXPLAIN (VERBOSE, ANALYZE) EXECUTE p(1)");
        assert_eq!(execution.root().explained_execution().unwrap().1, options);
        let bare = parse_explain("EXPLAIN EXECUTE p");
        assert!(bare.root().explained_execution().unwrap().1.costs);
        let invalid = parse_explain("EXPLAIN (FORMAT bogus) DECLARE c CURSOR FOR SELECT 1");
        assert!(matches!(
            invalid.root().explain_option_error(),
            Some(ExplainOptionError::InvalidFormat { .. })
        ));
        let yaml = parse_explain("EXPLAIN (FORMAT YAML) EXECUTE p");
        let display = yaml.root().explained_execution().unwrap().1;
        assert_eq!(display.output, crate::query::PgExplainOutput::Yaml);
        assert!(display.costs);
        let unsupported = parse_explain("EXPLAIN (FORMAT XML) EXECUTE p");
        assert!(matches!(
            unsupported.root().explain_option_error(),
            Some(ExplainOptionError::UnsupportedFormat)
        ));
        let invalid = parse_explain("EXPLAIN (GENERIC_PLAN, ANALYZE) SELECT $1");
        assert!(matches!(
            invalid.root().explain_option_error(),
            Some(ExplainOptionError::AnalyzeGenericPlan)
        ));
        let valid = parse_explain("EXPLAIN (GENERIC_PLAN, ANALYZE, GENERIC_PLAN FALSE) SELECT 1");
        assert!(valid.root().explain_option_error().is_none());
        let timing = parse_explain("EXPLAIN (TIMING) CREATE TABLE t AS SELECT 1 AS i");
        assert!(matches!(
            timing.root().explain_option_error(),
            Some(ExplainOptionError::TimingRequiresAnalyze)
        ));
    }

    #[test]
    fn pl_parameters_share_slots_and_reject_unknown_ordinals() {
        let statement = |sql: &[u8]| parse(
            sql, SqlMode::default(),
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
        for sql in [b"CALL log_entry(v)".as_slice(), b"DECLARE c CURSOR FOR SELECT $2"] {
            assert_eq!(statement(sql).bind_external_parameters(crate::NameConflict::PreferColumn, lookup).unwrap(), [7]);
        }
        for sql in [b"INSERT INTO t(v) VALUES (1)".as_slice(), b"UPDATE t SET v = 1"] {
            assert!(statement(sql).bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap().is_empty());
        }
        assert_eq!(statement(b"UPDATE t SET v[b.v] = v").bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap(), [3, 7]);
        assert_eq!(statement(b"SELECT v,$1").bind_external_parameters(crate::NameConflict::PreferParameter, lookup).unwrap_err(), ("$1".into(), 9));
    }

    #[test]
    fn reject_legacy_sql_forms() {
        let bounds = || StackBounds { low: 0, high: usize::MAX };
        for sql in [
            "SELECT @@version", "SET @value = 1", "SET @@session.autocommit=0",
            "SET GLOBAL statement_timeout = 1", "SET SESSION TRANSACTION READ ONLY",
            "SHOW VARIABLES LIKE 'version'", "SHOW GLOBAL VARIABLES", "USE app",
            "SELECT `column` FROM t", "SELECT ?", "SELECT 1 LIMIT 0, 2",
            "SELECT 1 INTO @v", "SELECT 1 INTO OUTFILE 'f'", "SELECT 1 INTO DUMPFILE 'f'",
            "LOAD DATA LOCAL INFILE 'f' INTO TABLE t", "LOAD DATA INFILE 'f' INTO TABLE t",
            "SELECT * FROM t FORCE INDEX (i)",
            "SELECT * FROM t AS OF SNAPSHOT 1", "SELECT * FROM t SAMPLE(25) SEED(1)",
            "SELECT * FROM t LOCK IN SHARE MODE", "SELECT * FROM t FOR UPDATE WAIT 1",
            "SELECT SQL_CALC_FOUND_ROWS DISTINCT id FROM t",
            "SELECT * FROM TABLE(GENERATOR(2))", "SELECT * FROM {oj a JOIN b ON true}",
            "SELECT [1,2]", "SELECT * FROM UNNEST([1,2])", "SELECT ARRAY(1,2)",
            "SELECT ARRAY_MAP(x -> x + 1, [1,2])", "SELECT id FROM t ORDER BY id APPROX LIMIT 1",
            "SELECT 'a' SOUNDS LIKE 'abc'", "SELECT 1 MEMBER OF ('[1]')",
            "CREATE TABLE t(v text CHUNK 8)", "SELECT JSON_QUERY('{}', '$' PRETTY)",
            "SELECT JSON_QUERY('{}', '$' DOT ON MISMATCH)", "SELECT JSON_VALUE('{}', '$' TRUNCATE)",
            "SELECT MATCH(body) AGAINST ('term') FROM t", "CREATE FULLTEXT INDEX i ON t(body)",
            "CREATE SPATIAL INDEX i ON t(g)", "CREATE VECTOR INDEX i ON t(v)",
            "INSERT IGNORE INTO t VALUES(1)", "REPLACE INTO t VALUES(1)", "INSERT INTO t SET x=1",
            "INSERT INTO t VALUES(1) ON DUPLICATE KEY UPDATE x=VALUES(x)",
            "INSERT INTO t SELECT x FROM u ON DUPLICATE KEY UPDATE x=u.x",
            "UPDATE t SET id=2 LIMIT 1", "UPDATE t JOIN s ON t.id=s.id SET t.x=s.x",
            "DELETE FROM t ORDER BY id LIMIT 2", "DELETE t FROM t JOIN s ON t.id=s.id",
            "CREATE DATABASE IF NOT EXISTS db", "DROP INDEX i ON t",
            "DROP TEMPORARY TABLE t", "DROP TABLES t", "ALTER TABLE t DROP FOREIGN KEY f",
            "ALTER TABLE t DROP CHECK c", "ALTER TABLE t ALTER CHECK c NOT ENFORCED",
            "CREATE TABLE t(id int, PRIMARY KEY k(id))",
            "CREATE TABLE t(id int, FOREIGN KEY k(id) REFERENCES u(id))",
            "CREATE TABLE t(id INT AUTO_INCREMENT)", "CREATE TABLE t(id INT UNSIGNED)",
            "CREATE TABLE t(id INT ZEROFILL)", "CREATE TABLE t(id INT) ENGINE=InnoDB",
            "CREATE TABLE t(s TEXT CHARACTER SET utf8)", "ALTER TABLE t MODIFY x int",
            "ALTER TABLE t CHANGE x y int", "OPTIMIZE TABLE t", "RENAME TABLE t TO u",
            "SELECT CONVERT('abc' USING utf8)", "SELECT 1 <=> 2", "VALUES ROW(1)", "SELECT 1 MINUS SELECT 2", "EXPLAIN EXTENDED SELECT 1",
            "PREPARE p FROM 'select 1'", "EXECUTE p USING @v", "KILL QUERY 42",
        ] {
            let error = parse(sql.as_bytes(), SqlMode::default(), ParseMode::Sql, bounds())
                .err().unwrap_or_else(|| panic!("accepted {sql}"));
            assert_eq!(error.kind, ParseErrorKind::Syntax, "{sql}");
        }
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
        use crate::BinaryOperator::{Power, Modulo};
        let expression = |sql: &str| parse(
            sql.as_bytes(), SqlMode::default(),
            ParseMode::Expression, StackBounds { low: 0, high: usize::MAX },
        );
        let power = expression("2 ^ 3").unwrap();
        assert_eq!(power.root().binary_expression().unwrap().0, Power);
        for sql in ["5 DIV 2", "5 mod 2", "true XoR false"] {
            let error = expression(sql).err().expect(sql);
            assert_eq!(error.kind, ParseErrorKind::Syntax, "{sql}");
            assert_eq!(error.diagnostic.span.start, sql.find(' ').unwrap() + 1, "{sql}");
        }
        let modulo = expression("MOD(5, 2)").unwrap();
        let call = modulo.root().function_syntax().unwrap();
        assert_eq!(call.name, "mod");
        assert_eq!(call.arguments.len(), 2);
        let remainder = expression("5 % 2").unwrap();
        assert_eq!(remainder.root().binary_expression().unwrap().0, Modulo);
    }

    #[test]
    fn postgres_does_not_treat_hash_as_a_comment() {
        let sql = b"UPDATE t SET n = 1 # 2 WHERE id = 3";
        let postgres = SqlMode::default();
        let statement = |sql: &[u8], mode| {
            parse(sql, mode, ParseMode::Sql, StackBounds { low: 0, high: usize::MAX })
        };
        let parsed = statement(sql, postgres).unwrap();
        let update = parsed.root().as_update().unwrap();
        assert!(update.filter().is_some(), "WHERE must not be discarded");
        assert!(statement(b"SELECT 1 # comment", SqlMode::default()).is_ok());
        let prefix = b"# comment\nSELECT 1";
        assert!(statement(prefix, postgres).is_err());
        assert!(statement(b"SELECT '# ^ DIV MOD XOR' /* # */ -- #", postgres).is_ok());
    }

    #[test]
    fn convert_using_is_distinct_from_ordinary_calls_and_casts() {
        let expression = |sql: &str| parse(
            sql.as_bytes(), SqlMode::default(),
            ParseMode::Expression, StackBounds { low: 0, high: usize::MAX },
        );
        for sql in ["CONVERT('abc' USING utf8)", "convert('abc' USING 'utf8')"] {
            assert!(expression(sql).is_err(), "{sql}");
        }
        for sql in [r#""convert"('abc', 'utf8')"#, "s.convert('abc', 'utf8')", "convert('abc', char)"] {
            let parsed = expression(sql).unwrap();
            assert!(parsed.root().convert_charset().is_none(), "{sql}");
        }
    }

    #[test]
    fn substr_is_an_ordinary_postgres_function() {
        let parse_expression = |sql: &str| {
            parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Expression,
                StackBounds { low: 0, high: usize::MAX },
            )
        };
        let call = parse_expression("SUBSTR('abc', 2) OVER ()").unwrap();
        let syntax = call.root().function_syntax().unwrap();
        assert_eq!(syntax.name, "substr");
        assert!(syntax.window.is_some());

        for sql in ["substr('abc' FROM 2)", "substr('abc' FROM 2 FOR 1)"] {
            let error = parse_expression(sql).err().expect("unexpected SUBSTR syntax");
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
                SqlMode::default(),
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

        let parse_call = |sql: &str| {
            parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Expression,
                StackBounds { low: 0, high: usize::MAX },
            )
        };
        for (sql, name, quantifier, arity, window) in [
            ("count(*)", "count", Default, 1, false),
            ("sum(DISTINCT amount)", "sum", Distinct, 1, false),
            ("avg(ALL amount)", "avg", All, 1, false),
            ("row_number() OVER (ORDER BY amount)", "row_number", Default, 0, true),
            ("lag(amount) OVER w", "lag", Default, 1, true),
            ("charset(amount)", "charset", Default, 1, false),
            ("collation(amount)", "collation", Default, 1, false),
        ] {
            let parsed = parse_call(sql).unwrap_or_else(|_| panic!("{sql}"));
            let syntax = parsed.root().function_syntax().unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(syntax.name, name);
            assert!(syntax.quantifier == quantifier);
            assert_eq!(syntax.arguments.len(), arity);
            assert_eq!(syntax.window.is_some(), window);
        }
        for name in ["array_agg", "group_concat", "listagg", "percentile_cont"] {
            let sql = format!("{name}(amount)");
            let parsed = parse_call(&sql).unwrap_or_else(|_| panic!("{sql}"));
            let syntax = parsed.root().function_syntax().unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(syntax.name, name);
            assert_eq!(syntax.arguments.len(), 1);
        }
        assert!(parse_call("array_agg(x ORDER BY y)").is_ok());
        for sql in ["group_concat(x SEPARATOR ',')", "count(DISTINCT *)", "rank() OVER"] {
            assert!(parse_call(sql).is_err(), "{sql}");
        }
        for sql in ["lag(x, 2) IGNORE NULLS OVER w", "first_value(x) RESPECT NULLS OVER ()"] {
            let parsed = parse_call(sql).unwrap_or_else(|_| panic!("{sql}"));
            assert!(parsed.root().function_syntax().unwrap().window.is_some(), "{sql}");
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
    let diagnostics = &Diagnostics::default();
    let parsed = match parse_mode {
        ParseMode::Expression => grammar::sql::expression(sql, mode, false, budget, diagnostics),
        ParseMode::Sql => grammar::sql::query(sql, mode, false, budget, diagnostics),
    };
    if let Some(offset) = budget.failure() { return Err(stack_failure(offset)); }
    let mut root = parsed.map_err(|error| ParseFailure::syntax(sql, mode, error, diagnostics))?;
    let mut truncated = Vec::new();
    let mut precision_warnings = Vec::new();
    let parameters = prepare_tokens(&mut root, &mut truncated, &mut precision_warnings)?;
    truncated.sort_unstable_by_key(|t| t.0);
    truncated.dedup();
    Ok(Parsed { root, parameters, truncated, precision_warnings })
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
    node: &mut Node, truncated: &mut Vec<(usize, String)>, precision_warnings: &mut Vec<String>,
) -> Result<usize, ParseFailure> {
    let view = node.kind == Kind::CreateView;
    let mut count = 0;
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        // select_statement already transformed a top-level destination to CTAS.
        if node.kind == Kind::PgIntoTable {
            let reason = if view { "views must not contain SELECT INTO" } else { "SELECT ... INTO is not allowed here" };
            return Err(ParseFailure::at(ParseErrorKind::Syntax, reason, node.span()));
        }
        if matches!(node.kind, Kind::CurrentTimestamp | Kind::Function) {
            clock_precision(node, precision_warnings);
        }
        if node.kind == Kind::Ident && node.as_text().len() > 63 {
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
            count = count.max(node.value as usize + 1);
        } else {
            pending.extend(node.children.iter_mut().rev());
        }
    }
    Ok(count)
}

fn star_target(item: &Node) -> &Node {
    if item.kind == Kind::Projection { &item.children[0] } else { item }
}

fn star_field(item: &Node, field: Node) -> Node {
    if item.kind == Kind::Projection { Node::projection(field, None) } else { field }
}
