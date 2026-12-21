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

//! Name hidden sort columns at the level where a lateral parameter is bound.
use super::super::{base, quote, Tree as PlanTree};
use super::*;
use query::Predicate;

struct Function {
    name: String,
    call: String,
    fields: Vec<String>,
}

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    output: Vec<String>,
    aggregate: bool,
    key: String,
    right: String,
    projected: Vec<String>,
    sorted: Vec<String>,
    filters: [Vec<String>; 2],
    function: Option<Function>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [driver, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }, lookup] = q.relations.as_slice()
        else {
            return None;
        };
        let (_, 2, Predicate::Compare { left, right, .. }) =
            optional::split(q, q.sources.root_id()?, JoinKind::Inner)?
        else {
            return None;
        };
        let (expression, column) = if matches!(right, Expr::Column(_)) {
            (left, right)
        } else {
            (right, left)
        };
        if matches!(expression, Expr::Column(_)) || !q.order.is_empty() || q.options.distinct {
            return None;
        }
        let mut local = Vec::new();
        let mut outer = Vec::new();
        let mut fields = Vec::new();
        for p in &sub.projection {
            if !matches!(p.expression, Expr::Column(_) | Expr::OuterColumn { .. }) {
                return None;
            };
            let name = r.plan_term(Some(q), sub, &p.expression, true).ok()?;
            if matches!(p.expression, Expr::Column(_)) {
                local.push(name.clone())
            } else {
                outer.push(name.clone())
            }
            fields.push(name);
        }
        let key = r
            .input_plan_term(q, &[vec![], fields.clone(), vec![]], expression)
            .ok()?;
        let right = r.plan_term(None, q, column, true).ok()?;
        let mut projected = local.clone();
        projected.extend(outer.iter().cloned());
        let mut sorted = local;
        sorted.extend(outer.iter().map(|e| format!("({e})")));
        let input = [
            vec![],
            fields
                .into_iter()
                .map(|e| {
                    if outer.contains(&e) {
                        format!("({e})")
                    } else {
                        e
                    }
                })
                .collect(),
            vec![],
        ];
        let output = q
            .projection
            .iter()
            .map(|p| r.input_plan_term(q, &input, &p.expression).ok())
            .collect::<Option<Vec<_>>>()?;
        let aggregate = q
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Aggregate(_)));
        let (source, function) = match sub.relations.as_slice() {
            [source] => (source, None),
            [RangeTableEntry::Generator {
                argument:
                    argument @ Expr::Call {
                        function: query::Function::Procedure(proc),
                        ..
                    },
                alias,
                columns,
                ordinality: false,
                ..
            }, source] => {
                let call = r.plan_term(Some(q), sub, argument, true).ok()?;
                let name = r.qualified_function_label(proc.oid).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                let fields = columns
                    .iter()
                    .map(|c| {
                        Some(format!(
                            "{alias}.{}",
                            quote(String::from_utf8(c.clone()).ok()?)
                        ))
                    })
                    .collect::<Option<_>>()?;
                let name = if r.function_label(proc.oid).ok()? == alias {
                    name
                } else {
                    format!("{name} {alias}")
                };
                (source, Some(Function { name, call, fields }))
            }
            _ => return None,
        };
        let filters = [
            q.filter
                .iter()
                .map(|p| {
                    r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                        .ok()
                })
                .collect::<Option<_>>()?,
            sub.filter
                .iter()
                .map(|p| {
                    r.plan_term(Some(q), sub, &Expr::Predicate(Box::new(p.clone())), true)
                        .ok()
                })
                .collect::<Option<_>>()?,
        ];
        Some(Self {
            ranges: [
                Range::new(driver)?,
                Range::new(source)?,
                Range::new(lookup)?,
            ],
            output,
            aggregate,
            key,
            right,
            projected,
            sorted,
            filters,
            function,
        })
    }

    pub(in super::super) fn render(
        mut self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        let [driver, source, lookup] = &self.ranges;
        let mut tree = PlanTree {
            lines: vec![],
            pad: String::new(),
            verbose: true,
        };
        let node = if self.aggregate {
            let Node::Aggregate { input, .. } = node else {
                return None;
            };
            tree.node("Aggregate", &self.output);
            self.output.clear();
            project(input)
        } else {
            node
        };
        let (left, child, params) = singleton::nested(node)?;
        if !params.lateral || params.output != JoinOutput::Matches {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: JoinMethod::Merge { keys },
            condition,
        } = project(child)
        else {
            return None;
        };
        let [(l, r)] = keys.as_slice() else {
            return None;
        };
        if !condition.predicates.is_empty() || condition.output != JoinOutput::Matches {
            return None;
        }
        let Node::Sort { input, keys, .. } = outer.as_ref() else {
            return None;
        };
        let (mut body, items) = singleton::items(input)?;
        if !matches!(keys.as_slice(),[k] if k.slot==*l)
            || !matches!(items.get(l.0)?, ProjectionItem::Compute { .. })
        {
            return None;
        }
        tree.node("Nested Loop", &[]);
        if access
            .settings
            .is_some_and(|(_, s)| !s.boolean(variables::Key::EnableNestloop))
        {
            tree.attr("Disabled", "true")
        }
        if !self.output.is_empty() {
            tree.attr("Output", &self.output.join(", "))
        }
        let siblings = tree.pad.len();
        fn peel<'a>(n: &'a Node, count: usize) -> Option<&'a Node> {
            match n {
                Node::Filter { input, predicates } if predicates.len() == count => Some(input),
                _ if count == 0 => Some(n),
                _ => None,
            }
        };
        let scan = peel(left, self.filters[0].len())?;
        let fields = parameterized::scan_fields(driver, access, base(scan)?)?;
        tree.node(&driver.path(access, scan, true)?, &[fields]);
        tree.filter("Filter", &self.filters[0]);
        tree.pad.truncate(siblings);
        let mut merged = Vec::new();
        if !self.aggregate {
            merged = self.sorted.clone();
            merged.push(self.right.clone())
        }
        tree.node("Merge Join", &merged);
        let sort_key = format!("({})", self.key);
        tree.attr("Merge Cond", &format!("({sort_key} = {})", self.right));
        let siblings = tree.pad.len();
        self.sorted.push(sort_key.clone());
        self.projected.push(self.key);
        tree.node("Sort", &self.sorted);
        tree.attr("Sort Key", &sort_key);
        body = peel(body, self.filters[1].len())?;
        let Node::BindOuter { input } = body else {
            return None;
        };
        if let Some(f) = self.function {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method: JoinMethod::NestedLoop { probe: None },
                condition,
            } = input.as_ref()
            else {
                return None;
            };
            if !matches!(outer.as_ref(), Node::FunctionScan { .. })
                || !condition.predicates.is_empty()
            {
                return None;
            }
            tree.node("Nested Loop", &self.projected);
            let depth = tree.pad.len();
            tree.node(&format!("Function Scan on {}", f.name), &f.fields);
            tree.attr("Function Call", &f.call);
            tree.pad.truncate(depth);
            if matches!(condition.reuse, InnerReuse::Materialize) {
                tree.node("Materialize", &[])
            }
            tree.node(&source.scan(access, table, true)?, &[]);
        } else {
            tree.node(&source.path(access, input, true)?, &self.projected);
            tree.filter("Filter", &self.filters[1]);
        }
        tree.pad.truncate(siblings);
        let mut right = &rhs.root;
        if let Node::Sort { input, keys, .. } = right {
            if !matches!(keys.as_slice(),[k] if k.slot==*r) {
                return None;
            }
            tree.node("Sort", std::slice::from_ref(&self.right));
            tree.attr("Sort Key", &self.right);
            right = input;
        }
        tree.node(&lookup.path(access, right, true)?, &[self.right]);
        Some(tree.lines)
    }
}
