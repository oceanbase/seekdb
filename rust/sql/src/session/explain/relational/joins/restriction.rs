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

//! Distinguish the parameter emitted by a scan from the value emitted
//! by its lateral consumer. A function above the join sees the latter.
use super::super::quote;
use super::*;
use query::{Function, Predicate};

pub(in crate::session::explain) struct Labels {
    inputs: [Range; 4],
    source: String,
    forwarded: String,
    filter: String,
    function: Option<Vec<String>>,
    output: String,
}
fn output(name: &str) -> String {
    format!("  Output: {name}")
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query: d, .. }, RangeTableEntry::Derived {
            query: s,
            lateral: false,
            ..
        }, RangeTableEntry::Derived {
            query: v,
            lateral: true,
            ..
        }, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        if !d.relations.is_empty()
            || !s.filter.is_empty()
            || !v.filter.is_empty()
            || q.grouping.is_some()
            || !q.order.is_empty()
            || q.options.distinct
        {
            return None;
        }
        let [a, b, c] = s.relations.as_slice() else {
            return None;
        };
        let [p] = v.relations.as_slice() else {
            return None;
        };
        let [test @ Predicate::Compare { .. }] = q.filter.as_slice() else {
            return None;
        };
        let [entry] = v.projection.as_slice() else {
            return None;
        };
        if !matches!(entry.expression, Expr::OuterColumn { levels: 1, .. }) {
            return None;
        }
        let fields = s
            .projection
            .iter()
            .map(|t| r.plan_term(None, s, &t.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let projected = s
            .projection
            .iter()
            .zip(&fields)
            .map(|(t, name)| {
                if matches!(t.expression, Expr::Column(_)) {
                    name.clone()
                } else {
                    format!("({name})")
                }
            })
            .collect();
        let mut inputs = vec![vec![], projected];
        let forwarded = r
            .scoped_input_term(&[q, v], &inputs, &entry.expression)
            .ok()?;
        inputs.push(vec![forwarded.clone()]);
        let filter = r
            .input_plan_term(q, &inputs, &Expr::Predicate(Box::new(test.clone())))
            .ok()?;
        inputs[2][0] = format!("({forwarded})");
        let function = match rest {
            [] => None,
            [RangeTableEntry::Generator {
                argument:
                    call @ Expr::Call {
                        function: Function::Procedure(proc),
                        ..
                    },
                alias,
                columns,
                ordinality: false,
                ..
            }] => {
                let [field] = columns.as_slice() else {
                    return None;
                };
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                let field = format!(
                    "{}.{}",
                    alias,
                    quote(String::from_utf8(field.clone()).ok()?)
                );
                let mut function = r.qualified_function_label(proc.oid).ok()?;
                if alias != r.function_label(proc.oid).ok()? {
                    function = format!("{function} {alias}")
                }
                let call = r.input_plan_term(q, &inputs, call).ok()?;
                inputs.push(vec![field.clone()]);
                Some(vec![
                    format!("Function Scan on {function}"),
                    output(&field),
                    format!("  Function Call: {call}"),
                ])
            }
            _ => return None,
        };
        if !q
            .projection
            .iter()
            .all(|t| matches!(&t.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0>=2))
        {
            return None;
        }
        let output = q
            .projection
            .iter()
            .map(|t| r.input_plan_term(q, &inputs, &t.expression).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            inputs: [
                Range::new(a)?,
                Range::new(b)?,
                Range::new(c)?,
                Range::new(p)?,
            ],
            source: fields.join(", "),
            forwarded,
            filter,
            function,
            output,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let [a, b, c, p] = self.inputs;
        let node = if self.function.is_some() {
            let (outer, Node::FunctionScan { .. }, condition) = singleton::nested(node)? else {
                return None;
            };
            if condition.output != JoinOutput::Matches || condition.reuse != InnerReuse::Scan {
                return None;
            }
            outer
        } else {
            node
        };
        let (driver, product, cross) = singleton::nested(node)?;
        if cross.output != JoinOutput::Matches || cross.lateral || cross.reuse != InnerReuse::Scan {
            return None;
        }
        let (
            Node::Join {
                outer,
                inner: Inner::Table(right),
                condition,
                method: JoinMethod::NestedLoop { probe: None },
            },
            items,
        ) = singleton::items(driver)?
        else {
            return None;
        };
        if !items
            .iter()
            .all(|item| matches!(item, ProjectionItem::Constant(_)))
        {
            return None;
        }
        let name = match condition.output {
            JoinOutput::PreserveLeft { .. } => "Nested Loop Left Join",
            JoinOutput::Matches => "Nested Loop",
            _ => return None,
        };
        let rhs = vec![c.scan(access, right, true)?];
        let rhs = match condition.reuse {
            InnerReuse::Scan => rhs,
            InnerReuse::Materialize => scope::wrap("Materialize", rhs),
            _ => return None,
        };
        let driver = scope::join(name, None, vec![b.path(access, outer, true)?], rhs);
        let (left, inner, condition) = singleton::nested(product)?;
        if !condition.lateral
            || condition.output != JoinOutput::Matches
            || condition.reuse != InnerReuse::Scan
        {
            return None;
        }
        let (source, _) = singleton::items(left)?;
        let (Node::Filter { input, predicates }, [ProjectionItem::Forward(_)]) =
            singleton::items(inner)?
        else {
            return None;
        };
        let Node::BindOuter { input } = &**input else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let field = output(&format!("({})", self.forwarded));
        let inner = scope::join(
            "Nested Loop",
            Some(field.clone()),
            vec![a.path(access, source, true)?, output(&self.source)],
            vec![
                p.path(access, input, true)?,
                output(&self.forwarded),
                format!("  Filter: {}", self.filter),
            ],
        );
        let join = scope::join("Nested Loop", Some(field), driver, inner);
        Some(if let Some(function) = self.function {
            scope::join("Nested Loop", Some(output(&self.output)), join, function)
        } else {
            join
        })
    }
}
