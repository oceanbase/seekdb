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

//! Scope-sensitive rewrites that still require range-table entries, CTE
//! definitions and outer references. Do not put operator rules here.

mod associate;
mod full;
use super::fields;
mod inline;
mod pull_up;
mod prune;
mod scalar_source;
mod self_join;
mod set_inputs;
mod values_array;
mod view;

use query::{ColumnRef, Expr, Query, RelationRef};
use sql_types::Oid;

use super::constant_value;
pub use full::UnsupportedFullJoin;
pub use inline::Inline;
pub use values_array::fold as fold_values;
pub use view::{inexpensive_filter, order_view_filters};

/// Facts read from the same statement snapshot as binding.
pub trait Catalog: Copy {
    type Error: From<UnsupportedFullJoin>;
    fn security_barrier(self, view: Oid) -> Result<bool, Self::Error>;
    fn strict_join_key(self, table: Oid, only: bool, columns: &[u64]) -> Result<bool, Self::Error>;
    fn self_join_key(
        self,
        table: Oid,
        only: bool,
        columns: &[u64],
        expressions: &[Expr],
    ) -> Result<bool, Self::Error>;
    fn required_attributes(self, table: Oid) -> Result<Vec<u64>, Self::Error>;
    fn estimated_rows(self, table: Oid) -> Result<Option<f32>, Self::Error>;
    fn estimated_groups(self, table: Oid, column: u64) -> Result<Option<f32>, Self::Error>;
}

/// Fold only for execution and EXPLAIN. Stored definitions keep their sources.
pub fn fold_sources(query: &mut Query<'_>) {
    values_array::plan(query);
    scalar_source::fold(query);
}

/// Removed scans still own authorized handles. EXPLAIN also needs the
/// retained CTE definitions before the main tree consumes them.
#[derive(Default)]
pub struct Prepared<'sql> {
    pub retained: Option<Vec<usize>>,
    pub discarded: Vec<RelationRef<'sql>>,
}

pub fn prepare_scopes<'sql, C: Catalog>(
    catalog: C,
    query: &mut Query<'sql>,
    from_limit: usize,
    join_limit: usize,
    write_target: bool,
) -> Result<Prepared<'sql>, C::Error> {
    debug_assert!(query.has_valid_conditions());
    crate::logical_plan::visit_scoped_expressions(query, 0, |expr, _| fields::project(expr));
    pull_up::rewrite(query);
    debug_assert!(query.has_valid_conditions());
    set_inputs::plan(catalog, query)?;
    let mut discarded = Vec::new();
    let retained = crate::prune_scalar_outputs(query, &mut discarded);
    crate::logical_plan::collapse_from(query, from_limit);
    prune::suffix(catalog, query, &mut discarded, write_target, true)?;
    if query.relations.len() <= join_limit {
        associate::left_inputs(query);
    }
    for child in &mut query.subqueries {
        if child.relations.len() <= join_limit && associate::has_outer_gate(child) {
            associate::left_inputs(child);
        }
    }
    associate::post_filter(query);
    full::validate(query)?;
    Ok(Prepared {
        retained,
        discarded,
    })
}

pub fn rejects_all(query: &Query<'_>) -> bool {
    prune::empty_filter(query)
}
