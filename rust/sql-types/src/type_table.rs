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

use crate::LogicalType;

/// A reference to a complete declaration in a plan's type table.
/// Only built-in handles can be resolved across plans.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct TypeHandle(u32);

const BUILTINS: &[LogicalType] = &[
    LogicalType::NULL,
    LogicalType::BIGINT,
    LogicalType::INTEGER,
    LogicalType::SMALLINT,
    LogicalType::TINYINT,
    LogicalType::MEDIUMINT,
    LogicalType::UNSIGNED_BIGINT,
    LogicalType::UNSIGNED_INTEGER,
    LogicalType::UNSIGNED_SMALLINT,
    LogicalType::UNSIGNED_TINYINT,
    LogicalType::UNSIGNED_MEDIUMINT,
];

#[derive(Debug, Default)]
pub struct TypeTable {
    declarations: Vec<LogicalType>,
}

impl TypeTable {
    pub fn intern(&mut self, logical_type: LogicalType) -> Option<TypeHandle> {
        if let Some(i) = BUILTINS.iter().position(|t| *t == logical_type) {
            return Some(TypeHandle(i as u32));
        }
        let index = self
            .declarations
            .iter()
            .position(|t| *t == logical_type)
            .unwrap_or(self.declarations.len());
        let id = u32::try_from(BUILTINS.len().checked_add(index)?).ok()?;
        if index == self.declarations.len() {
            self.declarations.push(logical_type);
        }
        Some(TypeHandle(id))
    }

    pub fn get(&self, id: TypeHandle) -> Option<LogicalType> {
        let i = id.0 as usize;
        BUILTINS
            .get(i)
            .or_else(|| self.declarations.get(i.checked_sub(BUILTINS.len())?))
            .copied()
    }
}
