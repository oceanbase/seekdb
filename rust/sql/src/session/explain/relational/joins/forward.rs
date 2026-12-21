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
    nested: Option<Box<Value>>,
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
        let [target] = q.projection.as_slice() else {
            return None;
        };
        if let [base, RangeTableEntry::Derived {
            query: child,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        {
            if !matches!(target.expression, Expr::Coalesce { .. })
                || !matches!(q.sources.single_root()?,
                Source::Join{kind:JoinKind::Left,conditions,..} if matches!(conditions.as_slice(),[Predicate::Truth(Expr::Boolean(true))]))
            {
                return None;
            }
            let inner = Self::capture(r, child)?;
            let names = [vec![], vec![format!("({})", inner.expression)]];
            let expression = r.input_plan_term(q, &names, &target.expression).ok()?;
            return Some(Self {
                scan: Range::new(base)?,
                expression,
                subplan: None,
                nested: Some(Box::new(inner)),
            });
        }
        let [base] = q.relations.as_slice() else {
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
                nested: None,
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
                    nested: None,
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
        let mut scan = if let Some(value) = &self.nested {
            let (outer, inner, c) = singleton::nested(base)?;
            if !matches!(c.output, JoinOutput::PreserveLeft { .. })
                || c.left_nulls.is_some()
                || !c.predicates.iter().all(|p| parameterized::always_true(p))
            {
                return None;
            }
            let mut lines = output("Nested Loop Left Join", &self.expression);
            child(&mut lines, parameterized::scan(&self.scan, access, outer)?);
            child(&mut lines, value.render(access, inner, c.reuse)?);
            lines
        } else if reuse == InnerReuse::Empty {
            self.scan.path(access, base, true)?;
            let mut lines = output("Result", &self.expression);
            lines.push(format!(
                "  Replaces: Scan on {}",
                quote(self.scan.alias.clone())
            ));
            lines.push("  One-Time Filter: false".into());
            lines
        } else {
            output(&self.scan.path(access, base, true)?, &self.expression)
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

/// A FULL USING alias projects a merged key above the hash join. Its
/// consumers see the coalesce, while the join still compares raw keys.
pub(in crate::session::explain) struct Using {
    left: Value,
    right: Range,
    field: String,
    reader: Range,
    lateral: bool,
}

impl Using {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived {
            query: joined,
            joined: true,
            ..
        }, tail @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Full,
            keys,
            conditions,
            ..
        } = joined.sources.single_root()?
        else {
            return None;
        };
        let [key] = keys.as_slice() else { return None };
        if conditions.len() != 1 || joined.projection.len() != 1 || q.projection.len() != 1 {
            return None;
        }
        let [RangeTableEntry::Derived { query: left, .. }, right] = joined.relations.as_slice()
        else {
            return None;
        };
        let left = Value::capture(r, left)?;
        let right = Range::new(right)?;
        let field = format!(
            "{}.{}",
            quote(right.alias.clone()),
            quote(String::from_utf8(key.name.clone()).ok()?)
        );
        let (sub, lateral) = match (tail, q.subqueries.as_slice()) {
            (
                [RangeTableEntry::Derived {
                    query,
                    lateral: true,
                    ..
                }],
                [],
            ) => (query.as_ref(), true),
            ([], [probe]) => (probe, false),
            _ => return None,
        };
        if !matches!(sub.projection.as_slice(),[p] if matches!(&p.expression,Expr::OuterColumn{levels:1,value:ColumnRef::Column(v)} if v.relation.0==0))
        {
            return None;
        }
        let [reader] = sub.relations.as_slice() else {
            return None;
        };
        Some(Self {
            left,
            right,
            field,
            reader: Range::new(reader)?,
            lateral,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (input, sub) = if self.lateral {
            let (outer, inner, c) = singleton::nested(node)?;
            if !c.lateral || c.reuse != InnerReuse::Scan || !c.predicates.is_empty() {
                return None;
            }
            (outer, inner)
        } else {
            let Node::ScalarApply { outer, probes } = node else {
                return None;
            };
            let [probe] = probes.as_slice() else {
                return None;
            };
            (outer.as_ref(), &probe.input)
        };
        let (join, items) = singleton::items(input)?;
        if !matches!(items,[ProjectionItem::Compute{expr,..}] if matches!(expr.kind(),scalar::PhysicalExprKind::FirstNonNull{inputs,..} if inputs.len()==2))
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left,
                    ..
                },
            condition,
        } = join
        else {
            return None;
        };
        if keys.len() != 1
            || condition.left_nulls.is_none()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let x = format!("({})", self.left.expression);
        let y = &self.field;
        let id = 1 + usize::from(self.left.subplan.is_some());
        let key = format!("COALESCE({x}, {y})");
        let fields = if self.lateral {
            format!("{x}, {y}")
        } else {
            format!("(SubPlan expr_{id})")
        };
        let mut hash = output("Hash Full Join", &fields);
        let lhs = self.left.render(access, outer, InnerReuse::Scan)?;
        let rhs = output(&self.right.scan(access, table, true)?, y);
        let (probe, build_input, a, b) = if *build_left {
            (rhs, lhs, y, &x)
        } else {
            (lhs, rhs, &x, y)
        };
        hash.push(format!("  Hash Cond: ({a} = {b})"));
        child(&mut hash, probe);
        let mut build = output("Hash", b);
        child(&mut build, build_input);
        child(&mut hash, build);
        let scan = output(&self.reader.path(access, bound(sub)?, true)?, &key);
        if self.lateral {
            let mut lines = output("Nested Loop", &format!("({key})"));
            child(&mut lines, hash);
            child(&mut lines, scan);
            Some(lines)
        } else {
            subplan(&mut hash, id, scan);
            Some(hash)
        }
    }
}
