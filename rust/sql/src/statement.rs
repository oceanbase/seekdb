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

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, RoleSelection, UnaryOperand, VariableScope};

use crate::{ddl, CompileSettings, DdlStatement};

pub struct StackBounds {
    pub low: usize,
    pub high: usize,
}

pub struct SyntaxError {
    pub kind: parser::ParseErrorKind,
    pub position: Option<usize>,
}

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
    leading: usize,
    source: &'sql [u8],
}

#[derive(Clone, Copy)]
pub struct QuerySource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

#[derive(Clone, Copy)]
pub struct WriteSource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

impl QuerySource<'_> {
    pub fn single_table(&self) -> Option<TableReference<'_>> {
        let query = self.node.as_query()?;
        let [source] = query.sources() else { return None };
        Some(TableReference::from(&source.as_named_table()?))
    }
}

pub enum Statement<'sql> {
    Transaction(TransactionCommand),
    Session(SessionCommand<'sql>),
    Select { query: QuerySource<'sql>, explain: Option<parser::query::ExplainFormat> },
    Ddl(DdlStatement<'sql>),
    Write(WriteSource<'sql>),
}

pub fn parse_statement(sql: &[u8], bounds: StackBounds, settings: CompileSettings) -> Result<ParsedStatement<'_>, SyntaxError> {
    parse_with_mode(sql, bounds, settings, settings.sql_mode.parser_mode())
}

pub(crate) fn parse_postgres(sql: &[u8], bounds: StackBounds, settings: CompileSettings) -> Result<ParsedStatement<'_>, SyntaxError> {
    let mode = parser::SqlMode { postgres: true, ansi_quotes: true, ..settings.sql_mode.parser_mode() };
    parse_with_mode(sql, bounds, settings, mode)
}

// Parser and binder spans are byte offsets in the trimmed statement.
// PostgreSQL reports a one-based character position in the original SQL.
fn character_position(source: &[u8], leading: usize, offset: usize) -> Option<usize> {
    let prefix = std::str::from_utf8(source.get(..offset)?).ok()?;
    Some(leading + prefix.chars().count() + 1)
}

fn parse_with_mode(sql: &[u8], bounds: StackBounds, settings: CompileSettings, mode: parser::SqlMode) -> Result<ParsedStatement<'_>, SyntaxError> {
    let leading = sql.len() - sql.trim_ascii_start().len();
    let source = sql[..parser::normalized_sql_length(sql)].trim_ascii();
    let syntax = match transaction_command(source) {
        Some(transaction) => ParsedSyntax::Transaction(transaction),
        None => {
            let parsed = parser::parse(
                source,
                mode,
                ParseMode::Sql,
                parser::StackBounds { low: bounds.low, high: bounds.high },
            ).map_err(|failure| {
                let position = if failure.expanded_sql.is_empty() {
                    character_position(source, leading, failure.diagnostic.span.start)
                } else {
                    None
                };
                SyntaxError { kind: failure.kind, position }
            })?;
            match map_transaction(parsed.root().simple_transaction_command()) {
                Some(transaction) => ParsedSyntax::Transaction(transaction),
                None => ParsedSyntax::Sql(parsed),
            }
        }
    };
    Ok(ParsedStatement { syntax, source, settings, leading })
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
    pub(crate) fn position(&self, offset: usize) -> Option<usize> {
        character_position(self.source, self.leading, offset)
    }

    pub fn parameter_count(&self) -> Result<u16, PrepareError> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else {
            return Ok(0);
        };
        if parsed.named_parameters() {
            return Err(PrepareError::Unsupported);
        }
        u16::try_from(parsed.parameters()).map_err(|_| PrepareError::TooManyParameters)
    }

    pub fn classify(&self) -> error::Result<Statement<'_>> {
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
        if let Some(command) = ddl::prepare_ddl(node, self.source, self.settings)? {
            return Ok(Statement::Ddl(command));
        }
        Ok(Statement::Write(WriteSource { node, source: self.source, settings: self.settings }))
    }
}

#[derive(Debug)]
pub enum PrepareError {
    Unsupported,
    TooManyParameters,
}

#[derive(Clone, Copy)]
pub struct TableReference<'sql> {
    pub schema: Option<&'sql [u8]>,
    pub name: &'sql [u8],
}

impl<'sql> From<&parser::query::NamedTable<'sql>> for TableReference<'sql> {
    fn from(table: &parser::query::NamedTable<'sql>) -> Self {
        Self { schema: table.schema.map(Node::as_text), name: table.name.as_text() }
    }
}

