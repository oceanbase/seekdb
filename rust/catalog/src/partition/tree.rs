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

/// The comparison's collation can come from either operand. IS NULL and
/// comparisons of noncollatable types have no collation requirement.
#[derive(Clone, Copy)]
pub struct RestrictionKey<'a> {
    pub expression: &'a query::Expr,
    pub collation: Option<Oid>,
}

pub type Equality<'a> = (RestrictionKey<'a>, Datum);

impl RestrictionKey<'_> {
    pub(super) fn matches(&self, map: &PartitionMap, i: usize, codec: &row_store::RowCodec) -> bool {
        if self.collation.is_some_and(|oid| oid != map.collations[i]) {
            return false;
        }
        let mut expr = self.expression;
        let ty = map.key_type(i).oid();
        if expr.sql_type().is_none_or(|input| input.oid() != ty
            && !(ty == Oid::VARCHAR && input.oid() == Oid::TEXT))
        {
            return false;
        }
        // Only look through outer relabels after checking the comparison
        // collation. Collations inside a computed key affect its value.
        while !map.sources[i].matches(expr, codec) {
            expr = match expr {
                query::Expr::Collate { value, .. } => value,
                // A common IN-list type can drop a length modifier. Never
                // bypass a cast that could truncate or pad the input.
                query::Expr::Call { function, operands, return_type, .. }
                    if matches!(ty, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)
                        && return_type.typmod() == -1 && operands.len() == 1
                        && operands[0].sql_type().is_some_and(|t| t.oid() == ty)
                        && (matches!(function, query::Function::Cast)
                            || matches!(function, query::Function::CatalogCast { cast, .. }
                                if cast.method == sql_types::postgres::routines::CastMethod::Binary))
                        => &operands[0],
                _ => return false,
            };
        }
        true
    }
}

impl PartitionMap {
    // An equality outside the key's SQL domain cannot match, even in
    // DEFAULT or in a partition with an unbounded endpoint.
    pub(super) fn equality_in_domain(&self, index: usize, value: &Datum) -> bool {
        !matches!(self.types[index], Oid::INT2 | Oid::INT4)
            || !matches!(value, Datum::Number(n) if !self.key_type(index).accepts_signed(*n))
    }

