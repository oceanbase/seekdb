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

use parser::TableReference;
use parser::Node;

pub struct CreateTable<'sql> {
    pub on_commit: parser::OnCommit,
    pub storage: Vec<catalog::RelationOption<'sql>>,
    pub inherits: Vec<TableReference<'sql>>,
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub unlogged: bool,
    pub partition: Option<(&'sql Node, &'sql [Node])>,
    pub elements: &'sql [Node],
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
    if node.foreign_server().is_some() {
        return Err(sql_error::unsupported());
    }
    let syntax = super::columns::create_table(node).ok_or_else(sql_error::unsupported)?;
    Ok(CreateTable {
        on_commit: syntax.on_commit,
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
}
