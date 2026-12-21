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

//! Describe an index endpoint evaluated by the hash build projection.
use super::super::{joined_membership::column, BindingId};
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    order: Vec<String>,
}

fn bitmap<'a>(
    access: &Access<'_>,
    range: &Range,
    node: &'a Node,
) -> Option<(&'a BindingId, Vec<String>)> {
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    let Node::Scan {
        table,
        access:
            ScanAccess::Secondary {
                index,
                key: IndexSearch::Tuple(search),
            },
    } = input.as_ref()
    else {
        return None;
    };
    if !search.bitmap || predicates.len() != 1 {
        return None;
    }
    let [v] = search.bound.as_slice() else {
        return None;
    };
    let (name, field) = movable::index(access, table, *index)?;
    let check = format!(
        "({field} {} {})",
        search.comparison.symbol(),
        v.as_i64().ok()??
    );
    let mut lines = vec![
        format!(
            "Bitmap Heap Scan on {}",
            range.relation(access, table, false)?
        ),
        format!("  Recheck Cond: {check}"),
    ];
    child(
        &mut lines,
        vec![
            format!("Bitmap Index Scan on {name}"),
            format!("  Index Cond: {check}"),
        ],
    );
    Some((table, lines))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [c] = sub.relations.as_slice() else {
            return None;
        };
        let [target] = sub.projection.as_slice() else {
            return None;
        };
        if !matches!(target.expression, Expr::Aggregate(_))
            || q.filter.len() != 2
            || q.order.is_empty()
        {
            return None;
        }
        let Source::Join {
            conditions,
            kind: JoinKind::Inner,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !conditions
            .iter()
            .any(|p| p.any_child(|e| matches!(e, Expr::Subquery { .. })))
        {
            return None;
        }
        let order = q
            .order
            .iter()
            .map(|k| {
                let expr = match &k.expression {
                    Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                    expr => expr,
                };
                r.plan_term(None, q, expr, true).ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            order,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let [a, b, c] = self.ranges;
        let Node::Sort {
            input, keys: order, ..
        } = node
        else {
            return None;
        };
        if order.len() != self.order.len() {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(build),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: false,
                    widths,
                },
            condition,
        } = project(input)
        else {
            return None;
        };
        if condition.output != JoinOutput::Matches
            || !condition.on_probes.is_empty()
            || condition.predicates.len() != keys.len()
        {
            return None;
        }
        let Node::ScalarApply {
            outer: scan,
            probes,
        } = project(&build.root)
        else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        let Node::ScalarSubquery { input, .. } = project(&probe.input) else {
            return None;
        };
        let Node::Limit {
            input,
            count: 1,
            offset: 0,
        } = input.as_ref()
        else {
            return None;
        };
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Endpoint(bounds),
                },
        } = input.as_ref()
        else {
            return None;
        };
        let (first, left) = bitmap(access, &a, outer)?;
        let (second, right) = bitmap(access, &b, scan)?;
        let mut tests = vec![];
        for (x, y) in keys {
            let lhs = column(&a, access, first, x.0)?;
            let rhs = if y.0 + 1 == widths.1 {
                "(SubPlan expr_1)".into()
            } else {
                column(&b, access, second, y.0)?
            };
            tests.push(format!("({lhs} = {rhs})"));
        }
        let (parameter, op) = bounds.parameter?;
        let value = column(&b, access, second, parameter.0)?;
        let (idx, field) = movable::index(access, table, *index)?;
        let relation = c.relation(access, table, false)?;
        let direction = if bounds.reverse != bounds.descending {
            " Backward"
        } else {
            ""
        };
        let seek = vec![
            format!("Index Only Scan{direction} using {idx} on {relation}"),
            format!(
                "  Index Cond: (({field} IS NOT NULL) AND ({field} {} {value}))",
                op.symbol()
            ),
        ];
        let mut result = vec![
            "Result".into(),
            "  Replaces: MinMaxAggregate".into(),
            "  InitPlan minmax_1".into(),
        ];
        let mut init = vec![];
        child(&mut init, scope::wrap("Limit", seek));
        result.extend(init.iter().map(|s| format!("  {s}")));
        let mut hash = scope::wrap("Hash", right);
        hash.push("  SubPlan expr_1".into());
        let mut sub = vec![];
        child(&mut sub, result);
        hash.extend(sub.iter().map(|s| format!("  {s}")));
        let join = scope::join(
            "Hash Join",
            Some(format!("  Hash Cond: {}", conjunction(&tests))),
            left,
            hash,
        );
        let terms = order
            .iter()
            .zip(self.order)
            .map(|(key, name)| {
                let dir = if key.descending { " DESC" } else { "" };
                let nulls = match (key.descending, key.nulls_first) {
                    (true, false) => " NULLS LAST",
                    (false, true) => " NULLS FIRST",
                    _ => "",
                };
                format!("{name}{dir}{nulls}")
            })
            .collect::<Vec<_>>();
        let mut lines = vec!["Sort".into(), format!("  Sort Key: {}", terms.join(", "))];
        child(&mut lines, join);
        Some(lines)
    }
}
