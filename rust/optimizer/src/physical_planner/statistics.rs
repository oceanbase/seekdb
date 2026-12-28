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

//! Read-only facts used to compare alternatives on the statement snapshot.
use super::join;
use crate::Unsupported;
use query::RelationRef;

pub trait Statistics {
    type Error: From<Unsupported>;

    fn count_star_equivalent(&self) -> Result<bool, Self::Error>;
    fn analyzed_rows(&self, table: &RelationRef<'_>) -> Result<Option<f32>, Self::Error>;
    fn join_search(&self) -> Option<join::Search>;
    fn security_barrier(&self, view: sql_types::Oid) -> Result<bool, Self::Error>;
    fn has_probe_index(
        &self,
        table: sql_types::Oid,
        column: &query::Var,
    ) -> Result<bool, Self::Error>;
    fn scalar_selectivity(
        &self,
        table: &RelationRef<'_>,
        via: Option<sql_types::Oid>,
        operator: sql_types::Oid,
        expression: &query::Expr,
        limit: i64,
    ) -> Result<Option<f64>, Self::Error>;
    fn constant_integer(&self, expression: &query::Expr) -> Option<i64>;

    fn estimated_groups(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
}
