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

//! Bind selected paths to authorized storage handles and input layouts.
//! Cost estimates and method settings belong to the optimizer.

use super::builder::PlanBuildError;
use optimizer::Unsupported;
use physical_plan::{Inner, Operator};
use query::{RelationIndex, RelationRef};
use physical_expr::InputSlot;

#[derive(Clone, Default)]
pub struct ColumnOrigin {
    pub schema: Vec<u8>,
    pub alias: Vec<u8>,
    pub table: Vec<u8>,
    /// Single signed integer usable by integer access paths.
    pub primary_key: Option<u64>,
    /// Complete storage key in declared order, including hidden locators.
    pub row_key: Vec<(u64, sql_types::SqlType)>,
}

pub struct OrderedIndex<I> {
    pub storage: I,
    pub positions: Vec<usize>,
    pub fetch_heap: bool,
}

pub enum ColumnOrigins {
    SingleTable(ColumnOrigin),
    Relations(Vec<ColumnOrigin>),
}

impl ColumnOrigins {
    pub fn get(&self, relation: Option<RelationIndex>) -> Option<&ColumnOrigin> {
        match self {
            Self::SingleTable(origin) => Some(origin),
            Self::Relations(origins) => relation.and_then(|RelationIndex(id)| origins.get(id)),
        }
    }
}

pub struct ScanTable<T> {
    pub columns: Vec<catalog_types::Column>,
    pub handle: T,
    pub slots: Vec<u64>,
    pub origin: ColumnOrigin,
    pub ordinary: bool,
}

/// Independent cursor bindings for the three sides of a self join
/// within one range partition, in ascending partition order.
pub struct JoinPartition<T, I> {
    pub keys: T,
    pub left: T,
    pub right: T,
    pub key_index: I,
    pub left_index: I,
    pub right_index: I,
    pub rows: f32,
}

pub use optimizer::physical_planner::aggregate::partition::PartitionParallelism;

pub use optimizer::physical_planner::scan::ParallelScan;

/// Record the origin of a projected target. Layout identity and the destination slot
/// identify the output even when several calls share a transition.
pub enum TargetOrigin {
    Window(Option<Vec<u8>>),
    Aggregate {
        filter: Option<InputSlot>,
        star: bool,
        order: Option<Vec<physical_plan::SortKey>>,
    },
}

pub type TargetObserver = std::rc::Rc<
    dyn Fn(&std::sync::Arc<sql_types::RowLayout>, InputSlot, sql_types::Oid, TargetOrigin),
>;

/// Metadata lookups borrow the statement snapshot. Taking or discarding
/// a table consumes its previously authorized binding exactly once.
pub trait PlanCatalog {
    type Error: From<Unsupported> + From<PlanBuildError> + From<super::InvalidPlan>;
    type Bindings;
    fn input_width(&self,source:&RelationRef<'_>)->Option<usize>;
    fn has_binding(&self,source:&optimizer::ScanBinding<'_>)->bool;
    fn discard(&mut self, source: &optimizer::ScanBinding<'_>) -> Result<(), Self::Error>;
    fn retain_probe_layouts(&self) -> bool {
        false
    }
    fn target_observer(&self) -> Option<TargetObserver> {
        None
    }

    fn observe_work_table(
        &mut self,
        _key: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _work: &optimizer::WorkTable<'_>,
        _columns: &[query::TargetEntry<'_>],
    ) {
    }

    fn observe_function(
        &mut self,
        _function: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _argument: &query::Expr,
        _alias: &[u8],
        _columns: &[Vec<u8>],
    ) {
    }

    fn rebind_function(
        &mut self,
        _old: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _new: &std::sync::Arc<physical_expr::PhysicalExpr>,
    ) {
    }

    /// Report the completed block after all its subplans.
    fn observe_root(&mut self, _replaced_aggregate: bool) {}

    /// Associate saved statement labels with this exact gate, after all
    /// initialization plans and child gates have been bound.
    fn observe_rejection(
        &mut self,
        gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        input: &Operator<Self::Table, Self::Index>,
    );

    /// A false gate can replace an entire physical join, leaving only its layout.
    fn observe_empty_join(
        &mut self,
        _gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _input: &Operator<Self::Table, Self::Index>,
        _lateral: Option<&physical_plan::Projection>,
    ) {
    }

    /// The inline input is still identifiable here, before the parent
    /// projection consumes it. Ordinary planning retains no extra state.
    fn observe_inline(
        &mut self,
        _origin: &ColumnOrigin,
        _input: &Inner<Self::Table, Self::Index>,
        _columns: &[query::TargetEntry<'_>],
        _aliases: &[std::borrow::Cow<'_, [u8]>],
    ) {
    }
    fn scan_slot(&self, _: &RelationRef<'_>, _: u64) -> Option<usize> {
        None
    }
    /// Input slots before projection, including hidden attributes.
    fn scan_layout(&self, _: &RelationRef<'_>) -> Option<Vec<sql_types::ColumnDesc>> {
        None
    }
    /// Recover the parent only for a complete ordered set of leaf scans.
    fn complete_parent(
        &self,
        _leaves: &[&Self::Table],
    ) -> Result<Option<Self::Table>, Self::Error> {
        Ok(None)
    }
    fn bind_groups(&mut self,table:&Self::Table,instance:usize)
        ->Result<Vec<Vec<(Self::Table,f32)>>,Self::Error>;
    /// Record the parent of a bound partition for EXPLAIN.
    fn observe_leaf(&self, parent:&Self::Table, leaf:&Self::Table);
    fn observe_write_partitions(&mut self, parent:&Self::Table, leaves:&[Self::Table]) -> Result<(), Self::Error>;
    fn bind_probe(&self,table:&Self::Table)->Result<Self::Table,Self::Error>;
    fn bind_leaf(&self,table:&Self::Table,position:usize)->Result<Self::Table,Self::Error>;
    type Table;
    type Index;
    fn install_bindings(&mut self,bindings:Self::Bindings)->Result<(),Self::Error>;
    fn finish_bindings(&self)->Result<(),Self::Error>;

    fn function_type(&self, oid: sql_types::Oid) -> Result<sql_types::SqlType, Self::Error>;
    fn aggregate_definition(&self,function:query::ProcedureRef)
        ->Result<sql_types::postgres::routines::AggregateDefinition,Self::Error>;
    fn user_aggregate(
        &self,
        _oid: sql_types::Oid,
        _inputs: &[sql_types::SqlType],
        _moving: bool,
    ) -> Result<std::sync::Arc<physical_plan::Transition>, Self::Error> {
        Err(Unsupported.into())
    }
    fn take_table(
        &mut self,
        source: &optimizer::ScanBinding<'_>,
        filter: &[query::Predicate],
    ) -> Result<ScanTable<Self::Table>, Self::Error>;
    fn bind_index(&self, table: &Self::Table, oid: sql_types::Oid) -> Result<Self::Index, Self::Error>;
    fn require_base(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
}
