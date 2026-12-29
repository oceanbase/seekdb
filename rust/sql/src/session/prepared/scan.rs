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

//! Choose a custom or generic scan on the current statement snapshot.
//! A bounded index probe estimates equality fanout without reading the heap.

use super::PreparedMetadata;
use crate::session::{cache, explain::Origins};
use crate::{rows::Access, select, session::ReadPlan, QuerySource, ReadCatalog};
use optimizer::physical_planner::scan::prepared::{
    sequential_cost, Equality, Estimate, PROBE_LIMIT,
};
use std::sync::atomic::Ordering;
use values::ScalarValue;
use variables::{Key, Value};

/// Compilation can be repeated after a conflicting DDL or when a read
/// needs a transaction owner. Charge only the plan retained for execution.
pub(in crate::session) struct PlanChoice {
    usage: std::sync::Arc<super::PlanUsage>,
    pub(in crate::session) generic: bool,
    // Only custom costs contribute samples. A generic estimate is retained
    // with the template for the next auto decision.
    cost: Option<f64>,
}

impl PlanChoice {
    pub(in crate::session) fn generic(metadata: &PreparedMetadata) -> Self {
        Self { usage: metadata.usage.clone(), generic: true, cost: None }
    }

    pub(in crate::session) fn scan_cost(&self) -> Option<f64> {
        self.cost.filter(|_| self.generic)
    }

    pub(in crate::session) fn record(&self) {
        if let Some(cost) = self.cost.filter(|_| !self.generic) {
            self.usage.record_cost(cost);
        }
        self.usage.record(self.generic);
    }
}

pub(in crate::session) fn plan(
    access: &Access<'_>,
    source: QuerySource<'_>,
    metadata: &PreparedMetadata,
    values: &[ScalarValue],
    explain: bool,
) -> error::Result<(ReadPlan, Option<Box<Origins>>, PlanChoice)> {
    let types = metadata.binding_parameters();
    let resolver = access.resolver()?;
    metadata.records.validate(resolver, true)?;
    let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
    let Some(Value::Text(mode)) = settings.get(Key::PlanCacheMode) else {
        return Err(sql_error::invalid_row());
    };
    let usage = &metadata.usage;
    let mut generic = values.is_empty() || mode == "force_generic_plan";
    let mut analyzed = select::analyze_select(
        resolver,
        b"",
        source,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let mut sample = None;
    if matches!(analyzed.query.subqueries.as_slice(), [q] if q.options.values_list) && !generic {
        let q = &mut analyzed.query;
        if let [query::RangeTableEntry::Table(t)] = q.relations.as_slice() {
            let rows = resolver.estimated_rows(t.id)?.unwrap_or(1000.);
            let cost = sequential_cost(f64::from(rows));
            generic = mode == "auto" && usage.prefer_generic(cost);
            if !generic && optimizer::query_optimizer::fold_values(q, values).is_some() {
                sample = Some(cost);
            }
        }
    }
    let mut origins = explain.then(|| Box::new(Origins::new(&analyzed.query)));
    let mut equality = None;
    let mut planned = select::optimize_with_origins(
        resolver,
        analyzed,
        select::ScanParameters::Execute(values),
        origins
            .as_deref_mut()
            .map(|o| o as &mut dyn select::PlanOrigins<_, _>),
        |q| {
            equality = Equality::capture(q);
            Ok(())
        },
    )?;
    if let Some(predicate) = equality {
        let estimate = predicate.choose(
            &mut planned.optimized,
            |table, column, parameter, slots, prefix_cost| -> error::Result<_> {
                if table.is_virtual() {
                    return Ok(None);
                }
                let relation = access.resolve(table)?;
                if relation.has_row_security()
                    || relation.has_descendants()
                    || relation.is_partitioned()
                {
                    return Ok(None);
                }
                let value = values.get(parameter).ok_or_else(sql_error::invalid_row)?;
                let rows = f64::from(resolver.estimated_rows(relation.oid())?.unwrap_or_default());
                if !rows.is_finite() || rows <= 0.0 {
                    return Ok(None);
                }
                let cost = prefix_cost.unwrap_or_else(|| sequential_cost(rows));
                generic |= mode == "auto" && usage.prefer_generic(cost);
                if generic {
                    sample = Some(cost);
                    return Ok(None);
                }
                let covered = slots
                    .is_some_and(|ids| ids.iter().all(|i| *i < relation.codec().columns().len()));
                let probe = if covered
                    && !value.is_null()
                    && settings.boolean(Key::EnableIndexscan)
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
            },
        )?;
        sample = estimate.or(sample);
    }
    let plan = planned.generate()?;
    metadata.validate_result(plan.columns())?;
    // EXPLAIN and execution must agree even when the cache itself is bypassed.
    // A parameter operand proves that this plan still reads the current key.
    if !generic && usage.try_generic(access, None) && cache::candidate(source, metadata)
        && cache::parameterized_key(&plan) && cache::cacheable(access, &plan).is_some()
    {
        return Ok((plan, origins, PlanChoice::generic(metadata)));
    }
    Ok((
        plan,
        origins,
        PlanChoice {
            usage: usage.clone(),
            generic,
            cost: sample,
        },
    ))
}

impl super::PlanUsage {
    // Runtime primary keys use the same access path for every value.
    // For a competing full scan compare its cost with measured custom estimates.
    pub(in crate::session) fn try_generic(&self, access: &Access<'_>, cost: Option<f64>) -> bool {
        let Some((_, settings)) = access.settings else { return false };
        matches!(settings.get(Key::PlanCacheMode), Some(Value::Text(mode))
            if mode == "force_generic_plan" || (mode == "auto" && self.custom.load(Ordering::Relaxed) >= 5
                && cost.is_none_or(|cost| self.prefer_generic(cost))))
    }

    fn prefer_generic(&self, cost: f64) -> bool {
        let samples = self.cost_samples.load(Ordering::Relaxed);
        let total = self.custom_cost.load(Ordering::Relaxed) as f64 / 1000.0;
        samples >= 5 && cost < total / samples as f64
    }

    fn record_cost(&self, cost: f64) {
        // The custom plan is rebuilt each time. Charge 1000 operator
        // evaluations per relation plus 1000 for the query itself.
        self.custom_cost
            .fetch_add(((cost + 5.0) * 1000.0).round() as i64, Ordering::Relaxed);
        self.cost_samples.fetch_add(1, Ordering::Relaxed);
    }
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
