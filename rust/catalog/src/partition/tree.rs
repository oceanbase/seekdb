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

//! Each partitioned relation owns one routing decision. Its targets index
//! either another decision or the flat list of physical scan descriptors.
//! All keys address the original input row, even for reordered attachments.
use super::*;
use std::collections::BTreeSet;

pub(crate) struct Dispatch {
    map: PartitionMap,
    targets: Vec<Target>,
}

enum Target {
    Branch(usize),
    Leaf(usize),
}

impl PartitionMap {
    // An incomplete proof must keep every child, including DEFAULT.
    fn scan_range(&self, codec: &row_store::RowCodec, equal: &[(&query::Expr, Datum)])
        -> Result<std::ops::Range<usize>>
    {
        let mut key = Vec::new();
        for (i, source) in self.sources.iter().enumerate() {
            if matches!(self.orders[i], KeyOrder::Sql(_)) {
                return Ok(0..self.items.len());
            }
            let Some((_, value)) = equal.iter().find(|(expr, _)|
                expr.sql_type().is_some_and(|ty| ty.oid() == self.key_type(i).oid())
                    && source.matches(expr, codec)) else { return Ok(0..self.items.len()) };
            key.push(value.clone());
        }
        Ok(self.route_index(&key)?.map_or(0..0, |i| i..i+1))
    }

    fn missing(&self, key: &[Datum]) -> Error {
        let values = key
            .iter()
            .zip(&self.types)
            .map(|(datum, ty)| {
                let mut text = match datum {
                    Datum::Null => "null".into(),
                    Datum::Numeric(n) => n.to_sql_text(),
                    Datum::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    Datum::Number(n) => match *ty {
                        Oid::BOOL => if *n == 0 { "f" } else { "t" }.into(),
                        Oid::DATE => values::Temporal::Date((*n).try_into().ok())
                            .iso_text()
                            .unwrap_or_default(),
                        Oid::TIMESTAMP => {
                            values::Temporal::DateTime(Some(*n)).iso_text().unwrap_or_default()
                        }
                        _ => n.to_string(),
                    },
                    Datum::Min | Datum::Max => unreachable!("bound sentinel in a tuple"),
                };
                if text.len() > 64 {
                    text.truncate(text.floor_char_boundary(64));
                    text.push_str("...");
                }
                text
            })
            .collect::<Vec<_>>()
            .join(", ");
        Error::NoPartition {
            table: self.relation.clone(),
            key: self.key_label.clone(),
            values,
        }
    }
}

impl Dispatch {
    pub(crate) fn route<'a>(
        tree: &[Self],
        leaves: &'a [Relation],
        row: &[ScalarValue],
    ) -> error::Result<&'a Relation> {
        let mut branch = 0;
        loop {
            let node = tree.get(branch).ok_or(Error::InvalidCatalog)?;
            let key = node.map.key(row)?;
            let index = node
                .map
                .route_index(&key)?
                .ok_or_else(|| node.map.missing(&key))?;
            match node.targets[index] {
                Target::Branch(i) => branch = i,
                Target::Leaf(i) => return Ok(&leaves[i]),
            }
        }
    }
}

impl Reader<'_> {
    /// Immediate parent first. The same path supplies lock order, direct
    /// writes, catalog introspection and membership cycle checks.
    pub(crate) fn partition_parents(self, class: &Class) -> Result<Vec<Class>> {
        let mut parents = Vec::new();
        let mut id = class.oid;
        let mut member = class.relispartition != 0;
        while member {
            let edge = self.partition_link(id)?;
            id = edge.inhparent;
            if edge.inhseqno != 1
                || id == class.oid
                || parents.iter().any(|p: &Class| p.oid == id)
            {
                return Err(Error::InvalidCatalog);
            }
            let parent = self.require::<Class>(id)?;
            if !matches!(parent.relkind.as_str(), "p" | "I") {
                return Err(Error::InvalidCatalog);
            }
            member = parent.relispartition != 0;
            parents.push(parent);
        }
        Ok(parents)
    }

    pub(crate) fn ancestor_maps(
        self,
        class: &Class,
        codec: &row_store::RowCodec,
    ) -> Result<Vec<(Oid, PartitionMap)>> {
        let mut child = class.oid;
        let mut constraints = Vec::new();
        for parent in self.partition_parents(class)? {
            let schema = self.column_schema(&parent)?;
            let map = self
                .partition_map(&parent, &schema)?
                .constrain_leaf(&schema, codec)?;
            constraints.push((child, map));
            child = parent.oid;
        }
        constraints.reverse();
        Ok(constraints)
    }

    /// A read needs only the qualifying leaves. Never construct write dispatches
    /// or open a child descriptor before its parent bound has been checked.
    pub(crate) fn open_partition_scan(
        self, class: &Class, schema: VersionedColumns, only: bool,
        equal: &[(&query::Expr, Datum)], virtuals: query::VirtualColumns,
    ) -> Result<Relation> {
        let mut pending = std::collections::VecDeque::new();
        if !only {
            pending.push_back(self.partition_children(class, &schema, false)?);
        }
        let codec = row_store::RowCodec::new(schema).map_err(|_| Error::InvalidCatalog)?;
        let mut seen = BTreeSet::from([class.oid]);
        let mut leaves = Vec::new();
        while let Some((map, children)) = pending.pop_front() {
            for index in map.scan_range(&codec, equal)? {
                let child = children.get(index).ok_or(Error::InvalidCatalog)?;
                if child.relkind == "p" {
                    if !seen.insert(child.oid) { return Err(Error::InvalidCatalog); }
                    let schema = self.column_schema(child)?;
                    let (mut map, children) = self.partition_children(child, &schema, false)?;
                    map.use_root_layout(&codec, &schema)?;
                    pending.push_back((map, children));
                } else {
                    let ns = self.require::<Namespace>(child.relnamespace)?;
                    let leaf = self.cached_relation(child, || self.open(child))?
                        .in_schema(&ns.nspname)
                        .under_parent(&codec)?;
                    leaves.push(leaf);
                }
            }
        }
        Relation::parent(class, codec, None, leaves, (Default::default(), virtuals))
    }

    pub(crate) fn open_parent(self, class: &Class) -> Result<Relation> {
        let schema = self.column_schema(class)?;
        let root = self.partition_children(class, &schema, false)?;
        let defaults = crate::relation::Defaults::load(class.oid, &schema, self)?;
        let codec = row_store::RowCodec::new(schema)
            .map_err(|_| Error::InvalidCatalog)?;
        let mut routing = Vec::new();
        let mut leaves = Vec::new();
        let mut seen = BTreeSet::from([class.oid]);
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some((map, children)) = queue.pop_front() {
            let mut targets = Vec::with_capacity(children.len());
            for child in children {
                if child.relkind == "p" {
                    if !seen.insert(child.oid) {
                        return Err(Error::InvalidCatalog);
                    }
                    let schema = self.column_schema(&child)?;
                    let (mut next, children) = self.partition_children(&child, &schema, false)?;
                    next.use_root_layout(&codec, &schema)?;
                    targets.push(Target::Branch(routing.len() + 1 + queue.len()));
                    queue.push_back((next, children));
                } else {
                    let ns = self.require::<Namespace>(child.relnamespace)?;
                    let leaf = self
                        .cached_relation(&child, || self.open(&child))?
                        .in_schema(&ns.nspname)
                        .under_parent(&codec)?;
                    targets.push(Target::Leaf(leaves.len()));
                    leaves.push(leaf);
                }
            }
            routing.push(Dispatch { map, targets });
        }
        Relation::parent(class, codec, Some(routing), leaves, defaults)
    }
}
