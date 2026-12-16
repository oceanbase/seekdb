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

//! Keep the SQL type for bound coercion alongside the shared B-tree layout.
use super::*;
use sql_types::SqlType;

#[derive(Clone)]
pub(crate) struct RecordOrder {
    pub(super) ty: SqlType,
    key: row_store::RecordKey,
}

impl RecordOrder {
    pub(crate) fn load(reader: Reader<'_>, oid: Oid) -> Result<Self> {
        Ok(Self {
            ty: SqlType::composite(oid).ok_or(Error::InvalidCatalog)?,
            key: reader.resolver().record_key(oid)?,
        })
    }

    pub(super) fn compare(&self, a: &[u8], b: &[u8]) -> Result<Ordering> {
        self.key.compare(a, b).map_err(|_| Error::InvalidCatalog)
    }
}
