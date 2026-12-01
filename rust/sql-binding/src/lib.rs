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

mod bridge;
pub mod catalog;
pub mod types;

#[cfg(test)]
mod tests;

use std::borrow::Cow;

use catalog::{CatalogSnapshot, ColumnType, RelationLookup, Table, TableName};
use sql_parser::{query::NamedTable, LiteralKind, Node, NodeKind};

#[derive(Clone, Copy, Default)]
pub struct QueryContext<'a> {
    pub decimal_integers: bool,
    pub parameterized: bool,
    pub default_database: &'a [u8],
    pub case_sensitive_table_names: bool,
    pub lowercase_table_names: bool,
}

pub struct StatementContext<'a> {
    pub query: QueryContext<'a>,
    pub safe_updates: bool,
}

pub enum BoundStatement<'sql> {
    Query(BoundQuery<'sql>),
    DeleteAll(BoundTable<'sql>),
}

pub struct BoundQuery<'sql> {
    pub projection: Vec<OutputColumn<'sql>>,
    pub relation: Option<BoundTable<'sql>>,
}

pub struct BoundTable<'sql> {
    pub id: u64,
    pub version: i64,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub alias: Option<&'sql [u8]>,
    pub database_explicit: bool,
}

pub struct OutputColumn<'sql> {
    pub expression: Expression,
    pub source_name: Cow<'sql, [u8]>,
    pub display_name: Cow<'sql, [u8]>,
    pub from_star: bool,
    pub explicit_alias: bool,
}

pub enum Expression {
    Null,
    Column {
        id: u64,
        ty: ColumnType,
    },
    SignedInteger {
        value: i64,
        length: i16,
        precision: i16,
    },
    UnsignedInteger {
        value: u64,
        length: i16,
        precision: i16,
    },
}

#[derive(Debug)]
pub enum BindError<CatalogError> {
    InvalidSourceSpan,
    NoDatabase,
    SafeUpdatesRequiresFilter,
    MissingTable { database: Vec<u8>, name: Vec<u8> },
    UnknownColumn(Vec<u8>),
    NoTablesUsed,
    DuplicateStar,
    UnknownStarTable(Vec<u8>),
    Catalog(CatalogError),
}

pub fn bind_statement<'sql, C: CatalogSnapshot>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: StatementContext<'_>,
    catalog: &mut C,
) -> Result<Option<BoundStatement<'sql>>, BindError<C::Error>> {
    match syntax.kind() {
        NodeKind::Select => bind_query(syntax, original_sql, context.query, catalog)
            .map(|query| query.map(BoundStatement::Query)),
        NodeKind::Delete => {
            let Some(target) = syntax.unfiltered_delete_target() else {
                return Ok(None);
            };
            let Some((relation, table)) = bind_table(target, context.query, catalog)? else {
                return Ok(None);
            };
            if table.has_triggers {
                return Ok(None);
            }
            if context.safe_updates {
                return Err(BindError::SafeUpdatesRequiresFilter);
            }
            Ok(Some(BoundStatement::DeleteAll(relation)))
        }
        _ => Ok(None),
    }
}

