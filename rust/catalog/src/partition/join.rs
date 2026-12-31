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

//! Form independent join inputs from corresponding subtrees. A missing
//! subpartition equality keeps all descendants together at that level.
use super::*;
use std::collections::BTreeMap;
mod overlap;

pub enum JoinRestriction<'a> {
    Values(RestrictionKey<'a>, Vec<Datum>),
    Intervals(&'a query::Expr, Vec<(i64, i64)>),
}

impl JoinRestriction<'_> {
    fn select(
        &self,
        map: &PartitionMap,
        table: &Relation,
        active: &mut [bool],
    ) -> Result<()> {
        match self {
            Self::Values(key, values) => {
                if matches!(map.orders[0], super::KeyOrder::Sql(_)) || !key.matches(map, 0, table.codec()) {
                    return Ok(());
                }
                let mut possible = vec![false; active.len()];
                for value in values {
                    if let Some(i) = map.route_index(std::slice::from_ref(value))? {
                        possible[i] = true;
                    }
                }
                for (keep, hit) in active.iter_mut().zip(possible) {
                    *keep &= hit;
                }
            }
            Self::Intervals(expr, ranges) => {
                if !map.sources[0].matches(expr, table.codec())
                    || expr.sql_type().is_none_or(|ty| ty.oid() != map.types[0])
                {
                    return Ok(());
                }
                for (keep, (_, bound)) in active.iter_mut().zip(&map.items) {
                    if let Bound::Range(lower, upper) = bound {
                        *keep &= ranges.iter().any(|&(lo, hi)| {
                            !matches!(lower.as_slice(),[Datum::Number(n)] if *n>hi)
                                && !matches!(upper.as_slice(),[Datum::Number(n)] if *n<=lo)
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

struct Tree {
    leaves: Vec<usize>,
    branch: Option<(PartitionMap, Vec<Tree>)>,
}

impl Tree {
    fn load(
        reader: Reader<'_>,
        table: &Relation,
        class: &Class,
        leaves: &BTreeMap<Oid, usize>,
        filters: &[Equality<'_>],
        choices: &[JoinRestriction<'_>],
        depth: usize,
    ) -> Result<Option<Self>> {
        if depth > 64 {
            return Ok(None);
        }
        if class.relkind != "p" {
            return Ok(leaves.get(&class.oid).map(|&i| Self {
                leaves: vec![i],
                branch: None,
            }));
        }
        let schema = reader.column_schema(class)?;
        let (mut map, children) = reader.partition_children(class, &schema, false)?;
        if depth != 0 {
            map.use_root_layout(table.codec(), &schema)?;
        }
        let selected = map.scan_range(table.codec(), filters)?;
        let mut active = vec![true; children.len()];
        if let [KeyOrder::Native] = map.orders.as_slice() {
            for choice in choices {
                choice.select(&map, table, &mut active)?;
            }
        }
        let mut nodes = Vec::with_capacity(children.len());
        let mut slots = vec![];
        for (i, child) in children.iter().enumerate() {
            if !selected.contains(&i) || !active[i] {
                nodes.push(Self {
                    leaves: vec![],
                    branch: None,
                });
                continue;
            }
            let Some(node) = Self::load(reader, table, child, leaves, filters, choices, depth + 1)?
            else {
                return Ok(None);
            };
            slots.extend_from_slice(&node.leaves);
            nodes.push(node);
        }
        Ok(Some(Self {
            leaves: slots,
            branch: Some((map, nodes)),
        }))
    }

    fn split(
        &self,
        other: &Self,
        keys: &[[usize; 2]],
        groups: &mut Vec<[Vec<usize>; 2]>,
        bounds: Option<query::PartitionJoinBounds>,
    ) -> Result<bool> {
        let (Some((a, l)), Some((b, r))) = (&self.branch, &other.branch) else {
            return Ok(false);
        };
        if a.strategy != b.strategy
            || a.types != b.types
            || a.sources.iter().zip(&b.sources).any(|(x, y)| {
                !matches!((x,y),
                (keys::Source::Slot(i),keys::Source::Slot(j)) if keys.contains(&[*i,*j]))
            })
            || !a
                .orders
                .iter()
                .chain(&b.orders)
                .all(|o| matches!(o, KeyOrder::Native))
        {
            return Ok(false);
        }
        let pairs = if a
            .items
            .iter()
            .map(|x| &x.1)
            .eq(b.items.iter().map(|x| &x.1))
        {
            (0..l.len()).map(|i| [i, i]).collect()
        } else if let Some(bounds) = bounds {
            let Some(pairs) = overlap::pairs(a, b, bounds, [l, r])? else {
                // A leaf with two partners cannot be repeated without
                // duplicating unmatched rows. Keep this subtree intact.
                if self.leaves.is_empty() || other.leaves.is_empty() {
                    return Ok(false);
                }
                groups.push([self.leaves.clone(), other.leaves.clone()]);
                return Ok(true);
            };
            pairs
        } else {
            return Ok(false);
        };
        if pairs
            .iter()
            .any(|&[i, j]| l[i].leaves.is_empty() != r[j].leaves.is_empty())
        {
            return Ok(false);
        }
        for [i, j] in pairs {
            let (x, y) = (&l[i], &r[j]);
            if !x.leaves.is_empty() && !x.split(y, keys, groups, bounds)? {
                groups.push([x.leaves.clone(), y.leaves.clone()]);
            }
        }
        Ok(true)
    }
}

impl Reader<'_> {
    pub(crate) fn scan_subtrees(
        self,
        table: &Relation,
        filters: &[Equality<'_>],
    ) -> Result<Option<Vec<usize>>> {
        let slots = table
            .leaves()
            .iter()
            .enumerate()
            .map(|(i, t)| (t.oid(), i))
            .collect();
        Ok(Tree::load(
            self,
            table,
            &self.require::<Class>(table.oid())?,
            &slots,
            filters,
            &[],
            0,
        )?
        .map(|t| t.leaves))
    }

    /// Each returned set is independent of all other groups. Stop at
    /// the first branch whose routing keys are not fixed by GROUP BY.
    pub(crate) fn grouping_partitions(self, table: &Relation, keys: &[query::Expr]) -> Result<Vec<Vec<usize>>> {
        fn visit(node: Tree, table: &Relation, keys: &[query::Expr], result: &mut Vec<Vec<usize>>) {
            if let Some((map, children)) = node.branch {
                if map.sources.iter().all(|s| keys.iter().any(|k| s.matches(k, table.codec())))
                    && map.orders.iter().all(|o| matches!(o,KeyOrder::Native)) {
                    for child in children { visit(child, table, keys, result) }
                    return;
                }
            }
            if !node.leaves.is_empty() { result.push(node.leaves); }
        }
        let slots = table.leaves().iter().enumerate().map(|(i, t)| (t.oid(), i)).collect();
        let mut result = vec![];
        if let Some(tree) = Tree::load(self, table, &self.require::<Class>(table.oid())?, &slots, &[], &[], 0)? {
            visit(tree, table, keys, &mut result);
        }
        Ok(result)
    }

    pub(crate) fn join_subtrees(
        self,
        tables: [&Relation; 2],
        keys: &[[usize; 2]],
        filters: [&[Equality<'_>]; 2],
        choices: [&[JoinRestriction<'_>]; 2],
        bounds: Option<query::PartitionJoinBounds>,
    ) -> Result<Vec<[Vec<usize>; 2]>> {
        let tree = |i: usize| -> Result<_> {
            let t = tables[i];
            let slots = t
                .leaves()
                .iter()
                .enumerate()
                .map(|(i, t)| (t.oid(), i))
                .collect();
            Tree::load(
                self,
                t,
                &self.require::<Class>(t.oid())?,
                &slots,
                filters[i],
                choices[i],
                0,
            )
        };
        let mut groups = Vec::new();
        if let (Some(a), Some(b)) = (tree(0)?, tree(1)?) {
            // Keep the existing flat paths for identical one-level maps.
            let unequal = matches!((&a.branch,&b.branch),(Some((x,_)),Some((y,_)))
                if !x.items.iter().map(|v|&v.1).eq(y.items.iter().map(|v|&v.1)));
            let nested = [&a, &b].iter().any(|t| {
                t.branch
                    .as_ref()
                    .is_some_and(|(_, children)| children.iter().any(|c| c.branch.is_some()))
            });
            if nested || unequal && bounds.is_some() {
                a.split(&b, keys, &mut groups, bounds)?;
            }
        }
        Ok(groups)
    }
}
