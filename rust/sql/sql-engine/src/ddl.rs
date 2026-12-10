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

use parser::{
    DatabaseDefinitionSyntax, IndexColumnSyntax, IndexKind, IndexMethod, IndexParserPropertyKind, Node, NodeKind,
    TableIndexSource, TableMutationSyntax, TableNameSyntax,
};

pub use binding::ddl::CreateIndex;
use catalog_metadata::column_history::ColumnDefinition;
use fulltext_analysis::{AnalyzerConfig, Parser};

use crate::{StatementError, TableReference};

const MAX_FULLTEXT_COLUMNS: usize = 64;

pub enum DdlStatement<'sql> {
    CreateTable(CreateTable<'sql>),
    CreateUpdatableView { name: TableReference<'sql>, source: TableReference<'sql>, replace: bool },
    DropViews { relations: Vec<TableReference<'sql>>, if_exists: bool },
    RebuildTable { target: TableReference<'sql>, optimize: bool },
    ForkTable { source: TableReference<'sql>, destination: TableReference<'sql> },
    RenameTables { tables: Vec<(TableReference<'sql>, TableReference<'sql>)>, alter: bool },
    DropTables { relations: Vec<TableReference<'sql>>, if_exists: bool },
    CreateIndex(CreateIndex<'sql>),
    CreateFulltextIndex(CreateFulltextIndex<'sql>),
    DropIndex { table: TableReference<'sql>, name: &'sql [u8] },
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
    DropDatabase { name: &'sql [u8], if_exists: bool },
    Freeze { major: bool },
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, StatementError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => {
            let ddl = binding::ddl::create_table(node).map_err(|error| match error {
                binding::ddl::CreateTableError::Unsupported => StatementError::Unsupported,
                binding::ddl::CreateTableError::InvalidEngine => StatementError::Syntax,
            })?;
            let syntax = ddl.syntax;
            DdlStatement::CreateTable(CreateTable {
                target: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                if_not_exists: syntax.if_not_exists,
                ignored_engines: ddl.ignored_engines,
                default_collation: ddl.default_collation,
                elements: syntax.elements,
                partition: syntax.partition,
            })
        }
        NodeKind::CreateView => {
            let view = node.view_definition().ok_or(StatementError::Unsupported)?;
            let query = view.query.as_query().ok_or(StatementError::Unsupported)?;
            let [source] = query.sources() else { return Err(StatementError::Unsupported); };
            let source = source.as_named_table().ok_or(StatementError::Unsupported)?;
            let mut projections = query.projections();
            if view.alter || !view.columns.is_empty() || !view.definer.is_empty()
                || view.check != parser::ViewCheck::None
                || !query.has_only_projection_source_filter() || query.filter().is_some()
                || projections.len() != 1 || !projections.next().is_some_and(|p| p.is_plain_star())
            {
                return Err(StatementError::Unsupported);
            }
            DdlStatement::CreateUpdatableView {
                name: table_reference(TableNameSyntax::from_relation(view.relation)),
                source: TableReference::from(&source),
                replace: view.replace,
            }
        }
        NodeKind::DropView => {
            let Some(TableMutationSyntax::Drop { relations, view: true, if_exists, .. }) = node.table_mutation() else {
                return Err(StatementError::Unsupported);
            };
            let relations = relations.iter().map(|relation| {
                table_reference(TableNameSyntax::from_relation(relation))
            }).collect();
            DdlStatement::DropViews { relations, if_exists }
        }
        NodeKind::OptimizeTable => {
            let Some(TableMutationSyntax::Optimize([relation])) = node.table_mutation() else {
                return Err(StatementError::Unsupported);
            };
            DdlStatement::RebuildTable {
                target: table_reference(TableNameSyntax::from_relation(relation)),
                optimize: true,
            }
        }
        NodeKind::ForkTable => {
            let copy = node.table_copy().ok_or(StatementError::Unsupported)?;
            DdlStatement::ForkTable {
                source: table_reference(copy.source),
                destination: table_reference(copy.destination),
            }
        }
        NodeKind::DropTable => {
            let Some(TableMutationSyntax::Drop { relations, view: false, temporary: false, if_exists }) =
                node.table_mutation()
            else {
                return Err(StatementError::Unsupported);
            };
            let relations = relations.iter().map(|relation| {
                let name = TableNameSyntax::from_relation(relation);
                TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() }
            }).collect();
            DdlStatement::DropTables { relations, if_exists }
        }
        NodeKind::RenameTables => {
            let Some(parser::TableMutationSyntax::Rename(rename)) = node.table_mutation() else {
                return Err(StatementError::Unsupported);
            };
            let tables = rename.pairs().map(|(source, destination)| {
                (table_reference(source), table_reference(destination))
            }).collect();
            DdlStatement::RenameTables { tables, alter: false }
        }
        NodeKind::CreateIndex => {
            let index = node.create_index().ok_or(StatementError::Unsupported)?;
            if index.kind == IndexKind::Fulltext {
                if !index.hints.is_empty() || index.name.database.is_some() {
                    return Err(StatementError::Unsupported);
                }
                let keys = index.columns();
                let options = index.options();
                DdlStatement::CreateFulltextIndex(bind_fulltext_index(
                    index.table,
                    Some(index.name.table.as_text()),
                    index.method,
                    index.partition,
                    keys,
                    options,
                    index.if_not_exists,
                )?)
            } else {
                DdlStatement::CreateIndex(
                    binding::ddl::create_index(node).ok_or(StatementError::Unsupported)?,
                )
            }
        }
        NodeKind::AlterTable => {
            let alter = node.alter_table().ok_or(StatementError::Unsupported)?;
            let [action] = alter.actions else {
                return Err(StatementError::Unsupported);
            };
            if action.kind() == NodeKind::TableForce && alter.hints.is_empty() {
                return Ok(Some(DdlStatement::RebuildTable { target: table_reference(alter.name), optimize: false }));
            }
            if let Some(destination) = action.table_rename_target() {
                if !alter.hints.is_empty() {
                    return Err(StatementError::Unsupported);
                }
                let tables = vec![(table_reference(alter.name), table_reference(destination))];
                return Ok(Some(DdlStatement::RenameTables { tables, alter: true }));
            }
            let index = action.index_addition().ok_or(StatementError::Unsupported)?;
            if index.kind != IndexKind::Fulltext || !alter.hints.is_empty() {
                return Err(StatementError::Unsupported);
            }
            let mut build = bind_fulltext_index(
                alter.name,
                index.name,
                index.method,
                index.partition,
                index.columns(),
                index.options,
                false,
            )?;
            build.alter = true;
            DdlStatement::CreateFulltextIndex(build)
        }
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    database: syntax.table.database.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateDatabase => {
            let Some(DatabaseDefinitionSyntax::Create { name, if_not_exists, options }) =
                node.database_definition()
            else {
                return Err(StatementError::Unsupported);
            };
            if !options.is_empty() {
                return Err(StatementError::Unsupported);
            }
            DdlStatement::CreateDatabase { name, if_not_exists }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropDatabase { name: syntax.name, if_exists: syntax.if_exists }
        }
        NodeKind::Freeze => {
            let Some(parser::FreezeSyntax { major, target: parser::FreezeTarget::All }) = node.freeze() else {
                return Err(StatementError::Unsupported);
            };
            DdlStatement::Freeze { major }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub struct CreateFulltextIndex<'sql> {
    pub table: TableReference<'sql>,
    pub name: &'sql [u8],
    pub columns: Vec<&'sql [u8]>,
    pub parser: Vec<u8>,
    pub properties: Vec<u8>,
    pub if_not_exists: bool,
    pub alter: bool,
}

fn table_reference(table: parser::TableNameSyntax<'_>) -> TableReference<'_> {
    TableReference { database: table.database.map(Node::as_text), name: table.table.as_text() }
}

fn index_column<'sql, E>(
    method: IndexMethod,
    partition: Option<&Node>,
    mut keys: impl ExactSizeIterator<Item = IndexColumnSyntax<'sql>>,
) -> Result<&'sql [u8], StatementError<E>> {
    let key = keys.next().ok_or(StatementError::Unsupported)?;
    if method != IndexMethod::Default || partition.is_some() || keys.len() != 0
        || key.prefix.is_some() || key.explicit_direction
    {
        return Err(StatementError::Unsupported);
    }
    key.plain_name.ok_or(StatementError::Unsupported)
}

fn bind_fulltext_index<'sql, E>(
    table: TableNameSyntax<'sql>,
    name: Option<&'sql [u8]>,
    method: IndexMethod,
    partition: Option<&Node>,
    keys: impl ExactSizeIterator<Item = IndexColumnSyntax<'sql>>,
    options: &[Node],
    if_not_exists: bool,
) -> Result<CreateFulltextIndex<'sql>, StatementError<E>> {
    let columns = fulltext_columns(method, partition, keys)?;
    let name = index_name(Some(name.unwrap_or(columns[0])))?;
    let (parser, properties) = bind_fulltext_options(options)?;
    Ok(CreateFulltextIndex {
        table: TableReference {
            database: table.database.map(Node::as_text),
            name: table.table.as_text(),
        },
        name,
        columns,
        parser,
        properties,
        if_not_exists,
        alter: false,
    })
}

fn fulltext_columns<'sql, E>(
    method: IndexMethod,
    partition: Option<&Node>,
    keys: impl ExactSizeIterator<Item = IndexColumnSyntax<'sql>>,
) -> Result<Vec<&'sql [u8]>, StatementError<E>> {
    if method != IndexMethod::Default || partition.is_some() || keys.len() == 0 {
        return Err(StatementError::Unsupported);
    }
    if keys.len() > MAX_FULLTEXT_COLUMNS {
        return Err(StatementError::TooManyIndexColumns);
    }
    let mut columns: Vec<&[u8]> = Vec::with_capacity(keys.len());
    for key in keys {
        let column = key.plain_name.ok_or(StatementError::Unsupported)?;
        if key.prefix.is_some() || key.explicit_direction
            || columns.iter().any(|name| catalog_metadata::name_matches(false, name, column))
        {
            return Err(StatementError::Unsupported);
        }
        columns.push(column);
    }
    Ok(columns)
}

fn index_name<E>(name: Option<&[u8]>) -> Result<&[u8], StatementError<E>> {
    name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
        .ok_or(StatementError::Unsupported)
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub ignored_engines: Vec<&'sql [u8]>,
    default_collation: sql_types::TextCollation,
    elements: &'sql [Node],
    partition: Option<&'sql Node>,
}

pub struct CreateTableElements {
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
    pub partition: Option<crate::Partitioning>,
}

pub struct InlineIndex {
    pub name: Vec<u8>,
    pub first_slot: usize,
    pub kind: InlineIndexKind,
}

pub enum InlineIndexKind {
    Ordinary { unique: bool },
    Fulltext { additional_slots: Vec<usize>, parser: Vec<u8>, properties: Vec<u8> },
}

impl CreateTable<'_> {
    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements<E>(&self) -> Result<CreateTableElements, StatementError<E>> {
        self.bind_elements_for_storage(false)
    }

    pub fn bind_elements_for_storage<E>(&self, allow_lobs: bool) -> Result<CreateTableElements, StatementError<E>> {
        let columns = self.bind_storage_columns(allow_lobs)?;
        let indexes = bind_inline_indexes(self.elements, &columns, self.partition.is_some())?;
        let partition = self.bind_partition(&columns)?;
        Ok(CreateTableElements { columns, indexes, partition })
    }

    /// Rebuild the row layout from a stored CREATE TABLE statement.
    /// The catalog supplies the current set of indexes independently.
    pub fn bind_storage_columns<E>(&self, allow_lobs: bool) -> Result<Vec<ColumnDefinition>, StatementError<E>> {
        let columns = self.elements.iter()
            .filter(|element| !matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        binding::ddl::bind_table_columns(columns, allow_lobs, true, self.partition.is_some(), self.default_collation).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => StatementError::Unsupported,
            binding::ddl::ColumnError::UnknownColumn => StatementError::UnknownColumn,
        })
    }

    pub fn bind_partition<E>(&self, columns: &[ColumnDefinition]) -> Result<Option<crate::Partitioning>, StatementError<E>> {
        self.partition.map(|node| crate::partition::bind(node, columns)).transpose()
    }

}

