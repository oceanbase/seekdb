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

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, RoleSelection, UnaryOperand, VariableScope};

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
    pub fn projects_tableoid(&self) -> bool {
        self.node.as_query().is_some_and(|query| query.projections().any(|projection| {
            projection.expression().as_node().is_tableoid_regclass()
        }))
    }

    pub fn single_table(&self) -> Option<TableReference<'_>> {
        let query = self.node.as_query()?;
        let [source] = query.sources() else { return None };
        Some(TableReference::from(&source.as_named_table()?))
    }
}

impl WriteSource<'_> {
    pub fn is_insert(&self) -> bool { self.node.kind() == NodeKind::Insert }

    pub fn single_table(&self) -> Option<TableReference<'_>> {
        let target = binding::write_target(self.node)?;
        Some((&target.source).into())
    }
}

pub enum BlockStep<'a> {
    Declare { name:&'a [u8], ty:&'a [u8] },
    Fetch { target:&'a [u8], source:Option<&'a [u8]>, query:QuerySource<'a> },
    Assign { target:&'a [u8], source:&'a [u8], field:&'a [u8] },
    Notice { message:&'a [u8], arguments:Vec<&'a [u8]> },
    Alter(DdlStatement<'a>),
}

pub enum Statement<'sql> {
    Block { steps: Vec<BlockStep<'sql>>, source:&'sql [u8] },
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
        None => {
            let parsed = parse(source, bounds, settings.parser_mode())?;
            match map_transaction(parsed.root().simple_transaction_command()) {
                Some(transaction) => ParsedSyntax::Transaction(transaction),
                None => ParsedSyntax::Sql(parsed),
            }
        }
    };
    Ok(ParsedStatement { syntax, source, settings })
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
    pub fn integer_function(&self) -> Option<parser::routine::IntegerFunction<'_>> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else { return None };
        parser::routine::integer_function(parsed.root())
    }

    pub fn create_partition(&self) -> Option<parser::CreatePartitionSyntax<'_>> {
        match &self.syntax {
            ParsedSyntax::Sql(parsed) => parsed.root().create_partition(),
            ParsedSyntax::Transaction(_) => None,
        }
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

    pub fn classify<E>(&self) -> Result<Statement<'_>, StatementError<E>> {
        let node = match &self.syntax {
            ParsedSyntax::Transaction(command) => return Ok(Statement::Transaction(*command)),
            ParsedSyntax::Sql(parsed) => parsed.root(),
        };
        if let Some(commands) = parser::routine::record_steps(node) {
            let mut steps = Vec::new();
            for (kind, operands, step) in commands {
                steps.push(match (kind, operands) {
                    (NodeKind::RecordDeclaration, [name, ty]) =>
                        BlockStep::Declare { name: name.as_text(), ty: ty.as_text() },
                    (NodeKind::RecordFetch, [target, source, select]) => {
                        let table = select.as_query().and_then(|q| q.sources().first())
                            .and_then(Node::as_named_table).ok_or(StatementError::Unsupported)?;
                        let whole = table.alias.unwrap_or(table.name).as_text();
                        let source = (source.kind() != NodeKind::Missing && source.as_text() != whole)
                            .then(||source.as_text());
                        BlockStep::Fetch { target:target.as_text(),source,
                            query:QuerySource { node:select, source:self.source,settings:self.settings } }
                    }
                    (NodeKind::RecordAssignment, [target,source,field]) => BlockStep::Assign {
                        target:target.as_text(),source:source.as_text(),field:field.as_text() },
                    (NodeKind::RaiseNotice, [message, args @ ..]) => BlockStep::Notice {
                        message:message.as_literal().ok_or(StatementError::Syntax)?.text,
                        arguments:args.iter().map(Node::as_text).collect() },
                    (NodeKind::AlterTable, _) => BlockStep::Alter(ddl::prepare_ddl(step)?.ok_or(StatementError::Unsupported)?),
                    _ => return Err(StatementError::Unsupported),
                });
            }
            return Ok(Statement::Block { steps,source:self.source });
        }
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

pub enum SavepointCommand<'sql> {
    Create(&'sql [u8]),
    Rollback(&'sql [u8]),
    Release(&'sql [u8]),
}

pub enum SessionCommand<'sql> {
    Prepare { name: &'sql [u8], sql: &'sql [u8] },
    Deallocate(&'sql [u8]),
    CreateRole { name: &'sql [u8], login: bool, conditional: bool },
    DropRole { name: &'sql [u8], conditional: bool },
    AssumeRole(&'sql [u8]),
    ResetSetting(&'sql [u8]),
    ShowSetting(&'sql [u8]),
    UseDatabase(&'sql [u8]),
    SetTransaction(parser::TransactionSetting),
    Savepoint(SavepointCommand<'sql>),
    SetGlobalVariables(Vec<VariableAssignment<'sql>>),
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
    GlobalVariable(&'sql [u8]),
    Version,
    VersionComment,
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    match root.kind() {
        NodeKind::Prepare => {
            let span = root.prepared_query()?.span();
            return Some(SessionCommand::Prepare { name: root.as_text(), sql: sql.get(span.start..span.end)? });
        }
        NodeKind::Deallocate => return Some(SessionCommand::Deallocate(root.as_text())),
        NodeKind::ResetSetting => return Some(SessionCommand::ResetSetting(root.as_text())),
        NodeKind::ShowSetting => return Some(SessionCommand::ShowSetting(root.as_text())),
        _ => {}
    }
    if let Some(name) = root.simple_role_name() {
        return Some(match root.kind() {
            NodeKind::CreateUser => SessionCommand::CreateRole {
                name, login: true, conditional: root.create_user()?.if_not_exists,
            },
            NodeKind::CreateRole => SessionCommand::CreateRole {
                name, login: false, conditional: matches!(root.account_mutation()?.kind,
                    parser::AccountMutationKind::CreateRole { if_not_exists: true }),
            },
            NodeKind::DropRole | NodeKind::DropUser => SessionCommand::DropRole {
                name, conditional: matches!(root.account_mutation()?.kind,
                    parser::AccountMutationKind::Drop { if_exists: true, .. }),
            },
            NodeKind::SetRole => SessionCommand::AssumeRole(name),
            _ => return None,
        });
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
            VariableValue::Integer(-i128::from(integer)),
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean =>
            VariableValue::Integer(i128::from(integer)),
        LiteralKind::Decimal => VariableValue::Decimal { text, negative },
        _ => VariableValue::Invalid,
    }
}
