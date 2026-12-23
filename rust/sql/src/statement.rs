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

pub(crate) struct StackBounds {
    pub low: usize,
    pub high: usize,
}

pub(crate) struct SyntaxError {
    pub description: String,
    pub token: Option<String>,
    pub kind: parser::ParseErrorKind,
    pub position: Option<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum TransactionCommand {
    Begin(Option<parser::TransactionSetting>),
    Start(Option<parser::TransactionSetting>),
    PrepareTransaction,
    Commit,
    Rollback,
    Chain { commit: bool },
}

enum ParsedSyntax {
    Transaction(TransactionCommand),
    Sql(Parsed),
}

/// Keep the parsed tree private while a session chooses and applies SQL work.
pub(crate) struct ParsedStatement<'sql> {
    syntax: ParsedSyntax,
    settings: CompileSettings,
    leading: usize,
    source: &'sql [u8],
}

#[derive(Clone, Copy)]
pub(crate) struct QuerySource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

#[derive(Clone, Copy)]
pub(crate) struct WriteSource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
    pub(crate) settings: CompileSettings,
}

impl<'sql> QuerySource<'sql> {
    pub(crate) fn analyzed_write(mut self, options: parser::query::PgExplainOptions) -> WriteSource<'sql> {
        self.settings.explain_write = Some(options);
        WriteSource { node: self.node, settings: self.settings, source: self.source }
    }
}

pub(crate) enum Statement<'sql> {
    Copy(parser::CopySyntax<'sql>),
    CopyQuery(parser::CopyQuerySyntax<'sql>, &'sql [u8], CompileSettings),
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
    parse_with_mode(sql, bounds, settings, postgres_mode(settings))
}

pub(crate) fn postgres_mode(settings: CompileSettings) -> parser::SqlMode {
    parser::SqlMode { postgres: true, ansi_quotes: true, ..settings.sql_mode.parser_mode() }
}

pub(crate) fn parse_stored_expression(sql: &str, settings: CompileSettings) -> error::Result<Parsed> {
    parser::parse(
        sql.as_bytes(),
        postgres_mode(settings),
        ParseMode::Expression,
        parser::StackBounds { low: 0, high: usize::MAX },
    ).map_err(|_| sql_error::unsupported())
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
                    let offset = failure.diagnostic.span.start;
                    if mode.postgres && offset == source.len() {
                        // Parsing strips trailing whitespace. At EOF the cursor
                        // belongs after that whitespace in the original SQL.
                        let tail = &sql[leading + source.len()..];
                        let spaces = tail.iter().take_while(|c| c.is_ascii_whitespace()).count();
                        character_position(sql, 0, leading + source.len() + spaces)
                    } else {
                        character_position(source, leading, offset)
                    }
                } else {
                    None
                };
                let span = failure.diagnostic.span;
                let token = if mode.postgres && position.is_some() {
                    source.get(span.start..span.end).map(|s| String::from_utf8_lossy(s).into_owned())
                } else {
                    None
                };
                let description = match failure.diagnostic.detail.as_str() {
                    "invalid Unicode escape in E string"
                    | "invalid Unicode escape"
                    | "invalid Unicode escape value"
                    | "invalid Unicode surrogate pair"
                    | "invalid Unicode escape character"
                    | "UESCAPE must be followed by a simple string literal"
                    | "invalid binary integer"
                    | "invalid octal integer"
                    | "invalid hexadecimal integer"
                    | "trailing junk after numeric literal"
                    | "trailing junk after parameter"
                    | "parameter number too large"
                    | "WITH clause containing a data-modifying statement must be at the top level"
                    | "views must not contain SELECT INTO"
                    | "SELECT ... INTO is not allowed here"
                    | "duplicate trigger events specified" => failure.diagnostic.detail,
                    _ if failure.kind == parser::ParseErrorKind::Syntax => "syntax error".into(),
                    _ => failure.diagnostic.detail,
                };
                SyntaxError { kind: failure.kind, position, token, description }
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
        parser::TransactionCommand::Begin => Some(TransactionCommand::Begin(None)),
        parser::TransactionCommand::PrepareTransaction => Some(TransactionCommand::PrepareTransaction),
        parser::TransactionCommand::Commit => Some(TransactionCommand::Commit),
        parser::TransactionCommand::Rollback => Some(TransactionCommand::Rollback),
        parser::TransactionCommand::Chain { commit } => Some(TransactionCommand::Chain { commit }),
        parser::TransactionCommand::None => None,
    }
}

