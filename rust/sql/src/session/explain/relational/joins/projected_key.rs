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

//! Local restrictions under a projection that contributes a lookup key.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    left: Range,
    right: Range,
    filters: [String; 2],
    lookup: Option<Lookup>,
}
struct Lookup {
    range: Range,
    key: String,
    field: String,
    targets: String,
    condition: String,
}
fn filter(p: &Predicate) -> Expr {
    Expr::Predicate(Box::new(p.clone()))
}

fn scan(
    range: &Range,
    access: &Access<'_>,
    node: &Node,
    verbose: bool,
    test: &str,
) -> Option<(Vec<String>, Vec<String>)> {
    let Node::Filter { input, predicates } = project(node) else {
        return None;
    };
    if predicates.len() != 1 {
        return None;
    }
    let mut rows = vec![range.path(access, input, verbose)?];
    let mut names = vec![];
    if verbose {
        names = limited::scan_names(access, range, super::super::base(input)?, true)?;
        rows.push(format!("  Output: {}", names.join(", ")));
    }
    rows.push(format!("  Filter: {test}"));
    Some((rows, names))
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [p] = q.filter.as_slice() else {
            return None;
        };
        if !q.order.is_empty() || q.limit.is_some() || q.grouping.is_some() || q.options.distinct {
            return None;
        }
        if let [RangeTableEntry::Derived {
            query: sub,
            lateral: false,
            ..
        }, table] = q.relations.as_slice()
        {
            if verbose
                || !matches!(q.sources.single_root()?,Source::Join{kind:JoinKind::Inner,conditions,..} if conditions.is_empty())
            {
                return None;
            }
            let [first] = sub.relations.as_slice() else {
                return None;
            };
            let [inner] = sub.filter.as_slice() else {
                return None;
            };
            return Some(Self {
                left: Range::new(first)?,
                right: Range::new(table)?,
                filters: [
                    r.plan_term(None, sub, &filter(inner), false).ok()?,
                    r.local_plan_term(q, 1, &filter(p)).ok()?,
                ],
                lookup: None,
            });
        }
        let [a, b, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }, table] = q.relations.as_slice()
        else {
            return None;
        };
        if !verbose || !sub.relations.is_empty() {
            return None;
        }
        let [item] = sub.projection.as_slice() else {
            return None;
        };
        let (middle, 3, test) = optional::split(q, q.sources.root_id()?, JoinKind::Left)? else {
            return None;
        };
        let (prefix, 2, _) = optional::split(q, middle, JoinKind::Left)? else {
            return None;
        };
        let (_, 1, local) = optional::split(q, prefix, JoinKind::Left)? else {
            return None;
        };
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            ..
        } = test
        else {
            return None;
        };
        if v.relation.0 != 3 {
            return None;
        }
        let key = r.plan_term(Some(q), sub, &item.expression, true).ok()?;
        let names = vec![vec![], vec![], vec![format!("({key})")], vec![]];
        let targets = q
            .projection
            .iter()
            .map(|t| r.input_plan_term(q, &names, &t.expression).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let lookup = Lookup {
            range: Range::new(table)?,
            field: r
                .plan_term(None, q, &Expr::Column(ColumnRef::Column(v.clone())), true)
                .ok()?,
            condition: r.input_plan_term(q, &names, &filter(test)).ok()?,
            key,
            targets,
        };
        Some(Self {
            left: Range::new(a)?,
            right: Range::new(b)?,
            filters: [
                r.plan_term(None, q, &filter(p), true).ok()?,
                r.plan_term(None, q, &filter(local), true).ok()?,
            ],
            lookup: Some(lookup),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut base = node;
        let mut outer = None;
        if let Some(probe) = &self.lookup {
            let (prefix, scan, c) = singleton::nested(node)?;
            if !matches!(c.output, JoinOutput::PreserveLeft { .. })
                || !c.lateral
                || c.predicates.len() != 1
                || !matches!(
                    scan,
                    Node::Scan {
                        access: plan::ScanAccess::Secondary {
                            key: plan::IndexSearch::Outer { covered: true, .. },
                            ..
                        },
                        ..
                    }
                )
            {
                return None;
            }
            base = singleton::items(prefix)?.0;
            outer = Some(vec![
                probe.range.scan_path(access, scan, true, true)?,
                format!("  Output: {}", probe.field),
                format!("  Index Cond: {}", probe.condition),
            ]);
        }
        let (left, right, c) = singleton::nested(base)?;
        let verbose = self.lookup.is_some();
        if !c.predicates.is_empty()
            || c.lateral
            || c.left_nulls.is_some()
            || !matches!(
                (verbose, c.output),
                (true, JoinOutput::PreserveLeft { .. }) | (false, JoinOutput::Matches)
            )
        {
            return None;
        }
        let (driver, mut names) = scan(&self.left, access, left, verbose, &self.filters[0])?;
        let (second, _) = scan(&self.right, access, right, verbose, &self.filters[1])?;
        let second = preserved::replay(second, c.reuse)?;
        if let Some(probe) = self.lookup {
            names.push(probe.key);
            let prefix = scope::join(
                "Nested Loop Left Join",
                Some(format!("  Output: {}", names.join(", "))),
                driver,
                second,
            );
            Some(scope::join(
                "Nested Loop Left Join",
                Some(format!("  Output: {}", probe.targets)),
                prefix,
                outer?,
            ))
        } else {
            Some(scope::join("Nested Loop", None, driver, second))
        }
    }
}
