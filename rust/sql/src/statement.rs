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

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, StackBounds, UnaryOperand};

use crate::{CompileSettings, DdlStatement};
pub(crate) use parser::TableReference;

pub(crate) fn parse(source: &[u8], settings: crate::CompileSettings) -> error::Result<crate::ParsedStatement<'_>> {
    crate::statement::parse_postgres(
        source,
        parser::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(error::Error::from)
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

impl WriteSource<'_> {
    pub(crate) fn command_tag(&self) -> &'static str {
        match self.node.kind() {
            parser::NodeKind::Insert => "INSERT",
            parser::NodeKind::Update => "UPDATE",
            parser::NodeKind::Delete => "DELETE",
            parser::NodeKind::Merge => "MERGE",
            _ => "a write",
        }
    }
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

pub(crate) fn postgres_mode(settings: CompileSettings) -> parser::SqlMode {
    parser::SqlMode { plpgsql: false, no_backslash_escapes: settings.standard_conforming_strings }
}

// Parser and binder spans are byte offsets in the trimmed statement.
// PostgreSQL reports a one-based character position in the original SQL.
fn character_position(source: &[u8], leading: usize, offset: usize) -> Option<usize> {
    let prefix = std::str::from_utf8(source.get(..offset)?).ok()?;
    Some(leading + prefix.chars().count() + 1)
}

// Cache keys and parser spans must refer to the same slice of the original SQL.
pub(crate) fn normalized_source(sql: &[u8]) -> &[u8] {
    sql[..parser::normalized_sql_length(sql)].trim_ascii()
}

