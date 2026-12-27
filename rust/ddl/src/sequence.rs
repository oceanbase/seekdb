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

//! Standalone sequences share option parsing and counter bounds with SERIAL
//! and IDENTITY. Resolve OWNED BY only after the sequence edit succeeds.
use binding::declaration::table_name;
use crate::{
    notices::{missing_relation, relation_exists, Notices},
    Ddl,
};
use catalog::{Oid, TableName};
use catalog_types::column_history::{
    ColumnDefinition, ColumnKind, SequenceChanges, SequenceError, SequenceOptions,
};
use parser::{Node, NodeKind, TableReference};
use sql_error::{Diagnostic, SqlState};
use sql_types::IntegerWidth;

pub(crate) struct Sequence<'sql> {
    target: TableReference<'sql>,
    action: Action<'sql>,
}

enum Action<'sql> {
    Create {
        if_not_exists: bool,
        unlogged: bool,
        definition: Definition<'sql>,
        owner: Option<Owner<'sql>>,
    },
    Alter {
        if_exists: bool,
        new_owner: Option<&'sql str>,
        // An ownership-only change must leave the counter untouched.
        definition: Option<Definition<'sql>>,
        owner: Option<Owner<'sql>>,
    },
    Persistence(bool),
}

struct Definition<'sql> {
    ty: Option<&'sql Node>,
    changes: SequenceChanges,
}

enum Owner<'sql> {
    Column(TableReference<'sql>, &'sql str),
    Detach,
}

impl<'sql> Sequence<'sql> {
    pub(crate) fn prepare(node: &'sql Node) -> error::Result<Self> {
        if node.kind() == NodeKind::AlterPersistence {
            let (name, unlogged) = node.sequence_persistence().ok_or_else(sql_error::syntax)?;
            return Ok(Self { target: name.into(), action: Action::Persistence(unlogged) });
        }
        let (name, optional, unlogged, temporary, entries) =
            node.sequence_options().ok_or_else(sql_error::syntax)?;
        let mut target = TableReference::from(name);
        if temporary {
            if target.schema.is_some_and(|schema| schema != b"pg_temp") {
                return Err(Diagnostic::error(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "cannot create temporary relation in non-temporary schema",
                )
                .into());
            }
            target.schema = Some(b"pg_temp");
        }
        let owner = match node.sequence_owner().map_err(|_| {
            let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid OWNED BY option");
            error.hint = Some("Specify OWNED BY table.column or OWNED BY NONE.".into());
            error
        })? {
            Some(Some((name, column))) => Some(Owner::Column(name.into(), std::str::from_utf8(column.as_text())?)),
            Some(None) => Some(Owner::Detach),
            None => None,
        };
        let mut types = node.sequence_types();
        let ty = types.next();
        if types.next().is_some() {
            return Err(sql_error::syntax());
        }
        let mut entries = entries.peekable();
        let has_changes = ty.is_some() || entries.peek().is_some();
        let definition = Definition { ty, changes: changes(entries)? };
        let action = if node.kind() == NodeKind::AlterSequence {
            Action::Alter {
                if_exists: optional,
                new_owner: node.sequence_new_owner().map(std::str::from_utf8).transpose()?,
                definition: has_changes.then_some(definition),
                owner,
            }
        } else {
            Action::Create { if_not_exists: optional, unlogged, definition, owner }
        };
        Ok(Self { target, action })
    }

    pub(crate) fn creation_target(&self) -> Option<TableReference<'sql>> {
        matches!(self.action, Action::Create { .. }).then_some(self.target)
    }

    pub(crate) fn allowed_in_function(&self) -> bool {
        !matches!(self.action, Action::Persistence(_))
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        match self.action {
            Action::Create { if_not_exists, unlogged, definition, owner } => {
                let (name, ty, options) = ddl.resolve(|resolver| {
                    let name = resolver.creation_target(table_name(self.target)?)?;
                    let width =
                        definition.ty.map(|node| width(resolver, node)).transpose()?.unwrap_or(IntegerWidth::I64);
                    let ty = sql_types::SqlType::integer(width).ok_or_else(sql_error::syntax)?.oid();
                    if resolver.builtin_type(ty.name())? != Some(ty) {
                        return Err(catalog::Error::InvalidCatalog.into());
                    }
                    let options =
                        definition.changes.apply(ColumnKind::Signed(width), None).map_err(invalid_options)?;
                    Ok((name, ty, options))
                })?;
                match ddl.create_sequence(name, ty, options, unlogged) {
                    Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                        relation_exists(name.table, if_not_exists, notices)?;
                    }
                    result => {
                        result?;
                        if let Some(owner @ Owner::Column(..)) = owner {
                            ddl.alter_sequence_owner(name, owner)?;
                        }
                    }
                }
                Ok("CREATE SEQUENCE")
            }
            Action::Alter { if_exists, definition, owner, new_owner } => {
                let result = ddl.lookup_name(self.target).and_then(|name| {
                    if let Some(role) = new_owner {
                        ddl.execute_with_role_dependencies(|catalog| Ok(catalog.change_sequence_owner(name, role)?))?;
                    }
                    if let Some(Definition { ty, mut changes }) = definition {
                        if let Some(ty) = ty {
                            changes.width = Some(ddl.resolve(|resolver| width(resolver, ty))?);
                        }
                        ddl.execute(|catalog| ddl.apply_persistence(catalog.alter_sequence(name, &changes)?))?;
                    }
                    Ok(name)
                });
                match result {
                    Err(e)
                        if if_exists
                            && matches!(e.find::<catalog::Error>(), Some(catalog::Error::TableNotFound)) =>
                    {
                        missing_relation(notices, self.target.name);
                    }
                    result => {
                        let name = result?;
                        if let Some(owner) = owner {
                            ddl.alter_sequence_owner(name, owner)?;
                        }
                    }
                }
                Ok("ALTER SEQUENCE")
            }
            Action::Persistence(unlogged) => {
                let name = ddl.lookup_name(self.target)?;
                ddl.execute(|catalog| ddl.apply_persistence(catalog.stage_sequence_persistence(name, unlogged)?))?;
                Ok("ALTER SEQUENCE")
            }
        }
    }
}

