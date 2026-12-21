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

//! A left join can expose a single nullable expression to several
//! parameterized Result nodes. Resolve it at the producing projection.
use super::super::super::quote;
use super::*;
use query::Function;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    left: Range,
    right: Range,
    value: Value,
    consumer: Consumer,
}
enum Consumer {
    Append(Vec<Option<String>>),
    Scan(Range),
}

enum Value {
    Row(Vec<String>),
    Merged { left: String, right: String },
}

impl Labels {
    pub(in crate::session::explain::relational) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let q = match q.relations.as_slice() {
            [RangeTableEntry::Derived { query, .. }]
                if q.filter.is_empty()
                    && q.projection.len() == 1
                    && q.grouping.is_none()
                    && q.order.is_empty() =>
            {
                query.as_ref()
            }
            _ => q,
        };
        let [driver, RangeTableEntry::Derived {
            query: pair,
            joined: true,
            ..
        }, RangeTableEntry::Derived {
            query: child,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [t] = q.projection.as_slice() else {
            return None;
        };
        if !matches!(&t.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==2)
            || !q.order.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let consumer = if let [table @ RangeTableEntry::Table(_)] = child.relations.as_slice() {
            if q.filter.len() != 1 || !child.filter.is_empty() {
                return None;
            }
            Consumer::Scan(Range::new(table)?)
        } else {
            if !q.filter.is_empty() {
                return None;
            }
            let set = if let [RangeTableEntry::Derived { query, .. }] = child.relations.as_slice() {
                query.set.as_ref()?
            } else {
                child.set.as_ref()?
            };
            if set.operator != sql_types::query::SetOperator::UnionAll {
                return None;
            }
            let query::SetInput::Compound(branches) = &set.input else {
                return None;
            };
            let literals = branches
                .iter()
                .map(|arm| {
                    let [target] = arm.query.projection.as_slice() else {
                        return None;
                    };
                    if target.expression.depends_on_row() {
                        return None;
                    }
                    r.plan_term(None, &arm.query, &target.expression, false)
                        .ok()
                })
                .collect();
            Consumer::Append(literals)
        };
        let [a, b] = pair.relations.as_slice() else {
            return None;
        };
        let Source::Join { kind, keys, .. } = pair.sources.single_root()? else {
            return None;
        };
        let right = Range::new(b)?;
        let (left, value) = match (kind, a) {
            (JoinKind::Inner, _) => {
                let fields = pair
                    .projection
                    .iter()
                    .map(|t| r.plan_term(None, pair, &t.expression, true).ok())
                    .collect::<Option<_>>()?;
                (Range::new(a)?, Value::Row(fields))
            }
            (JoinKind::Full, RangeTableEntry::Derived { query, .. }) => {
                let [key] = keys.as_slice() else { return None };
                let [base] = query.relations.as_slice() else {
                    return None;
                };
                let [p] = query.projection.as_slice() else {
                    return None;
                };
                if !matches!(
                    p.expression,
                    Expr::Call {
                        function: Function::Procedure(_),
                        ..
                    }
                ) {
                    return None;
                }
                let l = r.plan_term(None, query, &p.expression, true).ok()?;
                let col = quote(String::from_utf8(key.name.clone()).ok()?);
                let name = quote(right.alias.clone());
                (
                    Range::new(base)?,
                    Value::Merged {
                        left: l,
                        right: format!("{name}.{col}"),
                    },
                )
            }
            _ => return None,
        };
        Some(Self {
            driver: Range::new(driver)?,
            consumer,
            left,
            right,
            value,
        })
    }

    fn side(&self, access: &Access<'_>, node: &Node) -> Option<(String, Vec<String>)> {
        let (
            Node::Join {
                outer,
                inner: Inner::Table(table),
                method,
                condition,
            },
            fields,
        ) = items(node)?
        else {
            return None;
        };
        let right = vec![self.right.scan(access, table, true)?];
        let driver = scan(&self.left, access, project(outer))?;
        let Item::Compute { expr, .. } = fields.last()? else {
            return None;
        };
        match (&self.value, method, expr.kind()) {
            (
                Value::Row(columns),
                JoinMethod::NestedLoop { probe: None },
                Kind::Record { inputs, .. },
            ) if condition.reuse == InnerReuse::Materialize
                && condition.predicates.is_empty()
                && matches!(condition.output, JoinOutput::Matches)
                && inputs.len() == columns.len() =>
            {
                let value = format!("ROW({})", columns.join(", "));
                let mut lines = vec!["Nested Loop".into(), format!("  Output: {value}")];
                child(&mut lines, driver);
                let mut right = right;
                let fields = parameterized::scan_fields(&self.right, access, table)?;
                right.push(format!("  Output: {fields}"));
                child(&mut lines, buffered(&fields, right));
                Some((value, lines))
            }
            (
                Value::Merged { left, right: col },
                JoinMethod::HashPairs {
                    keys,
                    build_left: false,
                    ..
                },
                Kind::FirstNonNull { .. },
            ) if keys.len() == 1
                && fields.len() == 1
                && condition.left_nulls.is_some()
                && matches!(condition.output, JoinOutput::PreserveLeft { .. })
                && condition.predicates.len() == 1 =>
            {
                let value = format!("COALESCE({left}, {col})");
                let mut lines = vec![
                    "Hash Full Join".into(),
                    format!("  Output: {value}"),
                    format!("  Hash Cond: ({left} = {col})"),
                ];
                child(&mut lines, driver);
                let label = format!("  Output: {col}");
                let mut hash = vec!["Hash".into(), label.clone()];
                let mut right = right;
                right.push(label);
                child(&mut hash, right);
                child(&mut lines, hash);
                Some((value, lines))
            }
            _ => None,
        }
    }
    pub(in crate::session::explain::relational) fn render(
        self,
        access: &Access<'_>,
        root: &Node,
    ) -> Option<Vec<String>> {
        let root = match root {
            Node::Projection {
                input,
                expressions: Projection::Prefix(1),
            } => input,
            _ => root,
        };
        let (join, [Item::Forward(out)]) = items(root)? else {
            return None;
        };
        let (prefix, inner, c) = nested(join)?;
        if !c.lateral
            || !c.predicates.is_empty()
            || !matches!(c.output, JoinOutput::Matches)
            || c.reuse != InnerReuse::Scan
        {
            return None;
        }
        let (a, side, c) = nested(prefix)?;
        if !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || c.reuse != InnerReuse::Materialize
            || !c.predicates.iter().all(|p| always_true(p))
        {
            return None;
        }
        let (value, pair) = self.side(access, side)?;
        let label = format!("({value})");
        let mut prefix = vec!["Nested Loop Left Join".into(), format!("  Output: {label}")];
        child(&mut prefix, scan(&self.driver, access, a)?);
        child(&mut prefix, buffered(&label, pair));
        let mut lines = vec!["Nested Loop".into(), format!("  Output: ({label})")];
        child(&mut lines, prefix);
        let literals = match self.consumer {
            Consumer::Scan(range) => {
                let (Node::Filter { input, predicates }, [Item::Forward(f)]) = items(inner)? else {
                    return None;
                };
                let Node::BindOuter { input } = input.as_ref() else {
                    return None;
                };
                let [p] = predicates.as_slice() else {
                    return None;
                };
                let Kind::IsNotNull(cast) = p.kind() else {
                    return None;
                };
                let Kind::Convert { input: key } = cast.kind() else {
                    return None;
                };
                if key.input_slot() != Some(*f)
                    || f.0 + 1 != out.0
                    || cast.result_type().oid() != sql_types::Oid::TEXT
                {
                    return None;
                }
                child(
                    &mut lines,
                    vec![
                        range.path(access, input, true)?,
                        format!("  Output: {label}"),
                        format!("  Filter: (({label})::text IS NOT NULL)"),
                    ],
                );
                return Some(lines);
            }
            Consumer::Append(literals) => literals,
        };
        let inner = match items(inner) {
            Some((Node::BindOuter { input }, [Item::Forward(f)])) if f == out => input,
            _ => inner,
        };
        let Node::Append { children } = inner else {
            return None;
        };
        if children.len() != literals.len() {
            return None;
        }
        let mut append = vec!["Append".into()];
        for (i, n) in children.iter().enumerate() {
            let (Node::BindOuter { input }, [item]) = items(n)? else {
                return None;
            };
            if !matches!(**input, Node::OneRow) {
                return None;
            }
            let field = match item {
                Item::Forward(f) if f.0 + 1 == out.0 => label.clone(),
                Item::Compute { expr, .. } => match expr.kind() {
                    Kind::Convert { input }
                        if input.input_slot().is_some_and(|f| f.0 + 1 == out.0) =>
                    {
                        label.clone()
                    }
                    Kind::Convert { input }
                        if i > 0
                            && expr.result_type().oid() == sql_types::Oid::RECORD
                            && matches!(input.kind(),Kind::Constant(v) if v.is_null()) =>
                    {
                        "NULL::record".into()
                    }
                    _ => return None,
                },
                Item::Constant(_) if i > 0 => literals[i].clone()?,
                _ => return None,
            };
            child(
                &mut append,
                vec!["Result".into(), format!("  Output: {field}")],
            );
        }
        child(&mut lines, append);
        Some(lines)
    }
}
