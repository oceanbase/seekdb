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
pub(crate) mod prepared;
pub(crate) mod select;
pub(crate) mod write;
mod binding;
mod join;
mod output;
mod single_table;

use crate::native_catalog::CatalogError;
use sql_codegen::ProgramError;

pub(crate) enum QueryError {
    Unsupported,
    InvalidArgument,
    UnknownColumn,
    Catalog(CatalogError),
    Program(ProgramError),
}

impl From<CatalogError> for QueryError {
    fn from(error: CatalogError) -> Self { Self::Catalog(error) }
}

impl From<ProgramError> for QueryError {
    fn from(error: ProgramError) -> Self { Self::Program(error) }
}

impl From<sql_optimizer::Unsupported> for QueryError {
    fn from(_: sql_optimizer::Unsupported) -> Self { Self::Unsupported }
}