pub(crate) fn invalid_options(error: SequenceError) -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, error.to_string()).into()
}

fn width(resolver: catalog::Resolver<'_, '_>, ty: &Node) -> error::Result<IntegerWidth> {
    match binding::declaration::declared_type_oid(resolver, ty)? {
        Some(Oid::INT2) => Ok(IntegerWidth::I16),
        Some(Oid::INT4) => Ok(IntegerWidth::I32),
        Some(Oid::INT8) => Ok(IntegerWidth::I64),
        _ => Err(invalid_options(SequenceError::Type)),
    }
}

pub(crate) fn changes(options: impl Iterator<Item = (NodeKind, i64)>) -> error::Result<SequenceChanges> {
    let mut changes = SequenceChanges::default();
    for (option, n) in options {
        let repeated = match option {
            NodeKind::SequenceStart => changes.start.replace(n).is_some(),
            NodeKind::SequenceIncrement => changes.increment.replace(n).is_some(),
            NodeKind::SequenceMinimum => changes.min.replace(Some(n)).is_some(),
            NodeKind::SequenceMaximum => changes.max.replace(Some(n)).is_some(),
            NodeKind::SequenceNoMinimum => changes.min.replace(None).is_some(),
            NodeKind::SequenceNoMaximum => changes.max.replace(None).is_some(),
            NodeKind::SequenceCycle => changes.cycle.replace(n != 0).is_some(),
            NodeKind::SequenceCache => changes.cache.replace(n).is_some(),
            NodeKind::SequenceRestart => changes.restart.replace(None).is_some(),
            NodeKind::SequenceRestartWith => changes.restart.replace(Some(n)).is_some(),
            _ => return Err(sql_error::unsupported()),
        };
        if repeated {
            return Err(sql_error::syntax());
        }
    }
    Ok(changes)
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    fn create_sequence(
        &self,
        name: TableName<'_>,
        ty: Oid,
        options: SequenceOptions,
        unlogged: bool,
    ) -> error::Result<Oid> {
        self.execute(|catalog| {
            catalog.require_vacant_table(name)?;
            Ok(catalog.stage_sequence(name, ty, options, unlogged)?)
        })
    }

    pub(crate) fn create_serial_sequence(
        &self,
        table: TableName<'_>,
        column: &ColumnDefinition,
        unlogged: bool,
    ) -> error::Result<Oid> {
        let options = SequenceChanges::default().apply(column.data_type, None).map_err(invalid_options)?;
        let ty = column.sql_type.as_ref().ok_or_else(sql_error::unsupported)?.oid();
        let column = std::str::from_utf8(&column.name).map_err(|_| sql_error::syntax())?;
        let name = self.with_catalog(|catalog| Ok(catalog.sequence_name(table, column)?))?;
        self.create_sequence(TableName { schema: table.schema, table: &name }, ty, options, unlogged)
    }

    fn alter_sequence_owner(&self, name: TableName<'_>, owner: Owner<'_>) -> error::Result<()> {
        let owner = match owner {
            Owner::Column(table, column) => Some((self.lookup_name(table)?, column)),
            Owner::Detach => None,
        };
        self.execute(|catalog| Ok(catalog.alter_sequence_owner(name, owner)?))
    }

    pub(crate) fn own_sequences(&self, name: TableName<'_>, owners: &[(Oid, i64)]) -> error::Result<()> {
        if owners.is_empty() {
            return Ok(());
        }
        self.with_catalog(|catalog| Ok(catalog.own_sequences(name, owners)?))
    }
}
