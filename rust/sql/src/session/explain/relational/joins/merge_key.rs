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

//! Display the input sort expressions separately from the post-join filter.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 2],
    fields: [Vec<String>; 2],
    keys: [String; 2],
    output: Vec<String>,
    filter: Option<String>,
}

fn columns(e: &Expr, visit: &mut impl FnMut(&Expr, usize)) {
    if let Expr::Column(ColumnRef::Column(v)) = e {
        visit(e, v.relation.0)
    } else {
        e.for_each_child(|c| columns(c, visit));
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        if !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let (
            _,
            1,
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            },
        ) = optional::split(q, *q.sources.roots.first()?, JoinKind::Left)?
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let (l, h) = if matches!(left, Expr::Column(_)) {
            (left, right)
        } else {
            (right, left)
        };
        if !matches!(l,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
            || matches!(h, Expr::Column(_))
            || !h.sql_type()?.is_signed_integer()
            || !h.depends_on_row()
        {
            return None;
        }
        let term = |e: &Expr| r.plan_term(None, q, e, true).ok();
        let output = q
            .projection
            .iter()
            .map(|p| term(&p.expression))
            .collect::<Option<Vec<_>>>()?;
        let filter = match q.filter.as_slice() {
            [] => None,
            [p] => Some(Expr::Predicate(Box::new(p.clone()))),
            _ => return None,
        };
        let mut fields = [vec![], vec![]];
        let mut valid = true;
        for expr in q
            .projection
            .iter()
            .map(|p| &p.expression)
            .chain(filter.iter())
            .chain([l, h])
        {
            columns(expr, &mut |col, i| {
                if let (Some(names), Some(name)) = (fields.get_mut(i), term(col)) {
                    if !names.contains(&name) {
                        names.push(name)
                    }
                } else {
                    valid = false
                }
            });
        }
        if !valid {
            return None;
        }
        let filter = if let Some(f) = filter {
            Some(term(&f)?)
        } else {
            None
        };
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?],
            fields,
            keys: [term(l)?, term(h)?],
            output,
            filter,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let node = match (node, self.filter.is_some()) {
            (Node::Filter { input, predicates }, true) if predicates.len() == 1 => project(input),
            (n, false) => n,
            _ => return None,
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::Merge { keys },
            condition,
        } = node
        else {
            return None;
        };
        let [(_, key)] = keys.as_slice() else {
            return None;
        };
        let (right, items) = singleton::items(&inner.root)?;
        if condition.left_nulls.is_some()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !condition.predicates.is_empty()
            || !matches!(items.get(key.0), Some(ProjectionItem::Compute { .. }))
        {
            return None;
        }
        let [a, b] = self.keys;
        let mut out = vec![
            "Merge Left Join".to_owned(),
            format!("  Output: {}", self.output.join(", ")),
            format!("  Merge Cond: ({a} = ({b}))"),
        ];
        if let Some(filter) = self.filter {
            out.push(format!("  Filter: {filter}"))
        }
        for (i, input) in [outer.as_ref(), right].into_iter().enumerate() {
            let scan = self.ranges[i].path(access, input, true)?;
            let mut fields = self.fields[i].clone();
            let key = if i == 0 { a.clone() } else { format!("({b})") };
            if i == 1 {
                fields.push(key.clone())
            }
            let mut sort = vec![
                "Sort".into(),
                format!("  Output: {}", fields.join(", ")),
                format!("  Sort Key: {key}"),
            ];
            if i == 1 {
                *fields.last_mut()? = b.clone()
            }
            child(
                &mut sort,
                vec![scan, format!("  Output: {}", fields.join(", "))],
            );
            child(&mut out, sort);
        }
        Some(out)
    }
}
