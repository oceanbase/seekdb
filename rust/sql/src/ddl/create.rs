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

use crate::TableReference;
use parser::Node;

pub(crate) struct CreateTable<'sql> {
    pub foreign_server: Option<&'sql str>,
    pub on_commit_drop: bool,
    pub storage: Vec<catalog::RelationOption<'sql>>,
    pub inherits: Vec<TableReference<'sql>>,
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub unlogged: bool,
    pub partition: Option<(&'sql Node, &'sql [Node])>,
    pub(crate) elements: &'sql [Node],
}

pub(super) fn table_target(
    name: parser::TableNameSyntax<'_>,
    temporary: bool,
    unlogged: bool,
) -> error::Result<TableReference<'_>> {
    let schema = name.schema.map(Node::as_text);
    if temporary && unlogged {
        return Err(sql_error::syntax());
    }
    let conflict = if temporary && schema.is_some() && schema != Some(b"pg_temp") {
        Some("cannot create temporary relation in non-temporary schema")
    } else if unlogged && schema == Some(b"pg_temp") {
        Some("only temporary relations may be created in temporary schemas")
    } else {
        None
    };
    if let Some(message) = conflict {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION, message)
            .at_offset(name.schema.unwrap_or(name.table).span().start).into());
    }
    Ok(TableReference {
        schema: if temporary { Some(b"pg_temp") } else { schema },
        name: name.table.as_text(),
    })
}

pub(super) fn prepare(node: &Node) -> error::Result<CreateTable<'_>> {
    let ddl = binding::ddl::create_table(node).map_err(|error| match error {
        binding::ddl::CreateTableError::Unsupported => sql_error::unsupported(),
        binding::ddl::CreateTableError::InvalidEngine => sql_error::syntax(),
    })?;
    let syntax = ddl.syntax;
    Ok(CreateTable {
        foreign_server: node.foreign_server().map(std::str::from_utf8).transpose()?,
        on_commit_drop: syntax.on_commit_drop,
        storage: super::options::bind(syntax.storage, false, syntax.partition.is_some())?,
        inherits: syntax.inherits.iter().map(|parent| {
            let name = parser::TableNameSyntax::from_relation(parent);
            TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() }
        }).collect(),
        target: table_target(syntax.name, syntax.temporary, syntax.unlogged)?,
        if_not_exists: syntax.if_not_exists,
        unlogged: syntax.unlogged,
        elements: syntax.elements,
        partition: syntax.partition.and_then(Node::pg_partition_key),
    })
}
impl CreateTable<'_> {
    pub fn bind_elements(&self) -> error::Result<super::definition::TableElements<'_>> {
        super::definition::TableElements::bind(self.target.name, self.elements)
    }

    pub(crate) fn resolve_types(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        bound: &mut super::definition::TableElements<'_>,
        context: binding::BindingContext<'_>,
    ) -> error::Result<()> {
        for column in self.elements.iter().filter_map(Node::as_column_definition) {
            let [name] = parser::name_parts(column.name) else { return Err(sql_error::syntax()) };
            let def = bound.columns.iter_mut().find(|c| c.name == name.as_text()).ok_or(catalog::Error::MissingColumn)?;
            super::definition::resolve_column(resolver, context, column, def, None)?;
        }
        bound.validate_index_types()
    }
}
