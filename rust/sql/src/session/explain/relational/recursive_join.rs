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

//! Labels for the parameterized work-table scan of a lateral join.
use super::*;
use std::collections::BTreeMap;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    conditions: Vec<String>,
    keys: BTreeMap<u64, String>,
    cte: String,
    columns: Vec<String>,
    alias: String,
    work: String,
    filter: String,
}

fn ident(bytes: &[u8]) -> Option<String> {
    Some(quote(std::str::from_utf8(bytes).ok()?.to_owned()))
}

fn strip(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } | Node::BindOuter { input } = node {
        node = input;
    }
    node
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose {
            return None;
        }
        let [left, RangeTableEntry::Derived {
            query: child,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [source @ RangeTableEntry::CommonTable { reference, .. }] = child.relations.as_slice()
        else {
            return None;
        };
        let definition = child.common_tables.get(reference.index)?;
        let query::SetInput::Recursive(terms, None) = &definition.query.set.as_ref()?.input else {
            return None;
        };
        let [anchor, step] = terms.as_ref();
        let [entry @ RangeTableEntry::WorkingTable { .. }] = step.relations.as_slice() else {
            return None;
        };
        let columns = definition
            .columns
            .iter()
            .map(|c| ident(&c.name))
            .collect::<Option<Vec<_>>>()?;
        let (_, filter) = resolver
            .scan_terms(
                &[q],
                step,
                &step.projection.first()?.expression,
                None,
                &columns,
            )
            .ok()?;
        let cte = ident(&definition.name)?;
        let mut work = entry.visible_name().to_vec();
        if work == source.visible_name() {
            work.extend_from_slice(b"_1");
        }
        let alias = ident(source.visible_name())?;
        let mut keys = BTreeMap::new();
        for block in [anchor, step, child] {
            let mut remember = |var: query::Var, level| {
                if level == 1 {
                    if let Some(id) = var.catalog_id() {
                        let term = Expr::Column(query::ColumnRef::Column(var));
                        if let Ok(label) = resolver.plan_term(None, q, &term, true) {
                            keys.insert(id.0, label);
                        }
                    }
                }
                None
            };
            for target in &block.projection {
                target.expression.clone().substitute_columns(&mut remember);
            }
            for test in &block.filter {
                Expr::Predicate(Box::new(test.clone())).substitute_columns(&mut remember);
            }
        }
        let conditions = q
            .filter
            .iter()
            .map(|p| {
                resolver
                    .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            outer: Range::new(left)?,
            conditions,
            keys,
            cte,
            columns,
            alias,
            work: ident(&work)?,
            filter,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let node = if let Node::Aggregate {
            input, keys, sets, ..
        } = node
        {
            if !keys.is_empty() || !sets.is_empty() {
                return None;
            }
            lines.push("Aggregate".to_owned());
            strip(input)
        } else {
            node
        };
        let (node, order) = match node {
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } if !lines.is_empty() => {
                let Node::Projection {
                    expressions: plan::Projection::Expressions { items, .. },
                    ..
                } = input.as_ref()
                else {
                    return None;
                };
                (strip(input), Some((keys, items)))
            }
            _ => (node, None),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            condition,
            method: plan::JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !condition.lateral
            || !condition.predicates.is_empty()
            || !matches!(condition.output, plan::JoinOutput::Matches)
        {
            return None;
        }
        let Node::Recursive {
            input,
            predicates,
            parent_width,
            ..
        } = strip(&inner.root)
        else {
            return None;
        };
        if !matches!(strip(input), Node::OneRow) || predicates.is_empty() != self.filter.is_empty()
        {
            return None;
        }
        let outer = match outer.as_ref() {
            Node::Filter { input, predicates } if predicates.len() == self.conditions.len() => {
                input.as_ref()
            }
            node if self.conditions.is_empty() => node,
            _ => return None,
        };
        let name = self.outer.scan(access, base(outer)?, false)?;
        let mut pad = if let Some((order, projected)) = order {
            let Node::Projection {
                expressions: plan::Projection::Expressions { items, .. },
                ..
            } = &inner.root
            else {
                return None;
            };
            let mut names = Vec::new();
            for key in order {
                let plan::ProjectionItem::Forward(joined) = projected.get(key.slot.0)? else {
                    return None;
                };
                let plan::ProjectionItem::Forward(work) =
                    items.get(joined.0.checked_sub(*parent_width)?)?
                else {
                    return None;
                };
                let field = self.columns.get(work.0.checked_sub(*parent_width)?)?;
                let mut text = format!("{}.{field}", self.alias);
                if key.descending {
                    text.push_str(" DESC");
                }
                if key.nulls_first != key.descending {
                    text.push_str(if key.nulls_first {
                        " NULLS FIRST"
                    } else {
                        " NULLS LAST"
                    });
                }
                names.push(text);
            }
            lines.push("  ->  Sort".into());
            lines.push(format!("        Sort Key: {}", names.join(", ")));
            lines.push("        ->  Nested Loop".into());
            "            ".to_owned()
        } else if lines.is_empty() {
            lines.push("Nested Loop".into());
            String::new()
        } else {
            lines.push("  ->  Nested Loop".into());
            "      ".to_owned()
        };
        lines.push(format!("{pad}  ->  {name}"));
        if !self.conditions.is_empty() {
            let text = self.conditions.join(" AND ");
            let text = if self.conditions.len() > 1 {
                format!("({text})")
            } else {
                text
            };
            lines.push(format!("{pad}        Filter: {text}"));
        }
        if let InnerReuse::Memoize { column, .. } = condition.reuse {
            lines.push(format!("{pad}  ->  Memoize"));
            pad.push_str("      ");
            lines.push(format!("{pad}  Cache Key: {}", self.keys.get(&column)?));
            lines.push(format!("{pad}  Cache Mode: binary"));
        }
        let suffix = if self.alias == self.cte {
            String::new()
        } else {
            format!(" {}", self.alias)
        };
        lines.push(format!("{pad}  ->  CTE Scan on {}{suffix}", self.cte));
        lines.push(format!("{pad}        CTE {}", self.cte));
        lines.push(format!("{pad}          ->  Recursive Union"));
        lines.push(format!("{pad}                ->  Result"));
        let suffix = if self.work == self.cte {
            String::new()
        } else {
            format!(" {}", self.work)
        };
        lines.push(format!(
            "{pad}                ->  WorkTable Scan on {}{suffix}",
            self.cte
        ));
        if !self.filter.is_empty() {
            lines.push(format!(
                "{pad}                      Filter: {}",
                self.filter
            ));
        }
        Some(lines)
    }
}
