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

//! Correlated row membership over a scan with invocation-local parameters.
//! Resolve aliases before lowering and assign subplan labels by probe slot.
use super::super::quote;
use super::*;
use executor::plan::ProbeKind;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    values: Vec<String>,
    driver: Range,
    rows: Range,
    lookup: Range,
    output: String,
    derived: String,
    names: Vec<String>,
    filter: String,
    comparisons: Vec<String>,
    projected: String,
    equality: (String, usize),
    startup: usize,
    params: Vec<String>,
}

fn output(s: impl std::fmt::Display) -> String {
    format!("  Output: {s}")
}
fn labels(
    r: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    inputs: &[Vec<String>],
) -> Option<Vec<String>> {
    q.projection
        .iter()
        .map(|item| r.input_plan_term(q, inputs, &item.expression).ok())
        .collect()
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query: values, .. }, RangeTableEntry::Derived {
            query: side,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !values.options.values_list
            || q.options.distinct
            || q.grouping.is_some()
            || !q.filter.is_empty()
            || !q.order.is_empty()
        {
            return None;
        }
        let [driver, RangeTableEntry::Derived {
            query: wrapper,
            lateral: true,
            ..
        }] = side.relations.as_slice()
        else {
            return None;
        };
        let [boundary @ RangeTableEntry::Derived {
            query: rows,
            lateral: false,
            ..
        }] = wrapper.relations.as_slice()
        else {
            return None;
        };
        let [local] = rows.relations.as_slice() else {
            return None;
        };
        let [sub] = rows.subqueries.as_slice() else {
            return None;
        };
        let [source] = sub.relations.as_slice() else {
            return None;
        };
        let [test] = side.filter.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Row(fields),
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = rows.filter.as_slice()
        else {
            return None;
        };
        if operator.operation() != Some(query::Comparison::Eq)
            || fields.len() != sub.projection.len()
        {
            return None;
        }
        let derived = quote(String::from_utf8(boundary.visible_name().to_vec()).ok()?);
        let names = wrapper
            .projection
            .iter()
            .map(|p| r.plan_term(None, wrapper, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let inputs = [vec![], names.clone()];
        let filter = r
            .input_plan_term(side, &inputs, &Expr::Predicate(Box::new(test.clone())))
            .ok()?;
        let values = (1..=values.projection.len())
            .map(|i| format!(r#""*VALUES*".column{i}"#))
            .collect::<Vec<_>>();
        let outer = [values.clone(), labels(r, side, &inputs)?];
        let output = labels(r, q, &outer)?.join(", ");
        let comparisons = fields
            .iter()
            .map(|field| r.plan_term(None, rows, field, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let projected = sub
            .projection
            .iter()
            .map(|p| r.plan_term(Some(rows), sub, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let mut equality = None;
        let mut startup = None;
        for p in &sub.filter {
            match p {
                Predicate::Truth(Expr::Subquery { index, .. }) => startup = Some(*index),
                Predicate::Compare {
                    left,
                    operator,
                    right: Expr::Subquery { index, .. },
                    ..
                } if operator.operation() == Some(query::Comparison::Eq) => {
                    equality = Some((r.plan_term(Some(rows), sub, left, true).ok()?, *index));
                }
                _ => return None,
            }
        }
        let params = sub
            .subqueries
            .iter()
            .map(|init| {
                let [item] = init.projection.as_slice() else {
                    return None;
                };
                r.scoped_input_term(&[q, side, rows, sub, init], &outer, &item.expression)
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            driver: Range::new(driver)?,
            rows: Range::new(local)?,
            lookup: Range::new(source)?,
            values,
            output,
            derived,
            names,
            filter,
            comparisons,
            projected,
            equality: equality?,
            startup: startup?,
            params,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (driver, side, top) = singleton::nested(node)?;
        let (values, sub, c) = singleton::nested(project(side))?;
        if ![top, c]
            .iter()
            .all(|p| p.lateral && p.output == JoinOutput::Matches && p.predicates.is_empty())
        {
            return None;
        }
        if !matches!(project(values),Node::BindOuter{input} if matches!(**input,Node::Values{..})) {
            return None;
        }
        let (derived, tests) = filtered(sub)?;
        if tests != 1 {
            return None;
        }
        let (candidate, probes) = applied(derived)?;
        let [membership] = probes else { return None };
        let ProbeKind::RowTest {
            comparison,
            any: true,
            materialize: false,
        } = &membership.kind
        else {
            return None;
        };
        if !matches!(comparison.kind(),scalar::PhysicalExprKind::And(fields) if fields.len()==self.comparisons.len())
        {
            return None;
        }
        let (lookup, params) = applied(&membership.input)?;
        if params.len() != self.params.len()
            || !params.iter().all(|p| p.independent)
            || !matches!(params.get(self.startup)?.kind, ProbeKind::StartupFilter)
            || !matches!(params.get(self.equality.1)?.kind, ProbeKind::Scalar)
        {
            return None;
        }
        let mut scan = parameterized::scan(&self.lookup, access, lookup)?;
        scan.push(format!(
            "  Filter: ({} = (InitPlan expr_{}).col1)",
            self.equality.0,
            self.equality.1 + 1
        ));
        let mut result = vec![
            "Result".into(),
            output(self.projected),
            format!(
                "  One-Time Filter: (InitPlan expr_{}).col1",
                self.startup + 1
            ),
        ];
        for (i, (label, p)) in self.params.into_iter().zip(params).enumerate() {
            if !matches!(project(&p.input),Node::BindOuter{input} if matches!(**input,Node::OneRow))
            {
                return None;
            }
            result.push(format!("  InitPlan expr_{}", i + 1));
            subplan(&mut result, vec!["Result".into(), output(label)]);
        }
        child(&mut result, scan);
        let tests = self
            .comparisons
            .iter()
            .enumerate()
            .map(|(i, v)| format!("({v} = (SubPlan any_1).col{})", i + 1))
            .collect::<Vec<_>>();
        let mut rows = parameterized::scan(&self.rows, access, candidate)?;
        rows.push(format!("  Filter: (ANY {})", conjunction(&tests)));
        rows.push("  SubPlan any_1".into());
        subplan(&mut rows, result);
        let mut nested = vec![
            format!("Subquery Scan on {}", self.derived),
            output(self.names.join(", ")),
            format!("  Filter: {}", self.filter),
        ];
        child(&mut nested, rows);
        let values = vec![
            r#"Values Scan on "*VALUES*""#.into(),
            output(self.values.join(", ")),
        ];
        let inner = scope::join(
            "Nested Loop",
            Some(output([self.values, self.names].concat().join(", "))),
            values,
            nested,
        );
        Some(scope::join(
            "Nested Loop",
            Some(output(self.output)),
            parameterized::scan(&self.driver, access, driver)?,
            inner,
        ))
    }
}

fn filtered(node: &Node) -> Option<(&Node, usize)> {
    let Node::Filter { input, predicates } = project(node) else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    Some((input, predicates.len()))
}

fn applied(
    node: &Node,
) -> Option<(
    &Node,
    &[executor::plan::ScalarProbe<super::super::BindingId, sql_types::Oid>],
)> {
    let Node::Filter { input, predicates } = project(node) else {
        return None;
    };
    let Node::ScalarApply { outer, probes } = input.as_ref() else {
        return None;
    };
    let Node::BindOuter { input } = outer.as_ref() else {
        return None;
    };
    (predicates.len() == 1).then_some((input, probes))
}

fn subplan(lines: &mut Vec<String>, plan: Vec<String>) {
    let start = lines.len();
    child(lines, plan);
    for line in &mut lines[start..] {
        line.insert_str(0, "  ");
    }
}
