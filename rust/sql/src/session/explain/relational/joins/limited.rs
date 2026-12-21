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

//! Keep the scan target separate from the parameterized LIMIT target.
//! Each level adds a plan boundary around the outer Vars it forwards.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    base: [Range; 2],
    fields: [Vec<String>; 2],
    restriction: String,
    scans: Vec<Range>,
    filter: String,
    output: Vec<String>,
}

fn output(names: &[String]) -> String {
    format!("  Output: {}", names.join(", "))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, rest @ ..] = q.relations.as_slice() else {
            return None;
        };
        if rest.is_empty() || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let [filter] = q.filter.as_slice() else {
            return None;
        };
        let (left, 1, test) = optional::split(q, *q.sources.roots.first()?, JoinKind::Left)? else {
            return None;
        };
        if !matches!(q.sources.get(left)?,Source::Table(i) if i.0==0) {
            return None;
        }
        let mut labels = vec![vec![], vec![]];
        let mut scans = vec![];
        let mut fields: [Vec<String>; 2] = Default::default();
        for e in rest {
            let RangeTableEntry::Derived {
                query: sub,
                lateral: true,
                ..
            } = e
            else {
                return None;
            };
            let [table] = sub.relations.as_slice() else {
                return None;
            };
            if sub.limit.is_none() {
                return None;
            }
            scans.push(Range::new(table)?);
            let mut columns = vec![];
            for t in &sub.projection {
                columns.push(match &t.expression {
                    Expr::OuterColumn { levels: 1, value } => {
                        let name = r
                            .input_plan_term(q, &labels, &Expr::Column(value.clone()))
                            .ok()?;
                        format!("({name})")
                    }
                    Expr::Column(_) => r.plan_term(None, sub, &t.expression, true).ok()?,
                    _ => return None,
                })
            }
            labels.push(columns);
        }
        let mut output = vec![];
        for p in &q.projection {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            let name = r.input_plan_term(q, &labels, &p.expression).ok()?;
            if let Some(f) = fields.get_mut(v.relation.0) {
                f.push(name.clone())
            }
            output.push(name);
        }
        if fields.iter().any(Vec::is_empty) {
            return None;
        }
        let term = |p: &Predicate| {
            r.input_plan_term(q, &labels, &Expr::Predicate(Box::new(p.clone())))
                .ok()
        };
        Some(Self {
            base: [Range::new(a)?, Range::new(b)?],
            fields,
            scans,
            restriction: term(test)?,
            filter: term(filter)?,
            output,
        })
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let mut current = input.as_ref();
        let mut levels = vec![];
        for range in self.scans.iter().rev() {
            let (left, right, condition) = singleton::nested(current)?;
            if !condition.lateral
                || !matches!(condition.output, JoinOutput::Matches)
                || !condition.predicates.is_empty()
            {
                return None;
            }
            levels.push((right, range, condition.reuse));
            current = left;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = current
        else {
            return None;
        };
        let InnerReuse::Filtered { outer_width } = condition.reuse else {
            return None;
        };
        let JoinOutput::PreserveLeft { null_width } = condition.output else {
            return None;
        };
        // Base scans append system slots after the stored columns. Use
        // the join layout to locate the next relation in the outer row.
        let mut names = vec![None; outer_width + null_width];
        for (range, table, slots) in [
            (&self.base[0], super::super::base(outer)?, (0, outer_width)),
            (&self.base[1], table, (outer_width, null_width)),
        ] {
            let columns = scan_names(access, range, table, false)?;
            for (to, name) in names.iter_mut().skip(slots.0).take(slots.1).zip(columns) {
                *to = Some(name);
            }
        }
        let mut fields = self.fields.concat();
        let mut lines = vec!["Nested Loop Left Join".into(), output(&fields)];
        child(
            &mut lines,
            vec![
                self.base[0].path(access, outer, true)?,
                output(&self.fields[0]),
            ],
        );
        let mut right = vec!["Materialize".into(), output(&self.fields[1])];
        child(
            &mut right,
            vec![
                self.base[1].scan(access, table, true)?,
                output(&self.fields[1]),
                format!("  Filter: {}", self.restriction),
            ],
        );
        child(&mut lines, right);
        for (i, (limit, range, reuse)) in levels.into_iter().rev().enumerate() {
            let (inner, columns) = limited(access, range, limit, reuse, &names)?;
            fields.extend(columns.iter().cloned());
            names.extend(columns.into_iter().map(Some));
            let mut parent = vec!["Nested Loop".into()];
            if i + 1 == self.scans.len() {
                parent.push(output(&self.output));
                parent.push(format!("  Join Filter: {}", self.filter));
            } else {
                parent.push(output(&fields))
            }
            child(&mut parent, lines);
            child(&mut parent, inner);
            lines = parent;
        }
        Some(lines)
    }
}

pub(super) fn scan_names(
    access: &Access<'_>,
    range: &Range,
    table: &super::super::BindingId,
    visible_only: bool,
) -> Option<Vec<String>> {
    use sql_types::postgres::identifier::quote;
    let alias = quote(range.alias.clone());
    access
        .binding(table)
        .ok()?
        .table
        .codec()
        .columns()
        .iter()
        .filter(|c| !visible_only || c.visibility == catalog_types::ColumnVisibility::Visible)
        .map(|c| {
            Some(format!(
                "{alias}.{}",
                quote(String::from_utf8(c.name.clone()).ok()?)
            ))
        })
        .collect()
}

fn limited(
    access: &Access<'_>,
    range: &Range,
    node: &Node,
    reuse: InnerReuse,
    names: &[Option<String>],
) -> Option<(Vec<String>, Vec<String>)> {
    let Node::Limit {
        input, count: 1, ..
    } = node
    else {
        return None;
    };
    let (bound, items) = singleton::items(input)?;
    let Node::BindOuter { input } = bound else {
        return None;
    };
    let local = scan_names(access, range, super::super::base(input)?, false)?;
    let mut scan = vec![];
    let mut targets = vec![];
    for item in items {
        let ProjectionItem::Forward(slot) = item else {
            return None;
        };
        if slot.0 < names.len() {
            let name = names[slot.0].as_ref()?;
            scan.push(name.clone());
            targets.push(format!("({name})"));
        } else {
            let name = local.get(slot.0 - names.len())?;
            scan.push(name.clone());
            targets.push(name.clone());
        }
    }
    let mut lines = vec!["Limit".into(), output(&targets)];
    child(
        &mut lines,
        vec![range.path(access, input, true)?, output(&scan)],
    );
    match reuse {
        InnerReuse::MemoizeBinary { first, second } => {
            let mut keys = vec![names.get(first.0)?.clone()?];
            if let Some(k) = second {
                keys.push(names.get(k.0)?.clone()?)
            }
            let mut parent = vec![
                "Memoize".into(),
                output(&targets),
                format!("  Cache Key: {}", keys.join(", ")),
                "  Cache Mode: binary".into(),
            ];
            child(&mut parent, lines);
            lines = parent;
        }
        InnerReuse::Scan => {}
        _ => return None,
    }
    Some((lines, targets))
}
