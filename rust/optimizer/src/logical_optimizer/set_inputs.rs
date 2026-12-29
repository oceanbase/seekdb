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

//! Compound-query predicates and branch liveness on logical inputs.

use super::predicate::{integer, simple_restriction};
use crate::{ExpressionEvaluator, LogicalOperator, SetBranchExecution};
use query::{ColumnIdentity, ColumnRef, Expr, Predicate, TargetEntry};
use sql_types::query::SetOperator;

struct Arm<'a, 'sql> {
    columns: &'a [TargetEntry<'sql>],
    input: &'a mut Box<LogicalOperator<'sql>>,
    distinct: bool,
}

impl<'a, 'sql> Arm<'a, 'sql> {
    fn projected(node: &'a mut LogicalOperator<'sql>, lateral: bool) -> Option<Self> {
        use LogicalOperator::*;
        let (project, distinct) = match (node, lateral) {
            (
                Distinct {
                    input, prefix: 0, ..
                },
                false,
            ) => (input.as_mut(), true),
            (node, _) => (node, false),
        };
        let Project { input, columns, .. } = project else {
            return None;
        };
        let source = match input.as_ref() {
            Filter { input, .. } => input.as_ref(),
            source => source,
        };
        match source {
            OneRow | Scan { lock: None, .. } => {}
            Join {
                lock: None,
                on_probes,
                ..
            } if lateral && on_probes.is_empty() => {}
            Inline { .. } | FunctionScan { .. } | Sample { .. } if lateral => {}
            _ => return None,
        }
        columns
            .iter()
            .all(|item| {
                let value = &item.expression;
                value.is_immutable()
                    && !value.contains_window()
                    && !value.contains_aggregate()
                    && !value.contains_set_returning_call()
            })
            .then_some(Self {
                input,
                columns,
                distinct,
            })
    }

    fn uncoerced_scan(&self) -> bool {
        use LogicalOperator::*;
        let scan = match self.input.as_ref() {
            Filter { input, predicates } if predicates.iter().all(simple_restriction) => {
                input.as_ref()
            }
            node => node,
        };
        crate::logical_plan::join::plain_scan(scan, 0)
            && self
                .columns
                .iter()
                .all(|column| integer(&column.expression))
    }

    fn push(&mut self, predicate: Predicate, evaluator: &dyn ExpressionEvaluator) {
        use LogicalOperator::*;
        if let Filter { predicates, .. } = self.input.as_mut() {
            add_filter(predicates, predicate, evaluator);
        } else {
            let mut predicates = Vec::new();
            add_filter(&mut predicates, predicate, evaluator);
            if !predicates.is_empty() {
                let input = std::mem::replace(self.input, Box::new(OneRow));
                **self.input = Filter { input, predicates };
            }
        }
    }
}

/// Move only boolean output tests across an inner LATERAL UNION ALL.
/// Substituting the arm's expression keeps its outer-column levels intact.
fn lateral_filters(
    predicates: &mut Vec<Predicate>,
    branches: &mut [Arm<'_, '_>],
    evaluator: &dyn ExpressionEvaluator,
) {
    predicates.retain(|p| {
        let Predicate::Truth(Expr::Column(ColumnRef::Column(v))) = p else {
            return true;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return true;
        };
        if v.relation.0 != 1
            || !branches.iter().all(|b| {
                b.columns.get(index.0).is_some_and(|t| {
                    t.expression
                        .sql_type()
                        .is_some_and(|ty| ty.oid() == sql_types::Oid::BOOL)
                })
            })
        {
            return true;
        }
        for branch in branches.iter_mut() {
            let expr = branch.columns[index.0].expression.clone();
            if !matches!(expr, Expr::Boolean(true)) {
                let predicate = match expr {
                    Expr::Predicate(p) => *p,
                    e => Predicate::Truth(e),
                };
                branch.push(predicate, evaluator);
            }
        }
        false
    });
}

