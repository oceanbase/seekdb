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

//! Explain a unary aggregation pipeline using the actual worker boundary,
//! group keys and projections. Partial and final nodes share a query level.
use super::{ordered, Access, Expr, Node, Query, Range, RangeTableEntry};
use executor::plan::{AggregateExpr as Agg, Projection, ProjectionItem};

struct Level {
    keys: Vec<String>,
    source: Vec<String>,
}

pub(in crate::session::explain) struct Labels {
    levels: Vec<Level>,
    range: Range,
}

impl Labels {
    pub(in crate::session::explain) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        mut query: &Query<'_>,
    ) -> Option<Self> {
        let mut levels = Vec::new();
        let mut qualified = false;
        loop {
            if !query.filter.is_empty() || !query.having.is_empty() || query.options.distinct {
                return None;
            }
            let [entry] = query.relations.as_slice() else {
                return None;
            };
            if query
                .projection
                .iter()
                .any(|target| target.expression.contains_aggregate())
            {
                let mut keys = Vec::new();
                if let Some(group) = &query.grouping {
                    if !group.sets.is_empty() {
                        return None;
                    }
                    for key in &group.keys {
                        let term = match &key.expression {
                            Expr::OutputRef { index, .. } => {
                                &query.projection.get(index.0)?.expression
                            }
                            e => e,
                        };
                        keys.push(resolver.expanded_plan_term(query, term, qualified).ok()?);
                    }
                }
                let mut source = Vec::new();
                if let RangeTableEntry::Derived { query: child, .. }
                | RangeTableEntry::View { query: child, .. } = entry
                {
                    for item in &child.projection {
                        let e = &item.expression;
                        let name = resolver.expanded_plan_term(child, e, true).ok()?;
                        source.push(if matches!(e, Expr::Column(_)) {
                            name
                        } else {
                            format!("({name})")
                        });
                    }
                }
                levels.push(Level { keys, source });
            }
            if let RangeTableEntry::Derived { query: child, .. }
            | RangeTableEntry::View { query: child, .. } = entry
            {
                qualified = true;
                query = child;
            } else {
                if levels.is_empty() {
                    return None;
                }
                return Some(Self {
                    levels,
                    range: Range::new(entry)?,
                });
            }
        }
    }

    pub(in crate::session::explain) fn render(
        self,
        access: &Access<'_>,
        mut node: &Node,
    ) -> Option<Vec<String>> {
        let mut levels = self.levels.iter();
        let mut current = None;
        let mut lines = Vec::new();
        let mut indent = String::new();
        let mut parallel = false;
        loop {
            let prefix = if lines.is_empty() {
                String::new()
            } else {
                format!("{indent}->  ")
            };
            let pad = " ".repeat(prefix.len() + 2);
            match node {
                Node::Projection { input, expressions } => {
                    if matches!(&**input, Node::ProjectSet { .. })
                        && matches!(expressions, Projection::Expressions {items, ..}
                            if items.iter().any(|item| matches!(item, ProjectionItem::Compute {..})))
                    {
                        lines.push(format!("{prefix}Result"));
                    } else {
                        node = input;
                        continue;
                    }
                }
                Node::ProjectSet { .. } => lines.push(format!("{prefix}ProjectSet")),
                Node::Gather { splits, keys, .. } if keys.is_empty() => {
                    parallel = true;
                    lines.push(format!("{prefix}Gather"));
                    lines.push(format!(
                        "{pad}Workers Planned: {}",
                        1 + splits.len()
                    ));
                }
                Node::Aggregate {
                    hashed,
                    expressions,
                    keys,
                    sets,
                    ..
                } if sets.is_empty() => {
                    let phase = if expressions
                        .iter()
                        .any(|e| matches!(e, Agg::PartialString { .. } | Agg::PartialArray { .. })
                            || matches!(e, Agg::User { program, .. } if matches!(program.phase, executor::plan::TransitionPhase::Partial)))
                    {
                        "Partial "
                    } else {
                        current = Some(levels.next()?);
                        if expressions.iter().any(|e| {
                            matches!(e, Agg::CombineString(_) | Agg::CombineArray { .. })
                                || matches!(e, Agg::User { program, .. } if matches!(program.phase, executor::plan::TransitionPhase::Combine))
                                || matches!(e, Agg::Call(call) if call.is_combine())
                        }) {
                            "Finalize "
                        } else {
                            ""
                        }
                    };
                    let names = &current?.keys;
                    if names.len() != keys.len() {
                        return None;
                    }
                    let kind = if *hashed {
                        "HashAggregate"
                    } else if keys.is_empty() {
                        "Aggregate"
                    } else {
                        "GroupAggregate"
                    };
                    lines.push(format!("{prefix}{phase}{kind}"));
                    if !keys.is_empty() {
                        lines.push(format!("{pad}Group Key: {}", names.join(", ")));
                    }
                }
                Node::Sort {
                    keys,
                    input,
                    presorted: 0,
                    ..
                } => {
                    let Node::Projection {
                        expressions: Projection::Expressions { items, .. },
                        ..
                    } = &**input
                    else {
                        return None;
                    };
                    let mut order = keys.clone();
                    for key in &mut order {
                        let ProjectionItem::Forward(slot) = items.get(key.slot.0)? else {
                            return None;
                        };
                        key.slot = *slot;
                    }
                    let labels = ordered::Labels::keys(&current?.source, &order)?;
                    lines.push(format!("{prefix}Sort"));
                    lines.push(format!("{pad}Sort Key: {labels}"));
                }
                Node::Append { children }
                    if !parallel && !children.is_empty() && levels.next().is_none() =>
                {
                    lines.push(format!("{prefix}Append"));
                    let partial = matches!(children.first(), Some(Node::Aggregate { .. }));
                    for (i, child) in children.iter().enumerate() {
                        let mut range = Range {
                            schema: self.range.schema.clone(),
                            alias: self.range.alias.clone(),
                        };
                        let ordinal = i + usize::from(!partial);
                        if ordinal > 0 {
                            range.alias.push_str(&format!("_{ordinal}"));
                        }
                        let (source, indent) = if partial {
                            let Node::Aggregate {
                                input,
                                expressions,
                                keys,
                                sets,
                                ..
                            } = child
                            else {
                                return None;
                            };
                            if !keys.is_empty()
                                || !sets.is_empty()
                                || !expressions
                                    .iter()
                                    .all(|e| matches!(e, Agg::Call(call) if call.is_partial()))
                            {
                                return None;
                            }
                            lines.push(format!("{pad}->  Partial Aggregate"));
                            (&**input, format!("{pad}      "))
                        } else {
                            (child, pad.clone())
                        };
                        let name = range.scan(access, super::base(source)?, false)?;
                        lines.push(format!("{indent}->  {name}"));
                    }
                    return Some(lines);
                }
                Node::Scan { .. } if parallel && levels.next().is_none() => {
                    let name = self.range.path(access, node, false)?;
                    lines.push(format!("{prefix}Parallel {name}"));
                    return Some(lines);
                }
                _ => return None,
            }
            indent = pad;
            node = node.unary_input()?;
        }
    }
}
