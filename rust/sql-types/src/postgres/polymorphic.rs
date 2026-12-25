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

//! A polymorphic declaration has a stable pg_proc identity. Each call resolves
//! the two type families independently before building its expression.

use super::Oid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Exact,
    Compatible,
}

impl Oid {
    pub const fn family(self) -> Option<Family> {
        match self {
            Self::ANYELEMENT | Self::ANYARRAY | Self::ANYNONARRAY | Self::ANYENUM | Self::ANY_RANGE | Self::ANY_MULTIRANGE => Some(Family::Exact),
            Self::ANYCOMPATIBLE | Self::ANYCOMPATIBLEARRAY | Self::ANYCOMPATIBLENONARRAY
            | Self::ANYCOMPATIBLERANGE | Self::ANYCOMPATIBLEMULTIRANGE => Some(Family::Compatible),
            _ => None,
        }
    }

    pub fn missing_polymorphic_input(self, inputs: &[crate::SqlType]) -> Option<&'static str> {
        let family = self.family()?;
        if inputs.iter().any(|ty| match self {
            Self::ANY_RANGE | Self::ANY_MULTIRANGE => matches!(ty.oid(),Self::ANY_RANGE | Self::ANY_MULTIRANGE),
            Self::ANYCOMPATIBLERANGE | Self::ANYCOMPATIBLEMULTIRANGE =>
                matches!(ty.oid(),Self::ANYCOMPATIBLERANGE | Self::ANYCOMPATIBLEMULTIRANGE),
            _ => ty.oid().family() == Some(family),
        }) {
            return None;
        }
        Some(match self {
            Self::ANY_RANGE | Self::ANY_MULTIRANGE => "anyrange or anymultirange",
            Self::ANYCOMPATIBLERANGE | Self::ANYCOMPATIBLEMULTIRANGE => "anycompatiblerange or anycompatiblemultirange",
            _ if family == Family::Exact => "anyelement, anyarray, anynonarray, anyenum, anyrange, or anymultirange",
            _ => "anycompatible, anycompatiblearray, anycompatiblenonarray, anycompatiblerange, or anycompatiblemultirange",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FamilyTypes {
    pub element: Oid,
    pub array: Oid,
    pub range: Oid,
    pub multirange: Oid,
}

impl Default for FamilyTypes {
    fn default() -> Self {
        Self { element: Oid::INVALID, array: Oid::INVALID, range: Oid::INVALID, multirange: Oid::INVALID }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PolymorphicTypes {
    pub exact: FamilyTypes,
    pub compatible: FamilyTypes,
}

impl PolymorphicTypes {
    pub fn bind_coerced(&mut self, declared: Oid, actual: &crate::SqlType) -> bool {
        let family = match declared.family() {
            Some(Family::Exact) => &mut self.exact,
            Some(Family::Compatible) => &mut self.compatible,
            None => return true,
        };
        let actual = actual.base_type();
        let oid = actual.oid();
        let element = oid.array_element().or_else(|| actual.record_element())
            .or_else(|| actual.enum_element().map(crate::SqlType::oid));
        let resolved = match declared {
            Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY => {
                family.array = oid;
                let Some(element) = element else { return false };
                element
            }
            Oid::ANY_RANGE | Oid::ANYCOMPATIBLERANGE |
            Oid::ANY_MULTIRANGE | Oid::ANYCOMPATIBLEMULTIRANGE => {
                if let Some(types) = oid.range_family() {
                    family.range = types.range;
                    family.multirange = types.multi;
                    types.subtype
                } else if matches!(declared, Oid::ANY_RANGE | Oid::ANYCOMPATIBLERANGE) {
                    family.range = oid;
                    let Some(element) = actual.range_subtype() else { return false };
                    element
                } else {
                    family.multirange = oid;
                    return true;
                }
            }
            Oid::ANYNONARRAY | Oid::ANYCOMPATIBLENONARRAY if element.is_some() => return false,
            Oid::ANYENUM if !actual.is_named_enum() => return false,
            _ => oid,
        };
        if family.element != Oid::INVALID && family.element != resolved {
            return false;
        }
        family.element = resolved;
        true
    }

    pub fn resolve(self, declared: Oid) -> Oid {
        let types = match declared.family() {
            Some(Family::Exact) => self.exact,
            Some(Family::Compatible) => self.compatible,
            None => return declared,
        };
        match declared {
            Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY => types.array,
            Oid::ANY_RANGE | Oid::ANYCOMPATIBLERANGE => types.range,
            Oid::ANY_MULTIRANGE | Oid::ANYCOMPATIBLEMULTIRANGE => types.multirange,
            _ => types.element,
        }
    }
}
