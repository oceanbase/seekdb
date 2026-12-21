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

//! Label a function scan filtered by a projected column of its left input.
use super::super::quote;
use super::*;
use query::{Function, Predicate};

pub(in crate::session::explain) struct Labels {
    base: Range,
    generator: String,
    predicate: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query, .. }, RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: Function::Procedure(proc),
                    ..
                },
            columns,
            alias,
            ordinality: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [entry] = query.relations.as_slice() else {
            return None;
        };
        let [field] = columns.as_slice() else {
            return None;
        };
        let [p @ Predicate::Compare { .. }] = q.filter.as_slice() else {
            return None;
        };
        if q.grouping.is_some()
            || q.options.distinct
            || !q.order.is_empty()
            || !query.filter.is_empty()
        {
            return None;
        }
        let projected = query
            .projection
            .iter()
            .map(|p| r.plan_term(None, query, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let fields = [
            projected,
            vec![quote(String::from_utf8(field.clone()).ok()?)],
        ];
        let predicate = r
            .input_plan_term(q, &fields, &Expr::Predicate(Box::new(p.clone())))
            .ok()?;
        let name = r.function_label(proc.oid).ok()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let generator = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        Some(Self {
            base: Range::new(entry)?,
            generator,
            predicate,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, Node::Filter { input, predicates }, condition) = singleton::nested(node)?
        else {
            return None;
        };
        if !condition.lateral
            || !matches!(condition.output, JoinOutput::Matches)
            || predicates.len() != 1
            || !matches!(&**input, Node::FunctionScan { .. })
        {
            return None;
        }
        Some(scope::join(
            "Nested Loop",
            None,
            vec![self.base.path(access, project(outer), false)?],
            vec![
                format!("Function Scan on {}", self.generator),
                format!("  Filter: {}", self.predicate),
            ],
        ))
    }
}

/// A parameterized set-returning function evaluated for each row
/// of a projected base scan. Resolve argument slots through that projection.
pub(in crate::session::explain) struct Lateral {
    relation: Range,
    projection: Vec<String>,
    filters: Vec<String>,
    output: Vec<String>,
    function: String,
    field: String,
    call: String,
}

impl Lateral {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query: child, .. }, RangeTableEntry::Generator {
            argument:
                call @ Expr::Call {
                    function: Function::Procedure(proc),
                    ..
                },
            alias,
            columns,
            ordinality: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [base] = child.relations.as_slice() else {
            return None;
        };
        let [field] = columns.as_slice() else {
            return None;
        };
        if !q.filter.is_empty()
            || q.grouping.is_some()
            || !q.order.is_empty()
            || q.options.distinct
            || child.grouping.is_some()
            || child.options.distinct
            || child.limit.is_some()
            || !child.order.is_empty()
            || !child
                .projection
                .iter()
                .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
        {
            return None;
        }
        let projection = child
            .projection
            .iter()
            .map(|t| r.plan_term(None, child, &t.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let filters = child
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, child, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let field = format!(
            "{}.{}",
            alias,
            quote(String::from_utf8(field.clone()).ok()?)
        );
        let labels = [projection, vec![field.clone()]];
        let output = q
            .projection
            .iter()
            .map(|t| r.input_plan_term(q, &labels, &t.expression).ok())
            .collect::<Option<_>>()?;
        let call = r.input_plan_term(q, &labels, call).ok()?;
        let function = r.qualified_function_label(proc.oid).ok()?;
        let function = if alias == r.function_label(proc.oid).ok()? {
            function
        } else {
            format!("{function} {alias}")
        };
        let [projection, _] = labels;
        Some(Self {
            relation: Range::new(base)?,
            projection,
            filters,
            output,
            function,
            field,
            call,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, c) = singleton::nested(project(node))?;
        let Node::FunctionScan {
            function,
            input: None,
            ordinality: false,
            ..
        } = project(inner)
        else {
            return None;
        };
        // Direct generator arguments read previous scan slots without
        // needing a correlated subquery frame.
        let mut reads_outer = false;
        function.visit_inputs(&mut |_| reads_outer = true);
        if !reads_outer
            || !matches!(c.output, JoinOutput::Matches)
            || !matches!(c.reuse, InnerReuse::Scan)
            || !c.predicates.is_empty()
            || !c.on_probes.is_empty()
        {
            return None;
        }
        let mut scan = project(outer);
        if !self.filters.is_empty() {
            let Node::Filter { input, predicates } = scan else {
                return None;
            };
            if predicates.len() != self.filters.len() {
                return None;
            }
            scan = input;
        }
        let mut left = vec![
            self.relation.path(access, scan, true)?,
            format!("  Output: {}", self.projection.join(", ")),
        ];
        if let [filter] = self.filters.as_slice() {
            left.push(format!("  Filter: {filter}"))
        } else if !self.filters.is_empty() {
            left.push(format!("  Filter: ({})", self.filters.join(" AND ")))
        }
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Output: {}", self.output.join(", "))),
            left,
            vec![
                format!("Function Scan on {}", self.function),
                format!("  Output: {}", self.field),
                format!("  Function Call: {}", self.call),
            ],
        ))
    }
}

/// Label an aggregate over a correlated function, including the cache only
/// when the executor will retain rows for the indicated driving slot.
pub(in crate::session::explain) struct Group {
    table: Range,
    function: String,
}

impl Group {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [t @ RangeTableEntry::Table(_), RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: Function::Procedure(p),
                    ..
                },
            alias,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || !q.having.is_empty()
            || q.options.distinct
            || !q
                .projection
                .iter()
                .any(|t| t.expression.contains_aggregate())
        {
            return None;
        }
        let name = r.function_label(p.oid).ok()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let function = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        Some(Self {
            table: Range::new(t)?,
            function,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate { input, keys, .. } = node else {
            return None;
        };
        if !keys.is_empty() {
            return None;
        }
        let (outer, Node::FunctionScan { input: None, .. }, condition) =
            singleton::nested(project(input))?
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::Matches) || !condition.predicates.is_empty() {
            return None;
        }
        let driver = self.table.path(access, outer, false)?;
        let mut scan = vec![format!("Function Scan on {}", self.function)];
        match condition.reuse {
            InnerReuse::MemoizeBinary {
                first,
                second: None,
            } if condition.lateral => {
                let key = ordered::input_name(access, outer, first.0)?;
                let mut memo = vec![
                    "Memoize".into(),
                    format!("  Cache Key: {}.{key}", quote(self.table.alias)),
                    "  Cache Mode: binary".into(),
                ];
                child(&mut memo, scan);
                scan = memo;
            }
            InnerReuse::Scan => {}
            _ => return None,
        }
        Some(scope::wrap(
            "Aggregate",
            scope::join("Nested Loop", None, vec![driver], scan),
        ))
    }
}
