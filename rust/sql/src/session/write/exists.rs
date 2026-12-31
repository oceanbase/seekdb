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

//! An EXISTS action guard executes after locating the conflicting tuple.
//! The incoming row supplies query parameters, just as it does for SET.
use super::{Access, ExecContext};
use crate::{rows::BindingId, select, session::ReadPlan, ReadCatalog};
use catalog::{Oid, Relation};
use error::Result;
use query::{BoundParameter, ColumnRef, Expr, Predicate};
use values::ScalarValue;

pub(in crate::session) struct Exists {
    pub table: Option<BindingId>,
    pub alias: Option<Vec<u8>>,
    pub path: Path,
}

pub(in crate::session) enum Path {
    Prefix {
        index: Oid,
        parameter: usize,
        stats: Option<Box<std::cell::Cell<executor::ProbeStats>>>,
    },
    Query {
        read: Box<ReadPlan>,
        origins: Option<Box<crate::session::explain::Origins>>,
        metrics: Option<Box<executor::PlanMetrics>>,
    },
}

impl Exists {
    pub(in crate::session) fn measured(&self) -> bool {
        match &self.path {
            Path::Prefix { stats, .. } => stats.is_some(),
            Path::Query { metrics, .. } => metrics.is_some(),
        }
    }

    pub(super) fn compile(
        access: &Access<'_>,
        source: crate::QuerySource<'_>,
        types: binding::state::Parameters<'_>,
    ) -> Result<Self> {
        let resolver = access.resolver()?;
        let analyzed = select::analyze_select(
            resolver,
            b"",
            source,
            select::SelectPurpose::Execute(types),
            || Ok(access),
        )?;
        let q = &analyzed.query;
        let options = source.settings.explain_write;
        let analyze = options.is_some_and(|o| o.analyze);
        let alias = options.and_then(|_| q.relations.first().map(|r| r.visible_name().to_vec()));
        let predicates = q.filter.clone();
        let simple = analyzed.single_base_table().is_some()
            && q.lock.is_none()
            && q.grouping.is_none()
            && q.limit.is_none()
            && q.set.is_none()
            && q.subqueries.is_empty()
            && q.having.is_empty()
            && q.projection
                .iter()
                .all(|p| select::constant_value(&p.expression).is_some());
        // Always plan through the read binder before considering a probe, so
        // privileges, rewrites and relation locks are checked as for a SELECT.
        let (plan, origins) = crate::session::explain::Origins::nested(
            resolver,
            analyzed,
            source.settings.explain_write.is_some(),
        )?;
        let table = plan
            .existence_probe_table()
            .copied()
            .filter(|id| !id.is_virtual());
        if let Some(id) = table.filter(|_| simple) {
            if let Some(path) = prefix(access, &access.resolve(&id)?, &predicates, analyze)? {
                return Ok(Self { table, alias, path });
            }
        }
        Ok(Self {
            table,
            alias,
            path: Path::Query {
                read: Box::new(plan),
                origins,
                metrics: options.filter(|o| o.analyze).map(|o| {
                    Box::new(crate::session::explain::metrics(o))
                }),
            },
        })
    }

    pub(super) fn matches(
        &self,
        access: &Access<'_>,
        values: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        control: ExecContext<'_>,
    ) -> Result<bool> {
        match &self.path {
            Path::Prefix {
                index,
                parameter,
                stats,
            } => {
                control.check()?;
                let value = values.get(*parameter).ok_or_else(sql_error::invalid_row)?;
                if value.is_null() {
                    return Ok(false);
                }
                let table =
                    access.resolve(self.table.as_ref().ok_or_else(sql_error::invalid_row)?)?;
                let target = table.index_target(*index)?;
                let read = access
                    .instance
                    .engine()
                    .read(target.tablet, &access.snapshot, None)?;
                let bound = Some(std::slice::from_ref(value));
                let mut rows = row_store::tuple_range(&read, target, bound, bound)?;
                let found = rows.next().transpose()?.is_some();
                if let Some(stats) = stats {
                    let mut sample = stats.get();
                    sample.loops += 1;
                    sample.rows += u64::from(found);
                    stats.set(sample);
                }
                Ok(found)
            }
            Path::Query { read, metrics, .. } => {
                let control = metrics
                    .as_deref()
                    .map_or(control, |m| control.with_metrics(m));
                let mut found = false;
                read.execute(values, access, control, eval, |mut batches| {
                    found = batches.next(std::num::NonZeroUsize::MIN, &mut column_batch::DataChunk::default())?;
                    Ok(())
                })?;
                Ok(found)
            }
        }
    }
}

fn prefix(
    access: &Access<'_>,
    table: &Relation,
    predicates: &[Predicate],
    analyze: bool,
) -> Result<Option<Path>> {
    let enabled = |key| {
        access
            .settings
            .is_none_or(|(_, settings)| settings.boolean(key))
    };
    if !enabled(variables::Key::EnableIndexscan)
        || !enabled(variables::Key::EnableIndexonlyscan)
        || table.has_row_security()
        || table.has_descendants()
        || table.is_partitioned()
    {
        return Ok(None);
    }
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = predicates
    else {
        return Ok(None);
    };
    if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return Ok(None);
    }
    let (var, parameter) = match (left, right) {
        (
            Expr::Column(ColumnRef::Column(var)),
            Expr::Parameter(BoundParameter::Prepare { index, .. }),
        )
        | (
            Expr::Parameter(BoundParameter::Prepare { index, .. }),
            Expr::Column(ColumnRef::Column(var)),
        ) => (var, *index),
        _ => return Ok(None),
    };
    let Some(id) = var.catalog_id() else {
        return Ok(None);
    };
    if !var.column_type.sql_type.is_signed_integer()
        || left.try_return_type() != right.try_return_type()
    {
        return Ok(None);
    }
    let columns = table.codec().columns();
    // Estimate work until the first match, using heap pages and distinct
    // values. A cold B-tree probe pays for descent and random page reads.
    let resolver = access.resolver()?;
    let density = super::heap_density(&table);
    let rows = resolver
        .estimated_rows(table.oid())?
        .map(f64::from)
        .unwrap_or(10.0 * density)
        .max(1.0);
    let pages = (rows / density).ceil();
    let groups = resolver
        .estimated_groups(table.oid(), id.0)?
        .map(f64::from)
        .unwrap_or(200.0);
    let matches = (rows / groups.max(1.0)).round().max(1.0);
    let sequential = (pages + rows * 0.0125) / matches;
    let heap = (2.0 * pages * matches / (2.0 * pages + matches))
        .ceil()
        .min(pages);
    let descent = (rows.log2().ceil() + 50.0) * 0.0025;
    let probe = descent + access.random_page_cost() * (1.0 + heap) / matches + 0.0175;
    if enabled(variables::Key::EnableSeqscan) && sequential <= probe {
        return Ok(None);
    }
    // A prefix existence test doesn't need to decode trailing expressions.
    for index in table
        .indexes()
        .iter()
        .rev()
        .filter(|i| !i.partial && !i.exclusion)
    {
        let key = table.index_target(index.oid)?;
        if key.encoding == row_store::IndexEncoding::Tuple
            && matches!(key.parts.first(), Some(row_store::KeyPart::Column(slot, format))
                if columns[*slot].id == id.0 && format.order == Default::default())
        {
            return Ok(Some(Path::Prefix {
                index: index.oid,
                parameter,
                stats: analyze.then(Default::default),
            }));
        }
    }
    Ok(None)
}