fn bind_inline_indexes<'sql, E>(
    elements: &'sql [Node],
    columns: &[ColumnDefinition],
    partitioned: bool,
) -> Result<Vec<InlineIndex>, StatementError<E>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let (kind, indexed, name, options) = match element.table_index_source() {
            Some(TableIndexSource::Explicit(index)) => {
                let indexed = if index.kind == IndexKind::Fulltext {
                    fulltext_columns(index.method, index.partition, index.columns())?
                } else {
                    vec![index_column(index.method, index.partition, index.columns())?]
                };
                (index.kind, indexed, index.name, index.options)
            }
            Some(TableIndexSource::Column { name, unique: true, .. }) => {
                (IndexKind::Unique, vec![name.as_text()], Some(name.as_text()), &[][..])
            }
            _ => continue,
        };
        let default_name = matches!(kind, IndexKind::Fulltext | IndexKind::Unique).then_some(indexed[0]);
        let name = index_name(name.or(default_name))?;
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(StatementError::DuplicateIndex);
        }
        let mut slots = indexed.iter().map(|column| {
            columns.iter().position(|item| item.visible && name_matches(false, &item.name, column))
                .ok_or(StatementError::UnknownColumn)
        }).collect::<Result<Vec<_>, _>>()?;
        let first_slot = slots.remove(0);
        let definition = &columns[first_slot];
        let kind = match kind {
            IndexKind::Normal | IndexKind::Unique
                if options.is_empty()
                    && definition.key_position == 0
                    && definition.data_type.supports_native_index_key()
                    && match kind {
                        IndexKind::Unique => !partitioned,
                        _ => columns[0].visible,
                    } =>
            {
                InlineIndexKind::Ordinary { unique: kind == IndexKind::Unique }
            }
            IndexKind::Fulltext
                if definition.data_type.supports_native_fulltext()
                    && slots.iter().all(|&slot| columns[slot].data_type.supports_native_fulltext()
                        && columns[slot].text_collation == definition.text_collation) =>
            {
                let (parser, properties) = bind_fulltext_options(options)?;
                InlineIndexKind::Fulltext { additional_slots: slots, parser, properties }
            }
            _ => return Err(StatementError::Unsupported),
        };
        indexes.push(InlineIndex { name: name.to_vec(), first_slot, kind });
    }
    Ok(indexes)
}

