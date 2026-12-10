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
    DatabaseDefinitionSyntax, IndexKind, IndexMethod, IndexParserPropertyKind, Node, NodeKind,
    TableIndexSource, TableIndexSyntax, TableMutationSyntax, TableNameSyntax,
};

pub use binding::ddl::CreateIndex;
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use fulltext_analysis::{AnalyzerConfig, Parser, ParserPropertyValue};

use crate::{StatementError, TableReference};

pub enum DdlStatement<'sql> {
    CreateTable(CreateTable<'sql>),
    DropTables { relations: Vec<TableReference<'sql>>, if_exists: bool },
    CreateIndex(CreateIndex<'sql>),
    DropIndex { table: TableReference<'sql>, name: &'sql [u8] },
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
    DropDatabase { name: &'sql [u8], if_exists: bool },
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
                elements: syntax.elements,
            })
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
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or(StatementError::Unsupported)?,
        ),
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
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub ignored_engines: Vec<&'sql [u8]>,
    elements: &'sql [Node],
}

pub struct CreateTableElements {
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
}

pub struct InlineIndex {
    pub name: Vec<u8>,
    pub slot: usize,
    pub kind: InlineIndexKind,
}

pub enum InlineIndexKind {
    Ordinary,
    Fulltext { parser: Vec<u8>, properties: Vec<u8> },
}

impl CreateTable<'_> {
    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements<E>(&self) -> Result<CreateTableElements, StatementError<E>> {
        self.bind_elements_for_storage(false)
    }

    pub fn bind_elements_for_storage<E>(&self, allow_lobs: bool) -> Result<CreateTableElements, StatementError<E>> {
        let columns = self.bind_storage_columns(allow_lobs)?;
        let indexes = bind_inline_indexes(self.declared_indexes(), &columns)?;
        Ok(CreateTableElements { columns, indexes })
    }

    /// Rebuild the row layout from a stored CREATE TABLE statement.
    /// The catalog supplies the current set of indexes independently.
    pub fn bind_storage_columns<E>(&self, allow_lobs: bool) -> Result<Vec<ColumnDefinition>, StatementError<E>> {
        let columns = self.elements.iter()
            .filter(|element| !matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        let allow_hidden_key = self.declared_indexes().any(|index| index.kind == IndexKind::Fulltext);
        binding::ddl::bind_table_columns(columns, allow_lobs, allow_hidden_key).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => StatementError::Unsupported,
            binding::ddl::ColumnError::UnknownColumn => StatementError::UnknownColumn,
        })
    }

    fn declared_indexes(&self) -> impl Iterator<Item = TableIndexSyntax<'_>> {
        self.elements.iter().filter_map(|element| match element.table_index_source() {
            Some(TableIndexSource::Explicit(index)) => Some(index),
            _ => None,
        })
    }
}

fn bind_inline_indexes<'sql, E>(
    declarations: impl Iterator<Item = TableIndexSyntax<'sql>>,
    columns: &[ColumnDefinition],
) -> Result<Vec<InlineIndex>, StatementError<E>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for index in declarations {
        let mut keys = index.columns();
        let key = keys.next().ok_or(StatementError::Unsupported)?;
        if index.method != IndexMethod::Default || index.partition.is_some() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction
        {
            return Err(StatementError::Unsupported);
        }
        let column = key.plain_name.ok_or(StatementError::Unsupported)?;
        let name = index.name.or((index.kind == IndexKind::Fulltext).then_some(column))
            .filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or(StatementError::Unsupported)?;
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(StatementError::DuplicateIndex);
        }
        let slot = columns.iter().position(|item| item.visible && name_matches(false, &item.name, column))
            .ok_or(StatementError::UnknownColumn)?;
        let definition = &columns[slot];
        let kind = match index.kind {
            IndexKind::Normal
                if index.options.is_empty()
                    && columns[0].visible
                    && definition.key_position == 0
                    && definition.data_type.supports_native_index_key() =>
            {
                InlineIndexKind::Ordinary
            }
            IndexKind::Fulltext => {
                let ColumnKind::Varchar(collation) = definition.data_type else {
                    return Err(StatementError::Unsupported);
                };
                bind_fulltext_options(index.options, collation)?
            }
            _ => return Err(StatementError::Unsupported),
        };
        indexes.push(InlineIndex { name: name.to_vec(), slot, kind });
    }
    Ok(indexes)
}

fn bind_fulltext_options<E>(
    options: &[Node], collation: sql_types::TextCollation,
) -> Result<InlineIndexKind, StatementError<E>> {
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
            NgramTokenSize => "ngram_token_size",
            MinNgramSize => "min_ngram_size",
            MaxNgramSize => "max_ngram_size",
            IkMode => {
                let text = std::str::from_utf8(property.text).map_err(|_| StatementError::InvalidArgument)?;
                values.push(("ik_mode", ParserPropertyValue::Text(text)));
                continue;
            }
            StopwordTable | DictTable | QuantifierTable => return Err(StatementError::Unsupported),
        };
        values.push((name, ParserPropertyValue::Integer(property.number)));
    }
    let properties = AnalyzerConfig::ddl_properties(parser, collation, values).map_err(|_| StatementError::InvalidArgument)?;
    Ok(InlineIndexKind::Fulltext {
        parser: parser.name().as_bytes().to_vec(),
        properties: properties.into_bytes(),
    })
}