pub(crate) fn parse_postgres(sql: &[u8], bounds: StackBounds, settings: CompileSettings) -> Result<ParsedStatement<'_>, SyntaxError> {
    let leading = sql.len() - sql.trim_ascii_start().len();
    let source = normalized_source(sql);
    let syntax = match transaction_command(source) {
        Some(transaction) => ParsedSyntax::Transaction(transaction),
        None => {
            let parsed = parser::parse(
                source,
                postgres_mode(settings),
                ParseMode::Sql,
                bounds,
            ).map_err(|failure| {
                let position = {
                    let offset = failure.diagnostic.span.start;
                    if offset == source.len() {
                        // Parsing strips trailing whitespace. At EOF the cursor
                        // belongs after that whitespace in the original SQL.
                        let tail = &sql[leading + source.len()..];
                        let spaces = tail.iter().take_while(|c| c.is_ascii_whitespace()).count();
                        character_position(sql, 0, leading + source.len() + spaces)
                    } else {
                        character_position(source, leading, offset)
                    }
                };
                let span = failure.diagnostic.span;
                let token = if position.is_some() {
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
    pub(crate) fn query_id(&self, statement: &Statement<'_>) -> i64 {
        match statement {
            Statement::Select { query, .. } => return query.node.query_id(),
            Statement::Write(write) => return write.node.query_id(),
            // Activity identifies the EXECUTE command, while EXPLAIN identifies its body.
            Statement::Session(SessionCommand::Execute { .. }) => {
                if let Some(node) = self.syntax_root() {
                    return node.query_id();
                }
            }
            _ => {}
        }
        // Utility nodes can omit object names. Fast transaction commands have no tree.
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.source.hash(&mut hash);
        match hash.finish() as i64 { 0 => 1, id => id }
    }

    pub(crate) fn syntax_root(&self) -> Option<&Node> {
        match &self.syntax {
            ParsedSyntax::Transaction(_) => None,
            ParsedSyntax::Sql(parsed) => Some(parsed.root()),
        }
    }

    pub(crate) fn has_notices(&self) -> bool {
        !self.precision_warnings().is_empty() || self.truncated_identifiers().next().is_some()
    }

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

    pub(crate) fn routine_record_arguments(
        &mut self,
        routine: &str,
        records: &[(String, Vec<String>)],
    ) {
        if let ParsedSyntax::Sql(parsed) = &mut self.syntax {
            parsed.routine_record_arguments(routine, records);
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

    pub(crate) fn insert_parameters(&self) -> Vec<usize> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else {
            return Vec::new();
        };
        let root = parsed.root();
        if root.plain_values_target().is_none() {
            return Vec::new();
        }
        let Some(rows) = root.insert_value_rows() else {
            return Vec::new();
        };
        rows.flatten()
            .filter_map(|field| {
                let field = field.unparenthesized();
                if field.kind() == parser::NodeKind::Parameter {
                    Some(parser::expression::placeholder_index(field))
                } else {
                    field.external_parameter().map(|(index, ..)| index)
                }
            })
            .collect()
    }

    pub(crate) fn check_parameters(&self, supplied: usize) -> error::Result<()> {
        let count = self.parameter_count().map_err(|_| sql_error::unsupported())? as usize;
        if count <= supplied {
            return Ok(());
        }
        let ParsedSyntax::Sql(parsed) = &self.syntax else { return Err(sql_error::unsupported()) };
        // Without a USING list, GENERIC_PLAN infers the parameters of its
        // query. An explicit USING list still has to cover every reference.
        if supplied == 0 {
            use parser::query::ExplainFormat;
            let root = parsed.root();
            if matches!(root.explained_select(), Some((_, ExplainFormat::Postgres(options))) if options.generic_plan)
                || root.explained_creation().is_some_and(|(_, options)| options.generic_plan)
            {
                return Ok(());
            }
        }
        let (index, offset) = parsed.first_unbound_parameter(supplied).ok_or_else(sql_error::invalid_row)?;
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_PARAMETER, format!("there is no parameter ${index}"),
        );
        report.position = character_position(self.source, self.leading, offset);
        Err(report.into())
    }

    pub fn parameter_count(&self) -> Result<u16, std::num::TryFromIntError> {
        let ParsedSyntax::Sql(parsed) = &self.syntax else {
            return Ok(0);
        };
        // Placeholders inside PREPARE belong to its body, not to the
        // protocol message that registers the named statement.
        if parsed.root().prepared_types().is_some() {
            return Ok(0);
        }
        u16::try_from(parsed.parameters())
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
        if let Some(error) = node.explain_option_error() {
            use parser::query::ExplainOptionError;
            use sql_error::{Diagnostic, SqlState};
            return Err(match error {
                ExplainOptionError::InvalidFormat { value, offset } => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"unrecognized value for EXPLAIN option "format": "{}""#, String::from_utf8_lossy(value)),
                ).at_offset(offset).into(),
                ExplainOptionError::InvalidSerialize { value, offset } => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"unrecognized value for EXPLAIN option "serialize": "{}""#, String::from_utf8_lossy(value)),
                ).at_offset(offset).into(),
                ExplainOptionError::InvalidIo => Diagnostic::error(
                    SqlState::SYNTAX_ERROR, "io requires a Boolean value",
                ).into(),
                ExplainOptionError::UnsupportedFormat => sql_error::unsupported(),
                ExplainOptionError::AnalyzeGenericPlan => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together",
                ).into(),
                ExplainOptionError::TimingRequiresAnalyze => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE, "EXPLAIN option TIMING requires ANALYZE",
                ).into(),
                ExplainOptionError::UnsupportedIo => Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED, "EXPLAIN option IO is not supported",
                ).into(),
                ExplainOptionError::IoRequiresAnalyze => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE, "EXPLAIN option IO requires ANALYZE",
                ).into(),
                ExplainOptionError::SerializeRequiresAnalyze => Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE, "EXPLAIN option SERIALIZE requires ANALYZE",
                ).into(),
            });
        }
        if let Some(command) = session_command(node, self.source) {
            return Ok(Statement::Session(command));
        }
        let explained = node.explained_select();
        let command = explained.map_or(node, |(inner, _)| inner);
        // EXPLAIN plans the underlying SELECT without opening a portal.
        let command = if command.kind() == NodeKind::PgDeclareCursor {
            binding::explained_cursor_query(command)?
        } else {
            command
        };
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
            return Ok(Statement::Select {
                query: QuerySource { node: command, source: self.source, settings: self.settings },
                explain: explained.map(|(_, format)| format),
            });
        }
        if let Some(copy) = node.pg_copy_query() {
            return Ok(Statement::CopyQuery(copy, self.source, self.settings));
        }
        if let Some(copy) = node.pg_copy() {
            return Ok(Statement::Copy(copy));
        }
        if let Some(command) = ddl::command::prepare(node, self.source)? {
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
    DiscardPlans,
    DiscardSequences,
    DiscardTemp,
    DiscardAll,
    ResetParameter(&'sql [u8]),
    SetParameter(&'sql Node),
    AlterDefaults(&'sql Node),
    Prepare { name: &'sql [u8], query: &'sql [u8], offset: usize, types: &'sql [Node] },
    Execute { name: &'sql [u8], args: &'sql [Node], explain: Option<parser::query::PgExplainOptions> },
    Deallocate(&'sql [u8]),
    DeallocateAll,
    SetTransaction(parser::TransactionSetting),
    SetTransactionSnapshot(&'sql [u8]),
    SetConstraints { names: Vec<TableReference<'sql>>, deferred: bool },
    Savepoint(SavepointCommand<'sql>),
    AlterSystem(Vec<VariableAssignment<'sql>>),
    Identity { local: bool, authorization: bool, name: Option<&'sql [u8]> },
}

pub(crate) struct VariableAssignment<'sql> {
    pub name: &'sql [u8],
    pub value: VariableValue<'sql>,
}

pub(crate) enum VariableValue<'sql> {
    Default,
    Null,
    Integer(i128),
    Decimal { text: &'sql [u8], negative: bool },
    Text(&'sql [u8]),
    Invalid,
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
        NodeKind::DiscardPlans => return Some(SessionCommand::DiscardPlans),
        NodeKind::DiscardTemp => return Some(SessionCommand::DiscardTemp),
        NodeKind::DiscardAll => return Some(SessionCommand::DiscardAll),
        NodeKind::DiscardSequences => return Some(SessionCommand::DiscardSequences),
        NodeKind::ResetParameter => return Some(SessionCommand::ResetParameter(root.as_text())),
        NodeKind::ShowParameter => return Some(SessionCommand::ShowParameter(root.as_text())),
        NodeKind::AlterDefaults => return Some(SessionCommand::AlterDefaults(root)),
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
    if let Some((targets, deferred)) = root.constraint_settings() {
        return Some(SessionCommand::SetConstraints { names: parser::TableReference::from_relations(targets), deferred });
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
    if let Some(assignments) = root.configuration() {
        let changes = assignments.map(|assignment| {
            let value = match assignment.action {
                parser::ConfigurationAction::Reset => VariableValue::Default,
                parser::ConfigurationAction::Set { value } => variable_value(value),
            };
            VariableAssignment { name: assignment.name, value }
        });
        return Some(SessionCommand::AlterSystem(changes.collect()));
    }
    None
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
        LiteralKind::Decimal | LiteralKind::Float => VariableValue::Decimal { text, negative },
        _ => VariableValue::Invalid,
    }
}
