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

use super::{ScalarValue, TxFailure, Writer};
use catalog::{Relation, Resolver, TableName};
use sql_types::SqlType;
use values::record::Step;

pub(crate) struct UpdatedRow {
    pub storage: Relation,
    pub snapshot: engine::Snapshot,
    pub before: Vec<ScalarValue>,
    pub after: Vec<ScalarValue>,
}

impl Writer<'_> {
    pub(crate) fn refresh_composite_update(
        &self,
        storage: &Relation,
        before: &[ScalarValue],
        after: &[ScalarValue],
    ) -> error::Result<Option<UpdatedRow>> {
        if self.same_command()
            || !storage.codec().columns().iter().any(|column| {
                let ty = column.column_type.sql_type.base_type();
                ty.is_composite() || ty.record_element().is_some()
            })
        {
            return Ok(None);
        }
        let access = self.session.access_for(Some(self.tx), None)?;
        let current = access.resolver()?;
        let table = current
            .relation(TableName {
                schema: &storage.schema_name,
                table: &storage.name,
            })?
            .filter(|t| t.oid() == storage.oid())
            .ok_or(TxFailure::StaleSchema)?;
        if table.revision()? == storage.version().revision {
            return Ok(None);
        }
        let target = table.open_for_write(access.path)?;
        let columns = storage.codec().columns();
        if !columns
            .iter()
            .map(|c| (c.id, &c.column_type.sql_type))
            .eq(target
                .codec()
                .columns()
                .iter()
                .map(|c| (c.id, &c.column_type.sql_type)))
        {
            return Err(TxFailure::StaleSchema.into());
        }
        let mut row = UpdatedRow {
            storage: target,
            snapshot: access.snapshot.clone(),
            before: before.to_vec(),
            after: after.to_vec(),
        };
        let mut changed = false;
        for (index, column) in columns.iter().enumerate() {
            changed |= remap(
                self.resolver,
                current,
                &column.column_type.sql_type,
                &mut Vec::new(),
                &mut row.before[index],
                &mut row.after[index],
            )?;
        }
        if !changed {
            return Ok(None);
        }
        self.check_reentry(
            storage,
            before,
            crate::session::trigger::Modification::Update,
        )?;
        let key = row_store::row_key(row.storage.codec(), &row.before)?;
        let read = self
            .engine
            .read(row.storage.leaf()?.base.tablet, &row.snapshot, None)?;
        let bound = std::ops::Bound::Included(key.as_ref());
        let mut rows = row_store::scan_bytes(row.storage.codec(), &read, None, bound, bound)?;
        if rows
            .advance()?
            .is_none_or(|actual| actual.values() != row.before.as_slice())
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::TRIGGERED_DATA_CHANGE_VIOLATION,
                "tuple to be updated was already modified by an operation triggered by the current command",
            ).into());
        }
        Ok(Some(row))
    }
}

fn remap(
    old: Resolver<'_, '_>,
    new: Resolver<'_, '_>,
    ty: &SqlType,
    path: &mut Vec<Step>,
    before: &mut ScalarValue,
    after: &mut ScalarValue,
) -> error::Result<bool> {
    let ty = ty.base_type();
    let oid = if let Some(element) = ty.record_element() {
        path.push(Step::EachElement);
        element
    } else if ty.is_composite() {
        ty.oid()
    } else {
        return Ok(false);
    };
    if path.len() > 64 {
        return Err(sql_error::invalid_row());
    }
    let source = old.composite_slots(oid)?;
    let target = new.composite_slots(oid)?;
    let mut projection = Vec::new();
    let mut width = 0;
    let mut changed = false;
    for (index, slot) in target.iter().enumerate() {
        let prior = source.get(index).and_then(Option::as_ref);
        if let Some((_, field)) = slot {
            projection.push(prior.map(|_| width));
            if let Some((_, previous)) = prior {
                if field != previous {
                    return Err(TxFailure::StaleSchema.into());
                }
                path.push(Step::Field(width));
                changed |= remap(old, new, field, path, before, after)?;
                path.pop();
            }
        }
        width += usize::from(prior.is_some());
    }
    if !projection.iter().copied().eq((0..width).map(Some)) {
        for value in [before, after] {
            if let Some(bytes) = value.as_bytes().map_err(|_| sql_error::invalid_row())? {
                let bytes = values::record::project_nested(bytes, path, width, &projection)
                    .map_err(|_| sql_error::invalid_row())?;
                *value = ScalarValue::binary(bytes.into());
            }
        }
        changed = true;
    }
    if ty.record_element().is_some() {
        path.pop();
    }
    Ok(changed)
}
