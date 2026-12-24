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

use parser::{Node, NodeKind, TableReference};

pub(crate) fn check_on_commit(
    name: &parser::TableNameSyntax<'_>,
    temporary: bool,
    action: parser::OnCommit,
) -> error::Result<()> {
    if action != parser::OnCommit::Default && !temporary && !name.schema.is_some_and(|s| s.as_text() == b"pg_temp") {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_TABLE_DEFINITION,
            "ON COMMIT can only be used on temporary tables",
        ).into());
    }
    Ok(())
}

pub(crate) fn check_column_overrides(options: &[Node], kind: &str) -> error::Result<()> {
    if options.iter().filter_map(Node::partition_column_options)
        .flatten().any(|attr| attr.kind() == NodeKind::IdentityColumn)
    {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!("identity columns are not supported on {kind}"),
        ).into());
    }
    Ok(())
}

pub(crate) struct CreateTable<'sql> {
    pub(crate) on_commit: parser::OnCommit,
    pub(crate) storage: Vec<catalog::RelationOption<'sql>>,
    pub(crate) inherits: Vec<TableReference<'sql>>,
    pub(crate) target: TableReference<'sql>,
    pub(crate) if_not_exists: bool,
    pub(crate) unlogged: bool,
    pub(crate) partition: Option<(&'sql Node, &'sql [Node])>,
    pub(crate) elements: &'sql [Node],
}

pub(crate) fn table_target(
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

pub(crate) fn prepare<'sql>(
    node: &'sql Node,
    syntax: parser::CreateTableSyntax<'sql>,
) -> error::Result<CreateTable<'sql>> {
    if node.foreign_server().is_some() {
        return Err(sql_error::unsupported());
    }
    let partition = syntax.partition.map(|node| node.pg_partition_key().ok_or_else(sql_error::unsupported)).transpose()?;
    Ok(CreateTable {
        on_commit: syntax.on_commit,
        storage: crate::table::options::bind(syntax.storage, false, syntax.partition.is_some())?,
        inherits: syntax.inherits.iter().map(|parent| parser::TableNameSyntax::from_relation(parent).into()).collect(),
        target: table_target(syntax.name, syntax.temporary, syntax.unlogged)?,
        if_not_exists: syntax.if_not_exists,
        unlogged: syntax.unlogged,
        elements: syntax.elements,
        partition,
    })
}
