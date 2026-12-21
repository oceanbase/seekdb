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

//! Track a nullable projected value across a lateral rescan, an append,
//! or a scalar subplan. Subplan numbers follow evaluation order.
use super::super::quote;
use super::*;
use query::Predicate;

struct Value {
    scan: Range,
    expression: String,
    subplan: Option<String>,
}
enum Branch {
    Scan(Range),
    Product(Range, Range),
    Scalar,
}
enum Reader {
    Lateral(Vec<Branch>),
    Scalar(Range, Option<String>),
}
pub(in crate::session::explain) struct Labels {
    driver: Range,
    value: Value,
    reader: Reader,
    output: Vec<String>,
}

fn output(label: &str, text: &str) -> Vec<String> {
    vec![label.to_string(), format!("  Output: {text}")]
}
fn subplan(lines: &mut Vec<String>, n: usize, plan: Vec<String>) {
    lines.push(format!("  SubPlan expr_{n}"));
    let mut body = vec![];
    child(&mut body, plan);
    lines.extend(body.into_iter().map(|s| format!("  {s}")));
}
fn bound(n: &Node) -> Option<&Node> {
    let Node::BindOuter { input } = project(n) else {
        return None;
    };
    Some(input)
}
impl Value {
    fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [base] = q.relations.as_slice() else {
            return None;
        };
        let [target] = q.projection.as_slice() else {
            return None;
        };
        let scan = Range::new(base)?;
        match &target.expression {
            Expr::Call {
                function: query::Function::Cast,
                operands,
                return_type,
                ..
            } if matches!(operands.as_ref(), [Expr::Null]) => Some(Self {
                scan,
                expression: format!("NULL::{}", r.format_type(return_type.oid(), None).ok()?),
                subplan: None,
            }),
            Expr::Subquery {
                index,
                kind: query::SubqueryKind::Scalar,
                ..
            } => {
                let sub = q.subqueries.get(*index)?;
                let [p] = sub.projection.as_slice() else {
                    return None;
                };
                if !sub.relations.is_empty()
                    || !matches!(p.expression, Expr::OuterColumn { levels: 1, .. })
                {
                    return None;
                }
                let text = r.plan_term(Some(q), sub, &p.expression, true).ok()?;
                Some(Self {
                    scan,
                    expression: "(SubPlan expr_1)".into(),
                    subplan: Some(text),
                })
            }
            _ => None,
        }
    }
    fn render(&self, access: &Access<'_>, node: &Node, reuse: InnerReuse) -> Option<Vec<String>> {
        let mut base = project(node);
        if self.subplan.is_some() {
            let Node::ScalarApply { outer, probes } = base else {
                return None;
            };
            let [probe] = probes.as_slice() else {
                return None;
            };
            if !matches!(bound(&probe.input)?, Node::OneRow) {
                return None;
            }
            base = outer;
        }
        let path = self.scan.path(access, base, true)?;
        let mut scan = if reuse == InnerReuse::Empty {
            let mut lines = output("Result", &self.expression);
            lines.push(format!(
                "  Replaces: Scan on {}",
                quote(self.scan.alias.clone())
            ));
            lines.push("  One-Time Filter: false".into());
            lines
        } else {
            output(&path, &self.expression)
        };
        if let Some(expr) = &self.subplan {
            subplan(&mut scan, 1, output("Result", expr))
        }
        if reuse == InnerReuse::Materialize {
            let mut lines = output("Materialize", &format!("({})", self.expression));
            child(&mut lines, scan);
            Some(lines)
        } else {
            Some(scan)
        }
    }
}

fn branch(q: &Query<'_>) -> Option<Branch> {
    let [t] = q.projection.as_slice() else {
        return None;
    };
    match (&t.expression, q.relations.as_slice()) {
        (Expr::OuterColumn { levels: 1, .. }, [base]) => Some(Branch::Scan(Range::new(base)?)),
        (Expr::OuterColumn { levels: 1, .. }, [a, b]) => {
            Some(Branch::Product(Range::new(a)?, Range::new(b)?))
        }
        (Expr::Subquery { .. }, []) => Some(Branch::Scalar),
        _ => None,
    }
}

