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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JoinMethods {
    pub partitionwise: bool,
    pub nested_loop: bool,
    pub hash: bool,
    pub merge: bool,
}

impl Default for JoinMethods {
    fn default() -> Self {
        Self {
            partitionwise: false,
            nested_loop: true,
            hash: true,
            merge: true,
        }
    }
}

pub trait Statistics: super::scan::AccessCatalog<AccessError=Self::Error> {
    type Error: From<Unsupported> + From<crate::logical_optimizer::scopes::UnsupportedFullJoin>;
    /// Opaque statement-snapshot inputs. Neither scan handles nor indexes
    /// need to be cloneable or part of a logical operator.
    type Bindings;
    /// Move the requested initializer subset, or the remaining main inputs.
    fn take_bindings(&mut self, instances: Option<Vec<usize>>) -> Result<Self::Bindings, Self::Error>;
    type ScopeCatalog: crate::logical_optimizer::scopes::Catalog<Error = Self::Error>;

    fn aggregate(
        &self,
        function: query::ProcedureRef,
    ) -> Result<sql_types::postgres::routines::AggregateDefinition, Self::Error>;
    fn scope_catalog(&self) -> Self::ScopeCatalog;
    fn collapse_limits(&self) -> (usize, usize);

    fn hashable_group_column(&self, column: &sql_types::SqlType) -> bool;
    fn hashable_record(&self, _: sql_types::Oid) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn incremental_sort_enabled(&self)->bool{true}
    fn eager_aggregate_enabled(&self) -> bool { true }
    fn partition_aggregation_enabled(&self)->bool {false}
    fn aggregate_leaves(&self,_:&crate::ScanBinding<'_>)->Result<Vec<(usize,f32)>,Self::Error>{Ok(vec![])}
    fn partition_combine(&self,_:query::ProcedureRef,_:usize)->Result<bool,Self::Error>{Ok(false)}
    fn partition_groups(&mut self,_:&crate::ScanBinding<'_>,_:&[query::Expr])
        ->Result<Option<super::aggregate::partition::Groups>,Self::Error>{Ok(None)}
    fn hash_aggregation_enabled(&self) -> bool {
        true
    }
    fn memoize_enabled(&self) -> bool {
        true
    }
    fn sort_enabled(&self) -> bool {
        true
    }

    fn comparison_function(
        &self,
        _oid: sql_types::Oid,
    ) -> Result<Option<std::sync::Arc<query::SqlFunction>>, Self::Error> {
        Ok(None)
    }
    fn function_source(&self, _: &query::SqlFunction) -> Option<crate::logical_optimizer::FunctionSource> {
        None
    }
    fn count_star_equivalent(&self) -> Result<bool, Self::Error>;
    fn analyzed_rows(&self, table: &RelationRef<'_>) -> Result<Option<f32>, Self::Error>;
    fn base_scan(&self, source: &RelationRef<'_>) -> Option<super::scan::BaseScan>;
    fn custom_integer(&self,index:usize)->Option<i64>;
    fn sample_parameters(&self) -> bool {
        false
    }
    fn equality_sample(
        &self,
        _: &RelationRef<'_>,
        _: &super::scan::prepared::Equality,
        _: &std::collections::BTreeSet<u64>,
    ) -> Result<Option<super::scan::prepared::Estimate>, Self::Error> {
        Ok(None)
    }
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
    /// Scalar evaluation supplied by the SQL layer for this planning invocation.
    fn evaluator(&self) -> &dyn crate::ExpressionEvaluator;

    fn nonnull_fraction(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn foreign_join(
        &self,
        _: &RelationRef<'_>,
        _: &RelationRef<'_>,
        _: &[(u64, u64)],
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }

    fn estimated_join_keys(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn estimated_groups(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn routine_support(&self, _oid: sql_types::Oid) -> Result<sql_types::Oid, Self::Error> {
        Ok(sql_types::Oid::INVALID)
    }

    fn presorted_aggregate_enabled(&self) -> bool {
        true
    }

    fn join_methods(&self) -> JoinMethods {
        JoinMethods::default()
    }
    fn strict_join_columns(&self, _: &RelationRef<'_>, _: &[u64]) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn strict_join_key(&self, _: &RelationRef<'_>, _: u64) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn grouping_key(
        &self,
        _: &RelationRef<'_>,
        _: &[u64],
    ) -> Result<Option<Vec<u64>>, Self::Error> {
        Ok(None)
    }
    fn estimated_payload(&self, _: &RelationRef<'_>) -> Result<i64, Self::Error> {
        Ok(0)
    }
    /// A non-null marker for a real row, even if all user columns are NULL.
    fn row_witness(&self,source:&crate::ScanBinding<'_>)->Result<Option<(u64,sql_types::SqlType)>,Self::Error>;
    fn scan_width(&self, _: &RelationRef<'_>) -> Option<usize> {
        None
    }
    fn product_rows(&self, table: &RelationRef<'_>) -> Result<Option<f32>, Self::Error> {
        self.estimated_rows(table)
    }
    fn estimated_rows(&self, _: &RelationRef<'_>) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn work_mem_bytes(&self) -> Option<usize> {
        None
    }
    fn join_buffer_bytes(&self) -> usize;
}