/// Binds a query using the original SQL for field names.
/// During migration, unsupported query shapes return `Ok(None)`.
pub fn bind_query<'sql, C: CatalogSnapshot>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'_>,
    catalog: &mut C,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    let Some(query) = syntax
        .as_query()
        .filter(|query| query.has_only_projection_and_sources())
    else {
        return Ok(None);
    };
    let source = match query.sources() {
        [] => None,
        [source] => {
            let Some(table) = source.as_named_table() else {
                return Ok(None);
            };
            Some(table)
        }
        _ => return Ok(None),
    };
    let mut expressions = Vec::with_capacity(query.projections().len());
    for item in query.projections() {
        let node = item.expression();
        if let Some(literal) = bind_literal(node, context) {
            if context.parameterized {
                return Ok(None);
            }
            expressions.push(ProjectionInput::Literal(literal));
        } else if let Some(path) = node.column_path().filter(|path| {
            source.is_some()
                && (1..=3).contains(&path.len())
                && path.iter().all(|part| ordinary_identifier(part.as_text()))
                && path.last().is_some_and(|name| {
                    !name.as_text().eq_ignore_ascii_case(b"ora_rowscn")
                        && !name.as_text().eq_ignore_ascii_case(b"__pk_increment")
                })
        }) {
            expressions.push(ProjectionInput::Column(path));
        } else if let Some(qualifiers) = node.wildcard_path().filter(|path| {
            path.len() <= 2 && path.iter().all(|part| ordinary_identifier(part.as_text()))
        }) {
            expressions.push(ProjectionInput::Star(qualifiers));
        } else {
            return Ok(None);
        }
    }
    let resolved_source = if let Some(source) = source {
        let Some(source) = bind_table(source, context, catalog)? else {
            return Ok(None);
        };
        Some(source)
    } else {
        None
    };
    let mut projection = Vec::with_capacity(expressions.len());
    let mut has_bare_star = false;
    for (item, input) in query.projections().zip(expressions) {
        let (expression, column_name) = match input {
            ProjectionInput::Literal(literal) => (literal, None),
            ProjectionInput::Column(path) => {
                let (relation, table) = resolved_source.as_ref().expect("column has a source");
                let (expression, name) =
                    bind_column(path, relation, table, context.case_sensitive_table_names)?;
                (expression, Some(name))
            }
            ProjectionInput::Star(qualifiers) => {
                if qualifiers.is_empty() && std::mem::replace(&mut has_bare_star, true) {
                    return Err(BindError::DuplicateStar);
                }
                let Some((relation, table)) = &resolved_source else {
                    return Err(if qualifiers.is_empty() {
                        BindError::NoTablesUsed
                    } else {
                        BindError::UnknownStarTable(qualified_name(qualifiers))
                    });
                };
                if !matches_qualifiers(qualifiers, relation, context.case_sensitive_table_names) {
                    return Err(BindError::UnknownStarTable(qualified_name(qualifiers)));
                }
                projection.extend(
                    table
                        .columns
                        .iter()
                        .filter(|column| column.star_visible)
                        .map(|column| OutputColumn {
                            expression: Expression::Column {
                                id: column.id,
                                ty: column.ty,
                            },
                            source_name: Cow::Owned(column.name.clone()),
                            display_name: Cow::Owned(column.name.clone()),
                            from_star: true,
                            explicit_alias: false,
                        }),
                );
                continue;
            }
        };
        let span = item.expression().span();
        let source = original_sql
            .get(span.start..span.end)
            .ok_or(BindError::InvalidSourceSpan)?;
        let names = sql_parser::projection_names(item, source, None, false);
        projection.push(OutputColumn {
            expression,
            source_name: Cow::Borrowed(names.expression),
            display_name: Cow::Borrowed(if names.has_alias {
                names.explicit_alias
            } else {
                column_name.unwrap_or(names.alias)
            }),
            from_star: false,
            explicit_alias: names.has_alias,
        });
    }
    Ok(Some(BoundQuery {
        projection,
        relation: resolved_source.map(|(relation, _)| relation),
    }))
}

