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

use super::eligibility::{self, Candidate};
use ::plan_cache::{PlanDecision, TemplateCost};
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
    let mut candidate = eligibility::candidate(source, metadata);
    if candidate == Candidate::Block && select::CachedRead::capture(&analyzed, metadata, true).is_none() {
        candidate = Candidate::None;
    }
    build(access, analyzed, metadata, values, candidate, observe)
}

pub(super) fn analyze<'sql, 'a, 'db>(
    access: &'a Access<'db>, source: QuerySource<'sql>, metadata: &PreparedMetadata,
) -> error::Result<select::AnalyzedSelect<'sql, &'a Access<'db>>> {
    let resolver = access.resolver()?;
    metadata.validate_records(resolver)?;
    select::analyze_select(resolver, b"", source,
        select::SelectPurpose::Execute(metadata.binding_parameters()), || Ok(access))
}

pub(super) fn decision(access: &Access<'_>, metadata: &PreparedMetadata) -> error::Result<PlanDecision> {
    let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
    Ok(PlanDecision::new(&metadata.usage, super::mode(settings), !metadata.parameters.is_empty()))
}

pub(super) fn build<'a>(
    access: &Access<'_>,
    mut analyzed: select::AnalyzedSelect<'_, &Access<'_>>,
    metadata: &PreparedMetadata,
    values: &[ScalarValue],
    candidate: Candidate,
    observe: impl FnOnce(&query::Query<'_>) -> Option<&'a mut dyn select::PlanOrigins<BindingId, catalog::Oid>>,
) -> error::Result<(ReadPlan, PlanDecision)> {
    let resolver = access.resolver()?;
    let mut decision = decision(access, metadata)?;
    let mut specialized = false;
    if !decision.is_generic() && matches!(analyzed.query.subqueries.as_slice(), [q] if q.options.values_list) {
        let q = &mut analyzed.query;
        if let [query::RangeTableEntry::Table(t)] = q.relations.as_slice() {
            let rows = resolver.estimated_rows(t.id)?.unwrap_or(1000.);
            let cost = sequential_cost(f64::from(rows));
            if !decision.consider(TemplateCost::Estimated(cost))
                && optimizer::query_optimizer::fold_values(q, values).is_some()
            {
                specialized = true;
                decision.set_custom_cost(cost);
            }
        }
    }
    let origins = observe(&analyzed.query);
    let mut equality = None;
    // Captured blocks exclude partitions. Keep runtime values out of
    // their scan bindings so a stable template can serve the next Bind.
    let scan_values = if candidate == Candidate::Block { &[][..] } else { values };
    let mut planned = select::optimize_with_origins(
        resolver,
        analyzed,
        select::ScanParameters::Execute(scan_values),
        origins,
        |q| {
            equality = Equality::capture(q);
            Ok(())
        },
    )?;
    if let Some(predicate) = equality {
        let estimate = predicate.choose(&mut planned.optimized, |table, column, parameter, slots, prefix| {
            estimate_scan(access, &mut decision, table, column, values.get(parameter), slots, prefix)
        })?;
        if let Some(cost) = estimate {
            specialized = true;
            decision.set_custom_cost(cost);
        }
    }
    let plan = planned.generate()?;
    metadata.validate_result(plan.columns())?;
    // A parameter probe or folded VALUES can embed this execution's data.
    // Only value-independent paths qualify for stable template reuse.
    if !specialized && decision.template_cost().is_none() {
        let stable = match candidate {
            Candidate::None => false,
            Candidate::Direct => eligibility::parameterized_key(&plan) && eligibility::cacheable(access, &plan).is_some(),
            Candidate::Block => plan.reusable_block(),
        };
        if stable { decision.consider(TemplateCost::Stable); }
    }
    Ok((plan, decision))
}

// The optimizer owns path selection. SQL supplies estimates and may decline
// a value-specific probe when the generic path is already preferable.
fn estimate_scan(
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
