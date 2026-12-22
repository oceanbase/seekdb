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
use crate::{select, rows::Access, session::ReadPlan, QuerySource};
use binding::state::Parameters;
use executor::plan::{IndexSearch, PhysicalNode, PrimaryScan, PrimaryKeySelection, ScanAccess, TupleSearch};
use query::{BoundParameter, ColumnRef, Comparison, Expr, Predicate};
use sql_types::postgres::identifier::quote;
use std::sync::atomic::Ordering;
use values::ScalarValue;
use variables::{Key, Value};


struct ValuesJoin {
    range: String,
    subject: String,
}

impl ValuesJoin {
    fn capture(resolver: catalog::Resolver<'_, '_>, q: &query::Query<'_>) -> Option<Self> {
        let [child] = q.subqueries.as_slice() else { return None };
        let [source @ query::RangeTableEntry::Table(_)] = q.relations.as_slice() else { return None };
        let [Predicate::Compare { left, operator, right: Expr::Quantified { any: true, .. }, .. }]
            = q.filter.as_slice() else { return None };
        if !child.options.values_list || child.projection.len() != 1
            || codegen::key_comparison(*operator) != Some(Comparison::Eq)
        {
            return None;
        }
        Some(Self {
            range: std::str::from_utf8(source.visible_name()).ok()?.to_owned(),
            subject: resolver.plan_term(None, q, left, true).ok()?,
        })
    }

    fn render(self, access: &Access<'_>, plan: &ReadPlan) -> Option<Vec<String>> {
        use executor::plan::{Inner, SubqueryTest};
        let mut root = plan.root();
        while let PhysicalNode::Projection { input, .. } = root {
            root = input;
        }
        let PhysicalNode::SubqueryFilter {
            outer, inner: Inner::Query(rhs), predicates,
            test: SubqueryTest::Quantified { any: true, floating, membership, .. },
        } = root else { return None };
        if !predicates.is_empty() || (floating.is_none() && membership.is_none()) {
            return None;
        }
        let PhysicalNode::Scan {
            table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } = outer.as_ref() else { return None };
        if !matches!(rhs.root, PhysicalNode::ValueRows { .. } | PhysicalNode::Values { .. }) {
            return None;
        }
        let relation = access.resolve(table).ok()?;
        let binding = access.binding(table).ok()?;
        if binding.leaves().count() != 1 || relation.has_descendants() || relation.is_partitioned() {
            return None;
        }
        let mut name = quote(relation.name.clone());
        if self.range != relation.name {
            name.push(' ');
            name.push_str(&quote(self.range));
        }
        Some(vec![
            "Hash Semi Join".into(),
            format!(r#"  Hash Cond: ({} = "*VALUES*".column1)"#, self.subject),
            format!("  ->  Seq Scan on {name}"),
            "  ->  Hash".into(),
            r#"        ->  Values Scan on "*VALUES*""#.into(),
        ])
    }
}

struct Equality {
    column: u64,
    parameter: usize,
    range: String,
}

impl Equality {
    fn capture(q: &query::Query<'_>) -> Option<Self> {
        let [entry @ query::RangeTableEntry::Table(_)] = q.relations.as_slice() else { return None };
        let [Predicate::Compare { left, right, operator, .. }] = q.filter.as_slice() else { return None };
        if codegen::key_comparison(*operator) != Some(Comparison::Eq)
            || !left.sql_type()?.is_signed_integer() || left.sql_type() != right.sql_type() {
            return None;
        }
        let Expr::Column(ColumnRef::Column(var)) = left else { return None };
        let Expr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) = right
            else { return None };
        Some(Self {
            column: var.catalog_id()?.0,
            parameter: *index,
            range: std::str::from_utf8(entry.visible_name()).ok()?.to_owned(),
        })
    }
}

fn simple_scan<T, I>(
    node: &mut PhysicalNode<T, I>, aggregate: bool,
) -> Option<(&T, &mut ScanAccess<I>, bool)> {
    match node {
        PhysicalNode::Aggregate { input, keys, .. } if keys.is_empty() && !aggregate =>
            simple_scan(input, true),
        PhysicalNode::Projection { input, .. } | PhysicalNode::Filter { input, .. } =>
            simple_scan(input, aggregate),
        PhysicalNode::Scan { table, access: path @ ScanAccess::Table(
            PrimaryScan::Serial(PrimaryKeySelection::Full)) } => Some((table, path, aggregate)),
        _ => None,
    }
}

