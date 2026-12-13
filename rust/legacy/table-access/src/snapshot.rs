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

//! A version cutoff shared by all reads in a SQL catalog view.

use crate::{catalog::committed_schema_version, read_transaction, ReadStatement, Result};

#[derive(Clone, Copy)]
pub struct CatalogSnapshot {
    version: i64,
}

impl CatalogSnapshot {
    pub fn capture(statement: &ReadStatement<'_>) -> Result<Self> {
        Ok(Self { version: committed_schema_version(statement)? })
    }

    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn read<T>(&self, work: impl FnOnce(&ReadStatement<'_>, i64) -> Result<T>) -> Result<T> {
        read_transaction(|statement| work(statement, self.version))
    }
}
