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

//! Optimize authorized query blocks while range tables and source boundaries
//! are available. Logical rules operate on the resulting relational tree.

mod associate;
mod constant;
mod full;
mod inline;
mod keys;
mod merge;
mod normalize;
mod null_tests;
mod prune;
mod scalar_source;
mod self_join;
mod set_inputs;
mod simple;
mod subquery;
mod values_array;
mod view;

use query::{ColumnRef, Expr, Query, RelationRef};
use sql_types::Oid;

pub use constant::{constant_integer, constant_value};
pub use full::UnsupportedFullJoin;
pub use inline::Inline;
pub use normalize::normalize;
pub use values_array::fold as fold_values;
pub use view::{inexpensive_filter, order_view_filters};

/// Facts read from the same statement snapshot as binding.
pub trait Catalog: Copy {
    type Error: From<UnsupportedFullJoin>;
    fn security_barrier(self, view: Oid) -> Result<bool, Self::Error>;
    fn count_star_equivalent(self) -> Result<bool, Self::Error>;
    fn repeatable_scan(self, _: Oid, _: bool) -> Result<bool, Self::Error> { Ok(false) }
    fn has_row_security(self, _: Oid) -> Result<bool, Self::Error> { Ok(true) }
    fn strict_join_key(self, table: Oid, only: bool, columns: &[u64]) -> Result<bool, Self::Error>;
    /// A key that is unique even under GROUP BY's NULL equality.
    fn grouping_key(self, _: Oid, _: bool, _: &[u64]) -> Result<Option<Vec<u64>>, Self::Error> {
        Ok(None)
    }
    fn self_join_key(
        self,
        table: Oid,
        only: bool,
        columns: &[u64],
        expressions: &[Expr],
    ) -> Result<bool, Self::Error>;
    fn read_required_attributes(self, table: Oid, only: bool) -> Result<Vec<u64>, Self::Error>;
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
pub struct Prepared<'sql> {
    pub retained: Option<Vec<usize>>,
    pub discarded: Vec<RelationRef<'sql>>,
}

pub fn prepare<'sql, C: Catalog>(
    catalog: C,
    query: &mut Query<'sql>,
    from_limit: usize,
    join_limit: usize,
    write_target: bool,
) -> Result<Prepared<'sql>, C::Error> {
    debug_assert!(query.has_valid_conditions());
    null_tests::simplify(catalog, query)?;
    normalize(query);
    debug_assert!(query.has_valid_conditions());
    simplify_count(catalog, query)?;
    set_inputs::plan(catalog, query)?;
    let mut discarded = Vec::new();
    let retained = crate::prune_scalar_outputs(query, &mut discarded);
    crate::collapse_from(query, from_limit);
    prune::suffix(catalog, query, &mut discarded, write_target)?;
    if !write_target {
        merge::apply(catalog, query)?;
        keys::simplify(catalog, query)?;
        subquery::coalesce(catalog, query, &mut discarded)?;
        subquery::pull_up(catalog, query)?;
        debug_assert!(query.has_valid_conditions());
    }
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

/// Stable predicates independent of the joined write row guard the whole
/// source. Leave unsupported expressions in the normal filter.
pub fn write_startup(query: &mut Query<'_>) -> Vec<std::sync::Arc<physical_expr::PhysicalExpr>> {
    let mut startup = Vec::new();
    query.filter.retain(|predicate| {
        let expr = Expr::Predicate(Box::new(predicate.clone()));
        if expr.depends_on_row()
            || expr.references_outer()
            || expr.uses_parameter()
            || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable)
        {
            return true;
        }
        let Ok(test) = crate::physical_planner::build_row_expression(&expr, &[]) else {
            return true;
        };
        startup.push(test);
        false
    });
    startup
}

pub fn constant_gate<C: Catalog>(
    catalog: C,
    query: &Query<'_>,
) -> Result<Option<physical_expr::ExpressionGroup>, C::Error> {
    Ok(prune::empty_filter(catalog, query)?.then(crate::physical_planner::false_gate))
}

/// A non-null constant or a local NOT NULL column contributes exactly
/// one row. Don't discard computations, outer references, join-nullable
/// columns or ordering requirements. COUNT ignores NULLs, so even a
/// nullable unique key needs no per-aggregate duplicate elimination.
fn simplify_count<C: Catalog>(resolver: C, bound: &mut query::Query<'_>) -> Result<(), C::Error> {
    use query::Expr;
    use sql_types::postgres::builtins::procedure as proc;

    let plain = matches!(
        bound.relations.as_slice(),
        [query::RangeTableEntry::Table(_)]
    );
    let mut supported = None;
    for target in &mut bound.projection {
        let Expr::Aggregate(call) = &mut target.expression else {
            continue;
        };
        let Some(function) = &mut call.function else {
            continue;
        };
        if function.oid != proc::COUNT_ANY || call.ordered_alias.is_some() || !call.order.is_empty() {
            continue;
        }
        let [arg] = call.arguments.as_slice() else {
            continue;
        };
        if call.distinct {
            let ([query::RangeTableEntry::Table(t)], Expr::Column(ColumnRef::Column(v))) =
                (bound.relations.as_slice(), arg) else { continue };
            let Some(id) = v.catalog_id() else { continue };
            if v.relation.0 != 0 || t.sampling.is_some() || t.snapshot.is_some()
                || !matches!(v.column_type.sql_type.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
                || !resolver.strict_join_key(t.id, t.only, &[id.0])?
            {
                continue;
            }
            call.distinct = false;
        }
        if !matches!(
            arg,
            Expr::Literal(_)
                | Expr::Boolean(_)
                | Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
        ) && !(plain && matches!(arg, Expr::Column(_)) && !arg.nullable())
        {
            continue;
        }
        if supported.is_none() {
            supported = Some(resolver.count_star_equivalent()?);
        }
        if supported == Some(true) {
            function.oid = proc::COUNT_STAR;
            call.arguments.clear();
        }
    }
    Ok(())
}