impl ParsedStatement<'_> {
    pub(crate) fn precision_warnings(&self) -> &[String] {
        match &self.syntax {
            ParsedSyntax::Transaction(_) => &[],
            ParsedSyntax::Sql(parsed) => parsed.precision_warnings(),
        }
    }

    pub(crate) fn truncated_identifiers(&self) -> impl Iterator<Item = (&str, &str)> {
        let parsed = match &self.syntax {
            ParsedSyntax::Transaction(_) => None,
            ParsedSyntax::Sql(parsed) => Some(parsed),
        };
        parsed.into_iter().flat_map(Parsed::truncated_identifiers)
    }

    pub(crate) fn locate(&self, error: error::Error) -> error::Error {
        match error.downcast::<sql_error::LocatedDiagnostic>() {
            Ok(located) => {
                let mut diagnostic = located.diagnostic;
                diagnostic.position = character_position(self.source, self.leading, located.offset);
                diagnostic.into()
            }
            Err(error) => error,
        }
    }

    /// A separately parsed PREPARE body has already converted its byte
    /// offsets to characters. Add only the characters before the body.
    pub(crate) fn locate_body(&self, offset: usize, error: error::Error) -> error::Error {
        match error.downcast::<sql_error::Diagnostic>() {
            Ok(mut diagnostic) => {
                if let Some(position) = diagnostic.position {
                    diagnostic.position = character_position(self.source, self.leading, offset)
                        .map(|start| start - 1 + position);
                }
                diagnostic.into()
            }
            Err(other) => self.locate(other),
        }
    }

    pub(crate) fn bind_locals(&mut self, names: &[parser::LocalName<'_>]) -> error::Result<Vec<usize>> {
        let ParsedSyntax::Sql(parsed) = &mut self.syntax else { return Err(sql_error::unsupported()) };
        if (1..=parsed.parameters()).any(|i| {
            let name = format!("${i}");
            !names.contains(&parser::LocalName::Value(&name)) && !names.contains(&parser::LocalName::Record(&name))
        }) {
            return Err(sql_error::unsupported());
        }
        parsed.bind_locals(names).map_err(|err| sql_error::missing_record_field(&err.record, &err.field))
    }

    pub(crate) fn take_current_of(&mut self) -> Option<String> {
        match &mut self.syntax {
            ParsedSyntax::Sql(parsed) => parsed.root().current_of().map(|name| String::from_utf8_lossy(name).into_owned()),
            ParsedSyntax::Transaction(_) => None,
        }
    }

    pub(crate) fn expand_record_stars(&mut self, fields: impl FnMut(&str) -> Option<Vec<String>>) {
        if let ParsedSyntax::Sql(parsed) = &mut self.syntax {
            parsed.expand_record_stars(fields);
        }
    }

    pub(crate) fn bind_external_parameters<T: PartialEq>(
        &mut self, mode: parser::NameConflict<'_>, lookup: impl FnMut(&[&str]) -> Option<T>,
    ) -> error::Result<Vec<T>> {
        let ParsedSyntax::Sql(parsed) = &mut self.syntax else { return Err(sql_error::unsupported()) };
        parsed.bind_external_parameters(mode, lookup).map_err(|(name, offset)| {
            let mut diagnostic = sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_PARAMETER,
                format!("there is no parameter {name}"));
            diagnostic.position = character_position(self.source, self.leading, offset);
            diagnostic.into()
        })
    }

    pub(crate) fn check_parameters(&self, supplied: usize) -> error::Result<()> {
        let count = self.parameter_count().map_err(|_| sql_error::unsupported())? as usize;
        if count <= supplied {
            return Ok(());
        }
        let ParsedSyntax::Sql(parsed) = &self.syntax else { return Err(sql_error::unsupported()) };
        let (index, offset) = parsed.first_unbound_parameter(supplied).ok_or_else(sql_error::invalid_row)?;
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_PARAMETER, format!("there is no parameter ${index}"),
        );
        report.position = character_position(self.source, self.leading, offset);
        Err(report.into())
    }

    pub fn parameter_count(&self) -> Result<u16, PrepareError> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else {
            return Ok(0);
        };
        // Placeholders inside PREPARE belong to its body, not to the
        // protocol message that registers the named statement.
        if parsed.root().prepared_types().is_some() {
            return Ok(0);
        }
        if parsed.named_parameters() {
            return Err(PrepareError::Unsupported);
        }
        u16::try_from(parsed.parameters()).map_err(|_| PrepareError::TooManyParameters)
    }

    pub(crate) fn is_empty(&self) -> bool {
        matches!(&self.syntax, ParsedSyntax::Sql(parsed) if parsed.root().kind() == NodeKind::EmptyQuery)
    }

    pub fn classify(&self) -> error::Result<Statement<'_>> {
        let node = match &self.syntax {
            ParsedSyntax::Transaction(command) => return Ok(Statement::Transaction(*command)),
            ParsedSyntax::Sql(parsed) => parsed.root(),
        };
        if let Some(settings) = node.begin_settings().or_else(|| node.transaction_settings()) {
            if settings.deferrable.is_some() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "DEFERRABLE transaction mode is not supported").into());
            }
            if node.kind() == NodeKind::SetTransaction {
                return Ok(Statement::Session(SessionCommand::SetTransaction(settings)));
            }
            let command = if node.is_start_transaction() {
                TransactionCommand::Start(Some(settings))
            } else {
                TransactionCommand::Begin(Some(settings))
            };
            return Ok(Statement::Transaction(command));
        }
        if node.is_start_transaction() {
            return Ok(Statement::Transaction(TransactionCommand::Start(None)));
        }
        if let Some(message) = node.explain_option_error() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE, message).into());
        }
        if let Some(command) = session_command(node, self.source) {
            return Ok(Statement::Session(command));
        }
        let explained = node.explained_select();
        let command = explained.map_or(node, |(inner, _)| inner);
        if command.kind() == NodeKind::Merge {
            use sql_error::{Diagnostic, SqlState};
            if command.with_clause().is_recursive() {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                    "WITH RECURSIVE is not supported for MERGE statement").into());
            }
            if command.unreachable_merge_action() {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                    "unreachable WHEN clause specified after unconditional WHEN clause").into());
            }
            if let [target, source] = command.merge_names() {
                if target.as_text() == source.as_text() {
                    let mut report = Diagnostic::error(SqlState::DUPLICATE_ALIAS,
                        format!(r#"name "{}" specified more than once"#, std::str::from_utf8(target.as_text())?));
                    report.detail = Some("The name is used both as MERGE target table and data source.".into());
                    return Err(report.into());
                }
            }
            if let Some((column, offset)) = command.merge_system_column() {
                return Err(Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                    format!(r#"cannot use system column "{}" in MERGE WHEN condition"#, std::str::from_utf8(column)?))
                    .at_offset(offset).into());
            }
        }
        if node.kind() == NodeKind::Select || explained.is_some() {
            let (node, explain) = explained.map_or((node, None), |(node, format)| (node, Some(format)));
            return Ok(Statement::Select {
                query: QuerySource { node, source: self.source, settings: self.settings },
                explain,
            });
        }
        if let Some(copy) = node.pg_copy_query() {
            return Ok(Statement::CopyQuery(copy, self.source, self.settings));
        }
        if let Some(copy) = node.pg_copy() {
            return Ok(Statement::Copy(copy));
        }
        if let Some(command) = ddl::prepare_ddl(node, self.source, self.settings)? {
            return Ok(Statement::Ddl(command));
        }
        if node.conflict_select() && node.returning_projection().is_none() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "ON CONFLICT DO SELECT requires a RETURNING clause")
                .at_offset(node.conflict_clause().ok_or_else(sql_error::syntax)?.span().start).into());
        }
        Ok(Statement::Write(WriteSource { node, source: self.source, settings: self.settings }))
    }
}

