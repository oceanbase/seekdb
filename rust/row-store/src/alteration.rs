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

use crate::{Error, RowCodec, RowTransform};
use catalog_types::{native_table::VersionedColumns, ColumnVisibility};
use values::ScalarValue;

/// Visit each source row once in target column order. A rewrite and a
/// validation-only scan must see the same values, including fast defaults.
pub fn visit_altered_rows<T>(
    source: &RowCodec,
    read: &impl storage_row::RowRead,
    target: &RowCodec,
    schema: &VersionedColumns,
    transforms: &std::collections::BTreeMap<u64, RowTransform<'_>>,
    generated: &[(usize, crate::RowExpression)],
    counters: &[(u64, T)],
    mut next_identity: impl FnMut(&T) -> error::Result<i64>,
    mut visit: impl FnMut(&[ScalarValue]) -> error::Result<()>,
) -> error::Result<()> {
    let mut values = vec![ScalarValue::NULL; target.columns().len()];
    let mut copies = Vec::new();
    let mut computed = Vec::new();
    let mut identities = Vec::new();
    let old_slots: std::collections::BTreeMap<_, _> = source
        .columns()
        .iter()
        .enumerate()
        .map(|(slot, c)| (c.id, slot))
        .collect();
    let mut required = Vec::new();
    let live = schema
        .columns
        .iter()
        .filter(|c| c.lifetime.contains(schema.generation));
    for (slot, (column, definition)) in target.columns().iter().zip(live).enumerate() {
        // A backfill preserves existing row locators. A new locator
        // remains NULL here until the rewrite reserves its own value.
        if column.visibility != ColumnVisibility::Hidden && column.not_null_for_read {
            required.push(slot);
        }
        if let Some(expression) = transforms.get(&column.id) {
            computed.push((slot, expression));
        } else if let Some(&old) = old_slots.get(&column.id) {
            copies.push((slot, old));
        } else if let Some((_, counter)) = counters.iter().find(|(id, _)| *id == column.id) {
            identities.push((slot, counter));
        } else {
            let storage = &definition.definition.storage;
            if storage.has_original_default {
                let ty = &target.layout().column(slot).ok_or(Error::InvalidRow)?.sql_type;
                values[slot] = row_format::decode_default(ty, &storage.original_default)?;
            }
        }
    }
    if computed.len() != transforms.len() {
        return Err(Error::InvalidRow.into());
    }
    let unchanged = generated.is_empty()
        && computed.is_empty()
        && source.columns().len() == values.len()
        && target
            .columns()
            .iter()
            .enumerate()
            .all(|(n, c)| c.id == source.columns()[n].id);
    let mut rows = crate::scan(source, read, None, None)?;
    while let Some(row) = rows.advance()? {
        let projected = if unchanged {
            row.values()
        } else {
            for &(to, from) in &copies {
                values[to] = row.values()[from].clone();
            }
            // Every USING expression sees the same source tuple, even
            // if another subcommand replaces or drops a referenced field.
            for &(to, expression) in &computed {
                values[to] = expression(row.values())?;
            }
            for &(slot, counter) in &identities {
                values[slot] = ScalarValue::bigint(next_identity(counter)?);
            }
            // Generated columns see the completed destination tuple.
            for &(slot, ref program) in generated {
                values[slot] = program.evaluate(&values)?;
            }
            &values
        };
        if let Some(&slot) = required.iter().find(|&&i| matches!(projected[i], ScalarValue::NULL)) {
            return Err(Error::NotNull { slot }.into());
        }
        visit(projected)?;
    }
    Ok(())
}
