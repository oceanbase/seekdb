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

//! Verbose binary joins. A strict key proof belongs to one input, and
//! only applies when that input is the physical inner side of the join.
use super::super::base;
use super::*;
use crate::rows::BindingId;
use query::Predicate;

struct Input {
    range: Range,
    id: catalog::Oid,
    unique: bool,
    grouped: Option<String>,
}

impl Input {
    fn capture(
        r: catalog::Resolver<'_, '_>,
        entry: &RangeTableEntry<'_>,
        keys: &[u64],
    ) -> Option<Self> {
        let (entry, grouped) = match entry {
            RangeTableEntry::Table(_) => (entry, None),
            RangeTableEntry::Derived {
                query: q,
                lateral: false,
                ..
            } if q.filter.is_empty()
                && q.having.is_empty()
                && q.limit.is_none()
                && q.order.is_empty() =>
            {
                let [base] = q.relations.as_slice() else {
                    return None;
                };
                let [field] = q.projection.as_slice() else {
                    return None;
                };
                if !matches!(field.expression, Expr::Column(_))
                    || !(q.grouping.is_some() || q.options.distinct)
                {
                    return None;
                }
                (
                    base,
                    Some(r.plan_term(None, q, &field.expression, true).ok()?),
                )
            }
            _ => return None,
        };
        let RangeTableEntry::Table(t) = entry else {
            return None;
        };
        let unique =
            grouped.is_none() && !keys.is_empty() && r.strict_join_key(t.id, t.only, keys).ok()?;
        Some(Self {
            range: Range::new(entry)?,
            id: t.id,
            unique,
            grouped,
        })
    }

    fn scan(&self, access: &Access<'_>, id: &BindingId) -> Option<Vec<String>> {
        if id.version.oid != self.id {
            return None;
        }
        let fields = match &self.grouped {
            Some(name) => name.clone(),
            None => parameterized::scan_fields(&self.range, access, id)?,
        };
        Some(vec![
            self.range.scan(access, id, true)?,
            format!("  Output: {fields}"),
        ])
    }

    fn groups(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let field = self.grouped.as_ref()?;
        let mut lines;
        let sort = match project(node) {
            Node::Distinct { input, keys, .. } if keys.len() == 1 => {
                lines = vec!["Unique".into(), format!("  Output: {field}")];
                input
            }
            Node::Aggregate {
                input,
                keys,
                hashed: false,
                ..
            } if keys.len() == 1 => {
                lines = vec![
                    "Group".into(),
                    format!("  Output: {field}"),
                    format!("  Group Key: {field}"),
                ];
                input
            }
            _ => return None,
        };
        let Node::Sort {
            input,
            keys,
            presorted: 0,
            ..
        } = &**sort
        else {
            return None;
        };
        if keys.len() != 1 {
            return None;
        }
        let mut rows = vec![
            "Sort".into(),
            format!("  Output: {field}"),
            format!("  Sort Key: {field}"),
        ];
        child(&mut rows, self.scan(access, base(input)?)?);
        child(&mut lines, rows);
        Some(lines)
    }
}