#[derive(Debug)]
pub(crate) enum PrepareError {
    Unsupported,
    TooManyParameters,
}

#[derive(Clone, Copy)]
pub(crate) struct TableReference<'sql> {
    pub schema: Option<&'sql [u8]>,
    pub name: &'sql [u8],
}

impl<'sql> From<&parser::query::NamedTable<'sql>> for TableReference<'sql> {
    fn from(table: &parser::query::NamedTable<'sql>) -> Self {
        Self { schema: table.schema.map(Node::as_text), name: table.name.as_text() }
    }
}

pub(crate) enum RoleActivation {
    None,
    Default,
    All,
}

#[derive(Clone, Copy)]
pub(crate) enum SavepointCommand<'sql> {
    Create(&'sql [u8]),
    Rollback(&'sql [u8]),
    Release(&'sql [u8]),
}

pub(crate) enum SessionCommand<'sql> {
    Cursor(&'sql Node),
    LockRelation(parser::RelationLock<'sql>),
    ShowParameter(&'sql [u8]),
    DiscardSequences,
    DiscardTemp,
    DiscardAll,
    ResetParameter(&'sql [u8]),
    SetParameter(&'sql Node),
    AlterDefaults { database: Option<&'sql [u8]>, role: Option<&'sql [u8]>, action: &'sql Node },
    Prepare { name: &'sql [u8], query: &'sql [u8], offset: usize, types: &'sql [Node] },
    Execute { name: &'sql [u8], args: &'sql [Node], explain: Option<parser::query::PgExplainOptions> },
    Deallocate(&'sql [u8]),
    DeallocateAll,
    UseDatabase(&'sql [u8]),
    SetTransaction(parser::TransactionSetting),
    SetTransactionSnapshot(&'sql [u8]),
    SetConstraints { names: Vec<TableReference<'sql>>, deferred: bool },
    Savepoint(SavepointCommand<'sql>),
    SetGlobalVariables(Vec<VariableAssignment<'sql>>),
    AlterSystem(Vec<VariableAssignment<'sql>>),
    ShowVariables { scope: VariableScope, like: Option<(&'sql [u8], &'sql [u8])> },
    SetRole(RoleActivation),
    Identity { local: bool, authorization: bool, name: Option<&'sql [u8]> },
    SetNames { charset: &'sql [u8], collation: Option<&'sql [u8]> },
    SetVariable(Option<VariableAssignment<'sql>>),
    ReadVariables { projections: Vec<VariableProjection<'sql>>, has_row: Option<bool> },
    ShowWarnings(parser::ShowWarnings),
}

pub(crate) struct VariableAssignment<'sql> {
    pub name: &'sql [u8],
    pub value: VariableValue<'sql>,
}

pub(crate) enum VariableValue<'sql> {
    Reference(&'sql [u8], VariableScope),
    Default,
    Null,
    Integer(i128),
    Decimal { text: &'sql [u8], negative: bool },
    Text(&'sql [u8]),
    Invalid,
}

pub(crate) struct VariableProjection<'sql> {
    pub value: Option<SessionValue<'sql>>,
    pub name: Option<&'sql [u8]>,
}

pub(crate) enum SessionValue<'sql> {
    Variable(&'sql [u8], VariableScope),
    Version,
    VersionComment,
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    match root.kind() {
        NodeKind::PgDeclareCursor | NodeKind::PgFetchCursor | NodeKind::PgFetchBackward
        | NodeKind::PgMoveCursor | NodeKind::PgMoveBackward | NodeKind::PgCloseCursor =>
            return Some(SessionCommand::Cursor(root)),
        NodeKind::PgSetRole | NodeKind::PgSetAuthorization => return Some(SessionCommand::Identity {
            local: root.local_identity(),
            authorization: root.kind() == NodeKind::PgSetAuthorization,
            name: (!root.as_text().is_empty()).then(|| root.as_text()),
        }),
        NodeKind::LockRelation => return root.relation_lock().map(SessionCommand::LockRelation),
        NodeKind::SetParameter | NodeKind::SetLocalParameter => return Some(SessionCommand::SetParameter(root)),
        NodeKind::DiscardTemp => return Some(SessionCommand::DiscardTemp),
        NodeKind::DiscardAll => return Some(SessionCommand::DiscardAll),
        NodeKind::DiscardSequences => return Some(SessionCommand::DiscardSequences),
        NodeKind::ResetParameter => return Some(SessionCommand::ResetParameter(root.as_text())),
        NodeKind::ShowParameter => return Some(SessionCommand::ShowParameter(root.as_text())),
        NodeKind::AlterDefaults => {
            let [db, role, action] = parser::setting_assignments(root) else { return None };
            return Some(SessionCommand::AlterDefaults {
                database: (db.kind() != NodeKind::Missing).then(|| db.as_text()),
                role: (role.kind() != NodeKind::Missing).then(|| role.as_text()),
                action,
            });
        }
        _ => {}
    }
    if let Some(types) = root.prepared_types() {
        let span = root.span();
        return Some(SessionCommand::Prepare { name: root.as_text(), query: sql.get(span.start..span.end)?, offset: span.start, types });
    }
    let (execution, explain) = root.explained_execution().map_or((root, None), |(node, options)| (node, Some(options)));
    if let Some(args) = execution.execution_arguments() {
        return Some(SessionCommand::Execute { name: execution.as_text(), args, explain });
    }
    if root.kind() == NodeKind::Deallocate {
        return Some(if root.as_text().is_empty() {
            SessionCommand::DeallocateAll
        } else {
            SessionCommand::Deallocate(root.as_text())
        });
    }
    if let Some(database) = root.use_database() {
        return Some(SessionCommand::UseDatabase(database));
    }
    if let Some((targets, deferred)) = root.constraint_settings() {
        return Some(SessionCommand::SetConstraints { names: ddl::target_names(targets), deferred });
    }
    if root.kind() == NodeKind::SetTransactionSnapshot {
        return Some(SessionCommand::SetTransactionSnapshot(root.as_text()));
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
        limit.count.map_or(Some(1), integer).zip(limit.offset.map_or(Some(0), integer))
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
        LiteralKind::Decimal | LiteralKind::Float => VariableValue::Decimal { text, negative },
        _ => VariableValue::Invalid,
    }
}
