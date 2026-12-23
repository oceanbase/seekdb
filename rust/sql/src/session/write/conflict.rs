// Copyright (c) 2025 OceanBase.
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

//! Single-row conflict handling. Only the chosen unique index arbitrates
//! conflicts. Other constraints and index writes use the ordinary row writer.
use super::{Access, Writer, compile_write};
use catalog::{AttributeColumn, Oid, Relation};
use executor::{StatementWriter, plan::write::WriteOperation};
use parser::query::{Conflict, ConflictAction};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::acl::Privileges;
use values::{Row, ScalarValue};

type Target = crate::CompiledWrite<crate::rows::BindingId>;

pub(super) struct Plan {
    key: usize,
    index: Option<Oid>,
    action: Action,
    returning: Vec<usize>,
    pub(super) columns: Vec<crate::SelectColumn>,
}

enum Action {
    Nothing,
    Update {
        update: Target,
        excluded: Vec<usize>,
    },
    Select {
        lock: bool,
        filter: Option<(usize, i64)>,
    },
}

fn column(table: &Relation, name: &[u8]) -> error::Result<usize> {
    table
        .codec()
        .columns()
        .iter()
        .position(|c| c.name == name && c.visibility == catalog_types::ColumnVisibility::Visible)
        .ok_or_else(|| {
            catalog::Error::UnknownAttribute(
                String::from_utf8_lossy(name).into_owned(),
                table.name.clone(),
            )
            .into()
        })
}

