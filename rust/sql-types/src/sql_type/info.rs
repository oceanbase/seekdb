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

//! Definitions shared by declarations within a catalog snapshot.
//! The catalog owns database isolation and invalidation, not the type.

use super::{SqlType, Repr};
use crate::{postgres::range::RangeOrder, Oid};

/// Entries are in pg_enum.enumsortorder order. Persist the immutable
/// creation sequence too, so altering the type can never change existing
/// ordered keys, even if pg_enum renumbers every sort position.
#[derive(Debug, Eq, PartialEq, Hash, serde::Deserialize)]
#[serde(try_from = "Vec<(Oid, Box<str>, u64)>")]
pub struct EnumMembers {
    entries: Box<[(Oid, Box<str>)]>,
    created: Box<[u64]>,
    order: Box<[Box<[u8]>]>,
    #[serde(skip)]
    by_oid: Box<[usize]>,
    #[serde(skip)]
    by_name: Box<[usize]>,
}

impl TryFrom<Vec<(Oid, Box<str>, u64)>> for EnumMembers {
    type Error = &'static str;

    fn try_from(input: Vec<(Oid, Box<str>, u64)>) -> Result<Self, Self::Error> {
        let (entries, created): (Vec<_>, Vec<_>) = input.into_iter()
            .map(|(id, label, sequence)| ((id, label), sequence)).unzip();
        let order = enum_order(&created).ok_or("invalid enum creation sequence")?;
        if entries
            .iter()
            .any(|(oid, label)| *oid == Oid::INVALID || label.len() >= 64 || label.contains('\0'))
        {
            return Err("invalid enum member");
        }
        let by_oid = member_index(&entries, false)?;
        let by_name = member_index(&entries, true)?;
        Ok(Self {
            entries: entries.into(),
            created: created.into(),
            order,
            by_oid,
            by_name,
        })
    }
}

// Both lookup indexes address the same immutable member sequence.
fn member_index(entries: &[(Oid, Box<str>)], by_name: bool) -> Result<Box<[usize]>, &'static str> {
    let mut indices: Box<[_]> = (0..entries.len()).collect();
    let compare = |&a: &usize, &b: &usize| {
        if by_name {
            entries[a].1.cmp(&entries[b].1)
        } else {
            entries[a].0.cmp(&entries[b].0)
        }
    };
    indices.sort_unstable_by(compare);
    if indices.windows(2).any(|pair| compare(&pair[0], &pair[1]).is_eq()) {
        return Err("duplicate enum member");
    }
    Ok(indices)
}

/// Replay insertions against the final relative order. Each insertion
/// sees exactly the neighbors it saw at creation, independently of names,
/// OID allocation and floating point sort positions.
fn enum_order(created: &[u64]) -> Option<Box<[Box<[u8]>]>> {
    use std::collections::BTreeMap;
    let mut sequence = vec![None; created.len()];
    for (rank, &number) in created.iter().enumerate() {
        let index = usize::try_from(number.checked_sub(1)?).ok()?;
        if sequence.get_mut(index)?.replace(rank).is_some() { return None; }
    }
    let mut keys = BTreeMap::<usize, Box<[u8]>>::new();
    for (i, rank) in sequence.into_iter().enumerate() {
        let rank = rank?;
        let left = keys.range(..rank).next_back();
        let right = keys.range(rank..).next();
        let order = match (left, right) {
            (Some((_, a)), Some((_, b))) => between(a, b),
            _ => {
                // Leave both ends open for inexpensive appends and prepends.
                let offset = i32::try_from(i).ok()?;
                let position = if left.is_none() { -offset } else { offset };
                let mut bytes = (position ^ i32::MIN).to_be_bytes().to_vec();
                bytes.push(128);
                bytes.into_boxed_slice()
            }
        };
        keys.insert(rank, order);
    }
    Some(keys.into_values().collect())
}

/// Treat bytes as base-256 fractions, padded with zeros. Results always
/// end in a nonzero digit, so lexicographic order agrees with this order.
fn between(a: &[u8], b: &[u8]) -> Box<[u8]> {
    let mut bytes = Vec::new();
    let mut bounded = true;
    for i in 0.. {
        let low = u16::from(a.get(i).copied().unwrap_or(0));
        let high = if bounded { u16::from(b[i]) } else { 256 };
        if low + 1 < high {
            bytes.push(((low + high) / 2) as u8);
            break;
        }
        bytes.push(low as u8);
        bounded &= low == high;
    }
    bytes.into_boxed_slice()
}

