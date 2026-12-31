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

//! A bounded index probe estimates equality fanout without reading the heap.

use crate::{rows::{Access, BindingId}, ReadCatalog};
use ::plan_cache::{PlanDecision, TemplateCost};
use optimizer::physical_planner::scan::prepared::{sequential_cost, Estimate, PROBE_LIMIT};
use values::ScalarValue;
use variables::Key;

// The optimizer owns path selection. SQL supplies estimates and may decline
// a value-specific probe when the generic path is already preferable.
pub(super) fn scan(
    access: &Access<'_>, decision: &mut PlanDecision, table: &BindingId, column: u64,
    value: Option<&ScalarValue>, slots: Option<&[usize]>, prefix_cost: Option<f64>,
) -> error::Result<Option<Estimate<catalog::Oid>>> {
    if table.is_virtual() { return Ok(None); }
    let relation = access.resolve(table)?;
    if relation.has_row_security() || relation.has_descendants() || relation.is_partitioned() {
        return Ok(None);
    }
    let value = value.ok_or_else(sql_error::invalid_row)?;
    let rows = f64::from(access.resolver()?.estimated_rows(relation.oid())?.unwrap_or_default());
    if !rows.is_finite() || rows <= 0.0 { return Ok(None); }
    let cost = prefix_cost.unwrap_or_else(|| sequential_cost(rows));
    if decision.consider(TemplateCost::Estimated(cost)) { return Ok(None); }

    let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
    let covered = slots.is_some_and(|ids| ids.iter().all(|i| *i < relation.codec().columns().len()));
    let probe = if covered && !value.is_null() && settings.boolean(Key::EnableIndexscan)
        && settings.boolean(Key::EnableIndexonlyscan)
    {
        sample_index(access, &relation, column, value)?
    } else {
        None
    };
    Ok(Some(Estimate {
        rows, probe, random_page_cost: access.random_page_cost(),
        allow_sequential: settings.boolean(Key::EnableSeqscan),
    }))
}

fn sample_index(
    access: &Access<'_>,
    relation: &catalog::Relation,
    column: u64,
    value: &ScalarValue,
) -> error::Result<Option<(catalog::Oid, usize, ScalarValue)>> {
    let codec = relation.codec();
    // The exact signed key and locator reconstruct both physical slots.
    if !codec.compact_primary()
        || codec.columns().len() != 2
        || codec.columns()[1 - codec.primary_slot()].id != column
        || codec.has_virtual_columns()
    {
        return Ok(None);
    }
    for index in relation
        .indexes()
        .iter()
        .filter(|i| !i.partial && i.column == column)
    {
        let target = relation.index_target(index.oid)?;
        if target.encoding != row_store::IndexEncoding::Signed {
            continue;
        }
        let read = access
            .instance
            .engine()
            .read(target.tablet, &access.snapshot, None)?;
        let mut hits = 0;
        for item in row_store::lookup(&read, target.encoding, target.key_format(0), value)?
            .signed()
            .take(PROBE_LIMIT)
        {
            item?;
            hits += 1;
        }
        return Ok(Some((index.oid, hits, value.clone())));
    }
    Ok(None)
}
