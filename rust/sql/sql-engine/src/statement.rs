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

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, RoleSelection, VariableScope};

use crate::{ddl, CompileSettings, DdlStatement, StatementError};

/// The clocks captured when a request enters the SQL service. Elapsed time
/// uses the monotonic clock while storage uses epoch microseconds.
#[derive(Clone, Copy)]
pub struct StatementTime {
    received: Instant,
    timestamp: i64,
}

#[derive(Clone, Copy)]
pub struct StatementDeadline {
    pub instant: Instant,
    pub timestamp: i64,
}

impl StatementDeadline {
    pub fn capped_at(self, instant: Instant) -> Self {
        let instant = self.instant.min(instant);
        let reduction = i64::try_from(self.instant.duration_since(instant).as_micros())
            .unwrap_or(i64::MAX);
        Self { instant, timestamp: self.timestamp.saturating_sub(reduction) }
    }
}

impl StatementTime {
    pub fn capture() -> Self {
        let received = Instant::now();
        let timestamp = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX),
            Err(before) => -i64::try_from(before.duration().as_micros()).unwrap_or(i64::MAX),
        };
        Self { received, timestamp }
    }

    pub fn deadline(self, timeout: Duration) -> StatementDeadline {
        let micros = i64::try_from(timeout.as_micros()).unwrap_or(i64::MAX);
        StatementDeadline {
            instant: self.received + timeout,
            timestamp: self.timestamp.saturating_add(micros),
        }
    }

    pub fn evaluation(self, time_zone: Option<&dyn scalar::TimestampTimeZone>) -> scalar::EvalContext<'_> {
        scalar::EvalContext {
            time_zone,
            statement_timestamp: Some(self.timestamp),
            ..scalar::EvalContext::default()
        }
    }
}

pub struct StackBounds {
    pub low: usize,
    pub high: usize,
}

pub struct SyntaxError;

#[derive(Clone, Copy)]
pub enum TransactionCommand {
    Begin,
    Commit,
    Rollback,
}

enum ParsedSyntax {
    Transaction(TransactionCommand),
    Sql(Parsed),
}

/// Keep the parsed tree private while a session chooses and applies SQL work.
pub struct ParsedStatement<'sql> {
    syntax: ParsedSyntax,
    settings: CompileSettings,
    source: &'sql [u8],
}

pub struct QuerySource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

pub struct WriteSource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

pub enum Statement<'sql> {
    Transaction(TransactionCommand),
    Session(SessionCommand<'sql>),
    Select { query: QuerySource<'sql>, explain: Option<parser::query::ExplainFormat> },
    Ddl { command: DdlStatement<'sql>, source: &'sql [u8] },
    Write(WriteSource<'sql>),
}

pub fn parse_statement(sql: &[u8], bounds: StackBounds, settings: CompileSettings) -> Result<ParsedStatement<'_>, SyntaxError> {
    let source = sql[..parser::normalized_sql_length(sql)].trim_ascii();
    let syntax = match transaction_command(source) {
        Some(transaction) => ParsedSyntax::Transaction(transaction),
        None => ParsedSyntax::Sql(parse(source, bounds, settings.sql_mode.parser_mode())?),
    };
    Ok(ParsedStatement { syntax, source, settings })
}

fn transaction_command(source: &[u8]) -> Option<TransactionCommand> {
    let command = source.strip_suffix(b";").unwrap_or(source).trim_ascii_end();
    match parser::transaction_command(command) {
        parser::TransactionCommand::Begin => Some(TransactionCommand::Begin),
        parser::TransactionCommand::Commit => Some(TransactionCommand::Commit),
        parser::TransactionCommand::Rollback => Some(TransactionCommand::Rollback),
        parser::TransactionCommand::None => None,
    }
}

impl ParsedStatement<'_> {
    pub fn parameter_count(&self) -> Result<u16, PrepareError> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else {
            return Ok(0);
        };
        if parsed.named_parameters() {
            return Err(PrepareError::Unsupported);
        }
        u16::try_from(parsed.parameters()).map_err(|_| PrepareError::TooManyParameters)
    }

    pub fn classify<E>(&self) -> Result<Statement<'_>, StatementError<E>> {
        let node = match &self.syntax {
            ParsedSyntax::Transaction(command) => return Ok(Statement::Transaction(*command)),
            ParsedSyntax::Sql(parsed) => parsed.root(),
        };
        if let Some(command) = session_command(node, self.source) {
            return Ok(Statement::Session(command));
        }
        let explained = node.explained_select();
        if node.kind() == NodeKind::Select || explained.is_some() {
            let (node, explain) = explained.map_or((node, None), |(node, format)| (node, Some(format)));
            return Ok(Statement::Select {
                query: QuerySource { node, source: self.source, settings: self.settings },
                explain,
            });
        }
        if let Some(command) = ddl::prepare_ddl(node)? {
            return Ok(Statement::Ddl { command, source: self.source });
        }
        Ok(Statement::Write(WriteSource { node, source: self.source, settings: self.settings }))
    }
}

fn parse(source: &[u8], bounds: StackBounds, mode: parser::SqlMode) -> Result<Parsed, SyntaxError> {
    parser::parse(source, mode, ParseMode::Sql, parser::StackBounds {
        low: bounds.low,
        high: bounds.high,
    }).map_err(|_| SyntaxError)
}

#[derive(Debug)]
pub enum PrepareError {
    Unsupported,
    TooManyParameters,
}