impl serde::Serialize for EnumMembers {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.entries.iter().zip(self.created.iter())
            .map(|((id, name), created)| (id, name, created)))
    }
}

impl EnumMembers {
    /// Heap retained by this definition, excluding the enclosing Arc.
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.entries)
            + std::mem::size_of_val(&*self.created)
            + std::mem::size_of_val(&*self.order)
            + self.order.iter().map(|key| key.len()).sum::<usize>()
            + std::mem::size_of_val(&*self.by_oid)
            + std::mem::size_of_val(&*self.by_name)
            + self
                .entries
                .iter()
                .map(|(_, label)| label.len())
                .sum::<usize>()
    }

    /// Convert an array of member identities to its current labels, preserving
    /// dimensions and distinguishing SQL NULL from the label "NULL".
    pub fn render_array(&self, array: &mut crate::postgres::Array) -> Option<()> {
        for item in array.elements.iter_mut().flatten() {
            *item = self.label(Oid(item.parse().ok()?))?.to_owned();
        }
        Some(())
    }

    pub fn entries(&self) -> &[(Oid, Box<str>)] {
        &self.entries
    }

    pub fn order_key(&self, oid: Oid) -> Option<&[u8]> {
        Some(&self.order[self.rank(oid)?])
    }

    pub fn by_order_key(&self, key: &[u8]) -> Option<Oid> {
        let rank = self.order.binary_search_by(|bytes| bytes.as_ref().cmp(key)).ok()?;
        Some(self.entries[rank].0)
    }

    pub fn rank(&self, oid: Oid) -> Option<usize> {
        let pos = self
            .by_oid
            .binary_search_by_key(&oid, |&i| self.entries[i].0)
            .ok()?;
        Some(self.by_oid[pos])
    }

    pub fn label(&self, oid: Oid) -> Option<&str> {
        Some(&self.entries[self.rank(oid)?].1)
    }

    pub fn oid(&self, label: &str) -> Option<Oid> {
        let pos = self
            .by_name
            .binary_search_by(|&i| self.entries[i].1.as_ref().cmp(label))
            .ok()?;
        Some(self.entries[self.by_name[pos]].0)
    }
}

#[derive(Debug, Eq, PartialEq, Hash)]
pub enum TypeInfo {
    AnonymousRecord(Vec<(String, SqlType)>),
    Range { oid: Oid, subtype: Oid, order: RangeOrder, owner: Option<Oid> },
    Composite {
        oid: Oid,
    },
    EnumArray { oid: Oid, element: SqlType },
    RecordArray {
        oid: Oid,
        element: Oid,
        domain_array: Option<Oid>,
    },
    Domain {
        oid: Oid,
        base: SqlType,
    },
    NamedEnum {
        oid: Oid,
        members: EnumMembers,
    },
    /// Registered in this database, with no local execution kernel.
    Opaque {
        oid: Oid,
        typmod: i32,
        collation: Oid,
    },
}

pub(super) fn user_defined(oid: Oid) -> bool {
    !matches!(oid, Oid::INVALID | Oid::RECORD) && !oid.is_builtin()
}

impl SqlType {
    pub(super) fn shared(info: TypeInfo) -> Self {
        Self(Repr::shared(info))
    }

    #[inline]
    pub fn type_info(&self) -> Option<&TypeInfo> {
        self.0.definition()
    }

    pub fn resolved_range(oid: Oid, subtype: Oid, order: RangeOrder, owner: Option<Oid>) -> Option<Self> {
        (user_defined(oid) && subtype != Oid::INVALID && oid != subtype
            && owner.is_none_or(|range| user_defined(range) && range != oid))
            .then(|| Self::shared(TypeInfo::Range { oid, subtype, order, owner }))
    }

    /// The range type of a multirange, as resolved from pg_range.
    pub fn multirange_owner(&self) -> Option<Oid> {
        match self.type_info() {
            Some(TypeInfo::Range { owner, .. }) => *owner,
            _ => self.oid().range_family().filter(|f| f.multi == self.oid()).map(|f| f.range),
        }
    }