impl Plan {
    pub(super) fn bind(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        target: &Target,
        clause: Conflict<'_>,
    ) -> error::Result<Self> {
        let table = access.resolve(&target.table)?;
        let (source, _) = clause
            .insert
            .simple_insert_target()
            .ok_or_else(sql_error::unsupported)?;
        if !matches!(&target.operation, WriteOperation::Insert(rows) if rows.len() == 1)
            || table.name.as_bytes() != source.name.as_text()
            || table.has_triggers()
            || table.is_partitioned()
            || !table.generated_columns().is_empty()
            || table.codec().has_virtual_columns()
        {
            return Err(sql_error::unsupported());
        }
        let resolver = access.resolver()?;
        let role = access.actor()?;
        let attrs = table.codec().columns();
        let require = |slot: Option<usize>, modes| -> error::Result<()> {
            let attr = slot
                .map(|i| std::str::from_utf8(&attrs[i].name))
                .transpose()?
                .map(AttributeColumn::Name);
            if resolver.has_column_privilege(
                table.oid(),
                attr,
                role,
                modes,
                Privileges::default(),
            )? != Some(true)
            {
                return Err(catalog::Error::RelationPermission("table", table.name.clone()).into());
            }
            Ok(())
        };
        let selected = |node: &parser::Node| -> error::Result<usize> {
            let name = match node.column_path() {
                Some([name]) => name,
                Some([prefix, name]) if prefix.as_text() == table.name.as_bytes() => name,
                _ => return Err(sql_error::unsupported()),
            };
            let slot = column(&table, name.as_text())?;
            require(Some(slot), Privileges::SELECT)?;
            Ok(slot)
        };
        let key_name = clause.key.as_text();
        let constraint = if clause.constraint {
            let name = std::str::from_utf8(key_name)?;
            Some(
                resolver
                    .unique_constraint_index(table.oid(), name)?
                    .ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::UNDEFINED_OBJECT,
                            format!(
                                "constraint \"{name}\" for table \"{}\" does not exist",
                                table.name
                            ),
                        )
                    })?,
            )
        } else {
            None
        };
        let leaf = table.leaf()?;
        let mut arbiter = None;
        for desc in table.indexes() {
            if desc.partial || desc.exclusion || constraint.is_some_and(|oid| desc.oid != oid) {
                continue;
            }
            let index = table.index_target(desc.oid)?;
            if !index.unique || index.nulls_not_distinct {
                continue;
            }
            let Some((_, Some(slots))) = table.unique_key(index.tablet) else {
                continue;
            };
            let [slot] = slots.as_slice() else { continue };
            if constraint.is_some() || attrs[*slot].name == key_name {
                arbiter = Some((
                    *slot,
                    (index.tablet != leaf.base.tablet).then_some(desc.oid),
                ));
                break;
            }
        }
        if constraint.is_none()
            && table.primary_name.is_some()
            && attrs[table.codec().primary_slot()].name == key_name
        {
            arbiter = Some((table.codec().primary_slot(), None));
        }
        let (key, index) = arbiter.ok_or_else(|| {
            Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                "there is no unique or exclusion constraint matching the ON CONFLICT specification",
            )
        })?;
        require(Some(key), Privileges::SELECT)?;
        let action = match clause.action {
            ConflictAction::Nothing => Action::Nothing,
            ConflictAction::Select { lock, filter } => {
                if lock {
                    require(None, Privileges::UPDATE)?;
                }
                let filter = match filter {
                    None => None,
                    Some(node) => {
                        let Some((parser::BinaryOperator::Equal, left, right)) =
                            node.binary_expression()
                        else {
                            return Err(sql_error::unsupported());
                        };
                        let slot = selected(left)?;
                        let value = right
                            .literal()
                            .filter(|v| v.kind == parser::LiteralKind::Integer)
                            .ok_or_else(sql_error::unsupported)?;
                        if !matches!(
                            attrs[slot].column_type.sql_type.builtin(),
                            Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
                        ) {
                            return Err(sql_error::unsupported());
                        }
                        Some((slot, value.integer.try_into()?))
                    }
                };
                Action::Select { lock, filter }
            }
            ConflictAction::Update { node, excluded } => {
                let excluded = excluded
                    .into_iter()
                    .map(|name| {
                        let slot = column(&table, &name)?;
                        require(Some(slot), Privileges::SELECT)?;
                        Ok(slot)
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                let types = excluded
                    .iter()
                    .map(|&slot| Some(attrs[slot].column_type.sql_type.clone()))
                    .collect::<Vec<_>>();
                let update = compile_write(
                    access,
                    crate::WriteSource {
                        node: &node,
                        ..write
                    },
                    crate::catalog::Parameters::Prepared(&types),
                )?;
                if update.table.version != target.table.version {
                    return Err(error::transaction::Failure::StaleSchema.into());
                }
                Action::Update { update, excluded }
            }
        };
        let returning = clause
            .returning
            .iter()
            .map(selected)
            .collect::<error::Result<Vec<_>>>()?;
        let columns = returning
            .iter()
            .map(|&slot| {
                let attr = &attrs[slot];
                let mut col =
                    crate::system_view::column(&attr.name, attr.column_type.sql_type.oid());
                col.descriptor = attr.column_type.clone();
                col
            })
            .collect();
        Ok(Self {
            key,
            index,
            action,
            returning,
            columns,
        })
    }

    fn find(
        &self,
        writer: &Writer<'_>,
        table: &Relation,
        proposed: &Row,
    ) -> error::Result<Option<Row>> {
        let value = &proposed.values()[self.key];
        if value.is_null() {
            return Ok(None);
        }
        let leaf = table.leaf()?;
        let index = self.index.map(|oid| table.index_target(oid)).transpose()?;
        let probe = leaf.unique_probe(index, &[leaf.codec.columns()[self.key].id])?;
        let key = probe.key(std::slice::from_ref(value))?;
        let statement = writer.rows.statement();
        statement.lock_key(probe.tablet, &key)?;
        let id = if let Some(index) = index {
            let read = writer.engine.read(index.tablet, writer.snapshot, None)?;
            let Some(id) = row_store::lookup(&read, index.encoding, value)?
                .next()
                .transpose()?
            else {
                return Ok(None);
            };
            if matches!(
                self.action,
                Action::Update { .. } | Action::Select { lock: true, .. }
            ) {
                statement.lock_key(leaf.base.tablet, &row_store::key(id))?;
            }
            id
        } else {
            value
                .as_i64()
                .map_err(|_| sql_error::invalid_row())?
                .ok_or_else(sql_error::invalid_row)?
        };
        let read = writer
            .engine
            .read(leaf.base.tablet, writer.snapshot, None)?;
        let mut cursor = row_store::scan(&leaf.codec, &read, Some(id), Some(id))?;
        Ok(cursor.advance()?)
    }

    pub(super) fn execute(
        &self,
        target: &Target,
        writer: &mut Writer<'_>,
        table: &Relation,
        parameters: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
    ) -> error::Result<(u64, Option<crate::session::QueryRows>)> {
        let WriteOperation::Insert(input) = &target.operation else {
            return Err(sql_error::invalid_row());
        };
        let proposed = executor::form_write_row(
            &writer.direct(),
            table,
            &input[0],
            None,
            parameters,
            eval,
            1,
        )?;
        // PG checks the proposed tuple even if the arbiter later finds a
        // conflict. Never insert or evaluate CHECK expressions twice.
        let values = writer.normalize(proposed.values(), table, None)?;
        for (slot, column) in table.codec().columns().iter().enumerate() {
            if !column.column_type.nullable
                && column.visibility == catalog_types::ColumnVisibility::Visible
                && values[slot].is_null()
            {
                return Err(crate::diagnostic::write_failure(
                    &writer.details,
                    writer.date_style,
                    row_store::Error::NotNull { slot },
                    table,
                    &values,
                ));
            }
        }
        table.check_row(&values, writer.notice).map_err(|e| {
            crate::diagnostic::check_failure(&writer.details, writer.date_style, e, table, &values)
        })?;
        let proposed = Row::from_values(values.into_owned());
        let image = match self.find(writer, table, &proposed)? {
            None => {
                writer.insert_checked(table, proposed.values())?;
                Some(proposed)
            }
            Some(before) => match &self.action {
                Action::Nothing => None,
                Action::Select { filter, .. } => {
                    let keep = match filter {
                        Some((slot, n)) => {
                            before.values()[*slot]
                                .as_i64()
                                .map_err(|_| sql_error::invalid_row())?
                                == Some(*n)
                        }
                        None => true,
                    };
                    keep.then_some(before)
                }
                Action::Update { update, excluded } => {
                    let WriteOperation::Update { assignments, .. } = &update.operation else {
                        return Err(sql_error::invalid_row());
                    };
                    let values = excluded
                        .iter()
                        .map(|&i| proposed.values()[i].clone())
                        .collect::<Vec<_>>();
                    let mut rows = writer.direct();
                    let after = executor::form_write_row(
                        &rows,
                        table,
                        assignments,
                        Some(&before),
                        &values,
                        eval,
                        1,
                    )?;
                    let ids = assignments
                        .iter()
                        .map(|a| table.codec().columns()[a.slot.0].id)
                        .collect::<Vec<_>>();
                    rows.update(table, before.values(), after.values(), &ids)?;
                    Some(after)
                }
            },
        };
        let count = u64::from(image.is_some());
        let rows = (!self.returning.is_empty()).then(|| {
            let result = image
                .into_iter()
                .map(|row| {
                    self.returning
                        .iter()
                        .map(|&i| row.values()[i].clone())
                        .collect()
                })
                .collect();
            (self.columns.clone(), result)
        });
        Ok((count, rows))
    }
}