/// A predicate can move across UNION only if every branch has a safe
/// replacement. Never expose a partially translated predicate to planning.
pub(super) fn push_filters(node: &mut LogicalOperator<'_>, evaluator: &dyn ExpressionEvaluator) {
    use LogicalOperator::*;
    let Filter { input, predicates } = node else {
        return;
    };
    let (child, lateral) = match input.as_mut() {
        Inline {
            input,
            view: None,
            common_table: false,
            lateral: false,
            ..
        } => (input.as_mut(), false),
        Join {
            left,
            right,
            kind: query::JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
            ..
        } if matches!(left.as_ref(), Scan { lock: None, .. })
            && on_probes.is_empty()
            && conditions
                .iter()
                .all(|p| matches!(p, Predicate::Truth(Expr::Boolean(true)))) =>
        {
            let Inline {
                input,
                view: None,
                common_table: false,
                lateral: true,
                ..
            } = right.as_mut()
            else {
                return;
            };
            (input.as_mut(), true)
        }
        _ => return,
    };
    let ordered = matches!(child, Order { .. });
    let child = match child {
        Order { input, .. } if !lateral => input.as_mut(),
        child => child,
    };
    let child = match child {
        Distinct {
            input, prefix: 0, ..
        } if !lateral => input.as_mut(),
        child => child,
    };
    let Project { input: set, .. } = child else {
        return;
    };
    let Set {
        operator, branches, ..
    } = set.as_mut()
    else {
        return;
    };
    let binary = matches!(
        operator,
        SetOperator::Intersect
            | SetOperator::IntersectAll
            | SetOperator::Except
            | SetOperator::ExceptAll
    );
    if branches.is_empty()
        || *operator == SetOperator::None
        || (lateral && *operator != SetOperator::UnionAll)
        || (binary && (ordered || !predicates.iter().all(simple_restriction)))
    {
        return;
    }
    let Some(mut arms) = branches
        .iter_mut()
        .map(|(branch, _)| Arm::projected(branch, lateral))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    // Push through INTERSECT and EXCEPT only when both arms see the
    // same direct values and evaluating the restriction cannot throw.
    if binary && !arms.iter().all(Arm::uncoerced_scan) {
        return;
    }
    if lateral {
        lateral_filters(predicates, &mut arms, evaluator);
    } else {
        translate(predicates, &mut arms, *operator, evaluator);
    }
    if predicates.is_empty() {
        *node = *std::mem::replace(input, Box::new(OneRow));
    }
}

fn translate(
    predicates: &mut Vec<Predicate>,
    branches: &mut [Arm<'_, '_>],
    operator: SetOperator,
    evaluator: &dyn ExpressionEvaluator,
) {
    predicates.retain(|predicate| {
        if !predicate.is_immutable()
            || !(matches!(
                predicate,
                Predicate::Compare { .. } | Predicate::NullTest { .. } | Predicate::Logical { .. }
            ) || operator == SetOperator::UnionAll && matches!(predicate, Predicate::Truth(_)))
        {
            return true;
        }
        let replacements = branches
            .iter()
            .map(|branch| {
                let mut pushed = predicate.clone();
                let mut valid = true;
                pushed.substitute_columns(&mut |var, level| {
                    let replacement = match var.identity {
                        ColumnIdentity::Output(slot) if level == 0 && var.relation.0 == 0 => {
                            branch.columns.get(slot.0)
                        }
                        _ => None,
                    };
                    if matches!(
                        operator,
                        SetOperator::Intersect
                            | SetOperator::IntersectAll
                            | SetOperator::Except
                            | SetOperator::ExceptAll
                    ) && replacement.is_none_or(|item| {
                        item.expression.try_return_type() != Some(&var.column_type.sql_type)
                    }) {
                        valid = false;
                    }
                    // A UNION or a distinct branch may already have discarded
                    // equal rows whose binary images differ.
                    if var.column_type.sql_type.is_composite()
                        && (operator != SetOperator::UnionAll || branch.distinct)
                        && !predicate.fixes_record_key(&Expr::Column(query::ColumnRef::Column(var)))
                    {
                        valid = false;
                    }
                    valid &= replacement.is_some();
                    Some(replacement?.expression.clone())
                });
                valid.then_some(pushed)
            })
            .collect::<Option<Vec<_>>>();
        let Some(replacements) = replacements else {
            return true;
        };
        for (branch, pushed) in branches.iter_mut().zip(replacements) {
            branch.push(pushed, evaluator);
        }
        false
    });
}

