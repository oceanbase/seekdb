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

use crate::{FloatingWidth, IntegerType, IntegerWidth, SqlType};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalType {
    Null,
    I64,
    U64,
    F32,
    F64,
    Decimal,
    Temporal,
    Bytes,
    EnumSet,
}

impl SqlType {
    pub fn physical_type(self) -> PhysicalType {
        match self {
            Self::Null => PhysicalType::Null,
            Self::Integer(IntegerType::Signed(_)) => PhysicalType::I64,
            Self::Integer(IntegerType::Unsigned(_)) | Self::Bit(_) => PhysicalType::U64,
            Self::Floating(f) => match f.width {
                FloatingWidth::Single => PhysicalType::F32,
                FloatingWidth::Double => PhysicalType::F64,
            },
            Self::Temporal(_) => PhysicalType::Temporal,
            Self::Decimal(_) => PhysicalType::Decimal,
            Self::EnumSet(_) | Self::EnumSetInner(..) => PhysicalType::EnumSet,
            Self::Varchar(_)
            | Self::Varbinary(_)
            | Self::Char(_)
            | Self::Binary(_)
            | Self::Text(_)
            | Self::Blob(_)
            | Self::Json
            | Self::Geometry => PhysicalType::Bytes,
        }
    }
}

/// A reference to a complete declaration in a plan's type table.
/// Only built-in handles can be resolved across plans.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct TypeHandle(u32);

const BUILTINS: &[SqlType] = &[
    SqlType::Null,
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits32)),
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16)),
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits8)),
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits24)),
    SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64)),
    SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits32)),
    SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits16)),
    SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits8)),
    SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits24)),
];

#[derive(Debug, Default)]
pub struct TypeTable {
    declarations: Vec<SqlType>,
}

impl TypeTable {
    pub fn intern(&mut self, ty: SqlType) -> Option<TypeHandle> {
        if let Some(i) = BUILTINS.iter().position(|t| *t == ty) {
            return Some(TypeHandle(i as u32));
        }
        let index = self
            .declarations
            .iter()
            .position(|t| *t == ty)
            .unwrap_or(self.declarations.len());
        let id = u32::try_from(BUILTINS.len().checked_add(index)?).ok()?;
        if index == self.declarations.len() {
            self.declarations.push(ty);
        }
        Some(TypeHandle(id))
    }

    pub fn get(&self, id: TypeHandle) -> Option<SqlType> {
        let i = id.0 as usize;
        BUILTINS
            .get(i)
            .or_else(|| self.declarations.get(i.checked_sub(BUILTINS.len())?))
            .copied()
    }
}
