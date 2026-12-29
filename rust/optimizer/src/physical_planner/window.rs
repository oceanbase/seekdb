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

//! Schedule identical window specifications together before their output
//! slots exist. Ordinals here count window calls in projection order.
pub(crate) mod condition;
use crate::LogicalOperator;
pub use condition::Bound;
use query::{Expr, Predicate, SortKey, Window};
use sql_types::postgres::builtins::procedure as proc;

#[derive(Default)]
pub struct WindowStrategy {
    pub groups: Vec<Group>,
    consumed: Vec<usize>,
}

pub struct Group {
    pub rows: Vec<usize>,
    pub aggregates: Vec<usize>,
    pub framed: bool,
    pub redundant: usize,
    pub stop: Vec<Bound>,
    pub recheck: Vec<Bound>,
}

fn positional(expression: &Window) -> bool {
    matches!(
        expression.function.oid,
        proc::ROW_NUMBER
            | proc::RANK
            | proc::DENSE_RANK
            | proc::PERCENT_RANK
            | proc::CUME_DIST
            | proc::NTILE
            | proc::LAG
            | proc::LAG_OFFSET
            | proc::LAG_DEFAULT
            | proc::LEAD
            | proc::LEAD_OFFSET
            | proc::LEAD_DEFAULT
    )
}

fn frame(expression: &Window) -> Option<&Window> {
    (expression.frame_written && !positional(expression)).then_some(expression)
}

pub(super) fn select(node: &LogicalOperator<'_>, order: &[SortKey]) -> WindowStrategy {
    use LogicalOperator::*;
    let (input, projection) = match node {
        Window { input, columns, .. } | Aggregate { input, columns, .. } => {
            (input.as_ref(), columns)
        }
        _ => return WindowStrategy::default(),
    };
    let filters = match input {
        Filter { predicates, .. } => predicates.as_slice(),
        _ => &[],
    };
    let mut groups: Vec<(&query::Window, Group)> = Vec::new();
    // A scalar expression around a window is evaluated after the window
    // stage. Number its inputs in the same traversal as the upper projection,
    // including repeated calls and any hidden ORDER BY expressions.
    let mut nested = Vec::new();
    let split = projection.iter().any(|target| {
        let expr = &target.expression;
        expr.contains_set_returning_call()
            || !matches!(expr, Expr::Window(_)) && expr.contains_window()
    });
    if split {
        let mut targets: Vec<_> = projection.iter().map(|item| &item.expression).collect();
        for key in order {
            if !matches!(key.expression, Expr::OutputRef { .. })
                && !targets.contains(&&key.expression)
            {
                targets.push(&key.expression);
            }
        }
        for target in targets {
            target.visit_window_inputs(&mut |expr| {
                if let Expr::Window(window) = expr {
                    nested.push(window.clone());
                }
            });
        }
    }
    let direct = projection
        .iter()
        .filter_map(|target| match &target.expression {
            Expr::Window(window) if !split => Some(window.as_ref()),
            _ => None,
        });
    let windows = direct.chain(nested.iter().map(|window| window.as_ref()));
    for (ordinal, window) in windows.enumerate() {
        let spec = &window.specification;
        let index = groups
            .iter()
            .position(|(prior, _)| {
                prior.specification.partition == spec.partition
                    && prior.specification.order == spec.order
                    && frame(prior).map(|w| (w.frame, &w.frame_offsets))
                        == frame(window).map(|w| (w.frame, &w.frame_offsets))
            })
            .unwrap_or_else(|| {
                let redundant = spec
                    .order
                    .iter()
                    .rev()
                    .take_while(|key| partition_constant(&key.expression, &spec.partition, filters))
                    .count();
                groups.push((
                    window,
                    Group {
                        framed: frame(window).is_some(),
                        rows: Vec::new(),
                        aggregates: Vec::new(),
                        redundant,
                        stop: Vec::new(),
                        recheck: Vec::new(),
                    },
                ));
                groups.len() - 1
            });
        let group = &mut groups[index].1;
        if positional(window)
            || matches!(
                window.function.oid,
                proc::FIRST_VALUE | proc::LAST_VALUE | proc::NTH_VALUE
            )
        {
            group.rows.push(ordinal);
        } else {
            group.aggregates.push(ordinal);
        }
    }
    // A more specific prefix comes first. Evaluate the group matching
    // the final ORDER BY last, so that peers keep a consistent order.
    if groups.len() > 1 {
        let mut refs = Vec::<&Expr>::new();
        for key in order {
            let expression = match &key.expression {
                Expr::OutputRef { index, .. } => {
                    let Some(item) = projection.get(index.0) else {
                        continue;
                    };
                    &item.expression
                }
                expr => expr,
            };
            if !refs.contains(&expression) {
                refs.push(expression);
            }
        }
        for (window, _) in &groups {
            let spec = &window.specification;
            for expr in spec
                .partition
                .iter()
                .chain(spec.order.iter().map(|key| &key.expression))
            {
                if !refs.contains(&expr) {
                    refs.push(expr);
                }
            }
        }
        groups.sort_by_cached_key(|(window, _)| {
            let mut keys = Vec::new();
            let spec = &window.specification;
            let partition = spec.partition.iter().map(|expr| (expr, false, false));
            let order = spec
                .order
                .iter()
                .map(|key| (&key.expression, key.descending, key.nulls_first));
            for (expr, descending, nulls_first) in partition.chain(order) {
                let id = refs
                    .iter()
                    .position(|item| *item == expr)
                    .expect("registered window key");
                if !keys.iter().any(|&(index, _, _)| index == id) {
                    keys.push((id, descending, nulls_first));
                }
            }
            std::cmp::Reverse(keys)
        });
    }
    WindowStrategy {
        groups: groups.into_iter().map(|(_, group)| group).collect(),
        consumed: Vec::new(),
    }
}

// Equality with a partition key makes this ordering term constant for
// the sort, but not dispensable as an input to a RANGE offset comparison.
fn partition_constant(key: &Expr, partition: &[Expr], filters: &[Predicate]) -> bool {
    if !matches!(key, Expr::Column(_)) {
        return false;
    }
    if partition.contains(key) {
        return true;
    }
    filters.iter().any(|test| {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = test
        else {
            return false;
        };
        crate::access::key_comparison(*operator) == Some(query::Comparison::Eq)
            && [left, right].iter().all(|e| {
                matches!(e, Expr::Column(_)) && e.sql_type().is_some_and(|t| t.is_signed_integer())
            })
            && ((left == key && partition.contains(right))
                || (right == key && partition.contains(left)))
    })
}