    pub(super) fn scan_range(&self, codec: &row_store::RowCodec, equal: &[Equality<'_>])
        -> Result<std::ops::Range<usize>>
    {
        let mut key = Vec::new();
        for i in 0..self.sources.len() {
            if matches!(self.orders[i], KeyOrder::Sql(_)) {
                return Ok(0..self.items.len());
            }
            let Some((_, value)) = equal.iter().find(|(test, _)| test.matches(self, i, codec))
                else { return self.prefix_range(key) };
            if !self.equality_in_domain(i, value) {
                return Ok(0..0);
            }
            key.push(value.clone());
        }
        Ok(self.route_index(&key)?.map_or(0..0, |i| i..i+1))
    }

    fn prefix_range(&self, mut lower: Vec<Datum>) -> Result<std::ops::Range<usize>> {
        // An incomplete hash key gives no routing information. A range
        // prefix can span gaps or NULL suffixes that route to DEFAULT.
        if lower.is_empty() || self.strategy != Strategy::Range || self.default.is_some() {
            return Ok(0..self.items.len());
        }
        if lower.contains(&Datum::Null) {
            return Ok(0..0);
        }
        // Sorted, disjoint partitions intersecting the open interval
        // (prefix MINVALUE, prefix MAXVALUE) form a contiguous slice.
        let mut upper = lower.clone();
        lower.resize(self.sources.len(), Datum::Min);
        upper.resize(self.sources.len(), Datum::Max);
        let mut start = 0;
        for (i, (_, bound)) in self.items.iter().enumerate() {
            let Bound::Range(from, to) = bound else { return Err(Error::InvalidCatalog) };
            if !self.compare(to, &lower)?.is_gt() {
                start = i + 1;
            } else if !self.compare(from, &upper)?.is_lt() {
                return Ok(start..i);
            }
        }
        Ok(start..self.items.len())
    }

    fn missing(&self, key: &[Datum]) -> Error {
        let values = key
            .iter()
            .zip(&self.types)
            .enumerate()
            .map(|(i, (datum, ty))| {
                let mut text = match datum {
                    Datum::Null => "null".into(),
                    Datum::Enum(member) => self.key_type(i).enum_members()
                        .and_then(|members| members.label(*member))
                        .unwrap_or_default().to_owned(),
                    Datum::Float(bits) => float_text(*bits, *ty),
                    Datum::Numeric(n) => n.to_sql_text(),
                    Datum::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    Datum::Number(n) => match *ty {
                        Oid::BOOL => if *n == 0 { "f" } else { "t" }.into(),
                        Oid::DATE => values::Temporal::Date((*n).try_into().ok())
                            .iso_text()
                            .unwrap_or_default(),
                        Oid::TIMESTAMP => {
                            sql_types::postgres::DateStyle::Iso.timestamp(*n, None).unwrap_or_default()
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
            relation: self.relation_oid,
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
        stored: bool,
    ) -> error::Result<&'a Relation> {
        let mut branch = 0;
        loop {
            let node = tree.get(branch).ok_or(Error::InvalidCatalog)?;
            let key = node.map.key(row, stored)?;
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
        filters: &[ScanBranch<'_>], virtuals: query::VirtualColumns,
        earlier: Option<Reader<'_>>,
    ) -> Result<Relation> {
        let root = (!only).then(|| self.partition_children(class, &schema, false)).transpose()?;
        let codec = row_store::RowCodec::new(schema).map_err(|_| Error::InvalidCatalog)?;
        let mut seen = BTreeSet::from([class.oid]);
        let mut leaves = Vec::new();
        let mut pending = Vec::new();
        if let Some((map, children)) = root {
            map.scan_children(&codec, children, &filters.iter().collect::<Vec<_>>(), &mut pending)?;
        }
        while let Some((child, active)) = pending.pop() {
            if child.relkind == "p" {
                if !seen.insert(child.oid) { return Err(Error::InvalidCatalog); }
                let schema = self.column_schema(&child)?;
                let (mut map, children) = self.partition_children(&child, &schema, false)?;
                map.use_root_layout(&codec, &schema)?;
                map.scan_children(&codec, children, &active, &mut pending)?;
            } else {
                let ns = self.require::<Namespace>(child.relnamespace)?;
                let mut leaf = self.cached_relation(&child, || self.open(&child))?
                    .in_schema(&ns.nspname)
                    .under_parent(&codec)?;
                if let Some(view) = earlier { leaf.restrict_scan_indexes(view)?; }
                leaves.push(leaf);
            }
        }
        Relation::parent(class, codec, None, leaves, (Default::default(), virtuals))
    }

    pub(crate) fn open_parent(self, class: &Class) -> Result<Relation> {
        self.open_parent_with(class, |_, _| Ok(()))
    }

    pub(crate) fn open_parent_with(
        self, class: &Class, mut prepare: impl FnMut(&Class, &mut Relation) -> Result<()>,
    ) -> Result<Relation> {
        let schema = self.column_schema(class)?;
        let root = self.partition_children(class, &schema, false)?;
        let defaults = crate::relation::Defaults::load(class.oid, &schema, self)?;
        let codec = row_store::RowCodec::new(schema)
            .map_err(|_| Error::InvalidCatalog)?;
        // Traverse siblings in bound order and finish each subtree before
        // visiting its next sibling, just as a partitioned scan does.
        let mut routing = vec![Dispatch { map: root.0, targets: Vec::new() }];
        let mut leaves = Vec::new();
        let mut seen = BTreeSet::from([class.oid]);
        let mut pending = vec![(0usize, root.1.into_iter())];
        while let Some((branch, children)) = pending.last_mut() {
            let Some(child) = children.next() else {
                pending.pop();
                continue;
            };
            if child.relkind == "p" {
                if !seen.insert(child.oid) { return Err(Error::InvalidCatalog); }
                let schema = self.column_schema(&child)?;
                let (mut map, children) = self.partition_children(&child, &schema, false)?;
                map.use_root_layout(&codec, &schema)?;
                let id = routing.len();
                routing[*branch].targets.push(Target::Branch(id));
                routing.push(Dispatch { map, targets: Vec::new() });
                pending.push((id, children.into_iter()));
            } else {
                let ns = self.require::<Namespace>(child.relnamespace)?;
                let mut leaf = self.cached_relation(&child, || self.open(&child))?
                    .in_schema(&ns.nspname)
                    .under_parent(&codec)?;
                prepare(&child, &mut leaf)?;
                routing[*branch].targets.push(Target::Leaf(leaves.len()));
                leaves.push(leaf);
            }
        }
        Relation::parent(class, codec, Some(routing), leaves, defaults)
    }
}
