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

use super::{compile_write, Access, ExecContext, Writer};
use crate::rows::BindingId;
use catalog::Relation;
use sql_error::{Diagnostic, SqlState};
use values::ScalarValue;

pub(super) struct Conflict {
    arbiters: Vec<engine::TabletId>,
    keys: Vec<usize>,
    nulls_not_distinct: bool,
    update: Option<crate::CompiledWrite<BindingId>>,
    pub(super) parameters: Vec<Option<sql_types::SqlType>>,
}

impl Conflict {
    pub(super) fn compile(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        table: &Relation,
        target: parser::query::ConflictTarget<'_>,
        insert: &super::WritePlan,
        types: crate::catalog::Parameters<'_>,
    ) -> error::Result<Self> {
        if table.has_descendants()
            || table.is_partitioned()
            // The insert path runs its own triggers before arbitration.
            // An UPDATE action also needs its own statement-trigger phases.
            || table.row_triggers(catalog::TriggerEvent::Update).any(|trigger|
                trigger.before() || !matches!(trigger.program, catalog::TriggerProgram::Block(_)))
            || [true, false].into_iter().any(|before|
                table.statement_triggers(catalog::TriggerEvent::Update, before).next().is_some())
            || !table.generated_columns().is_empty()
            || !table.record_fields().is_empty()
        {
            return Err(sql_error::unsupported());
        }
        let leaf = table.leaf()?;
        let columns = leaf.codec.columns();
        use parser::query::ConflictTarget;
        let mut keys = Vec::new();
        let mut arbiters = Vec::new();
        match target {
            ConflictTarget::Constraint(name) => {
                let oid = access
                    .resolver()?
                    .unique_constraint_index(table.oid(), name)?;
                let tablet = if let Some(index) = table.indexes().iter().position(|i| i.oid == oid) {
                    let target = &leaf.indexes[index];
                    if !target.unique || target.predicate.is_some() {
                        return Err(sql_error::unsupported());
                    }
                    target.tablet
                } else if table
                    .primary_name
                    .as_ref()
                    .is_some_and(|n| n.as_bytes() == name)
                {
                    leaf.base.tablet
                } else {
                    return Err(sql_error::unsupported());
                };
                keys = table
                    .unique_key(tablet)
                    .and_then(|(_, parts)| parts)
                    .ok_or_else(sql_error::unsupported)?;
                arbiters.push(tablet);
            }
            ConflictTarget::Columns(names) => {
                for name in names {
                    let slot = columns
                        .iter()
                        .position(|c| {
                            c.visibility == catalog_types::ColumnVisibility::Visible
                                && c.name == name.as_text()
                        })
                        .ok_or_else(|| {
                            Diagnostic::error(
                                SqlState::UNDEFINED_COLUMN,
                                format!(
                                    "column \"{}\" does not exist",
                                    String::from_utf8_lossy(name.as_text())
                                ),
                            )
                        })?;
                    keys.push(slot);
                }
                keys.sort_unstable();
                keys.dedup();
                arbiters.extend(
                    std::iter::once(leaf.base.tablet)
                        .chain(
                            leaf.indexes
                                .iter()
                                .filter(|i| i.unique && i.predicate.is_none())
                                .map(|i| i.tablet),
                        )
                        .filter(|&tablet| {
                            table.unique_key(tablet).is_some_and(|(_, parts)| {
                                parts.is_some_and(|mut slots| {
                                    slots.sort_unstable();
                                    slots == keys
                                })
                            })
                        }),
                );
            }
        }
        if arbiters.is_empty() {
            return Err(Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                "there is no unique or exclusion constraint matching the ON CONFLICT specification",
            )
            .into());
        }
        let names = columns
            .iter()
            .map(|c| c.name.as_slice())
            .collect::<Vec<_>>();
        let nulls_not_distinct = leaf
            .indexes
            .iter()
            .any(|index| index.nulls_not_distinct && arbiters.contains(&index.tablet));
        let action = write
            .node
            .conflict_action(&names, &keys, nulls_not_distinct)
            .ok_or_else(sql_error::unsupported)?;
        let mut parameters = Vec::new();
        let update = action
            .map(|(node, count)| {
                let mut params = columns
                    .iter()
                    .map(|c| Some(c.column_type.sql_type.clone()))
                    .collect::<Vec<_>>();
                if count > 0 {
                    let crate::catalog::Parameters::Prepared(hints) = types else {
                        return Err(sql_error::unsupported());
                    };
                    let mut external = insert.parameter_types(count);
                    for (slot, hint) in external.iter_mut().zip(hints) {
                        if hint.is_some() { slot.clone_from(hint); }
                    }
                    params.extend(external);
                }
                let update = compile_write(
                    access,
                    crate::WriteSource {
                        node: &node,
                        ..write
                    },
                    crate::catalog::Parameters::Prepared(&params),
                )?;
                if count > 0 {
                    parameters = update.parameter_types(params.len()).split_off(columns.len());
                }
                Ok(update)
            })
            .transpose()?;
        Ok(Self {
            arbiters,
            keys,
            nulls_not_distinct,
            update,
            parameters,
        })
    }

    pub(super) fn apply(
        &self,
        writer: &mut Writer<'_>,
        table: &Relation,
        row: &[ScalarValue],
        external: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        affected: &mut std::collections::HashSet<Vec<u8>>,
    ) -> error::Result<bool> {
        let Some(candidate) = writer.before_insert(table, row)? else { return Ok(false) };
        let row = candidate.as_ref();
        let inserted = writer.insert_with_arbiters(table, row, Some(&self.arbiters))?;
        let Some(update) = &self.update else {
            return Ok(inserted);
        };
        let values = self
            .keys
            .iter()
            .map(|&slot| row[slot].clone())
            .collect::<Vec<_>>();
        if self.nulls_not_distinct || values.iter().all(|value| !value.is_null()) {
            let key = row_store::not_distinct_key(&values)?;
            if !affected.insert(key) {
                return Err(Diagnostic::error(
                    SqlState::CARDINALITY_VIOLATION,
                    "ON CONFLICT DO UPDATE command cannot affect row a second time",
                )
                .into());
            }
        }
        if !inserted {
            let combined;
            let values = if self.parameters.is_empty() {
                row
            } else {
                let args = external.get(..self.parameters.len()).ok_or_else(sql_error::unsupported)?;
                combined = [row, args].concat();
                &combined
            };
            let (matched, _) = update.execute(writer, table, values, eval, control)?;
            if matched == 0 {
                // A concurrent transaction committed after the statement snapshot.
                return Err(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleWrite,
                )
                .into());
            }
            if matched != 1 {
                return Err(sql_error::invalid_row());
            }
        }
        Ok(true)
    }
}