fn bind_table<'sql, C: CatalogSnapshot>(
    source: NamedTable<'sql>,
    context: QueryContext<'_>,
    catalog: &mut C,
) -> Result<Option<(BoundTable<'sql>, Table)>, BindError<C::Error>> {
    if [source.database, Some(source.name), source.alias]
        .into_iter()
        .flatten()
        .any(|identifier| !ordinary_identifier(identifier.as_text()))
    {
        return Ok(None);
    }
    let database = source
        .database
        .map_or(context.default_database, Node::as_text);
    if database.is_empty() {
        return Err(BindError::NoDatabase);
    }
    if !ordinary_identifier(database) {
        return Ok(None);
    }
    let name = source.name.as_text();
    let (database, name) = if context.lowercase_table_names {
        (database.to_ascii_lowercase(), name.to_ascii_lowercase())
    } else {
        (database.to_vec(), name.to_vec())
    };
    let table = match catalog
        .read_table(TableName {
            database: &database,
            name: &name,
        })
        .map_err(BindError::Catalog)?
    {
        RelationLookup::Table(table) => table,
        RelationLookup::Missing => return Err(BindError::MissingTable { database, name }),
        RelationLookup::Unsupported => return Ok(None),
    };
    if table
        .columns
        .iter()
        .any(|column| !ordinary_identifier(&column.name))
    {
        return Ok(None);
    }
    let relation = BoundTable {
        id: table.id,
        version: table.version,
        database,
        name,
        alias: source.alias.map(Node::as_text),
        database_explicit: source.database.is_some(),
    };
    Ok(Some((relation, table)))
}

enum ProjectionInput<'a> {
    Literal(Expression),
    Column(&'a [Node]),
    Star(&'a [Node]),
}

fn ordinary_identifier(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn bind_column<'sql, E>(
    path: &'sql [Node],
    relation: &BoundTable<'_>,
    table: &Table,
    case_sensitive: bool,
) -> Result<(Expression, &'sql [u8]), BindError<E>> {
    let [qualifier @ .., name] = path else {
        unreachable!("nonempty column path")
    };
    if matches_qualifiers(qualifier, relation, case_sensitive) {
        if let Some(column) = table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name.as_text()))
        {
            return Ok((
                Expression::Column {
                    id: column.id,
                    ty: column.ty,
                },
                name.as_text(),
            ));
        }
    }
    Err(BindError::UnknownColumn(qualified_name(path)))
}

fn qualified_name(path: &[Node]) -> Vec<u8> {
    path.iter()
        .map(Node::as_text)
        .collect::<Vec<_>>()
        .join(&b'.')
}

fn matches_qualifiers(qualifier: &[Node], relation: &BoundTable<'_>, case_sensitive: bool) -> bool {
    let matches = |a: &[u8], b: &[u8]| {
        if case_sensitive {
            a == b
        } else {
            a.eq_ignore_ascii_case(b)
        }
    };
    let visible_table = relation.alias.unwrap_or(&relation.name);
    match qualifier {
        [] => true,
        [table] => matches(table.as_text(), visible_table),
        [database, table] => {
            matches(database.as_text(), &relation.database)
                && matches(table.as_text(), visible_table)
        }
        _ => unreachable!("column path has at most three parts"),
    }
}

fn bind_literal(node: &Node, context: QueryContext<'_>) -> Option<Expression> {
    let literal = node.literal().filter(|literal| !literal.hidden)?;
    match literal.kind {
        LiteralKind::Null if literal.integer == 0 => Some(Expression::Null),
        LiteralKind::Integer | LiteralKind::Unsigned => {
            let length = i16::try_from(literal.text.len()).ok()?;
            let precision = integral_literal_precision(length, context.decimal_integers, false, 0);
            if literal.kind == LiteralKind::Integer {
                Some(Expression::SignedInteger {
                    value: literal.integer as i64,
                    length,
                    precision,
                })
            } else {
                Some(Expression::UnsignedInteger {
                    value: literal.integer,
                    length,
                    precision,
                })
            }
        }
        _ => None,
    }
}

pub fn integral_literal_precision(
    token_length: i16,
    infer_decimal_integer: bool,
    arithmetic: bool,
    minimum: i16,
) -> i16 {
    if !infer_decimal_integer {
        token_length
    } else if !arithmetic {
        20
    } else {
        let precision = match token_length {
            ..=4 => 4,
            5..=8 => 8,
            9..=16 => 16,
            _ => 20,
        };
        minimum.max(precision)
    }
}