// Simplify the translated predicate, not the parent expression. An OR
// can become a conjunction in only one branch. UNKNOWN is not FALSE when
// the value is still nested below another boolean operation.
fn simplify(expr: Expr, evaluator: &dyn ExpressionEvaluator) -> Expr {
    if let Some(value) = evaluator.constant_value(&expr).and_then(|v| v.truth().ok()) {
        return match value {
            values::Truth::True => Expr::Boolean(true),
            values::Truth::False => Expr::Boolean(false),
            _ => expr,
        };
    }
    let Expr::Predicate(test) = expr else {
        return expr;
    };
    let Predicate::Logical { operator, operands } = *test else {
        return Expr::Predicate(test);
    };
    let identity = match operator {
        query::LogicalOperator::And => true,
        query::LogicalOperator::Or => false,
        _ => return Expr::Predicate(Box::new(Predicate::Logical { operator, operands })),
    };
    let mut kept = Vec::new();
    for operand in operands {
        match simplify(operand, evaluator) {
            Expr::Boolean(b) if b == identity => {}
            Expr::Boolean(b) => return Expr::Boolean(b),
            other => kept.push(other),
        }
    }
    match kept.len() {
        0 => Expr::Boolean(identity),
        1 => kept.remove(0),
        _ => Expr::Predicate(Box::new(Predicate::Logical {
            operator,
            operands: kept,
        })),
    }
}

fn add_filter(
    filters: &mut Vec<Predicate>,
    predicate: Predicate,
    evaluator: &dyn ExpressionEvaluator,
) {
    let expr = simplify(Expr::Predicate(Box::new(predicate)), evaluator);
    let predicate = match expr {
        Expr::Boolean(true) => return,
        Expr::Predicate(p) => *p,
        other => Predicate::Truth(other),
    };
    match predicate {
        Predicate::Logical {
            operator: query::LogicalOperator::And,
            operands,
        } => {
            for expr in operands {
                filters.push(match expr {
                    Expr::Predicate(p) => *p,
                    other => Predicate::Truth(other),
                });
            }
        }
        // In a WHERE clause a strict reflexive comparison discards NULL.
        Predicate::Compare {
            left,
            operator,
            right,
            ..
        } if matches!(left, Expr::Column(ColumnRef::Column(_)))
            && left == right
            && left
                .try_return_type()
                .is_some_and(|t| t.is_signed_integer())
            && crate::access::key_comparison(operator) == Some(query::Comparison::Eq) =>
        {
            filters.push(Predicate::NullTest {
                row_width: None,
                operand: left,
                negated: true,
            });
        }
        other => filters.push(other),
    }
}

fn execution(
    node: &LogicalOperator<'_>,
    operator: SetOperator,
    evaluator: &dyn ExpressionEvaluator,
) -> SetBranchExecution {
    use LogicalOperator::*;
    use SetBranchExecution::{Empty, Pruned, Read};
    match node {
        Limit { input, .. }
        | Page { input, .. }
        | Order { input, .. }
        | Distinct { input, .. }
        | Project { input, .. }
        | Window { input, .. } => execution(input, operator, evaluator),
        Set { branches, .. }
            if !branches.is_empty() && branches.iter().all(|(_, state)| *state == Pruned) =>
        {
            Pruned
        }
        Filter { input, predicates }
            if predicates.iter().any(|predicate| {
                predicate.is_immutable()
                    && evaluator
                        .constant_value(&Expr::Predicate(Box::new(predicate.clone())))
                        .and_then(|v| v.truth().ok())
                        .is_some_and(|v| v != values::Truth::True)
            }) =>
        {
            if matches!(input.as_ref(), OneRow)
                && matches!(operator, SetOperator::Union | SetOperator::UnionAll)
            {
                Empty
            } else {
                Pruned
            }
        }
        // Global aggregation and empty grouping sets can still produce a row.
        _ => Read,
    }
}

pub(super) fn prune(node: &mut LogicalOperator<'_>, evaluator: &dyn ExpressionEvaluator) {
    use SetBranchExecution::{Empty, Pruned};
    let LogicalOperator::Set {
        branches, operator, ..
    } = node
    else {
        return;
    };
    for (branch, state) in branches.iter_mut() {
        *state = execution(branch, *operator, evaluator);
    }
    match *operator {
        SetOperator::Intersect | SetOperator::IntersectAll
            if branches.iter().any(|b| b.1 == Pruned) =>
        {
            for branch in branches {
                branch.1 = Pruned;
            }
        }
        SetOperator::Except | SetOperator::ExceptAll => {
            if let [left, right] = branches.as_mut_slice() {
                // An empty right side of EXCEPT DISTINCT still requires
                // grouping the left. EXCEPT ALL can pass the left through.
                if left.1 == Pruned {
                    right.1 = Pruned;
                } else if right.1 == Pruned && *operator == SetOperator::Except {
                    right.1 = Empty;
                }
            }
        }
        _ => {}
    }
}
