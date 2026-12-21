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

//! Grouping sets retain duplicate keys. A lateral projection needed
//! by a sibling function remains a Result below the actual hash aggregate.
use super::*;
use query::Function;

enum SourcePlan {
    Scan(Range),
    Function(String),
}

pub(in crate::session::explain) struct Labels {
    key: String,
    source: SourcePlan,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let group = q.grouping.as_ref()?;
        if group.sets.is_empty()
            || !q.order.is_empty()
            || !q.having.is_empty()
            || !q.filter.is_empty()
        {
            return None;
        }
        let [key] = group.keys.as_slice() else {
            return None;
        };
        let [RangeTableEntry::Derived { query: one, .. }, RangeTableEntry::Derived {
            query: body,
            lateral: true,
            ..
        }, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        if let Some(folded) = optimizer::grouped_scan(q) {
            let range = Range::new(body.relations.first()?)?;
            return Some(Self {
                key: r.plan_term(None, body, &folded, true).ok()?,
                source: SourcePlan::Scan(range),
            });
        }
        let [RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: Function::Procedure(f),
                    ..
                },
            alias,
            ordinality: false,
            ..
        }] = rest
        else {
            return None;
        };
        let target = optimizer::key_output(&q.projection, &key.expression)?;
        let Expr::Column(ColumnRef::Column(v)) = &q.projection.get(target)?.expression else {
            return None;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return None;
        };
        if v.relation.0 != 1 || !body.relations.is_empty() || !one.relations.is_empty() {
            return None;
        }
        let Expr::Call {
            function: Function::Procedure(p),
            operands,
            ..
        } = &body.projection.get(index.0)?.expression
        else {
            return None;
        };
        let symbol = sql_types::postgres::builtins::OPERATORS
            .iter()
            .find(|op| Some(op.oid) == p.operator)?
            .name
            .symbol();
        let [a, b] = operands.as_ref() else {
            return None;
        };
        let operand = |e: &Expr| match e {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } if v.relation.0 == 0 => {
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                let Expr::SignedInteger { value, .. } = one.projection.get(i.0)?.expression else {
                    return None;
                };
                Some(format!("({value})"))
            }
            Expr::SignedInteger { value, .. } => Some(value.to_string()),
            _ => None,
        };
        let key = format!("(({} {symbol} {}))", operand(a)?, operand(b)?);
        let name = r.function_label(f.oid).ok()?;
        let alias = super::super::quote(String::from_utf8(alias.to_vec()).ok()?);
        let scan = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        Some(Self {
            key,
            source: SourcePlan::Function(scan),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            input,
            sets,
            input_layout,
            expressions,
            ..
        } = root
        else {
            return None;
        };
        if !plan::hash_group_keys(sets, input_layout, expressions)
            || sets.iter().any(|s| s.key_count > 1)
        {
            return None;
        }
        let empty = sets.iter().filter(|s| s.key_count == 0).count();
        let mut rows = vec![if empty == 0 {
            "HashAggregate".into()
        } else {
            "MixedAggregate".into()
        }];
        rows.extend((empty..sets.len()).map(|_| format!("  Hash Key: {}", self.key)));
        rows.extend((0..empty).map(|_| "  Group Key: ()".to_string()));
        let source = match self.source {
            SourcePlan::Scan(range) => vec![range.path(access, project(input), false)?],
            SourcePlan::Function(name) => {
                let Node::Join {
                    outer,
                    inner: Inner::Query(f),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition,
                } = project(input)
                else {
                    return None;
                };
                if !matches!(f.root, Node::FunctionScan { .. }) || !condition.predicates.is_empty()
                {
                    return None;
                }
                let Node::Join {
                    outer,
                    inner: Inner::Query(one),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition,
                } = outer.as_ref()
                else {
                    return None;
                };
                let Node::BindOuter { input } = project(&one.root) else {
                    return None;
                };
                if !condition.lateral
                    || !matches!(&**input, Node::OneRow)
                    || !matches!(project(outer), Node::OneRow)
                {
                    return None;
                }
                let mut pair = vec!["Nested Loop".into()];
                child(&mut pair, vec!["Result".into()]);
                child(&mut pair, vec!["Result".into()]);
                let mut body = vec!["Nested Loop".into()];
                child(&mut body, pair);
                child(&mut body, vec![format!("Function Scan on {name}")]);
                body
            }
        };
        child(&mut rows, source);
        Some(rows)
    }
}

/// Resolve derived grouping expressions in the scope where they are
/// evaluated, before null extension of the optional input.
pub(in crate::session::explain) struct Sorted {
    left: Range,
    right: Range,
    keys: Vec<String>,
}

impl Sorted {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let group = q.grouping.as_ref()?;
        if !group.sets.is_empty()
            || group.keys.is_empty()
            || !q.having.is_empty()
            || !q.order.is_empty()
            || !q.filter.is_empty()
            || q.projection
                .iter()
                .any(|p| p.expression.contains_aggregate())
        {
            return None;
        }
        let [left, RangeTableEntry::Derived {
            query: sub,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [right] = sub.relations.as_slice() else {
            return None;
        };
        if !matches!(q.sources.single_root()?,Source::Join{kind:JoinKind::Left,conditions,..}
            if matches!(conditions.as_slice(),[] | [query::Predicate::Truth(Expr::Boolean(true))]))
        {
            return None;
        }
        let keys = group
            .keys
            .iter()
            .map(|k| {
                let Expr::Column(ColumnRef::Column(v)) = &k.expression else {
                    return None;
                };
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                if v.relation.0 != 1 {
                    return None;
                }
                let value = &sub.projection.get(i.0)?.expression;
                let name = r.plan_term(Some(q), sub, value, true).ok()?;
                Some(if matches!(value, Expr::Column(_)) {
                    name
                } else {
                    format!("({name})")
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            left: Range::new(left)?,
            right: Range::new(right)?,
            keys,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            hashed: false,
            input,
            keys,
            expressions,
            sets,
            ..
        } = node
        else {
            return None;
        };
        let Node::Sort {
            input,
            keys: sort,
            presorted: 0,
            ..
        } = &**input
        else {
            return None;
        };
        if !sets.is_empty()
            || keys.len() != self.keys.len()
            || !expressions
                .iter()
                .all(|a| matches!(a, plan::AggregateExpr::GroupKey(_)))
        {
            return None;
        }
        let Node::Join {
            outer,
            inner,
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
        } = project(input)
        else {
            return None;
        };
        if c.lateral || !matches!(c.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let mut right = vec![match inner {
            Inner::Table(table) => self.right.scan(access, table, false)?,
            Inner::Query(plan) => self.right.path(access, project(&plan.root), false)?,
        }];
        if matches!(c.reuse, InnerReuse::Materialize) {
            right = scope::wrap("Materialize", right)
        }
        let join = scope::join(
            "Nested Loop Left Join",
            None,
            vec![self.left.path(access, outer, false)?],
            right,
        );
        let mut sorted = vec![
            "Sort".into(),
            format!("  Sort Key: {}", ordered::Labels::keys(&self.keys, sort)?),
        ];
        child(&mut sorted, join);
        let mut lines = vec![
            "Group".into(),
            format!("  Group Key: {}", ordered::Labels::keys(&self.keys, keys)?),
        ];
        child(&mut lines, sorted);
        Some(lines)
    }
}
