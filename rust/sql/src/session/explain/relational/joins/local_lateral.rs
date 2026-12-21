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

//! The right subtree of the product is independent of the first table.
//! Distinguish materializing that subtree from memoizing a lateral scan
//! inside it by a repeated parameter.
use super::super::joined_membership::column;
use super::*;
use query::{Function, Predicate};
use sql_types::postgres::identifier::quote;

enum Probe {
    Table(Range),
    Function(String),
}
pub(in crate::session::explain) struct Labels {
    first: Range,
    driver: Range,
    probe: Probe,
    check: String,
    filters: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.projection
                .iter()
                .any(|p| p.expression.contains_aggregate())
        {
            return None;
        }
        let Source::Join {
            right,
            kind: JoinKind::Left,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let Source::Join {
            conditions,
            kind: JoinKind::Left,
            ..
        } = q.sources.get(*right)?
        else {
            return None;
        };
        let [test] = conditions.as_slice() else {
            return None;
        };
        let check = r
            .plan_term(None, q, &Expr::Predicate(Box::new(test.clone())), true)
            .ok()?;
        let [entry] = sub.relations.as_slice() else {
            return None;
        };
        let probe = match entry {
            RangeTableEntry::Generator {
                argument:
                    Expr::Call {
                        function: Function::Procedure(proc),
                        ..
                    },
                alias,
                ..
            } => {
                let name = r.function_label(proc.oid).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                Probe::Function(if name == alias {
                    name
                } else {
                    format!("{name} {alias}")
                })
            }
            _ => Probe::Table(Range::new(entry)?),
        };
        let mut filters = vec![];
        for p in &sub.filter {
            let Predicate::Compare {
                left,
                right: Expr::OuterColumn { levels: 1, value },
                operator,
                ..
            } = p
            else {
                return None;
            };
            let field = r.local_plan_term(sub, 0, left).ok()?;
            let parameter = r
                .plan_term(None, q, &Expr::Column(value.clone()), true)
                .ok()?;
            let op = codegen::key_comparison(*operator)?.symbol();
            filters.push(format!("({field} {op} {parameter})"));
        }
        Some(Self {
            first: Range::new(a)?,
            driver: Range::new(b)?,
            probe,
            check,
            filters,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (first, branch, caller) = singleton::nested(node)?;
        let (driver, input, probe) = singleton::nested(branch)?;
        if caller.lateral
            || !probe.lateral
            || probe.predicates.len() != 1
            || !matches!(caller.output, JoinOutput::PreserveLeft { .. })
            || !matches!(probe.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let scan = match project(input) {
            Node::Filter { input, predicates } if predicates.len() == self.filters.len() => {
                input.as_ref()
            }
            other if self.filters.is_empty() => other,
            _ => return None,
        };
        let Node::BindOuter { input } = scan else {
            return None;
        };
        let mut rows = match (self.probe, input.as_ref()) {
            (Probe::Table(range), n) => vec![range.path(access, n, false)?],
            (Probe::Function(name), Node::FunctionScan { .. }) => {
                vec![format!("Function Scan on {name}")]
            }
            _ => return None,
        };
        if !self.filters.is_empty() {
            rows.push(format!("  Filter: {}", conjunction(&self.filters)));
        }
        match probe.reuse {
            InnerReuse::MemoizeBinary {
                first: key,
                second: None,
            } => {
                let Node::Scan { table, .. } = driver else {
                    return None;
                };
                let field = column(&self.driver, access, table, key.0)?;
                let mut memo = vec![
                    "Memoize".into(),
                    format!("  Cache Key: {field}"),
                    "  Cache Mode: binary".into(),
                ];
                child(&mut memo, rows);
                rows = memo;
            }
            InnerReuse::Scan => (),
            _ => return None,
        }
        let branch = scope::join(
            "Nested Loop Left Join",
            Some(format!("  Join Filter: {}", self.check)),
            vec![self.driver.path(access, driver, false)?],
            rows,
        );
        let right = match caller.reuse {
            InnerReuse::Materialize => scope::wrap("Materialize", branch),
            InnerReuse::Scan => branch,
            _ => return None,
        };
        Some(scope::join(
            "Nested Loop Left Join",
            None,
            vec![self.first.path(access, first, false)?],
            right,
        ))
    }
}
