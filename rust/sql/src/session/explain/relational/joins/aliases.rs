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

//! Follow projected slots through a nullable join alias. Constants carry
//! parentheses only above the join that can replace them with NULL.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use scalar::{PhysicalExpr, PhysicalExprKind as Kind};

pub(in super::super) struct Labels {
    driver: Option<Range>,
    left: Range,
    right: Range,
}

fn leaf(mut entry: &RangeTableEntry<'_>) -> Option<Range> {
    while let RangeTableEntry::Derived { query, .. } = entry {
        let [child] = query.relations.as_slice() else {
            return None;
        };
        entry = child;
    }
    Range::new(entry)
}

fn items(mut node: &Node) -> Option<&[ProjectionItem]> {
    while let Node::Projection {
        expressions: Projection::Prefix(_),
        input,
    } = node
    {
        node = input;
    }
    Some(singleton::items(node)?.1)
}

fn name(access: &Access<'_>, r: &Range, scan: &Node, slot: usize) -> Option<String> {
    Some(format!(
        "{}.{}",
        quote(r.alias.clone()),
        ordered::input_name(access, scan, slot)?
    ))
}

fn fields(access: &Access<'_>, r: &Range, n: &Node) -> Option<Vec<String>> {
    items(n)?
        .iter()
        .map(|item| match item {
            ProjectionItem::Forward(slot) => name(access, r, project(n), slot.0),
            ProjectionItem::Constant(v) => Some(v.as_i64().ok()??.to_string()),
            _ => None,
        })
        .collect()
}

fn output(fields: &[String]) -> String {
    format!("  Output: {}", fields.join(", "))
}

fn distinct(fields: &[String]) -> Vec<String> {
    let mut names = vec![];
    for f in fields {
        if !names.contains(f) {
            names.push(f.clone());
        }
    }
    names
}

fn operands(e: &PhysicalExpr) -> Option<(&PhysicalExpr, &PhysicalExpr)> {
    match e.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } if function.comparison() == Some(query::Comparison::Eq) => {
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            Some((a, b))
        }
        Kind::NativeCompare(query::Comparison::Eq, _, a, b) => Some((a, b)),
        _ => None,
    }
}

fn pair_output(p: &Projection, inputs: &[String]) -> Option<Vec<String>> {
    match p {
        Projection::Prefix(n) => Some(inputs.get(..*n)?.to_vec()),
        Projection::Expressions { items, .. } => items
            .iter()
            .map(|item| match item {
                ProjectionItem::Forward(i) => Some(inputs.get(i.0)?.clone()),
                ProjectionItem::Compute { expr, result_type }
                    if result_type.oid() == sql_types::Oid::INT8 =>
                {
                    let Kind::Convert { input, .. } = expr.kind() else {
                        return None;
                    };
                    let value = inputs.get(input.input_slot()?.0)?.parse::<i64>().ok()?;
                    Some(format!("'{value}'::bigint"))
                }
                _ => None,
            })
            .collect(),
    }
}

fn literal(s: &str) -> bool {
    s.starts_with('\'') || s.parse::<i64>().is_ok()
}

