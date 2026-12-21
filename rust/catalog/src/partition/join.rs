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
        filters: &[(&query::Expr, Datum)],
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
        let mut nodes = Vec::with_capacity(children.len());
        let mut slots = vec![];
        for (i, child) in children.iter().enumerate() {
            if !selected.contains(&i) {
                nodes.push(Self {
                    leaves: vec![],
                    branch: None,
                });
                continue;
            }
            let Some(node) = Self::load(reader, table, child, leaves, filters, depth + 1)? else {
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

    fn split(&self, other: &Self, keys: &[[usize; 2]], groups: &mut Vec<[Vec<usize>; 2]>) -> bool {
        let (Some((a, l)), Some((b, r))) = (&self.branch, &other.branch) else {
            return false;
        };
        if a.strategy != b.strategy
            || a.types != b.types
            || !a
                .items
                .iter()
                .map(|x| &x.1)
                .eq(b.items.iter().map(|x| &x.1))
            || a.sources.iter().zip(&b.sources).any(|(x, y)| {
                !matches!((x,y),
                (keys::Source::Slot(i),keys::Source::Slot(j)) if keys.contains(&[*i,*j]))
            })
            || !a
                .orders
                .iter()
                .chain(&b.orders)
                .all(|o| matches!(o, KeyOrder::Native))
            || l.iter()
                .zip(r)
                .any(|(x, y)| x.leaves.is_empty() != y.leaves.is_empty())
        {
            return false;
        }
        for (x, y) in l.iter().zip(r) {
            if !x.leaves.is_empty() && !x.split(y, keys, groups) {
                groups.push([x.leaves.clone(), y.leaves.clone()]);
            }
        }
        true
    }
}

impl Reader<'_> {
    pub(crate) fn scan_subtrees(
        self,
        table: &Relation,
        filters: &[(&query::Expr, Datum)],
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
            0,
        )?
        .map(|t| t.leaves))
    }

    pub(crate) fn join_subtrees(
        self,
        tables: [&Relation; 2],
        keys: &[[usize; 2]],
        filters: [&[(&query::Expr, Datum)]; 2],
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
                0,
            )
        };
        let mut groups = Vec::new();
        if let (Some(a), Some(b)) = (tree(0)?, tree(1)?) {
            // The flat path already handles ordinary one-level partitioning.
            if [&a, &b].iter().any(|t| {
                t.branch
                    .as_ref()
                    .is_some_and(|(_, children)| children.iter().any(|c| c.branch.is_some()))
            }) {
                a.split(&b, keys, &mut groups);
            }
        }
        Ok(groups)
    }
}