#[derive(Clone, Copy)]
pub struct TableReference<'sql> {
    pub database: Option<&'sql [u8]>,
    pub name: &'sql [u8],
}

impl<'sql> From<&parser::query::NamedTable<'sql>> for TableReference<'sql> {
    fn from(table: &parser::query::NamedTable<'sql>) -> Self {
        Self { database: table.database.map(Node::as_text), name: table.name.as_text() }
    }
}

pub enum RoleActivation {
    None,
    Default,
    All,
}

pub enum SessionCommand<'sql> {
    SetRole(RoleActivation),
    SetNames { charset: &'sql [u8], collation: Option<&'sql [u8]> },
    SetVariable(Option<VariableAssignment<'sql>>),
    ReadVariables { projections: Vec<VariableProjection<'sql>>, has_row: Option<bool> },
    ShowWarnings(parser::ShowWarnings),
}

pub struct VariableAssignment<'sql> {
    pub name: &'sql [u8],
    pub value: VariableValue<'sql>,
}

pub enum VariableValue<'sql> {
    Default,
    Null,
    Integer(i128),
    Text(&'sql [u8]),
    Invalid,
}

pub struct VariableProjection<'sql> {
    pub value: Option<SessionValue<'sql>>,
    pub name: Option<&'sql [u8]>,
}

pub enum SessionValue<'sql> {
    Variable(&'sql [u8]),
    MysqlPort,
    Version,
    VersionComment,
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    if let Some(show) = root.show_warnings() {
        return Some(SessionCommand::ShowWarnings(show));
    }
    if let Some((charset, collation)) = parser::set_names(root) {
        return Some(SessionCommand::SetNames { charset, collation });
    }
    if root.kind() == NodeKind::VariableSet {
        return Some(SessionCommand::SetVariable(variable_assignment(root)));
    }
    if let Some(role) = root.role_activation().filter(|role| role.session_only) {
        let activation = match role.selection {
            RoleSelection::None => RoleActivation::None,
            RoleSelection::Default => RoleActivation::Default,
            RoleSelection::All => RoleActivation::All,
            _ => return None,
        };
        return Some(SessionCommand::SetRole(activation));
    }
    let query = root.as_query()?;
    if !query.has_only_projection_source_filter_limit()
        || !query.sources().is_empty()
        || query.filter().is_some()
        || !query.projections().any(|projection| {
            let expression = projection.expression().as_node();
            expression.kind() == NodeKind::SystemVariable || is_mysql_port(expression)
        })
    {
        return None;
    }
    let projections = query.projections().map(|projection| {
        let expression = projection.expression().as_node();
        let value = if is_mysql_port(expression) {
            Some(SessionValue::MysqlPort)
        } else if expression.kind() == NodeKind::SystemVariable {
            let name = parser::expression::variable_name(expression).as_bytes();
            if name.eq_ignore_ascii_case(b"version_comment") {
                Some(SessionValue::VersionComment)
            } else if name.eq_ignore_ascii_case(b"version") {
                Some(SessionValue::Version)
            } else if parser::expression::variable_scope(expression) != VariableScope::Global {
                Some(SessionValue::Variable(name))
            } else {
                None
            }
        } else {
            None
        };
        let span = expression.span();
        let name = projection.alias().map(Node::as_text)
            .or_else(|| sql.get(span.start..span.end));
        VariableProjection { value, name }
    }).collect();
    let has_row = if let Some(limit) = query.limit() {
        let integer = |node: &Node| node.literal()
            .filter(|literal| matches!(literal.kind, LiteralKind::Integer | LiteralKind::Unsigned))
            .map(|literal| literal.integer);
        integer(limit.count).zip(limit.offset.map_or(Some(0), integer))
            .map(|(count, offset)| count != 0 && offset == 0)
    } else {
        Some(true)
    };
    Some(SessionCommand::ReadVariables { projections, has_row })
}

fn variable_assignment(root: &Node) -> Option<VariableAssignment<'_>> {
    let [assignment] = parser::setting_assignments(root) else { return None };
    let (target, value) = parser::setting_target_value(assignment)?;
    if parser::setting_scope(assignment) == VariableScope::Global
        || target.kind() == NodeKind::UserVariable
    {
        return None;
    }
    let value = if value.kind() == NodeKind::Default {
        VariableValue::Default
    } else {
        let original = value;
        let (value, sign) = match original.as_unary() {
            Some(unary) if unary.operator() == parser::UnaryOperator::Minus => (unary.operand(), -1),
            Some(unary) if unary.operator() == parser::UnaryOperator::Plus => (unary.operand(), 1),
            _ => (value, 1),
        };
        match value.literal() {
            Some(literal) => match literal.kind {
                LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean =>
                    VariableValue::Integer(i128::from(literal.integer) * sign),
                LiteralKind::String if sign == 1 => VariableValue::Text(literal.text),
                LiteralKind::Null => VariableValue::Null,
                _ => VariableValue::Invalid,
            },
            None => match original.column_path() {
                Some([name]) => VariableValue::Text(name.as_text()),
                _ => VariableValue::Invalid,
            },
        }
    };
    Some(VariableAssignment { name: target.as_text(), value })
}

fn is_mysql_port(expression: &Node) -> bool {
    expression.unqualified_function()
        .is_some_and(|(name, args)| name.eq_ignore_ascii_case("mysql_port") && args.is_empty())
}
