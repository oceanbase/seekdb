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

//! Scalar WITH scans in MERGE action projections. Evaluate only after
//! the join has selected an action, against that candidate's old image.
use super::*;

#[derive(Default)]
pub(in crate::session) struct ProbeStats {
    pub calls: u64,
    pub rows: u64,
    pub removed: u64,
}

pub(in crate::session) struct Probe {
    slot: usize,
    pub name: String,
    pub alias: String,
    pub output: String,
    pub condition: String,
    pub correlated: bool,
    pub limit: Option<usize>,
    pub column_output: bool,
    predicates: Vec<Program>,
    value: Program,
}

pub(super) fn has_subquery(e: &Expr) -> bool {
    matches!(e, Expr::Subquery { .. }) || e.any_child(has_subquery)
}

pub(super) fn project(e: &mut Expr, start: usize, count: usize) -> Option<()> {
    if !has_subquery(e) {
        return Some(());
    }
    match e {
        Expr::Subquery {
            index,
            width: 1,
            kind: query::SubqueryKind::Scalar,
            return_type: Some(ty),
            ..
        } if *index < count => {
            *e = Expr::Column(ColumnRef::Column(query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Output(query::OutputOrdinal(start + *index)),
                column_type: sql_types::ColumnDesc::new(ty.clone(), true),
                generated: false,
                width: catalog_types::ColumnWidth::Default,
            }));
        }
        Expr::Call { operands, .. } => {
            for arg in operands {
                project(arg, start, count)?;
            }
        }
        // CASE and other short-circuiting expressions need lazy arguments.
        _ => return None,
    }
    Some(())
}

impl Probe {
    pub(super) fn account(&self, storage: &mut PlanStorage<'_>) {
        storage.expressions(&self.predicates);
        storage.expression(&self.value);
    }

    pub(super) fn bind(
        access: &Access<'_>,
        parent: &query::Query<'_>,
        sub: &query::Query<'_>,
        target: usize,
        table: &Relation,
        source: Option<usize>,
        aliases: &mut std::collections::BTreeMap<usize, usize>,
    ) -> Option<Self> {
        if sub.grouping.is_some()
            || !sub.having.is_empty()
            || !sub.order.is_empty()
            || sub.options.distinct
            || sub.lock.is_some()
            || sub.set.is_some()
            || !sub.subqueries.is_empty()
            || !sub.common_tables.is_empty()
        {
            return None;
        }
        let [entry] = sub.relations.as_slice() else {
            return None;
        };
        let [item] = sub.projection.as_slice() else {
            return None;
        };
        let relation = entry.named_table()?;
        if relation.id != catalog::Oid::INVALID {
            return None;
        }
        let slot = usize::try_from(relation.version.get() - 1).ok()?;
        let common = access.common.get(slot)?;
        if relation.name != common.name {
            return None;
        }
        let limit = if let Some(limit) = &sub.limit {
            if limit.with_ties || limit.offset.is_some() {
                return None;
            }
            let count = crate::select::constant_value(&limit.count.as_ref()?.expression)?
                .as_i64()
                .ok()??;
            Some(usize::try_from(count).ok()?)
        } else {
            None
        };
        let quote = |name: &[u8]| {
            Some(sql_types::postgres::identifier::quote(
                std::str::from_utf8(name).ok()?.to_owned(),
            ))
        };
        let name = std::str::from_utf8(&common.name).ok()?.to_owned();
        let index = aliases
            .entry(slot)
            .or_insert(usize::from(source == Some(slot)));
        let alias = if *index == 0 || relation.alias.is_some() {
            std::str::from_utf8(entry.visible_name()).ok()?.to_owned()
        } else {
            format!("{name}_{index}")
        };
        *index += 1;
        let cols = common
            .columns
            .iter()
            .map(|c| quote(&c.name))
            .collect::<Option<Vec<_>>>()?;
        let (output, condition) = access
            .resolver()
            .ok()?
            .scan_terms(
                &[parent],
                sub,
                &item.expression,
                Some(&quote(alias.as_bytes())?),
                &cols,
            )
            .ok()?;
        let width = cols.len();
        let layout = vec![0; width + table.codec().columns().len()];
        let mut correlated = false;
        let mut compile = |mut expr: Expr| {
            if expr.contains_aggregate()
                || expr.contains_window()
                || expr.contains_set_returning_call()
            {
                return None;
            }
            let mut valid = true;
            expr.substitute_columns(&mut |mut v, level| {
                let id = v.catalog_id()?.0;
                let position = match level {
                    0 if v.relation.0 == 0 && (1..=width as u64).contains(&id) => id as usize - 1,
                    1 if v.relation.0 == target => {
                        correlated = true;
                        width + table.codec().columns().iter().position(|c| c.id == id)?
                    }
                    _ => {
                        valid = false;
                        return None;
                    }
                };
                v.identity = query::ColumnIdentity::Output(query::OutputOrdinal(position));
                v.relation = query::RelationIndex(0);
                Some(Expr::Column(ColumnRef::Column(v)))
            });
            if !valid || expr.references_outer() {
                return None;
            }
            plan_builder::build_row_expression(&expr, &layout).ok()
        };
        let predicates = sub
            .filter
            .iter()
            .map(|p| compile(Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<Vec<_>>>()?;
        let value = compile(item.expression.clone())?;
        Some(Self {
            slot,
            name,
            alias,
            output,
            condition,
            correlated,
            limit,
            column_output: matches!(item.expression, Expr::Column(_)),
            predicates,
            value,
        })
    }

    pub(super) fn evaluate(
        &self,
        access: &Access<'_>,
        target: &[ScalarValue],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        control: ExecContext<'_>,
        cache: &mut Option<ScalarValue>,
        stats: Option<&mut ProbeStats>,
    ) -> Result<ScalarValue> {
        if let Some(value) = cache.as_ref() {
            return Ok(value.clone());
        }
        let mut result = None;
        let rows = &access
            .common
            .get(self.slot)
            .ok_or_else(sql_error::invalid_row)?
            .rows;
        let mut cursor = rows.iter();
        while self.limit != Some(0) && !(self.limit == Some(1) && result.is_some()) {
            let Some(row) = cursor.next() else { break };
            control.check()?;
            let input = values::Row::from_values([row.as_slice(), target].concat());
            if physical_expr::matches_filter(&self.predicates, &input, params, eval)? {
                if result.is_some() {
                    return Err(physical_expr::Error::SubqueryCardinality.into());
                }
                let evaluation = physical_expr::ColumnEvaluation::values(input.values(), params, eval);
                result = Some(evaluation.value(&self.value)?);
            }
        }
        if let Some(stats) = stats {
            let produced = u64::from(result.is_some());
            stats.calls += 1;
            stats.rows += produced;
            stats.removed += (rows.len() - cursor.len()) as u64 - produced;
        }
        let value = result.unwrap_or(ScalarValue::NULL);
        if !self.correlated {
            *cache = Some(value.clone());
        }
        Ok(value)
    }
}