fn bind_fulltext_options<E>(
    options: &[Node],
) -> Result<(Vec<u8>, Vec<u8>), StatementError<E>> {
    let mut parser = None;
    let mut properties = None;
    let mut local = false;
    for option in options {
        match option.kind() {
            NodeKind::ParserName if parser.is_none() => {
                parser = Some(Parser::parse(option.index_parser_name())
                    .map_err(|_| StatementError::InvalidArgument)?);
            }
            NodeKind::ParserProperties if properties.is_none() => properties = Some(option),
            NodeKind::IndexScope if !local && !option.index_option_global() => local = true,
            _ => return Err(StatementError::Unsupported),
        }
    }
    let parser = parser.unwrap_or(Parser::Space);
    let mut values = Vec::new();
    for property in properties.into_iter().flat_map(Node::index_parser_properties) {
        use IndexParserPropertyKind::*;
        let name = match property.kind {
            MinTokenSize => "min_token_size",
            MaxTokenSize => "max_token_size",
            MinNgramSize => "min_ngram_size",
            MaxNgramSize => "max_ngram_size",
            StopwordTable | DictTable | QuantifierTable => return Err(StatementError::Unsupported),
        };
        values.push((name, property.number));
    }
    let properties = AnalyzerConfig::ddl_properties(parser, values)
        .map_err(|_| StatementError::InvalidArgument)?;
    Ok((parser.name().as_bytes().to_vec(), properties.into_bytes()))
}
