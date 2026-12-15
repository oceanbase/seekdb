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

use super::{Declaration, LogicalType, Repr, ValueKind};
use crate::{Builtin, Oid};

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RecordField {
    pub name: Box<str>,
    pub logical_type: LogicalType,
}

impl RecordField {
    pub fn new(name: impl Into<Box<str>>, logical_type: LogicalType) -> Self {
        Self {
            name: name.into(),
            logical_type,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldError {
    NotRecord,
    Missing,
    Ambiguous,
}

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

#[derive(Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TypeInfo {
    NamedEnum {
        oid: Oid,
        members: EnumMembers,
    },
    Record {
        fields: Box<[RecordField]>,
    },
    /// Registered in this database, with no local execution kernel.
    Opaque {
        oid: Oid,
        typmod: i32,
        collation: Oid,
    },
}

fn user_defined(oid: Oid) -> bool {
    !matches!(oid, Oid::INVALID | Oid::RECORD) && Builtin::from_oid(oid).is_none()
}

impl TypeInfo {
    pub(super) fn valid(&self) -> bool {
        match self {
            Self::NamedEnum { oid, .. } | Self::Opaque { oid, .. } => user_defined(*oid),
            Self::Record { .. } => true,
        }
    }

    pub(super) fn kind(&self) -> ValueKind {
        match self {
            Self::NamedEnum { .. } => ValueKind::NamedEnum,
            Self::Record { .. } => ValueKind::Record,
            Self::Opaque { .. } => ValueKind::Opaque,
        }
    }
}

impl LogicalType {
    fn shared(info: TypeInfo) -> Self {
        Self(Repr::shared(Declaration::Shared(info)))
    }

    pub fn type_info(&self) -> Option<&TypeInfo> {
        match self.0.definition() {
            Some(Declaration::Shared(info)) => Some(info),
            _ => None,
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

    pub fn row(types: impl IntoIterator<Item = Self>) -> Self {
        Self::record(
            types
                .into_iter()
                .enumerate()
                .map(|(i, field)| RecordField::new(format!("f{}", i + 1), field)),
        )
    }

    pub fn record(fields: impl IntoIterator<Item = RecordField>) -> Self {
        Self::shared(TypeInfo::Record {
            fields: fields.into_iter().collect(),
        })
    }

    pub fn fields(&self) -> Option<&[RecordField]> {
        match self.type_info()? {
            TypeInfo::Record { fields } => Some(fields),
            _ => None,
        }
    }

    pub fn bind_field(&self, name: &str) -> Result<(usize, &Self), FieldError> {
        let mut found = self
            .fields()
            .ok_or(FieldError::NotRecord)?
            .iter()
            .enumerate()
            .filter(|(_, field)| field.name.as_ref() == name);
        let (index, field) = found.next().ok_or(FieldError::Missing)?;
        if found.next().is_some() {
            return Err(FieldError::Ambiguous);
        }
        Ok((index, &field.logical_type))
    }
}
