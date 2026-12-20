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
use crate::{rows::BindingId, select, session::ReadPlan};
use catalog::{Oid, Relation};
use error::Result;
use query::{BoundParameter, ColumnRef, Expr, Predicate};
use values::ScalarValue;

pub(in crate::session) struct Exists {
    pub table: Option<BindingId>,
    pub alias: Option<Vec<u8>>,
    pub predicates: Vec<Predicate>,
    pub path: Path,
}

pub(in crate::session) enum Path {
    Prefix { index: Oid, parameter: usize },
    Query(Box<ReadPlan>),
}

impl Exists {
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
        let alias = q.relations.first().map(|r| r.visible_name().to_vec());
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
        let plan = analyzed.plan(resolver)?;
        let table = plan
            .sequential_scan()
            .copied()
            .filter(|id| !id.is_virtual());
        if let Some(id) = table.filter(|_| simple) {
            if let Some(path) = prefix(access, &access.resolve(&id)?, &predicates)? {
                return Ok(Self {
                    table,
                    alias,
                    predicates,
                    path,
                });
            }
        }
        Ok(Self {
            table,
            alias,
            predicates,
            path: Path::Query(Box::new(plan)),
        })
    }

    pub(super) fn matches(
        &self,
        access: &Access<'_>,
        values: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
    ) -> Result<bool> {
        match &self.path {
            Path::Prefix { index, parameter } => {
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
                let mut rows = row_store::tuple_range(&read, bound, bound)?;
                Ok(rows.next().transpose()?.is_some())
            }
            Path::Query(read) => {
                let mut found = false;
                read.execute(values, access, control, eval, |mut rows| {
                    found = rows.next_batch(std::num::NonZeroUsize::MIN)?.is_some();
                    Ok(())
                })?;
                Ok(found)
            }
        }
    }
}

fn prefix(access: &Access<'_>, table: &Relation, predicates: &[Predicate]) -> Result<Option<Path>> {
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
    if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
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
    let width = columns
        .iter()
        .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
        .map(|c| match c.column_type.sql_type.oid().len_bytes() {
            n if n > 0 => i32::from(n),
            _ => 32,
        })
        .sum::<i32>();
    let density = f64::from((8168 / (28 + width)).max(1));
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
    let probe = descent + 4.0 * (1.0 + heap) / matches + 0.0175;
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
            && matches!(key.parts.first(), Some(row_store::KeyPart::Column(slot, order))
                if columns[*slot].id == id.0 && *order == Default::default())
        {
            return Ok(Some(Path::Prefix {
                index: index.oid,
                parameter,
            }));
        }
    }
    Ok(None)
}
