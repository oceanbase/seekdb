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

//! Statement preparation and result adapters for the authenticated session.

pub(crate) mod ddl;
pub(crate) mod explain;
pub(crate) mod select;
pub(crate) mod write;
mod columns;

use crate::native_catalog::CatalogError;

pub(crate) type StatementError = sql_engine::StatementError<CatalogError>;

impl From<CatalogError> for StatementError {
    fn from(error: CatalogError) -> Self { Self::Catalog(error) }
}
