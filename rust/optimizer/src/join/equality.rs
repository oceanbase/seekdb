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

//! Infer primary point predicates on validated inner join edges.
use super::{Input, JoinStats};
use query::{ColumnRef, Comparison, ComparisonType, Expr, Predicate};

/// The caller has verified a plain inner join of same-type signed integers.
/// For a.pk = b.x and b.x = c, add a.pk = c as a possible driving key.
/// Keep the bound join and filter predicates for residual and NULL checks.
pub(super) fn infer_points(
    optimizer: &crate::Optimizer,
    inputs: &mut [Input],
    stats: &[JoinStats],
    clauses: &[&mut Vec<Predicate>],
    filters: &mut Vec<Predicate>,
    local: &[Predicate],
) {
    let constants = || filters.iter().chain(local);
    if !constants().any(|p| {
        matches!(
            p,
            Predicate::Compare {
                operator,
                right: Expr::SignedInteger { .. },
                ..
            } if crate::access::key_comparison(*operator) == Some(Comparison::Eq)
        )
    }) {
        return;
    }

    let mut derived = Vec::new();
    for p in clauses
        .iter()
        .flat_map(|clause| clause.iter())
        .chain(filters.iter())
    {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            continue;
        };
        if crate::access::key_comparison(*operator) != Some(Comparison::Eq) {
            continue;
        }
        let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) = (left, right) else {
            continue;
        };
        for (key, value) in [(a, b), (b, a)] {
            let i = key.relation.0;
            if inputs[i].point || key.catalog_id().is_none_or(|id| id.0 != stats[i].primary) {
                continue;
            }
            let constant = constants().find_map(|f| match f {
                Predicate::Compare {
                    operator,
                    left: Expr::Column(ColumnRef::Column(v)),
                    right: c @ Expr::SignedInteger { .. },
                    ..
                } if v == value && crate::access::key_comparison(*operator) == Some(Comparison::Eq) => {
                    Some(c)
                }
                _ => None,
            });
            if let Some(c) = constant {
                let point = Predicate::Compare {
                    left: Expr::Column(ColumnRef::Column(key.clone())),
                    right: c.clone(),
                    operator: query::ComparisonOperator::Native(Comparison::Eq),
                    comparison_type: ComparisonType::Value,
                };
                if optimizer.can_drive(&point) {
                    inputs[i].point = true;
                    derived.push(point);
                }
            }
        }
    }
    filters.append(&mut derived);
}
