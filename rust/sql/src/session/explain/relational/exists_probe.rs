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

//! Correlated EXISTS inside a disjunction. Preserve the logical column
//! labels, then determine subplan strategy and access from each physical scan.
use super::{
    plan, quote, Access, Expr, Node, Predicate, Query, Range, RangeTableEntry, ScanAccess,
};
use plan::{ExistsStrategy, IndexSearch, ProbeKind};
use sql_types::postgres::identifier::unique;
use std::collections::BTreeSet;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    outer_key: String,
    inner_key: String,
    outer_first: bool,
    alternatives: Vec<Option<String>>,
    restrictions: Vec<String>,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose || !q.order.is_empty() || q.grouping.is_some() || q.limit.is_some() {
            return None;
        }
        let [source] = q.relations.as_slice() else {
            return None;
        };
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [target] = child.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = child.filter.as_slice()
        else {
            return None;
        };
        if operator.operation() != Some(query::Comparison::Eq) {
            return None;
        }
        let (Expr::OuterColumn { levels: 1, value }, local @ Expr::Column(_), outer_first) =
            (if matches!(left, Expr::OuterColumn { .. }) {
                (left, right, true)
            } else {
                (right, left, false)
            })
        else {
            return None;
        };
        let outer_key = resolver
            .plan_term(None, q, &Expr::Column(value.clone()), false)
            .ok()?;
        let inner_key = resolver.plan_term(Some(q), child, local, false).ok()?;
        let mut alternatives = Vec::new();
        let mut restrictions = Vec::new();
        for p in &q.filter {
            if let Predicate::Logical {
                operator: query::LogicalOperator::Or,
                operands,
            } = p
            {
                if !alternatives.is_empty() {
                    return None;
                }
                for expr in operands {
                    if matches!(expr,Expr::Predicate(test) if matches!(&**test,Predicate::Exists{negated:false,..}))
                    {
                        alternatives.push(None);
                    } else {
                        alternatives.push(Some(resolver.plan_term(None, q, expr, false).ok()?));
                    }
                }
            } else {
                restrictions.push(super::predicate_label(resolver, q, p, false)?);
            }
        }
        if alternatives.iter().filter(|t| t.is_none()).count() != 1 {
            return None;
        }
        Some(Self {
            outer: Range::new(source)?,
            inner: Range::new(target)?,
            outer_key,
            inner_key,
            outer_first,
            alternatives,
            restrictions,
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        if let Node::Aggregate {
            input, keys, sets, ..
        } = node
        {
            if !keys.is_empty() || !sets.is_empty() {
                return None;
            }
            lines.push("Aggregate".to_string());
            node = input;
        }
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        let mut names = BTreeSet::new();
        let alias = unique(&self.outer.alias, &mut names);
        let depth = usize::from(!lines.is_empty());
        if let Node::Append { children } = node {
            lines.push(format!("{}Append", prefix(depth)));
            let aliases: Vec<_> = children
                .iter()
                .map(|_| unique(&self.outer.alias, &mut names))
                .collect();
            for (branch, alias) in children.iter().zip(aliases) {
                self.branch(access, branch, depth + 1, alias, &mut names, &mut lines)?;
            }
        } else {
            self.branch(access, node, depth, alias, &mut names, &mut lines)?;
        }
        Some(lines)
    }

    fn branch(
        &self,
        access: &Access<'_>,
        node: &Node,
        depth: usize,
        alias: String,
        names: &mut BTreeSet<String>,
        lines: &mut Vec<String>,
    ) -> Option<()> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 + self.restrictions.len() {
            return None;
        }
        let Node::ScalarApply {
            outer: scan,
            probes,
        } = &**input
        else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        let Node::Scan {
            table,
            access: path,
        } = &**scan
        else {
            return None;
        };
        let Node::Scan {
            table: inner,
            access: probe_access,
        } = &probe.input
        else {
            return None;
        };
        let hash = match (&probe.kind, probe_access) {
            (
                ProbeKind::IntegerExists {
                    strategy: ExistsStrategy::HashInner,
                    ..
                },
                _,
            ) => true,
            (
                ProbeKind::IntegerExists {
                    strategy: ExistsStrategy::Rescan,
                    ..
                },
                ScanAccess::Table(_),
            )
            | (
                ProbeKind::Exists,
                ScanAccess::Secondary {
                    key: IndexSearch::Outer { .. },
                    ..
                },
            ) => false,
            _ => return None,
        };
        let outer = Range {
            alias,
            schema: self.outer.schema.clone(),
        };
        let pad = "      ".repeat(depth);
        let bitmap = if let ScanAccess::Secondary {
            index,
            key: IndexSearch::Tuple(t),
        } = path
        {
            let [restriction] = self.restrictions.as_slice() else {
                return None;
            };
            if !t.bitmap {
                lines.push(format!(
                    "{}{}",
                    prefix(depth),
                    outer.scan_path(access, scan, false, true)?
                ));
                lines.push(format!("{pad}  Index Cond: {restriction}"));
                None
            } else {
                let binding = access.binding(table).ok()?;
                let (_, leaf) = binding.leaves().next()?;
                let idx = leaf.indexes().iter().find(|i| i.oid == *index)?;
                let name = quote(String::from_utf8(idx.name.clone()).ok()?);
                lines.push(format!(
                    "{}Bitmap Heap Scan on {}",
                    prefix(depth),
                    outer.relation(access, table, false)?
                ));
                lines.push(format!("{pad}  Recheck Cond: {}", self.restrictions[0]));
                Some(name)
            }
        } else {
            lines.push(format!(
                "{}{}",
                prefix(depth),
                outer.path(access, scan, false)?
            ));
            None
        };
        let plan = if hash { "exists_to_any_1" } else { "exists_1" };
        let test = if hash {
            format!("(ANY ({} = (hashed SubPlan {plan}).col1))", self.outer_key)
        } else {
            format!("EXISTS(SubPlan {plan})")
        };
        let parts = self
            .alternatives
            .iter()
            .map(|e| e.as_deref().unwrap_or(&test))
            .collect::<Vec<_>>();
        let mut conditions = vec![format!("({})", parts.join(" OR "))];
        if matches!(path, ScanAccess::Table(_)) {
            conditions.extend(self.restrictions.iter().cloned());
        }
        let filter = if conditions.len() == 1 {
            conditions.pop()?
        } else {
            format!("({})", conditions.join(" AND "))
        };
        lines.push(format!("{pad}  Filter: {filter}"));
        if let Some(name) = bitmap {
            lines.push(format!("{pad}  ->  Bitmap Index Scan on {name}"));
            lines.push(format!("{pad}        Index Cond: {}", self.restrictions[0]));
        }
        lines.push(format!("{pad}  SubPlan {plan}"));
        let parent = format!("{}.{}", quote(outer.alias), self.outer_key);
        let binding = access.binding(inner).ok()?;
        let alias = unique(&self.inner.alias, names);
        let indent = format!("{pad}  ");
        if binding.leaves().count() > 1 {
            if !matches!(probe_access, ScanAccess::Table(_)) {
                return None;
            }
            lines.push(format!("{indent}  ->  Append"));
            for (_, leaf) in binding.leaves() {
                let alias = quote(unique(&self.inner.alias, names));
                lines.push(format!(
                    "{indent}        ->  Seq Scan on {} {alias}",
                    quote(leaf.name.clone())
                ));
                if !hash {
                    let (a, b) = if self.outer_first {
                        (&parent, &self.inner_key)
                    } else {
                        (&self.inner_key, &parent)
                    };
                    lines.push(format!("{indent}              Filter: ({a} = {b})"));
                }
            }
        } else {
            let range = Range {
                alias,
                schema: self.inner.schema.clone(),
            };
            lines.push(format!(
                "{indent}  ->  {}",
                range.path(access, &probe.input, false)?
            ));
            if !hash {
                let condition = if matches!(probe_access, ScanAccess::Table(_)) {
                    "Filter"
                } else {
                    "Index Cond"
                };
                lines.push(format!(
                    "{indent}        {condition}: ({} = {parent})",
                    self.inner_key
                ));
            }
        }
        Some(())
    }
}

fn prefix(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}  ->  ", "      ".repeat(depth - 1))
    }
}