    pub fn range_order(&self) -> Option<RangeOrder> {
        match self.type_info() {
            Some(TypeInfo::Range { order, .. }) => Some(order.clone()),
            _ => self.oid().range_family().map(|family| family.subtype.into()),
        }
    }

    pub fn range_subtype(&self) -> Option<Oid> {
        match self.type_info() {
            Some(TypeInfo::Range { subtype, .. }) => Some(*subtype),
            _ if self.oid().is_range() => self.oid().range_family().map(|f| f.subtype),
            _ => None,
        }
    }

    /// A row produced by a subquery has no pg_class identity. Keep its
    /// ordered names with the types so consumers can resolve (row).field.
    pub fn anonymous_record(fields: Vec<(String, SqlType)>) -> Option<Self> {
        fields.iter().all(|(name, ty)| !name.as_bytes().contains(&0) && ty.supports_value())
            .then(|| Self::shared(TypeInfo::AnonymousRecord(fields)))
    }

    pub fn record_fields(&self) -> Option<&[(String, SqlType)]> {
        match self.type_info() {
            Some(TypeInfo::AnonymousRecord(fields)) => Some(fields),
            _ => None,
        }
    }

    /// Heap storage for a runtime record descriptor. Count a nested layout
    /// shared by multiple fields only once within a retained record.
    pub fn record_heap_bytes(&self) -> usize {
        use std::collections::HashSet;

        fn charge(ty: &SqlType, seen: &mut HashSet<*const TypeInfo>) -> usize {
            let Some(TypeInfo::AnonymousRecord(fields)) = ty.type_info() else {
                return 0;
            };
            let entries = fields.capacity().saturating_mul(size_of::<(String, SqlType)>());
            fields.iter().fold(Repr::SHARED_BYTES.saturating_add(entries), |bytes, (name, field)| {
                let bytes = bytes.saturating_add(name.capacity());
                // Flat rows need no auxiliary allocation.
                match field.type_info() {
                    Some(info @ TypeInfo::AnonymousRecord(_)) if seen.insert(std::ptr::from_ref(info)) => {
                        bytes.saturating_add(charge(field, seen))
                    }
                    _ => bytes,
                }
            })
        }

        charge(self, &mut HashSet::new())
    }

    pub fn composite(oid: Oid) -> Option<Self> {
        user_defined(oid).then(|| Self::shared(TypeInfo::Composite { oid }))
    }

    pub fn is_composite(&self) -> bool {
        matches!(self.type_info(), Some(TypeInfo::Composite { .. }))
    }

    pub fn enum_array(oid: Oid, element: SqlType) -> Option<Self> {
        (user_defined(oid) && element.base_type().is_named_enum()
            && oid != element.oid() && oid != element.base_type().oid())
            .then(|| Self::shared(TypeInfo::EnumArray { oid, element }))
    }

    pub fn enum_element(&self) -> Option<&SqlType> {
        match self.type_info()? {
            TypeInfo::EnumArray { element, .. } => Some(element),
            _ => None,
        }
    }

    /// Keep the declared element for type resolution and its underlying
    /// enum for member IDs, ordering and output.
    pub fn enum_array_members(&self) -> Option<&EnumMembers> {
        self.enum_element()?.base_type().enum_members()
    }

    /// An enum array stores member identities, independent of label changes.
    pub fn enum_array_text(&self, stored: &str) -> Option<String> {
        let members = self.enum_array_members()?;
        let mut array = crate::postgres::Array::parse(stored, Oid::TEXT_ARRAY)?;
        members.render_array(&mut array)?;
        Some(array.to_string())
    }

    pub fn record_array(oid: Oid, element: Oid) -> Option<Self> {
        Self::named_array(oid, element, None)
    }

    /// Arrays of domains have a named element OID like arrays of records.
    /// Keep the underlying builtin array for comparison without replacing
    /// the declared element used for casts, constraint checks and output.
    pub fn named_array(oid: Oid, element: Oid, domain_array: Option<Oid>) -> Option<Self> {
        (user_defined(oid) && user_defined(element) && oid != element
            && domain_array.is_none_or(|array| array.is_true_array()))
            .then(|| Self::shared(TypeInfo::RecordArray { oid, element, domain_array }))
    }

