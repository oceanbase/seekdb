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
use crate::Oid;

/// Entries are in pg_enum.enumsortorder order. Persist entries only.
/// The two indexes borrow no storage outside this definition.
#[derive(Debug, Eq, PartialEq, Hash, serde::Deserialize)]
#[serde(try_from = "Vec<(Oid, Box<str>)>")]
pub struct EnumMembers {
    entries: Box<[(Oid, Box<str>)]>,
    #[serde(skip)]
    by_oid: Box<[usize]>,
    #[serde(skip)]
    by_name: Box<[usize]>,
}

impl TryFrom<Vec<(Oid, Box<str>)>> for EnumMembers {
    type Error = &'static str;

    fn try_from(entries: Vec<(Oid, Box<str>)>) -> Result<Self, Self::Error> {
        if entries
            .iter()
            .any(|(oid, label)| *oid == Oid::INVALID || label.len() >= 64 || label.contains('\0'))
        {
            return Err("invalid enum member");
        }
        let mut by_oid: Box<[_]> = (0..entries.len()).collect();
        let mut by_name = by_oid.clone();
        by_oid.sort_unstable_by_key(|&i| entries[i].0);
        by_name.sort_unstable_by(|&a, &b| entries[a].1.cmp(&entries[b].1));
        if by_oid
            .windows(2)
            .any(|pair| entries[pair[0]].0 == entries[pair[1]].0)
            || by_name
                .windows(2)
                .any(|pair| entries[pair[0]].1 == entries[pair[1]].1)
        {
            return Err("duplicate enum member");
        }
        Ok(Self {
            entries: entries.into(),
            by_oid,
            by_name,
        })
    }
}

impl serde::Serialize for EnumMembers {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl EnumMembers {
    /// Heap retained by this definition, excluding the enclosing Arc.
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.entries)
            + std::mem::size_of_val(&*self.by_oid)
            + std::mem::size_of_val(&*self.by_name)
            + self
                .entries
                .iter()
                .map(|(_, label)| label.len())
                .sum::<usize>()
    }

    pub fn entries(&self) -> &[(Oid, Box<str>)] {
        &self.entries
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
    Range { oid: Oid, subtype: Oid },
    Composite {
        oid: Oid,
    },
    EnumArray { oid: Oid, element: SqlType },
    RecordArray {
        oid: Oid,
        element: Oid,
    },
    Domain {
        oid: Oid,
        base: SqlType,
        native_size: Option<i16>,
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

    pub fn type_info(&self) -> Option<&TypeInfo> {
        self.0.definition()
    }

    pub fn range(oid: Oid, subtype: Oid) -> Option<Self> {
        (user_defined(oid) && subtype != Oid::INVALID && oid != subtype)
            .then(|| Self::shared(TypeInfo::Range { oid, subtype }))
    }

    pub fn range_subtype(&self) -> Option<Oid> {
        match self.type_info() {
            Some(TypeInfo::Range { subtype, .. }) => Some(*subtype),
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

    pub fn composite(oid: Oid) -> Option<Self> {
        user_defined(oid).then(|| Self::shared(TypeInfo::Composite { oid }))
    }

    pub fn is_composite(&self) -> bool {
        matches!(self.type_info(), Some(TypeInfo::Composite { .. }))
    }

    pub fn enum_array(oid: Oid, element: SqlType) -> Option<Self> {
        (user_defined(oid) && element.is_named_enum() && oid != element.oid())
            .then(|| Self::shared(TypeInfo::EnumArray { oid, element }))
    }

    pub fn enum_element(&self) -> Option<&SqlType> {
        match self.type_info()? {
            TypeInfo::EnumArray { element, .. } => Some(element),
            _ => None,
        }
    }

    /// An enum array stores member identities, independent of label changes.
    pub fn enum_array_text(&self, stored: &str) -> Option<String> {
        let members = self.enum_element()?.enum_members()?;
        let mut array = crate::postgres::Array::parse(stored, Oid::TEXT_ARRAY)?;
        for item in array.elements.iter_mut().flatten() {
            *item = members.label(Oid(item.parse().ok()?))?.to_owned();
        }
        Some(array.to_string())
    }

    pub fn record_array(oid: Oid, element: Oid) -> Option<Self> {
        (user_defined(oid) && user_defined(element) && oid != element)
            .then(|| Self::shared(TypeInfo::RecordArray { oid, element }))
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
                TypeInfo::Composite { .. } | TypeInfo::RecordArray { .. } | TypeInfo::EnumArray { .. } | TypeInfo::Opaque { .. }
            ));
        (user_defined(oid) && oid != base.oid() && valid_base)
            .then(|| Self::shared(TypeInfo::Domain { oid, base, native_size: None }))
    }

    // Native datums use the bytea storage codec but retain their own wire identity.
    pub fn native_fixed(oid: Oid, size: i16) -> Option<Self> {
        (user_defined(oid) && size > 0).then(|| Self::shared(TypeInfo::Domain {
            oid,
            base: Self::varbinary(size as u32),
            native_size: Some(size),
        }))
    }

    pub fn native_size(&self) -> Option<i16> {
        match self.type_info() {
            Some(TypeInfo::Domain { native_size, .. }) => *native_size,
            _ => None,
        }
    }

    pub fn is_domain(&self) -> bool {
        matches!(self.type_info(), Some(TypeInfo::Domain { .. }))
    }

    pub fn base_type(&self) -> &Self {
        match self.type_info() {
            Some(TypeInfo::Domain { base, .. }) => base,
            _ => self,
        }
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
        if !user_defined(oid) {
            return None;
        }
        let entries: Vec<_> = members
            .into_iter()
            .map(|(id, s)| (id, s.into_boxed_str()))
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