pub enum RoleActivation {
    None,
    Default,
    All,
}

#[derive(Clone, Copy)]
pub enum SavepointCommand<'sql> {
    Create(&'sql [u8]),
    Rollback(&'sql [u8]),
    Release(&'sql [u8]),
}

pub enum SessionCommand<'sql> {
    LockRelation(parser::RelationLock<'sql>),
    Function {
        procedure: &'static types::postgres::Procedure,
        args: &'sql [Node],
        label: &'sql [u8],
    },
    SetSearchPath { names: &'sql [Node], local: bool },
    ShowSearchPath,
    ResetSearchPath,
    DeallocateAll,
    UseDatabase(&'sql [u8]),
    SetTransaction(parser::TransactionSetting),
    Savepoint(SavepointCommand<'sql>),
    SetGlobalVariables(Vec<VariableAssignment<'sql>>),
    AlterSystem(Vec<VariableAssignment<'sql>>),
    ShowVariables { scope: VariableScope, like: Option<(&'sql [u8], &'sql [u8])> },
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
    Reference(&'sql [u8], VariableScope),
    Default,
    Null,
    Integer(i128),
    Decimal { text: &'sql [u8], negative: bool },
    Text(&'sql [u8]),
    Invalid,
}

pub struct VariableProjection<'sql> {
    pub value: Option<SessionValue<'sql>>,
    pub name: Option<&'sql [u8]>,
}

pub enum SessionValue<'sql> {
    Variable(&'sql [u8], VariableScope),
    Version,
    VersionComment,
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    match root.kind() {
        NodeKind::LockRelation => return root.relation_lock().map(SessionCommand::LockRelation),
        NodeKind::SetSearchPath | NodeKind::SetLocalSearchPath =>
            return Some(SessionCommand::SetSearchPath {
                names: parser::setting_assignments(root),
                local: root.kind() == NodeKind::SetLocalSearchPath,
            }),
        NodeKind::ResetSearchPath => return Some(SessionCommand::ResetSearchPath),
        NodeKind::ShowSearchPath => return Some(SessionCommand::ShowSearchPath),
        _ => {}
    }
    if root.kind() == NodeKind::Deallocate && root.as_text().is_empty() {
        return Some(SessionCommand::DeallocateAll);
    }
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
    if let Some(assignments) = root.configuration() {
        let changes = assignments.map(|assignment| {
            let value = match assignment.action {
                parser::ConfigurationAction::Reset => VariableValue::Default,
                parser::ConfigurationAction::Set { value, .. } => variable_value(value),
            };
            VariableAssignment { name: assignment.name, value }
        });
        return Some(SessionCommand::AlterSystem(changes.collect()));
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
            expression.kind() == NodeKind::SystemVariable
        })
    {
        return None;
    }
    let projections = query.projections().map(|projection| {
        let expression = projection.expression().as_node();
        let value = if expression.kind() == NodeKind::SystemVariable {
            let name = parser::expression::variable_name(expression).as_bytes();
            if name.eq_ignore_ascii_case(b"version_comment") {
                Some(SessionValue::VersionComment)
            } else if name.eq_ignore_ascii_case(b"version") {
                Some(SessionValue::Version)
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
    if node.kind() == NodeKind::SystemVariable {
        return VariableValue::Reference(node.as_text(), parser::expression::variable_scope(node));
    }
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
            LiteralKind::String | LiteralKind::Date | LiteralKind::Time | LiteralKind::Timestamp
                if !negative => VariableValue::Text(literal.text),
            LiteralKind::Null if !negative => VariableValue::Null,
            kind => numeric_value(kind, literal.integer, literal.text, negative),
        },
        None => VariableValue::Invalid,
    }
}

fn numeric_value(kind: LiteralKind, integer: u64, text: &[u8], negative: bool) -> VariableValue<'_> {
    match kind {
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean if negative =>
            VariableValue::Integer(-i128::from(integer)),
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean =>
            VariableValue::Integer(i128::from(integer)),
        LiteralKind::Decimal | LiteralKind::Float => VariableValue::Decimal { text, negative },
        _ => VariableValue::Invalid,
    }
}

/// Capture once for this execution. Cached expressions never own a clock value.
pub(crate) fn evaluation_context() -> scalar::EvalContext<'static> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let micros = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_micros() as i128,
        Err(error) => -(error.duration().as_micros() as i128),
    };
    scalar::EvalContext {
        statement_unix_micros: i64::try_from(micros).ok(),
        ..Default::default()
    }
}