    pub fn domain_array_storage(&self) -> Option<Oid> {
        match self.type_info() {
            Some(TypeInfo::RecordArray { domain_array, .. }) => *domain_array,
            _ => None,
        }
    }

    /// Select the calendar formatter without changing the declared type or its input rules.
    pub fn text_output_oid(&self) -> Oid {
        let base = self.base_type();
        if let Some(TypeInfo::Range { order: RangeOrder::Scalar(subtype), owner, .. }) = base.type_info() {
            if !subtype.is_calendar_scalar() { return base.oid(); }
            if let Some(family) = crate::postgres::range::BUILTINS.iter().find(|f| f.subtype == *subtype) {
                return if owner.is_some() { family.multi } else { family.range };
            }
        }
        base.domain_array_storage()
            .filter(|oid| oid.is_calendar_range_or_array())
            .unwrap_or(base.oid())
    }

    /// Builtin element type used by scalar comparisons, including arrays of domains.
    pub fn array_storage_element(&self) -> Option<Oid> {
        let base = self.base_type();
        base.domain_array_storage().unwrap_or(base.oid()).array_element()
    }

    /// The SQL element identity, independent of the array's physical storage.
    /// OID vectors also expose an element, but are not multidimensional arrays.
    pub fn array_element_oid(&self) -> Option<Oid> {
        self.oid().array_element()
            .or_else(|| self.record_element())
            .or_else(|| self.enum_element().map(Self::oid))
    }

    pub fn record_element(&self) -> Option<Oid> {
        match self.type_info() {
            Some(TypeInfo::RecordArray { element, .. }) => Some(*element),
            _ => None,
        }
    }

    pub fn domain(oid: Oid, base: Self) -> Option<Self> {
        // A domain may name an array without a local value codec. Keep
        // its base identity for catalog lookup and dependency tracking.
        let valid_base = base.builtin().is_some() || base.is_named_enum()
            || matches!(base.type_info(), Some(
                TypeInfo::Composite { .. } | TypeInfo::RecordArray { .. } | TypeInfo::EnumArray { .. } | TypeInfo::Opaque { .. } | TypeInfo::Range { .. }
            ));
        (user_defined(oid) && oid != base.oid() && valid_base)
            .then(|| Self::shared(TypeInfo::Domain { oid, base }))
    }

    pub fn is_domain(&self) -> bool {
        matches!(self.type_info(), Some(TypeInfo::Domain { .. }))
    }

    #[inline]
    pub fn base_type(&self) -> &Self {
        match self.type_info() {
            Some(TypeInfo::Domain { base, .. }) => base,
            _ => self,
        }
    }

    /// The declaration is known, but there is no local value codec.
    pub fn is_opaque(&self) -> bool {
        matches!(self.type_info(), Some(TypeInfo::Opaque { .. }))
    }

    pub fn opaque(oid: Oid, typmod: i32, collation: Oid) -> Option<Self> {
        user_defined(oid).then(|| {
            Self::shared(TypeInfo::Opaque {
                oid,
                typmod,
                collation,
            })
        })
    }

    /// The caller provides the members sorted by their catalog order key.
    pub fn named_enum(oid: Oid, members: impl IntoIterator<Item = (Oid, String)>) -> Option<Self> {
        Self::ordered_enum(oid, members.into_iter().enumerate()
            .map(|(i, (id, name))| (id, name, i as u64 + 1)))
    }

    /// Catalog order and creation order are independent. Creation numbers
    /// start at one and are unique within this enum.
    pub fn ordered_enum(oid: Oid, members: impl IntoIterator<Item = (Oid, String, u64)>) -> Option<Self> {
        if !user_defined(oid) {
            return None;
        }
        let entries: Vec<_> = members
            .into_iter()
            .map(|(id, s, created)| (id, s.into_boxed_str(), created))
            .collect();
        Some(Self::shared(TypeInfo::NamedEnum {
            oid,
            members: entries.try_into().ok()?,
        }))
    }

    /// Heap retained when the catalog caches a named enum declaration.
    pub fn named_enum_heap_bytes(&self) -> Option<usize> {
        Some(Repr::SHARED_BYTES + self.enum_members()?.heap_bytes())
    }

    pub fn enum_members(&self) -> Option<&EnumMembers> {
        match self.type_info()? {
            TypeInfo::NamedEnum { members, .. } => Some(members),
            _ => None,
        }
    }
}
