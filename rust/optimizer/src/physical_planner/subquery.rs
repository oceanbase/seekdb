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

//! Select a subquery implementation while references are still bound expressions.
use super::{BlockMode, Planner, ProjectionSpec};
use crate::{plan::*, LogicalPlan, PlanCatalog};
use query::{Expr, Predicate};

type Probes<'sql, T, I> = Vec<Probe<'sql, T, I>>;

impl<C: PlanCatalog> Planner<'_, C> {
    pub(super) fn probes<'sql>(
        &mut self,
        probes: Vec<crate::ScalarProbe<'sql>>,
    ) -> Result<Probes<'sql, C::Table, C::Index>, C::Error> {
        let mut plans = Vec::with_capacity(probes.len());
        for mut probe in probes {
            // Probe predicates belong to the child, never to the outer join.
            probe.input.collect_inner_filters(&mut probe.predicates)?;
            let fast = integer_probe(&probe);
            let input = self.joins(probe.input, &mut Vec::new(), BlockMode::Correlated, &[])?;
            if let Some(strategy) = fast {
                plans.push(Probe::Integer { input, strategy: Box::new(strategy) });
                continue;
            }
            let spec = ProjectionSpec {
                projection: vec![probe.target],
                filter: probe.predicates,
                order: probe.order,
                ..Default::default()
            };
            let outer = JoinPlan::BindOuter(Box::new(input));
            let source = if probe.children.is_empty() {
                Source::Join { plan: outer, positions: None }
            } else {
                Source::Apply { outer, probes: self.probes(probe.children)? }
            };
            plans.push(Probe::General {
                kind: probe.kind,
                independent: probe.independent,
                plan: Box::new(spec.finish(source, probe.limit)?),
            });
        }
        Ok(plans)
    }
}

// Only direct local columns can be addressed by the compact integer probes.
// An outer expression must be immutable and independent of the inner row.
fn integer_probe(probe: &crate::ScalarProbe<'_>) -> Option<ProbeStrategy> {
    use query::{ColumnRef, SubqueryKind};
    use sql_types::postgres::routines::Volatility;
    let [Predicate::Compare {
        operator,
        left,
        right,
        ..
    }] = probe.predicates.as_slice()
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !matches!(probe.input, LogicalPlan::Scan { .. })
        || !probe.children.is_empty()
        || !probe.order.is_empty()
        || probe.limit.offset != 0
    {
        return None;
    }
    let (key, inner) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    if !integer(key) || !integer(inner) || !local(inner) {
        return None;
    }
    let output = &probe.target.expression;
    match probe.kind {
        SubqueryKind::Scalar
            if probe.limit.count == Some(1)
                && local(output)
                && integer(output)
                && key.references_outer()
                && !key.depends_on_row()
                && !key.exceeds_volatility(Volatility::Immutable) =>
        {
            Some(ProbeStrategy::FirstInteger {
                key: key.clone(),
                inner: inner.clone(),
                output: output.clone(),
            })
        }
        SubqueryKind::Set
            if probe.limit.count != Some(0)
                && matches!(
                    key,
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(_)
                    }
                ) =>
        {
            Some(ProbeStrategy::IntegerExists {
                outer: key.clone(),
                inner: inner.clone(),
            })
        }
        _ => None,
    }
}

fn integer(e: &Expr) -> bool {
    use sql_types::Oid;
    matches!(
        e.sql_type().and_then(|t| t.builtin()),
        Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
    )
}

fn local(e: &Expr) -> bool {
    matches!(e, Expr::Column(query::ColumnRef::Column(_)))
}

pub(super) fn use_membership(predicates: &[Predicate], test: &crate::SubqueryTest) -> bool {
    let outer = |e: &Expr| {
        matches!(
            e,
            Expr::OuterColumn {
                levels: 1,
                value: query::ColumnRef::Column(_)
            }
        )
    };
    match (test, predicates) {
        (
            crate::SubqueryTest::Exists { .. },
            [Predicate::Compare {
                operator,
                left,
                right,
                ..
            }],
        ) => {
            crate::access::key_comparison(*operator) == Some(query::Comparison::Eq)
                && integer(left)
                && integer(right)
                && ((outer(left) && local(right)) || (local(left) && outer(right)))
        }
        (
            crate::SubqueryTest::Quantified {
                operator,
                left,
                right,
                any: true,
            },
            [],
        ) => {
            crate::access::key_comparison(*operator) == Some(query::Comparison::Eq)
                && integer(left)
                && integer(right)
                && local(left)
                && (local(right) || matches!(right, Expr::OutputRef { .. }))
        }
        _ => false,
    }
}
