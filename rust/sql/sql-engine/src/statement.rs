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

use parser::{LiteralKind, Node, NodeKind, ParseMode, Parsed, SqlMode, VariableScope};

use crate::{ddl, DdlStatement, QueryError};

pub struct StackBounds {
    pub low: usize,
    pub high: usize,
}

pub struct SyntaxError;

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

pub struct WriteSource<'sql> {
    pub(crate) node: &'sql Node,
    pub(crate) source: &'sql [u8],
}

pub enum Statement<'sql> {
    Session(SessionCommand<'sql>),
    Select { query: QuerySource<'sql>, explain: bool },
    Ddl { command: DdlStatement<'sql>, source: &'sql [u8] },
    Write(WriteSource<'sql>),
}

pub fn parse_text(sql: &[u8], bounds: StackBounds) -> Result<TextStatement<'_>, SyntaxError> {
    let source = sql[..parser::normalized_sql_length(sql)].trim_ascii();
    let command = source.strip_suffix(b";").unwrap_or(source).trim_ascii_end();
    let transaction = match parser::transaction_command(command) {
        parser::TransactionCommand::Begin => TransactionCommand::Begin,
        parser::TransactionCommand::Commit => TransactionCommand::Commit,
        parser::TransactionCommand::Rollback => TransactionCommand::Rollback,
        parser::TransactionCommand::None => {
            return Ok(TextStatement::Sql(ParsedStatement { parsed: parse(source, bounds)?, source }));
        }
    };
    Ok(TextStatement::Transaction(transaction))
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

pub struct ParsedPrepare {
    parsed: Parsed,
    parameters: u16,
}

pub enum PreparedShape<'sql> {
    Projection,
    Point(PointQuery<'sql>),
}

#[derive(Clone, Copy)]
pub struct PointQuery<'sql> {
    pub source: TableReference<'sql>,
    pub table_alias: Option<&'sql [u8]>,
    pub key: &'sql [u8],
    pub payload: &'sql [u8],
    pub output_alias: Option<&'sql [u8]>,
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

pub fn parse_prepare(source: &[u8], bounds: StackBounds) -> Result<ParsedPrepare, PrepareError> {
    let parsed = parse(source, bounds).map_err(|_| PrepareError::Syntax)?;
    if parsed.root().as_query().is_none() {
        return Err(PrepareError::Unsupported);
    }
    let parameters = u16::try_from(parsed.parameters()).map_err(|_| PrepareError::TooManyParameters)?;
    Ok(ParsedPrepare { parsed, parameters })
}

impl ParsedPrepare {
    pub fn parameters(&self) -> u16 { self.parameters }

    pub fn shape(&self) -> Option<PreparedShape<'_>> {
        let query = self.parsed.root().as_query()?;
        if !query.sources().is_empty() {
            let point = binding::prepared_point(&self.parsed)?;
            return Some(PreparedShape::Point(PointQuery {
                source: TableReference::from(&point.source),
                table_alias: point.source.alias.map(Node::as_text),
                key: point.key,
                payload: point.payload,
                output_alias: point.alias.map(Node::as_text),
            }));
        }
        if self.parameters == 0 || query.projections().len() != usize::from(self.parameters)
            || self.parsed.named_parameters() || !query.has_only_projection_source_filter()
            || query.projections().any(|p| p.alias().is_some() || p.expression().literal()
                .is_none_or(|literal| literal.kind != LiteralKind::Placeholder))
        {
            return None;
        }
        Some(PreparedShape::Projection)
    }
}

pub enum SessionCommand<'sql> {
    SetNames { charset: &'sql [u8], collation: Option<&'sql [u8]> },
    SetVariable(Option<VariableAssignment<'sql>>),
    ReadVariables(Vec<VariableProjection<'sql>>),
}

pub struct VariableAssignment<'sql> {
    pub name: &'sql [u8],
    pub value: VariableValue<'sql>,
}

pub enum VariableValue<'sql> {
    Default,
    Integer(u64),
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
}

fn session_command<'sql>(root: &'sql Node, sql: &'sql [u8]) -> Option<SessionCommand<'sql>> {
    if let Some((charset, collation)) = parser::set_names(root) {
        return Some(SessionCommand::SetNames { charset, collation });
    }
    if root.kind() == NodeKind::VariableSet {
        return Some(SessionCommand::SetVariable(variable_assignment(root)));
    }
    let query = root.as_query()?;
    if !query.has_only_projection_source_filter()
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
        } else if expression.kind() == NodeKind::SystemVariable
            && parser::expression::variable_scope(expression) != VariableScope::Global
        {
            Some(SessionValue::Variable(parser::expression::variable_name(expression).as_bytes()))
        } else {
            None
        };
        let span = expression.span();
        let name = projection.alias().map(Node::as_text)
            .or_else(|| sql.get(span.start..span.end));
        VariableProjection { value, name }
    }).collect();
    Some(SessionCommand::ReadVariables(projections))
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
        match value.literal() {
            Some(literal) => match literal.kind {
                LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean =>
                    VariableValue::Integer(literal.integer),
                LiteralKind::String => VariableValue::Text(literal.text),
                _ => VariableValue::Invalid,
            },
            None => VariableValue::Invalid,
        }
    };
    Some(VariableAssignment { name: target.as_text(), value })
}

fn is_mysql_port(expression: &Node) -> bool {
    expression.unqualified_function()
        .is_some_and(|(name, args)| name.eq_ignore_ascii_case("mysql_port") && args.is_empty())
}
