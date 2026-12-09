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

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, SqlMode, UnaryOperand, VariableScope};

use crate::{ddl, DdlStatement, QueryError};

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

pub enum TextStatement<'sql> {
    Transaction(TransactionCommand),
    Sql(ParsedStatement<'sql>),
}

/// Keep the parsed tree private while a session chooses and applies SQL work.
pub struct ParsedStatement<'sql> {
    parsed: Parsed,
    source: &'sql [u8],
}

pub struct QuerySource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
}

#[derive(Clone, Copy)]
pub struct WriteSource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
}

impl QuerySource<'_> {
    pub fn single_table(&self) -> Option<TableReference<'_>> {
        let query = self.node.as_query()?;
        let [source] = query.sources() else { return None };
        Some(TableReference::from(&source.as_named_table()?))
    }
}

pub enum Statement<'sql> {
    Session(SessionCommand<'sql>),
    Select { query: QuerySource<'sql>, explain: bool },
    Ddl { command: DdlStatement<'sql>, source: &'sql [u8] },
    Write(WriteSource<'sql>),
}

pub fn parse_text(sql: &[u8]) -> Result<TextStatement<'_>, SyntaxError> {
    parse_text_with_stack_bounds(sql, StackBounds { low: 0, high: usize::MAX })
}

pub fn parse_text_with_stack_bounds(
    sql: &[u8],
    bounds: StackBounds,
) -> Result<TextStatement<'_>, SyntaxError> {
    let source = sql[..parser::normalized_sql_length(sql)].trim_ascii();
    if let Some(transaction) = transaction_command(source) {
        return Ok(TextStatement::Transaction(transaction));
    }
    let parsed = parse(source, bounds)?;
    if let Some(command) = map_transaction(parsed.root().simple_transaction_command()) {
        return Ok(TextStatement::Transaction(command));
    }
    Ok(TextStatement::Sql(ParsedStatement { parsed, source }))
}

fn transaction_command(source: &[u8]) -> Option<TransactionCommand> {
    let command = source.strip_suffix(b";").unwrap_or(source).trim_ascii_end();
    map_transaction(parser::transaction_command(command))
}

fn map_transaction(command: parser::TransactionCommand) -> Option<TransactionCommand> {
    match command {
        parser::TransactionCommand::Begin => Some(TransactionCommand::Begin),
        parser::TransactionCommand::Commit => Some(TransactionCommand::Commit),
        parser::TransactionCommand::Rollback => Some(TransactionCommand::Rollback),
        parser::TransactionCommand::None => None,
    }
}

impl ParsedStatement<'_> {
    pub fn classify<E>(&self) -> Result<Statement<'_>, QueryError<E>> {
        let node = self.parsed.root();
        if let Some(command) = session_command(node, self.source) {
            return Ok(Statement::Session(command));
        }
        let explained = node.explained_select();
        if node.kind() == NodeKind::Select || explained.is_some() {
            return Ok(Statement::Select {
                query: QuerySource { node: explained.unwrap_or(node), source: self.source },
                explain: explained.is_some(),
            });
        }
        if let Some(command) = ddl::prepare_ddl(node)? {
            return Ok(Statement::Ddl { command, source: self.source });
        }
        Ok(Statement::Write(WriteSource { node, source: self.source }))
    }
}

fn parse(source: &[u8], bounds: StackBounds) -> Result<Parsed, SyntaxError> {
    parser::parse(source, SqlMode::default(), ParseMode::Sql, parser::StackBounds {
        low: bounds.low,
        high: bounds.high,
    }).map_err(|_| SyntaxError)
}

pub enum PrepareError {
    Syntax,
    Unsupported,
    TooManyParameters,
}

pub enum PrepareStatement<'sql> {
    Transaction(TransactionCommand),
    Sql { statement: ParsedStatement<'sql>, parameters: u16 },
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

pub fn parse_prepare(source: &[u8], bounds: StackBounds) -> Result<PrepareStatement<'_>, PrepareError> {
    match parse_text_with_stack_bounds(source, bounds).map_err(|_| PrepareError::Syntax)? {
        TextStatement::Transaction(command) => Ok(PrepareStatement::Transaction(command)),
        TextStatement::Sql(statement) => {
            if statement.parsed.named_parameters() {
                return Err(PrepareError::Unsupported);
            }
            let parameters = u16::try_from(statement.parsed.parameters())
                .map_err(|_| PrepareError::TooManyParameters)?;
            Ok(PrepareStatement::Sql { statement, parameters })
        }
    }
}