impl Branch {
    fn render(
        &self,
        access: &Access<'_>,
        node: &Node,
        key: &str,
        id: usize,
    ) -> Option<Vec<String>> {
        match self {
            Self::Scan(r) => Some(output(&r.path(access, bound(node)?, true)?, key)),
            Self::Product(a, b) => {
                let Node::Join {
                    outer,
                    inner: Inner::Table(table),
                    condition,
                    method: JoinMethod::NestedLoop { probe: None },
                } = bound(node)?
                else {
                    return None;
                };
                if !condition.predicates.is_empty() || condition.reuse != InnerReuse::Materialize {
                    return None;
                }
                let mut lines = output("Nested Loop", key);
                child(&mut lines, parameterized::scan(a, access, outer)?);
                child(
                    &mut lines,
                    scope::wrap("Materialize", vec![b.scan(access, table, true)?]),
                );
                Some(lines)
            }
            Self::Scalar => {
                let Node::ScalarApply { outer, probes } = project(node) else {
                    return None;
                };
                let [probe] = probes.as_slice() else {
                    return None;
                };
                if !matches!(bound(outer)?, Node::OneRow)
                    || !matches!(bound(&probe.input)?, Node::OneRow)
                {
                    return None;
                }
                let mut lines = output("Result", &format!("(SubPlan expr_{id})"));
                subplan(&mut lines, id, output("Result", key));
                Some(lines)
            }
        }
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [base, RangeTableEntry::Derived {
            query: input,
            lateral: false,
            ..
        }, tail @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.sources.nodes.iter().any(|(_,s)|matches!(s,Source::Join{kind:JoinKind::Left,conditions,..} if matches!(conditions.as_slice(),[Predicate::Truth(Expr::Boolean(_))]))) {return None}
        let driver = Range::new(base)?;
        let value = Value::capture(r, input)?;
        let key = format!("({})", value.expression);
        let id = 1 + usize::from(value.subplan.is_some());
        let (reader, output) = match (tail, q.subqueries.as_slice()) {
            (
                [RangeTableEntry::Derived {
                    query: sub,
                    lateral: true,
                    ..
                }],
                [],
            ) => {
                let paths = if let Some(set) = sub.set.as_ref() {
                    let query::SetInput::Compound(members) = &set.input else {
                        return None;
                    };
                    members
                        .iter()
                        .map(|b| branch(&b.query))
                        .collect::<Option<Vec<_>>>()?
                } else {
                    vec![branch(sub)?]
                };
                let copy = if matches!(paths.first()?, Branch::Scalar) {
                    format!("(SubPlan expr_{id})")
                } else {
                    key.clone()
                };
                let outputs = q
                    .projection
                    .iter()
                    .map(|t| match &t.expression {
                        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 1 => {
                            Some(key.clone())
                        }
                        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 2 => {
                            Some(format!("({copy})"))
                        }
                        _ => None,
                    })
                    .collect::<Option<_>>()?;
                (Reader::Lateral(paths), outputs)
            }
            ([], [sub]) => {
                let [t] = sub.projection.as_slice() else {
                    return None;
                };
                let [table] = sub.relations.as_slice() else {
                    return None;
                };
                let aggregate = match &t.expression {
                    Expr::Aggregate(_) => Some(
                        r.scoped_input_term(&[q, sub], &[vec![], vec![key]], &t.expression)
                            .ok()?,
                    ),
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(v),
                    } if v.relation.0 == 1 => None,
                    _ => return None,
                };
                (
                    Reader::Scalar(Range::new(table)?, aggregate),
                    vec![format!("(SubPlan expr_{id})")],
                )
            }
            _ => return None,
        };
        Some(Self {
            driver,
            value,
            reader,
            output,
        })
    }

    fn join(&self, access: &Access<'_>, node: &Node, fields: &str) -> Option<Vec<String>> {
        let (left, right, c) = singleton::nested(project(node))?;
        if !matches!(c.output, JoinOutput::PreserveLeft { .. }) || c.left_nulls.is_some() {
            return None;
        }
        let mut lines = output("Nested Loop Left Join", fields);
        if c.reuse == InnerReuse::Empty {
            lines.push("  Join Filter: false".into())
        }
        child(&mut lines, parameterized::scan(&self.driver, access, left)?);
        child(&mut lines, self.value.render(access, right, c.reuse)?);
        Some(lines)
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let key = format!("({})", self.value.expression);
        let id = 1 + usize::from(self.value.subplan.is_some());
        let fields = self.output.join(", ");
        match &self.reader {
            Reader::Lateral(paths) => {
                let (left, right, c) = singleton::nested(node)?;
                if !c.lateral || !c.predicates.is_empty() {
                    return None;
                }
                let mut lines = output("Nested Loop", &fields);
                child(&mut lines, self.join(access, left, &key)?);
                let mut scan = if let Node::Append { children } = right {
                    if paths.len() != children.len() {
                        return None;
                    }
                    let mut append = vec!["Append".into()];
                    for (i, (p, n)) in paths.iter().zip(children).enumerate() {
                        child(&mut append, p.render(access, n, &key, id + i)?)
                    }
                    append
                } else {
                    let [p] = paths.as_slice() else { return None };
                    p.render(access, right, &key, id)?
                };
                if matches!(c.reuse, InnerReuse::MemoizeBinary { second: None, .. }) {
                    let mut memo = output("Memoize", self.output.last()?);
                    memo.push(format!("  Cache Key: {key}"));
                    memo.push("  Cache Mode: binary".into());
                    child(&mut memo, scan);
                    scan = memo;
                }
                child(&mut lines, scan);
                Some(lines)
            }
            Reader::Scalar(range, agg) => {
                let Node::ScalarApply { outer, probes } = node else {
                    return None;
                };
                let [probe] = probes.as_slice() else {
                    return None;
                };
                let mut lines = if agg.is_some() {
                    let Node::Aggregate { input, .. } = &**outer else {
                        return None;
                    };
                    let mut lines = output("Aggregate", &fields);
                    child(&mut lines, self.join(access, input, &key)?);
                    lines
                } else {
                    self.join(access, outer, &fields)?
                };
                subplan(
                    &mut lines,
                    id,
                    output(
                        &range.path(access, bound(&probe.input)?, true)?,
                        agg.as_ref().unwrap_or(&key),
                    ),
                );
                Some(lines)
            }
        }
    }
}