/// Compilation can be repeated after a conflicting DDL or when a read
/// needs a transaction owner. Charge only the plan retained for execution.
pub(in crate::session) struct PlanChoice {
    usage: std::sync::Arc<super::PlanUsage>,
    generic: bool,
    cost: Option<f64>,
}

impl PlanChoice {
    pub(in crate::session) fn record(&self) {
        if let Some(cost) = self.cost { self.usage.record_cost(cost); }
        self.usage.record(self.generic);
    }
}

pub(in crate::session) fn plan(
    access: &Access<'_>, source: QuerySource<'_>, metadata: &PreparedMetadata,
    values: &[ScalarValue], explain: bool,
) -> error::Result<(ReadPlan, Option<Vec<String>>, PlanChoice)> {
    let types = Parameters::Prepared(&metadata.parameters);
    let resolver = access.resolver()?;
    let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
    let Some(Value::Text(mode)) = settings.get(Key::PlanCacheMode) else { return Err(sql_error::invalid_row()) };
    let usage = &metadata.usage;
    let mut generic = values.is_empty() || mode == "force_generic_plan";
    let mut analyzed = select::analyze_select(resolver, b"", source, select::SelectPurpose::Execute(types), || Ok(access))?;
    let mut sample = None;
    let mut array_filter = None;
    if matches!(analyzed.query.subqueries.as_slice(), [q] if q.options.values_list) && !generic {
        let q = &mut analyzed.query;
        if let [query::RangeTableEntry::Table(t)] = q.relations.as_slice() {
            let rows = resolver.estimated_rows(t.id)?.unwrap_or(1000.);
            let cost = sequential_cost(f64::from(rows));
            generic = mode == "auto" && usage.prefer_generic(cost);
            if !generic && select::values_array::fold(q, values).is_some() {
                sample = Some(cost);
                if explain && !q.filter.is_empty() && q.order.is_empty() && q.grouping.is_none() && q.limit.is_none() {
                    let range = std::str::from_utf8(q.relations[0].visible_name())?;
                    array_filter = crate::session::explain::filter(
                        resolver, q, range, &q.filter[0],
                    ).ok().map(|term| (range.to_owned(), term));
                }
            }
        }
    }
    let join = if explain { ValuesJoin::capture(resolver, &analyzed.query) } else { None };
    let mut equality = None;
    let mut plan = select::plan_observing_rewrite(resolver, analyzed, select::ScanParameters::Execute(values), |q| {
        equality = Equality::capture(q);
        Ok(())
    })?;
    metadata.validate_result(plan.columns())?;
    let mut lines = join.and_then(|labels| labels.render(access, &plan));
    if let (Some((range, term)), Some(table)) = (array_filter, plan.sequential_scan()) {
        if !table.is_virtual() {
            let relation = access.resolve(table)?;
            let name = if relation.name == range {
                quote(range)
            } else {
                format!("{} {}", quote(relation.name.clone()), quote(range))
            };
            let binding = access.binding(table)?;
            if binding.leaves().next().is_none() {
                lines = Some(vec!["Result".into(), format!("  Replaces: Scan on {name}"),
                    "  One-Time Filter: false".into()]);
            } else if !relation.is_partitioned() && !relation.has_descendants() {
                lines = Some(vec![format!("Seq Scan on {name}"), format!("  Filter: {term}")]);
            }
        }
    }
    if let Some(predicate) = equality {
        let slots = plan.root().scan_slots();
        if let Some((table, path, aggregate)) = simple_scan(plan.root_mut(), false) {
            if !table.is_virtual() {
                let relation = access.resolve(table)?;
                if !relation.has_row_security() && !relation.has_descendants() && !relation.is_partitioned() {
                    let value = values.get(predicate.parameter).ok_or_else(sql_error::invalid_row)?;
                    let rows = resolver.estimated_rows(relation.oid())?.unwrap_or_default();
                    let covered = slots.is_some_and(|ids| ids.iter().all(|i| *i < relation.codec().columns().len()));
                    if rows > 0.0 {
                        let sequential = sequential_cost(f64::from(rows));
                        generic |= mode == "auto" && usage.prefer_generic(sequential);
                        if !generic {
                            let mut cost = sequential;
                            if covered && !value.is_null() && settings.boolean(Key::EnableIndexscan)
                                && settings.boolean(Key::EnableIndexonlyscan) {
                                cost = predicate.choose_index(access, &relation, value, path, sequential)?;
                            }
                            sample = Some(cost);
                        }
                    }
                    if explain {
                        lines = Some(predicate.describe(&relation, path, value, generic, aggregate)?);
                    }
                }
            }
        }
    }
    if explain && lines.is_none() {
        lines = Some(crate::session::explain::physical_lines(access, &plan, None)?);
    }
    Ok((plan, lines, PlanChoice { usage: usage.clone(), generic, cost: sample }))
}