pub enum SavepointCommand<'sql> {
    Create(&'sql [u8]),
    Rollback(&'sql [u8]),
    Release(&'sql [u8]),
}

pub enum SessionCommand<'sql> {
    UseDatabase(&'sql [u8]),
    SetTransaction(parser::TransactionSetting),
    Savepoint(SavepointCommand<'sql>),
    SetNames { charset: &'sql [u8], collation: Option<&'sql [u8]> },
    SetVariable(Option<VariableAssignment<'sql>>),
    SetGlobalVariables(Vec<VariableAssignment<'sql>>),
    ShowVariables { scope: VariableScope, like: Option<(&'sql [u8], &'sql [u8])> },
    ReadVariables { projections: Vec<VariableProjection<'sql>>, has_row: Option<bool> },
    ShowWarnings(parser::ShowWarnings),
}

pub struct VariableAssignment<'sql> {
    pub name: &'sql [u8],
    pub value: VariableValue<'sql>,
}

pub enum VariableValue<'sql> {
    Default,
    Integer(u64),
    NegativeInteger(u64),
    Decimal { text: &'sql [u8], negative: bool },
    Null,
    Text(&'sql [u8]),
    Invalid,
}

pub struct VariableProjection<'sql> {
    pub value: Option<SessionValue<'sql>>,
    pub name: Option<&'sql [u8]>,
}

pub enum SessionValue<'sql> {
    Variable(&'sql [u8], VariableScope),
    GlobalVariable(&'sql [u8]),
    MysqlPort,
    Version,
    VersionComment,
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    if let Some(database) = root.use_database() {
        return Some(SessionCommand::UseDatabase(database));
    }
    if let Some(settings) = root.transaction_settings() {
        return Some(SessionCommand::SetTransaction(settings));
    }
    let point = match root.kind() {
        NodeKind::Savepoint => Some(SavepointCommand::Create(root.as_text())),
        NodeKind::RollbackSavepoint => Some(SavepointCommand::Rollback(root.as_text())),
        NodeKind::ReleaseSavepoint => Some(SavepointCommand::Release(root.as_text())),
        _ => None,
    };
    if let Some(point) = point {
        return Some(SessionCommand::Savepoint(point));
    }
    if let Some(show) = root.show_warnings() {
        return Some(SessionCommand::ShowWarnings(show));
    }
    if let Some((charset, collation)) = parser::set_names(root) {
        return Some(SessionCommand::SetNames { charset, collation });
    }
    if let Some((scope, like)) = root.variables_filter() {
        return Some(SessionCommand::ShowVariables { scope, like });
    }
    if root.kind() == NodeKind::VariableSet {
        let assignments = parser::setting_assignments(root);
        if assignments.first().is_some_and(|first| parser::setting_scope(first) == VariableScope::Global) {
            let global = assignments.iter().map(|assignment| {
                if parser::setting_scope(assignment) == VariableScope::Session {
                    return None;
                }
                variable_assignment(assignment)
            }).collect::<Option<Vec<_>>>();
            return Some(global.map_or(SessionCommand::SetVariable(None), SessionCommand::SetGlobalVariables));
        }
        let single = match assignments {
            [assignment] => variable_assignment(assignment),
            _ => None,
        };
        return Some(SessionCommand::SetVariable(single));
    }
    let query = root.as_query()?;
    if !query.has_only_projection_source_filter_limit()
        || !query.sources().is_empty()
        || query.filter().is_some()
        || !query.projections().any(|projection| {
            let expression = projection.expression();
            expression.kind() == NodeKind::SystemVariable || is_mysql_port(expression)
        })
    {
        return None;
    }
    let projections = query.projections().map(|projection| {
        let expression = projection.expression();
        let value = if is_mysql_port(expression) {
            Some(SessionValue::MysqlPort)
        } else if expression.kind() == NodeKind::SystemVariable {
            let name = parser::expression::variable_name(expression).as_bytes();
            if name.eq_ignore_ascii_case(b"version_comment") {
                Some(SessionValue::VersionComment)
            } else if name.eq_ignore_ascii_case(b"version") {
                Some(SessionValue::Version)
            } else if parser::expression::variable_scope(expression) == VariableScope::Global {
                Some(SessionValue::GlobalVariable(name))
            } else {
                Some(SessionValue::Variable(name, parser::expression::variable_scope(expression)))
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

fn variable_assignment(assignment: &Node) -> Option<VariableAssignment<'_>> {
    let (target, value) = parser::setting_target_value(assignment)?;
    if target.kind() == NodeKind::UserVariable {
        return None;
    }
    Some(VariableAssignment { name: target.as_text(), value: variable_value(value) })
}

fn variable_value(node: &Node) -> VariableValue<'_> {
    if node.kind() == NodeKind::Default {
        return VariableValue::Default;
    }
    let (node, negative) = match node.numeric_signs() {
        Some(signs) => {
            let negative = signs.negations % 2 != 0;
            match signs.operand {
                UnaryOperand::Resolve(node) => (node, negative),
                UnaryOperand::MinimumInteger(_) => {
                    return numeric_value(LiteralKind::Integer, 1 << 63, b"", !negative);
                }
                UnaryOperand::Literal { kind, integer, text } => {
                    return numeric_value(kind, integer, text, negative);
                }
            }
        }
        None => (node, false),
    };
    match node.literal() {
        Some(literal) => match literal.kind {
            LiteralKind::String if !negative => VariableValue::Text(literal.text),
            LiteralKind::Null if !negative => VariableValue::Null,
            kind => numeric_value(kind, literal.integer, literal.text, negative),
        },
        None => VariableValue::Invalid,
    }
}

fn numeric_value(kind: LiteralKind, integer: u64, text: &[u8], negative: bool) -> VariableValue<'_> {
    match kind {
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean if negative =>
            VariableValue::NegativeInteger(integer),
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean =>
            VariableValue::Integer(integer),
        LiteralKind::Decimal => VariableValue::Decimal { text, negative },
        _ => VariableValue::Invalid,
    }
}

fn is_mysql_port(expression: &Node) -> bool {
    expression.unqualified_function()
        .is_some_and(|(name, args)| name.eq_ignore_ascii_case("mysql_port") && args.is_empty())
}
