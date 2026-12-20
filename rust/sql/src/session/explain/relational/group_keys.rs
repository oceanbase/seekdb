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

//! Group key slots still address the original projection after pruning.
use super::{
    base, plan, quote, Access, BindingId, Expr, Inner, InnerReuse, Node, Predicate, Query, Range,
    Source,
};

pub(in super::super) struct Labels {
    ranges: Vec<Range>,
    keys: Vec<(String, String)>,
    conditions: Vec<[String; 2]>,
}

// A stored full scan opens one sequential cursor for each selected leaf.
// Display that concatenation in the same order as QueryCursor::Stored.
fn scan(
    lines: &mut Vec<String>,
    prefix: &str,
    access: &Access<'_>,
    id: &BindingId,
    range: &Range,
) -> Option<()> {
    let binding = access.binding(id).ok()?;
    let count = binding.leaves().count();
    if count == 0 {
        return None;
    }
    if count == 1 {
        lines.push(format!("{prefix}->  {}", range.scan(access, id, false)?));
        return Some(());
    }
    lines.push(format!("{prefix}->  Append"));
    for (i, (_, leaf)) in binding.leaves().enumerate() {
        let alias = quote(format!("{}_{}", range.alias, i + 1));
        let name = quote(leaf.name.clone());
        let label = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        lines.push(format!("{prefix}      ->  Seq Scan on {label}"));
    }
    Some(())
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let group = q.grouping.as_ref()?;
        if group.keys.len() < 2
            || !group.sets.is_empty()
            || !q.order.is_empty()
            || !q.filter.is_empty()
            || !q.having.is_empty()
            || q.options.distinct
            || q.relations.is_empty()
            || q.relations.len() > 2
        {
            return None;
        }
        let ranges = q
            .relations
            .iter()
            .map(Range::new)
            .collect::<Option<Vec<_>>>()?;
        let term = |expr: &Expr, qualified| resolver.plan_term(None, q, expr, qualified).ok();
        let keys = group
            .keys
            .iter()
            .map(|key| {
                let expr = match &key.expression {
                    Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                    e => e,
                };
                if !matches!(expr, Expr::Column(_)) {
                    return None;
                }
                Some((term(expr, false)?, term(expr, true)?))
            })
            .collect::<Option<_>>()?;
        let mut conditions = Vec::new();
        if ranges.len() == 2 {
            let Source::Join {
                kind,
                conditions: predicates,
                ..
            } = q.sources.single_root()?
            else {
                return None;
            };
            match kind {
                query::JoinKind::Inner => {
                    for p in predicates {
                        let Predicate::Compare {
                            operator,
                            left,
                            right,
                            ..
                        } = p
                        else {
                            return None;
                        };
                        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
                            return None;
                        }
                        let Expr::Column(query::ColumnRef::Column(a)) = left else {
                            return None;
                        };
                        let Expr::Column(query::ColumnRef::Column(b)) = right else {
                            return None;
                        };
                        if a.relation == b.relation {
                            return None;
                        }
                        let mut pair = [term(left, true)?, term(right, true)?];
                        if a.relation.0 != 0 {
                            pair.swap(0, 1)
                        }
                        conditions.push(pair);
                    }
                }
                query::JoinKind::Left
                    if predicates.is_empty()
                        || matches!(
                            predicates.as_slice(),
                            [Predicate::Truth(Expr::Boolean(true))]
                        ) =>
                {
                    ()
                }
                _ => return None,
            }
        }
        Some(Self {
            ranges,
            keys,
            conditions,
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            hashed: true,
            keys,
            input,
            sets,
            ..
        } = node
        else {
            return None;
        };
        if !sets.is_empty() || keys.is_empty() {
            return None;
        }
        let mut source = &**input;
        while let Node::Projection { input, .. } = source {
            source = input;
        }
        let qualified =
            self.ranges.len() > 1 || access.binding(base(source)?).ok()?.leaves().count() > 1;
        let labels = keys
            .iter()
            .map(|key| {
                let (plain, full) = self.keys.get(key.slot.0)?;
                Some(if qualified {
                    full.as_str()
                } else {
                    plain.as_str()
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let mut lines = vec![
            "HashAggregate".into(),
            format!("  Group Key: {}", labels.join(", ")),
        ];
        match self.ranges.as_slice() {
            [range] => scan(&mut lines, "  ", access, base(source)?, range)?,
            [left, right] => {
                let Node::Join {
                    outer,
                    inner: Inner::Table(rhs),
                    method,
                    condition,
                } = source
                else {
                    return None;
                };
                let sides = [(base(outer)?, left), (rhs, right)];
                match method {
                    plan::JoinMethod::HashPairs {
                        build_left, keys, ..
                    } if matches!(condition.output, plan::JoinOutput::Matches)
                        && keys.len() == self.conditions.len() =>
                    {
                        let probe = usize::from(*build_left);
                        let build = 1 - probe;
                        let mut terms = self
                            .conditions
                            .iter()
                            .map(|pair| format!("({} = {})", pair[probe], pair[build]))
                            .collect::<Vec<_>>();
                        let label = if terms.len() == 1 {
                            terms.pop()?
                        } else {
                            format!("({})", terms.join(" AND "))
                        };
                        lines.push("  ->  Hash Join".into());
                        lines.push(format!("        Hash Cond: {label}"));
                        scan(
                            &mut lines,
                            "        ",
                            access,
                            sides[probe].0,
                            sides[probe].1,
                        )?;
                        lines.push("        ->  Hash".into());
                        scan(
                            &mut lines,
                            "              ",
                            access,
                            sides[build].0,
                            sides[build].1,
                        )?;
                    }
                    plan::JoinMethod::NestedLoop { probe: None }
                        if matches!(condition.output, plan::JoinOutput::PreserveLeft { .. })
                            && self.conditions.is_empty() =>
                    {
                        lines.push("  ->  Nested Loop Left Join".into());
                        scan(&mut lines, "        ", access, sides[0].0, left)?;
                        let prefix = if condition.reuse == InnerReuse::Materialize {
                            lines.push("        ->  Materialize".into());
                            "              "
                        } else {
                            "        "
                        };
                        scan(&mut lines, prefix, access, rhs, right)?;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(lines)
    }
}
