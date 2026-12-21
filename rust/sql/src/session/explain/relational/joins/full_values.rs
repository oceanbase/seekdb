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

//! Explain hash keys projected below a FULL JOIN on VALUES inputs.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    targets: Vec<String>,
    hash: String,
    filter: Option<String>,
    names: [String; 2],
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let Source::Join {
            kind: JoinKind::Full,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if q.relations.len() != 2
            || codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !matches!(left, Expr::Case(_) | Expr::Coalesce { .. })
                && !matches!(right, Expr::Case(_) | Expr::Coalesce { .. })
        {
            return None;
        }
        let names = [r#""*VALUES*""#.to_owned(), r#""*VALUES*_1""#.to_owned()];
        let columns = q
            .relations
            .iter()
            .zip(&names)
            .map(|(entry, name)| {
                let RangeTableEntry::Derived { query, .. } = entry else {
                    return None;
                };
                if !query.options.values_list {
                    return None;
                }
                Some(
                    (1..=query.projection.len())
                        .map(|i| format!("{name}.column{i}"))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Option<Vec<_>>>()?;
        let term = |e: &Expr| r.input_plan_term(q, &columns, e).ok();
        let targets = q
            .projection
            .iter()
            .map(|p| term(&p.expression))
            .collect::<Option<_>>()?;
        let mut first = None;
        fn relation(e: &Expr, i: &mut Option<usize>) {
            if let Expr::Column(ColumnRef::Column(v)) = e {
                *i = Some(v.relation.0);
            } else {
                e.for_each_child(|c| relation(c, i));
            }
        }
        relation(left, &mut first);
        let (a, b) = if first? == 0 {
            (left, right)
        } else {
            (right, left)
        };
        let hash = format!("({} = {})", term(a)?, term(b)?);
        let filter = match q.filter.as_slice() {
            [] => None,
            [p] => Some(term(&Expr::Predicate(Box::new(p.clone())))?),
            _ => return None,
        };
        Some(Self {
            targets,
            hash,
            filter,
            names,
        })
    }

    pub(in super::super) fn render(self, node: &Node) -> Option<Vec<String>> {
        let (node, sort) = if let Node::Sort { input, keys, .. } = node {
            (
                project(input),
                Some(ordered::Labels::keys(&self.targets, keys)?),
            )
        } else {
            (node, None)
        };
        let node = if self.filter.is_some() {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != 1 {
                return None;
            }
            project(input)
        } else {
            node
        };
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            condition,
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: false,
                    ..
                },
        } = node
        else {
            return None;
        };
        if condition.left_nulls.is_none()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || keys.len() != 1
            || !condition.predicates.is_empty()
            || !matches!(project(outer), Node::Values { .. })
            || !matches!(project(&rhs.root), Node::Values { .. })
        {
            return None;
        }
        let mut rows = vec![
            "Hash Full Join".into(),
            format!("  Hash Cond: {}", self.hash),
        ];
        if let Some(filter) = self.filter {
            rows.push(format!("  Filter: {filter}"));
        }
        child(&mut rows, vec![format!("Values Scan on {}", self.names[0])]);
        let mut hash = vec!["Hash".into()];
        child(&mut hash, vec![format!("Values Scan on {}", self.names[1])]);
        child(&mut rows, hash);
        Some(if let Some(k) = sort {
            sorted(rows, &k)
        } else {
            rows
        })
    }
}
