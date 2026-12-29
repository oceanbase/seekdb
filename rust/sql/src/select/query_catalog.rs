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

impl optimizer::query_optimizer::Catalog for QueryCatalog<'_, '_> {
    type Error = error::Error;
    fn security_barrier(self, view: Oid) -> error::Result<bool> {
        Ok(self.0.security_barrier(view)?)
    }
    fn count_star_equivalent(self) -> error::Result<bool> {
        use sql_types::postgres::builtins::procedure as proc;
        let input = self.0.aggregate(proc::COUNT_ANY)?;
        let star = self.0.aggregate(proc::COUNT_STAR)?;
        Ok(
            self.0.routine_support(proc::COUNT_ANY)? == proc::INT8INC_SUPPORT
                && input.transition == proc::INT8INC_ANY
                && star.transition == proc::INT8INC
                && input.initial_value == star.initial_value
                && input.final_function == star.final_function,
        )
    }
    fn repeatable_scan(self, table: Oid, only: bool) -> error::Result<bool> {
        Ok(self.0.repeatable_scan(table, only)?)
    }
    fn has_row_security(self, table: Oid) -> error::Result<bool> {
        Ok(self.0.has_row_security(table)?)
    }
    fn strict_join_key(self, table: Oid, only: bool, columns: &[u64]) -> error::Result<bool> {
        Ok(self.0.strict_join_key(table, only, columns)?)
    }
    fn grouping_key(self, table: Oid, only: bool, columns: &[u64]) -> error::Result<Option<Vec<u64>>> {
        Ok(self.0.grouping_key(table, only, columns)?)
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
    fn read_required_attributes(self, table: Oid, only: bool) -> error::Result<Vec<u64>> {
        Ok(self.0.read_required_attributes(table, only)?)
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
