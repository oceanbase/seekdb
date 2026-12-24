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

use super::Access;
use catalog::{Oid, Resolver};
use sql_error::{Diagnostic, SqlState};
use sql_spi::Slot;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

#[derive(Default, Clone)]
pub(super) struct RecordCasts(BTreeMap<Oid, Descriptor>);

#[derive(Clone)]
struct Descriptor {
    generation: i64,
    fields: Vec<Slot>,
    argument_of: Option<Oid>,
    projected: std::collections::BTreeSet<usize>,
}

impl RecordCasts {
    pub(super) fn capture(
        resolver: Resolver<'_, '_>,
        plan: &super::ReadPlan,
        constants_only: bool,
    ) -> error::Result<Self> {
        let mut records = Self::default();
        records.include(resolver, plan, constants_only)?;
        Ok(records)
    }

    pub(super) fn include(
        &mut self,
        resolver: Resolver<'_, '_>,
        plan: &super::ReadPlan,
        constants_only: bool,
    ) -> error::Result<()> {
        for reference in &plan.records {
            if reference.field.is_some() || constants_only && !reference.constant {
                continue;
            }
            sql_spi::RecordLayouts::capture([&reference.ty], |oid| {
                self.observe(resolver, oid)?;
                let desc = self.0.get_mut(&oid).ok_or_else(sql_error::invalid_row)?;
                desc.argument_of = desc.argument_of.or(reference.argument_of);
                Ok(desc.fields.clone())
            })?;
        }
        for reference in &plan.records {
            if let Some(slot) = reference.field {
                if let Some(desc) = self.0.get_mut(&reference.ty.oid()) {
                    if let Some((attnum, _)) = desc
                        .fields
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| f.is_some())
                        .nth(slot)
                    {
                        desc.projected.insert(attnum);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, resolver: Resolver<'_, '_>, oid: Oid) -> error::Result<()> {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(oid) {
            entry.insert(Descriptor {
                generation: resolver.composite_generation(oid)?,
                fields: resolver.composite_slots(oid)?,
                argument_of: None,
                projected: Default::default(),
            });
        }
        Ok(())
    }

    pub(super) fn validate(
        &self,
        resolver: Resolver<'_, '_>,
        check_projection: bool,
    ) -> error::Result<()> {
        for (&oid, desc) in &self.0 {
            let current = resolver.composite_slots(oid)?;
            for (i, (old, new)) in desc.fields.iter().zip(&current).enumerate() {
                if let (Some((_, old)), Some((_, new))) = (old, new) {
                    if old.oid() != new.oid() && check_projection && desc.projected.contains(&i) {
                        let mut error = Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            format!("attribute {} has wrong type", i + 1),
                        );
                        error.detail = Some(format!(
                            "Table has type {}, but query expects {}.",
                            resolver.format_type(new.oid(), None)?,
                            resolver.format_type(old.oid(), None)?
                        ));
                        return Err(error.into());
                    }
                }
            }
            if let Err(error) = sql_spi::RecordLayouts::check(&desc.fields, &current) {
                let Some(function) = desc.argument_of else {
                    return Err(error);
                };
                let signature = resolver.object_name(Oid::REGPROCEDURE, function)?;
                return Err(super::spi::annotate(error, |report| {
                    report.context = Some(format!(
                        "PL/pgSQL function {signature} while storing call arguments into local variables"
                    ));
                }));
            }
            if current == desc.fields && desc.generation != resolver.composite_generation(oid)? {
                return Err(sql_error::datum_version_mismatch());
            }
        }
        Ok(())
    }

    pub(super) fn validate_live(&self, access: &Access<'_>) -> error::Result<()> {
        let Some(tx) = access.owner.filter(|_| !self.0.is_empty()) else {
            return Ok(());
        };
        let snapshot = access.instance.engine().catalog_snapshot(tx)?;
        self.validate(access.instance.catalog()?.resolver(&snapshot), false)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

type Entries = Arc<VecDeque<(Oid, Vec<u8>, RecordCasts)>>;

#[derive(Default)]
pub(super) struct RoutineRecords {
    entries: Entries,
    committed: Entries,
    savepoints: Vec<(Vec<u8>, Entries)>,
}

impl RoutineRecords {
    pub(super) fn finish(&mut self, committed: bool) {
        if committed {
            self.committed = self.entries.clone();
        } else {
            self.entries = self.committed.clone();
        }
        self.savepoints.clear();
    }

    pub(super) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.entries.clone()));
    }

    pub(super) fn restore(&mut self, name: &[u8], rollback: bool) {
        if let Some(i) = self.savepoints.iter().rposition(|(n, _)| n == name) {
            if rollback {
                self.entries = self.savepoints[i].1.clone();
            }
            self.savepoints.truncate(i + usize::from(rollback));
        }
    }

    pub(super) fn invalidate(&mut self, oid: Oid) {
        if self.entries.iter().any(|(id, ..)| *id == oid) {
            Arc::make_mut(&mut self.entries).retain(|(id, ..)| *id != oid);
        }
    }

    pub(super) fn bind(
        &mut self,
        oid: Oid,
        sql: &[u8],
        plan: &super::ReadPlan,
        resolver: Resolver<'_, '_>,
    ) -> error::Result<()> {
        let current = RecordCasts::capture(resolver, plan, true)?;
        if current.is_empty() {
            return Ok(());
        }
        if let Some(i) = self
            .entries
            .iter()
            .position(|(id, source, _)| *id == oid && source == sql)
        {
            let prior = &self.entries[i].2;
            if prior.0.keys().eq(current.0.keys()) {
                return prior.validate(resolver, false);
            }
            Arc::make_mut(&mut self.entries).remove(i);
        }
        let entries = Arc::make_mut(&mut self.entries);
        if entries.len() >= 256 {
            entries.pop_front();
        }
        entries.push_back((oid, sql.to_vec(), current));
        Ok(())
    }
}
