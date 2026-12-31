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

use super::eligibility;
use ::plan_cache::{Mode, PlanDecision, TemplateCost};
use crate::{rows::{Access, BindingId}, select::{self, ReadPlan}, PreparedMetadata, QuerySource, ReadCatalog};
use optimizer::physical_planner::scan::prepared::{
    sequential_cost, Equality, Estimate, PROBE_LIMIT,
};
use values::ScalarValue;
use variables::Key;

pub(crate) fn plan<'a>(
    access: &Access<'_>,
    source: QuerySource<'_>,
    metadata: &PreparedMetadata,
    values: &[ScalarValue],
    observe: impl FnOnce(&query::Query<'_>) -> Option<&'a mut dyn select::PlanOrigins<BindingId, catalog::Oid>>,
) -> error::Result<(ReadPlan, PlanDecision)> {
    let analyzed = analyze(access, source, metadata)?;
    build(access, analyzed, metadata, values, eligibility::candidate(source, metadata), observe)
}

pub(super) fn analyze<'sql, 'a, 'db>(
    access: &'a Access<'db>, source: QuerySource<'sql>, metadata: &PreparedMetadata,
) -> error::Result<select::AnalyzedSelect<'sql, &'a Access<'db>>> {
    let resolver = access.resolver()?;
    metadata.validate_records(resolver)?;
    select::analyze_select(resolver, b"", source,
        select::SelectPurpose::Execute(metadata.binding_parameters()), || Ok(access))
}

pub(super) fn build<'a>(
    access: &Access<'_>,
    mut analyzed: select::AnalyzedSelect<'_, &Access<'_>>,
    metadata: &PreparedMetadata,
    values: &[ScalarValue],
    candidate: bool,
    observe: impl FnOnce(&query::Query<'_>) -> Option<&'a mut dyn select::PlanOrigins<BindingId, catalog::Oid>>,
) -> error::Result<(ReadPlan, PlanDecision)> {
    let resolver = access.resolver()?;
    let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
    let mode = super::mode(settings);
    let usage = &metadata.usage;
    let mut generic = values.is_empty() || mode == Mode::ForceGeneric;
    let mut sample = None;
    if matches!(analyzed.query.subqueries.as_slice(), [q] if q.options.values_list) && !generic {
        let q = &mut analyzed.query;
        if let [query::RangeTableEntry::Table(t)] = q.relations.as_slice() {
            let rows = resolver.estimated_rows(t.id)?.unwrap_or(1000.);
            let cost = sequential_cost(f64::from(rows));
            generic = mode.try_generic(usage, TemplateCost::Estimated(cost));
            if !generic && optimizer::query_optimizer::fold_values(q, values).is_some() {
                sample = Some(cost);
            }
        }
    }
    let origins = observe(&analyzed.query);
    let mut equality = None;
    let mut planned = select::optimize_with_origins(
        resolver,
        analyzed,
        select::ScanParameters::Execute(values),
        origins,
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
                generic |= mode.try_generic(usage, TemplateCost::Estimated(cost));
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
    if !generic && mode.try_generic(usage, TemplateCost::Stable) && candidate
        && eligibility::parameterized_key(&plan) && eligibility::cacheable(access, &plan).is_some()
    {
        return Ok((plan, PlanDecision::generic(usage)));
    }
    Ok((plan, PlanDecision::new(usage, generic, sample)))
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