pub(in crate::session::explain) struct Labels {
    sides: [Input; 2],
    tests: Vec<String>,
    equalities: Vec<[String; 2]>,
    filters: Vec<String>,
    output: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        if !q.order.is_empty()
            || q.limit.is_some()
            || q.grouping.is_some()
            || !q.subqueries.is_empty()
            || q.options.distinct
            || q.projection
                .iter()
                .any(|p| !matches!(p.expression, Expr::Column(_)))
        {
            return None;
        }
        let Source::Join {
            kind,
            left,
            right,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !matches!(q.sources.get(*left)?,Source::Table(i) if i.0==0)
            || !matches!(q.sources.get(*right)?,Source::Table(i) if i.0==1)
        {
            return None;
        }
        let field = |e: &Expr| {
            if let Expr::Column(ColumnRef::Column(v)) = e {
                if let Some(RangeTableEntry::Derived { query, .. }) = q.relations.get(v.relation.0)
                {
                    let ColumnIdentity::Output(i) = v.identity else {
                        return None;
                    };
                    return r
                        .plan_term(None, query, &query.projection.get(i.0)?.expression, true)
                        .ok();
                }
            }
            r.plan_term(None, q, e, true).ok()
        };
        let mut key_positions = Vec::new();
        let mut keys = [vec![], vec![]];
        let mut tests = vec![];
        let mut equalities = vec![];
        for p in conditions {
            let Predicate::Compare {
                left: l,
                right: h,
                operator,
                ..
            } = p
            else {
                return None;
            };
            let (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))) = (l, h)
            else {
                return None;
            };
            if x.relation == y.relation {
                return None;
            }
            let test = r
                .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()?;
            if codegen::key_comparison(*operator) == Some(query::Comparison::Eq) {
                let mut pair = [field(l)?, field(h)?];
                if x.relation.0 == 1 {
                    pair.swap(0, 1);
                }
                key_positions.push(tests.len());
                equalities.push(pair);
                for var in [x, y] {
                    if let Some(id) = var.catalog_id() {
                        keys.get_mut(var.relation.0)?.push(id.0);
                    }
                }
            }
            tests.push(test);
        }
        if *kind == JoinKind::Inner
            && !key_positions.is_empty()
            && keys.iter().all(|side| side.len() == key_positions.len())
        {
            let [RangeTableEntry::Table(a), RangeTableEntry::Table(b)] = q.relations.as_slice()
            else {
                return None;
            };
            let indexes = [
                r.join_index_columns(a.id).ok()?,
                r.join_index_columns(b.id).ok()?,
            ];
            // Partial-index implication derives all equalities with the
            // indexed table as the inner input. Otherwise, the index keys
            // themselves are matched first. Building a parameterized scan
            // then derives the remaining clauses from its outer input.
            let partial = indexes.iter().position(|(partial, _)| *partial);
            let first = indexes.iter().enumerate().find_map(|(side, (_, paths))| {
                paths
                    .iter()
                    .find(|path| keys[side].iter().any(|k| path.contains(k)))
                    .map(|path| (side, path))
            });
            for (j, pos) in key_positions.into_iter().enumerate() {
                let outer = if let Some(side) = partial {
                    1 - side
                } else if let Some((side, path)) = first {
                    if path.contains(&keys[side][j]) {
                        side
                    } else {
                        1 - side
                    }
                } else {
                    continue;
                };
                let pair = &equalities[j];
                tests[pos] = format!("({} = {})", pair[outer], pair[1 - outer]);
            }
        } else if matches!(b, RangeTableEntry::Derived { .. }) {
            for (pos, pair) in key_positions.into_iter().zip(&equalities) {
                tests[pos] = format!("({} = {})", pair[0], pair[1]);
            }
        }
        let output = q
            .projection
            .iter()
            .map(|p| field(&p.expression))
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let filters = q
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let sides = [
            Input::capture(r, a, &keys[0])?,
            Input::capture(r, b, &keys[1])?,
        ];
        if sides[0].id == sides[1].id {
            return None;
        }
        Some(Self {
            sides,
            tests,
            equalities,
            filters,
            output,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method,
        } = node
        else {
            return None;
        };
        if condition.lateral
            || !condition.on_probes.is_empty()
            || self.tests.len() != condition.predicates.len()
        {
            return None;
        }
        let swapped = table.version.oid == self.sides[0].id;
        let (outer_side, inner_side) = if swapped {
            (&self.sides[1], &self.sides[0])
        } else {
            (&self.sides[0], &self.sides[1])
        };
        let mut left = if outer_side.grouped.is_some() {
            outer_side.groups(access, outer)?
        } else if let Node::Filter { input, predicates } = &**outer {
            if self.filters.len() != predicates.len() || self.filters.is_empty() {
                return None;
            }
            let mut rows = outer_side.scan(access, base(input)?)?;
            rows.push(format!("  Filter: {}", conjunction(&self.filters)));
            rows
        } else {
            if !self.filters.is_empty() {
                return None;
            }
            outer_side.scan(access, base(outer)?)?
        };
        let mut right = inner_side.scan(access, table)?;
        let (hash, reverse) = match method {
            JoinMethod::HashPairs {
                build_left, keys, ..
            } if keys.len() == self.equalities.len() && keys.len() == self.tests.len() => {
                (true, *build_left)
            }
            JoinMethod::NestedLoop { probe: None } => (false, false),
            _ => return None,
        };
        let mut preserve = [
            matches!(condition.output, JoinOutput::PreserveLeft { .. }),
            condition.left_nulls.is_some(),
        ];
        if !matches!(
            condition.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        ) {
            return None;
        }
        if reverse {
            std::mem::swap(&mut left, &mut right);
            preserve.swap(0, 1);
        }
        let name = match (hash, preserve) {
            (true, [false, false]) => "Hash Join",
            (true, [true, false]) => "Hash Left Join",
            (true, [false, true]) => "Hash Right Join",
            (true, [true, true]) => "Hash Full Join",
            (false, [false, false]) => "Nested Loop",
            (false, [true, false]) => "Nested Loop Left Join",
            _ => return None,
        };
        let mut lines = vec![name.to_string(), format!("  Output: {}", self.output)];
        let build = if reverse { outer_side } else { inner_side };
        if build.unique {
            lines.push("  Inner Unique: true".into());
        }
        let buffer = if hash {
            let i = usize::from(reverse != swapped);
            let terms = self
                .equalities
                .iter()
                .map(|pair| format!("({} = {})", pair[i], pair[1 - i]))
                .collect::<Vec<_>>();
            lines.push(format!("  Hash Cond: {}", conjunction(&terms)));
            Some("Hash")
        } else {
            if !self.tests.is_empty() {
                lines.push(format!("  Join Filter: {}", conjunction(&self.tests)));
            }
            match condition.reuse {
                InnerReuse::Materialize => Some("Materialize"),
                InnerReuse::Scan => None,
                _ => return None,
            }
        };
        if let Some(kind) = buffer {
            let mut rows = vec![kind.to_string(), right.get(1)?.clone()];
            child(&mut rows, right);
            right = rows;
        }
        child(&mut lines, left);
        child(&mut lines, right);
        Some(lines)
    }
}
