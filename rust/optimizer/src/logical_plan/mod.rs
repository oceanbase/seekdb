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

//! Build the relational tree and preserve range identities across query scopes.

mod nodes;
mod source;
use source::source;
pub(crate) use source::visit_scoped_expressions;
pub(crate) mod join;
pub use nodes::{JoinScope, LogicalOperator, RecursiveAnchor, RowLimit, RowProbe, ScalarProbe, SetBranchExecution,
    SubqueryTest, Unsupported, WorkTable};
pub(crate) mod cte;
pub use cte::prune_scalar_outputs;
mod grouping;
pub(crate) use grouping::needs_row;
mod existence;
pub mod fixed_exists;
mod joined_exists;
mod witness;
mod constant_join;
mod collapse;
pub(crate) use collapse::collapse_from;
mod singleton;

mod builder;
pub use builder::{build, key_output, single_scope};
pub(crate) use builder::{final_outputs, row_limit};
use builder::{build_block, simple_exists_projection, simple_subquery};

/// Own the relational tree and the authorized inputs that became unused
/// during CTE localization. The latter must still be accounted for once.
pub struct LogicalPlan<'sql> {
    pub(crate) scan_cost: Option<f64>,
    pub(crate) startup: Vec<query::Expr>,
    pub(crate) empty: bool,
    pub(crate) root: LogicalOperator<'sql>,
    pub(crate) discarded: Vec<query::RelationRef<'sql>>,
}

impl<'sql> LogicalPlan<'sql> {
    pub fn root(&self) -> &LogicalOperator<'sql> {
        &self.root
    }

    /// The root can produce no rows. Keep its output and bindings for
    /// result description, authorization and EXPLAIN.
    pub fn known_empty(&self) -> bool {
        self.empty
    }

    /// Tests evaluated once by the write command, before opening its source.
    pub fn startup(&self) -> &[query::Expr] {
        &self.startup
    }

    /// Estimated cost for the prepared statement cache, when sampled.
    pub fn scan_cost(&self) -> Option<f64> {
        self.scan_cost
    }

    /// Consume the plan once, accounting for references removed during planning.
    pub fn into_parts(self) -> (LogicalOperator<'sql>, Vec<query::RelationRef<'sql>>) {
        (self.root, self.discarded)
    }
}

/// An unlocked logical scan without TABLESAMPLE or index hints.
/// Rules requiring a particular snapshot, partition set or ONLY check those separately.
pub fn logical_scan<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
) -> Option<(query::RelationIndex, &'a query::RelationRef<'sql>)> {
    match node {
        LogicalOperator::Scan {
            table,
            relation,
            lock: None, ..
        } if table.sampling.is_none() && table.index_hints.is_none() => Some((*relation, table)),
        _ => None,
    }
}
