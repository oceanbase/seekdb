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

//! Correlated probes above an aggregate read the finished group, never a
//! representative input row. Make their group keys and outer aggregates
//! explicit prefix slots of that row before compiling the inner scan.

use super::{visit_group_inputs, PlanBuildError, ProjectionSpec};
use optimizer::ScalarProbe;
use query::{ColumnIdentity, ColumnRef, Expr, OutputOrdinal, RelationIndex, Var};

fn localize(expr: &mut Expr) {
    if let Expr::OuterColumn { levels: 1, value } = expr {
        *expr = Expr::Column(value.clone());
    } else {
        expr.for_each_child_mut(localize);
    }
}

fn rebind(expr: &mut Expr, keys: &[Expr], params: &mut Vec<Expr>) -> Result<(), PlanBuildError> {
    if !expr.references_outer() {
        return Ok(());
    }
    if expr.references_beyond(1) {
        return Err(PlanBuildError::Unsupported);
    }
    let mut candidate = expr.clone();
    localize(&mut candidate);
    if !expr.references_local_input()
        && (matches!(expr, Expr::Aggregate(_)) || keys.contains(&candidate))
    {
        let ty = candidate.sql_type().ok_or(PlanBuildError::Unsupported)?;
        let column_type = sql_types::ColumnDesc::new(ty, candidate.nullable());
        let width = candidate.width();
        let slot = params
            .iter()
            .position(|p| p == &candidate && !p.is_volatile())
            .unwrap_or_else(|| {
                params.push(candidate);
                params.len() - 1
            });
        *expr = Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(Var {
                relation: RelationIndex(0),
                identity: ColumnIdentity::Output(OutputOrdinal(slot)),
                column_type,
                width,
                generated: false,
            }),
        };
        return Ok(());
    }
    if matches!(
        expr,
        Expr::OuterColumn { .. } | Expr::OuterOutput { .. } | Expr::Aggregate(_)
    ) {
        return Err(PlanBuildError::Unsupported);
    }
    expr.try_for_each_child_mut(|e| rebind(e, keys, params))
}

impl ProjectionSpec<'_> {
    pub(crate) fn can_hash_group_inputs(&self) -> bool {
        fn needs_order(e: &Expr) -> bool {
            match e {
                Expr::Aggregate(a) => a.distinct || !a.order.is_empty(),
                _ => e.any_child(needs_order),
            }
        }
        !self.group_parameters.iter().any(needs_order)
            && !self
                .projection
                .iter()
                .any(|item| needs_order(&item.expression))
            && !self.having.iter().any(|p| p.any_child(needs_order))
    }

    pub(crate) fn bind_group_parameters(
        &mut self,
        probes: &mut [(usize, ScalarProbe<'_>)],
    ) -> Result<Option<usize>, PlanBuildError> {
        let mut ids = self.group_probe_ids()?;
        // An aggregate can be the only reference to the parent group,
        // inside the scalar query that will consume its result.
        if let ([(id, ScalarProbe::Rows(row))], [target]) = (&*probes, self.projection.as_slice()) {
            if matches!(target.expression, Expr::Subquery { index, kind: query::SubqueryKind::Scalar, .. } if index == *id)
                && matches!(row.target.expression, Expr::Aggregate(_))
                && row.target.expression.references_outer() && !row.target.expression.references_local_input()
            {
                ids.insert(*id);
            }
        }
        if ids.is_empty() {
            return Ok(None);
        }
        let mut keys = Vec::new();
        for key in &self.group_keys {
            keys.push(
                self.group_target(&key.expression)?
                    .map_or(&key.expression, |t| &t.expression)
                    .clone(),
            );
        }
        for (id, probe) in probes {
            if !ids.contains(id) {
                continue;
            }
            let ScalarProbe::Rows(row) = probe else {
                continue;
            };
            if row.independent {
                continue;
            }
            if !row.children.is_empty()
                || !self.group_sets.is_empty()
                || self
                    .projection
                    .iter()
                    .any(|t| t.expression.contains_window())
            {
                return Err(PlanBuildError::Unsupported);
            }
            for predicate in &mut row.predicates {
                predicate
                    .try_for_each_child_mut(|e| rebind(e, &keys, &mut self.group_parameters))?;
            }
            rebind(
                &mut row.target.expression,
                &keys,
                &mut self.group_parameters,
            )?;
            for key in &mut row.order {
                rebind(&mut key.expression, &keys, &mut self.group_parameters)?;
            }
        }
        if self.group_parameters.is_empty() {
            return Ok(None);
        }
        let mut targets: Vec<_> = self.projection.iter().map(|t| &t.expression).collect();
        if !self.distinct {
            for key in &self.order {
                if !matches!(key.expression, Expr::OutputRef { .. })
                    && !targets.contains(&&key.expression)
                {
                    targets.push(&key.expression);
                }
            }
        }
        let mut width = self.group_parameters.len();
        visit_group_inputs(&keys, targets.into_iter(), &self.having, |expr| {
            if matches!(expr, Expr::Aggregate(_)) || keys.contains(expr) {
                width += 1;
            }
        });
        Ok(Some(width))
    }
}