impl Labels {
    pub(in super::super) fn capture(q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived { query, .. }] = q.relations.as_slice() else {
            return None;
        };
        if !matches!(
            q.sources.single_root(),
            Some(Source::Join {
                kind: JoinKind::Left,
                ..
            })
        ) || !q.filter.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let [b, c] = query.relations.as_slice() else {
            return None;
        };
        if !matches!(
            query.sources.single_root(),
            Some(Source::Join {
                kind: JoinKind::Left,
                ..
            })
        ) || !matches!(b, RangeTableEntry::Derived { .. })
            || !matches!(c, RangeTableEntry::Derived { .. })
        {
            return None;
        }
        let driver = if matches!(a,RangeTableEntry::Derived{query,..} if query.options.values_list && query.projection.len()==1)
        {
            None
        } else {
            Some(Range::new(a)?)
        };
        Some(Self {
            driver,
            left: leaf(b)?,
            right: leaf(c)?,
        })
    }

    fn pair(&self, access: &Access<'_>, side: &Node) -> Option<(Vec<String>, Vec<String>)> {
        let Node::Projection { input, expressions } = side else {
            return None;
        };
        let (l, r, join) = singleton::nested(input)?;
        if !matches!(join.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let left = fields(access, &self.left, l)?;
        let right = fields(access, &self.right, r)?;
        let mut source = left.clone();
        source.extend(right.iter().cloned());
        let outputs = pair_output(expressions, &source)?;
        let mut selected = distinct(&outputs);
        selected.sort_by_key(|s| literal(s));
        let mut rows = vec!["Nested Loop Left Join".into(), output(&selected)];
        let scan = left
            .iter()
            .filter(|s| !literal(s))
            .cloned()
            .collect::<Vec<_>>();
        child(
            &mut rows,
            vec![
                self.left.path(access, project(l), true)?,
                output(&distinct(&scan)),
            ],
        );
        let label = output(&distinct(&right));
        match project(r) {
            n @ Node::Scan {
                access:
                    ScanAccess::Secondary {
                        key:
                            IndexSearch::Outer {
                                slot,
                                position: 0,
                                covered: true,
                            },
                        ..
                    },
                ..
            } if join.lateral && join.predicates.len() == 1 => {
                let [field] = right.as_slice() else {
                    return None;
                };
                let key = left.get(slot.0)?;
                child(
                    &mut rows,
                    vec![
                        self.right.scan_path(access, n, true, true)?,
                        label,
                        format!("  Index Cond: ({field} = {key})"),
                    ],
                );
            }
            Node::Filter { input, predicates }
                if join.reuse == InnerReuse::Materialize && join.predicates.is_empty() =>
            {
                let [test] = predicates.as_slice() else {
                    return None;
                };
                let (a, b) = operands(test)?;
                let term = |e: &PhysicalExpr| match e.kind() {
                    Kind::Input(slot) => name(access, &self.right, input, slot.0),
                    Kind::Constant(v) => Some(v.as_i64().ok()??.to_string()),
                    _ => None,
                };
                let mut buffer = vec!["Materialize".into(), label.clone()];
                child(
                    &mut buffer,
                    vec![
                        self.right.path(access, input, true)?,
                        label,
                        format!("  Filter: ({} = {})", term(a)?, term(b)?),
                    ],
                );
                child(&mut rows, buffer);
            }
            _ => return None,
        }
        Some((
            rows,
            outputs
                .into_iter()
                .map(|s| if literal(&s) { format!("({s})") } else { s })
                .collect(),
        ))
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let (node, keys) = match root {
            Node::Sort { keys, input, .. } => (input.as_ref(), Some(keys)),
            _ => (root, None),
        };
        let Node::Projection { input, expressions } = node else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(side),
            method,
            condition,
        } = input.as_ref()
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let (pair, fields) = self.pair(access, &side.root)?;
        let (rows, targets) = match (&self.driver, method) {
            (None, JoinMethod::NestedLoop { probe: None })
                if condition.reuse == InnerReuse::Materialize
                    && matches!(**outer, Node::Values { .. }) =>
            {
                let driver = r#""*VALUES*".column1"#.to_owned();
                let mut source = vec![driver.clone()];
                source.extend(fields.iter().cloned());
                let targets = pair_output(expressions, &source)?;
                let [test] = condition.predicates.as_slice() else {
                    return None;
                };
                let (a, b) = operands(test)?;
                let filter = format!(
                    "  Join Filter: ({} = {})",
                    source.get(a.input_slot()?.0)?,
                    source.get(b.input_slot()?.0)?
                );
                let mut rows = vec!["Nested Loop Left Join".into(), output(&targets), filter];
                child(
                    &mut rows,
                    vec![r#"Values Scan on "*VALUES*""#.into(), output(&[driver])],
                );
                let mut buffer = vec!["Materialize".into(), output(&fields)];
                child(&mut buffer, pair);
                child(&mut rows, buffer);
                (rows, targets)
            }
            (
                Some(range),
                JoinMethod::HashPairs {
                    keys,
                    build_left: true,
                    widths: (width, _),
                },
            ) => {
                let [(x, y)] = keys.as_slice() else {
                    return None;
                };
                let key = name(access, range, outer, x.0)?;
                let mut source = vec![String::new(); *width];
                *source.get_mut(x.0)? = key.clone();
                source.extend(fields.iter().cloned());
                let targets = pair_output(expressions, &source)?;
                if targets.iter().any(String::is_empty) {
                    return None;
                }
                let mut rows = vec![
                    "Hash Right Join".into(),
                    output(&targets),
                    format!("  Hash Cond: ({} = {key})", fields.get(y.0)?),
                ];
                child(&mut rows, pair);
                let label = output(&[key]);
                let mut hash = vec!["Hash".into(), label.clone()];
                child(&mut hash, vec![range.path(access, outer, true)?, label]);
                child(&mut rows, hash);
                (rows, targets)
            }
            _ => return None,
        };
        if let Some(keys) = keys {
            let mut sort = vec![
                "Sort".into(),
                output(&targets),
                format!("  Sort Key: {}", ordered::Labels::keys(&targets, keys)?),
            ];
            child(&mut sort, rows);
            Some(sort)
        } else {
            Some(rows)
        }
    }
}
