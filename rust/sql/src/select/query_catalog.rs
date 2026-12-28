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

//! Catalog adapter for query-block optimization.

use catalog::Oid;

#[derive(Clone, Copy)]
pub(super) struct QueryCatalog<'a, 'b>(pub(super) catalog::Resolver<'a, 'b>);

impl optimizer::logical_optimizer::blocks::Catalog for QueryCatalog<'_, '_> {
    type Error = error::Error;
    fn security_barrier(self, view: Oid) -> error::Result<bool> {
        Ok(self.0.security_barrier(view)?)
    }
    fn strict_join_key(self, table: Oid, only: bool, columns: &[u64]) -> error::Result<bool> {
        Ok(self.0.strict_join_key(table, only, columns)?)
    }
    fn self_join_key(
        self,
        table: Oid,
        only: bool,
        columns: &[u64],
        expressions: &[query::Expr],
    ) -> error::Result<bool> {
        Ok(self.0.self_join_key(table, only, columns, expressions)?)
    }
    fn required_attributes(self, table: Oid) -> error::Result<Vec<u64>> {
        Ok(self.0.required_attributes(table)?)
    }
    fn estimated_rows(self, table: Oid) -> error::Result<Option<f32>> {
        Ok(self.0.estimated_rows(table)?)
    }
    fn estimated_groups(self, table: Oid, column: u64) -> error::Result<Option<f32>> {
        Ok(self.0.estimated_groups(table, column)?)
    }
}