// Model 128 narrow tuples per page plus per-row CPU and one equality test.
fn sequential_cost(rows: f64) -> f64 {
    (rows / 128.0).ceil() + rows * 0.0125
}

impl super::PlanUsage {
    fn prefer_generic(&self, cost: f64) -> bool {
        let samples = self.cost_samples.load(Ordering::Relaxed);
        let total = self.custom_cost.load(Ordering::Relaxed) as f64 / 1000.0;
        samples >= 5 && cost < total / samples as f64
    }

    fn record_cost(&self, cost: f64) {
        // The custom plan is rebuilt each time. Charge 1000 operator
        // evaluations per relation plus 1000 for the query itself.
        self.custom_cost.fetch_add(((cost + 5.0) * 1000.0).round() as i64, Ordering::Relaxed);
        self.cost_samples.fetch_add(1, Ordering::Relaxed);
    }
}

impl Equality {
    fn choose_index(
        &self, access: &Access<'_>, relation: &catalog::Relation, value: &ScalarValue,
        path: &mut ScanAccess<catalog::Oid>, sequential: f64,
    ) -> error::Result<f64> {
        let codec = relation.codec();
        // The exact signed key and locator reconstruct both physical slots.
        if !codec.compact_primary() || codec.columns().len() != 2 || codec.columns()[1 - codec.primary_slot()].id != self.column
            || codec.has_virtual_columns() {
            return Ok(sequential);
        }
        for index in relation.indexes().iter().filter(|i| !i.partial && i.column == self.column) {
            let target = relation.index_target(index.oid)?;
            if target.encoding != row_store::IndexEncoding::Signed { continue; }
            let read = access.instance.engine().read(target.tablet, &access.snapshot, None)?;
            let mut hits = 0;
            const LIMIT: usize = 128;
            for item in row_store::lookup(&read, target.encoding, target.key_format(0), value)?.signed().take(LIMIT) {
                item?;
                hits += 1;
            }
            // Keep the original scan when the bounded probe cannot establish
            // a saving. Do not materialize a popular key during planning.
            let probe = 4.0 + hits as f64 * 0.025;
            if hits < LIMIT && probe < sequential {
                *path = ScanAccess::Secondary { index: index.oid, key: IndexSearch::Tuple(TupleSearch {
                    heap: None, comparison: Comparison::Eq, bound: vec![value.clone()], bitmap: false,
                }) };
                return Ok(probe);
            }
            break;
        }
        Ok(sequential)
    }

    fn describe(
        &self, relation: &catalog::Relation, path: &ScanAccess<catalog::Oid>, value: &ScalarValue,
        generic: bool, aggregate: bool,
    ) -> error::Result<Vec<String>> {
        let column = relation.codec().columns().iter().find(|c| c.id == self.column).ok_or_else(sql_error::invalid_row)?;
        let column = quote(String::from_utf8(column.name.clone())?);
        let rhs = if generic { format!("${}", self.parameter + 1) }
            else { value.as_i64().map_err(|_| sql_error::invalid_row())?.map_or("NULL".into(), |v| v.to_string()) };
        let mut output = Vec::new();
        let (prefix, indent) = if aggregate {
            output.push("Aggregate".into());
            ("  ->  ", "        ")
        } else { ("", "  ") };
        let mut name = quote(relation.name.clone());
        if relation.name != self.range {
            name.push(' ');
            name.push_str(&quote(self.range.clone()));
        }
        let (kind, label) = match path {
            ScanAccess::Secondary { index, .. } => {
                let index = relation.indexes().iter().find(|i| i.oid == *index).ok_or_else(sql_error::invalid_row)?;
                let index = quote(String::from_utf8(index.name.clone())?);
                (format!("Index Only Scan using {index}"), "Index Cond")
            }
            ScanAccess::Table(_) => ("Seq Scan".into(), "Filter"),
            _ => return Err(sql_error::unsupported()),
        };
        output.push(format!("{prefix}{kind} on {name}"));
        output.push(format!("{indent}{label}: ({column} = {rhs})"));
        Ok(output)
    }
}
