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

mod associate;
mod joins;
mod geqo;
mod prune;
mod self_join;
mod full;
mod scalar_source;
mod presence;
mod catalog_paths;
use catalog_types::Table;
use executor::{ExecContext, StatementReader};
pub use executor::QueryBatches;
use query::{ColumnRef, Expr, RelationRef, CatalogColumnId};
use catalog_types::FulltextIndex;
use codegen::{self, ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
use executor::plan::{PrimaryKeySelection, PhysicalNode, PhysicalPlan, PrimaryScan, Projection, ScanAccess};
use sql_types::{ColumnDesc, SqlType};
use values::ScalarValue;
use std::collections::BTreeMap;
use std::fmt::Write;

use binding::state::{Binder, StatementCatalog};
use catalog_types::{RelationLookup, TableName};
use std::cell::RefCell;
use std::collections::BTreeSet;
use crate::{QuerySource, TableReference};

fn evaluate_constant(expr: &query::Expr) -> Option<Result<ScalarValue, scalar::Error>> {
    if expr.depends_on_row() || expr.uses_parameter()
        || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) {
        return None;
    }
    Some(codegen::row_expression(expr, &[]).ok()?.evaluate(&[]))
}

pub(crate) fn constant_value(expr: &query::Expr) -> Option<ScalarValue> {
    evaluate_constant(expr)?.ok()
}

// Keep the result of simplification, including the nullability of a
// surviving nonconstant expression. A strict call alone proves no such fact.
enum Folded {
    Constant(ScalarValue),
    NonNull,
    Unknown,
}

impl Folded {
    fn value(self) -> Option<ScalarValue> {
        if let Self::Constant(value) = self { Some(value) } else { None }
    }

    fn non_null(&self) -> bool {
        match self {
            Self::Constant(v) => !v.is_null(),
            Self::NonNull => true,
            Self::Unknown => false,
        }
    }

    fn truth(&self) -> Option<values::Truth> {
        if let Self::Constant(value) = self { value.truth().ok() } else { None }
    }

    fn runtime(non_null: bool) -> Self {
        if non_null { Self::NonNull } else { Self::Unknown }
    }
}

// Planning may evaluate immutable expressions even for an empty scan. Walk
// conditional branches in SQL order before applying any filter pruning.
struct ConditionalPlanner<'a> {
    eval: scalar::EvalContext<'a>,
    params: &'a [ScalarValue],
    scope: &'a query::Query<'a>,
}

impl ConditionalPlanner<'_> {
    // Fold with one statement context, never with the defaults of a
    // standalone executor. Missing session inputs remain runtime values.
    fn fold(&self, program: &scalar::PhysicalExpr) -> error::Result<Option<ScalarValue>> {
        match program.evaluate_without_row(self.params, self.eval) {
            Ok(value) => Ok(Some(value)),
            Err(scalar::Error::MissingInput) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    // Normalize immutable count expressions once, before both conditional
    // planning and the optimizer decide whether EXISTS needs its targets.
    // Keep errors in place: the subplan may belong to a discarded CASE arm.
    fn fold_limits(query: &mut query::Query<'_>, eval: scalar::EvalContext<'_>, params: &[ScalarValue]) {
        for child in &mut query.subqueries {
            Self::fold_limits(child, eval, params);
            let Some(count) = child.limit.as_mut().and_then(|limit| limit.count.as_mut()) else { continue };
            let expr = &count.expression;
            if matches!(expr, Expr::Null | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
                || expr.depends_on_row() || (params.is_empty() && expr.uses_parameter()) || !expr.is_immutable() { continue; }
            let Ok(program) = codegen::row_expression(expr, &[]) else { continue };
            let Ok(value) = program.evaluate_without_row(params, eval) else { continue };
            if value.is_null() {
                count.expression = Expr::Null;
            } else if let Ok(Some(value)) = value.as_i64() {
                let digits = value.unsigned_abs().checked_ilog10().unwrap_or(0) as i16 + 1;
                count.expression = Expr::SignedInteger { value, length: digits + i16::from(value < 0), precision: digits };
            }
        }
    }

    // As in pull_up_simple_values, a sole, nonvolatile, one-row source
    // supplies known values. Never substitute a null-extended join input.
    fn singleton<'q>(query: &'q query::Query<'q>) -> Option<&'q query::Query<'q>> {
        match query.relations.as_slice() {
            [query::RangeTableEntry::Derived { query: child, lateral: false, .. }]
                if child.subqueries.is_empty() && query.singleton_source() => Some(child),
            _ => None,
        }
    }

    fn query(&self) -> error::Result<()> {
        let query = self.scope;
        let input = Self::singleton(query);
        // Sort and group expressions are hidden targets in PostgreSQL.
        let targets = query.projection.iter().map(|item| &item.expression);
        let keys = query.order.iter().chain(query.grouping.iter().flat_map(|g| &g.keys));
        for expr in targets.chain(keys.map(|key| &key.expression)) {
            if let Some(source) = input {
                let mut projected = expr.clone();
                projected.substitute_columns(&mut |var, level| {
                    let query::ColumnIdentity::Output(slot) = var.identity else { return None };
                    if level != 0 || var.relation.0 != 0 { return None; }
                    Some(source.projection.get(slot.0)?.expression.clone())
                });
                self.child(&projected)?;
            } else {
                self.child(expr)?;
            }
        }
        self.qualifiers(query, input)
    }

    // A bare projection runs once unconditionally. Leave its ordinary
    // calculations to the executor (including its error context); only
    // conditional expressions and subplans introduce further gates.
    fn unconditional(&self, expr: &Expr) -> error::Result<()> {
        match expr {
            Expr::Case(_) | Expr::Coalesce { .. } | Expr::Predicate(_) | Expr::Subquery { .. } =>
                self.check(expr).map(|_| ()),
            _ => expr.try_for_each_child(|child| self.unconditional(child)),
        }
    }

    fn qualifiers(&self, query: &query::Query<'_>, input: Option<&query::Query<'_>>) -> error::Result<()> {
        self.clauses(&query.filter, input)?;
        self.clauses(&query.having, input)?;
        for (_, source) in &query.sources.nodes {
            if let query::Source::Join { conditions, .. } = source {
                self.clauses(conditions, None)?;
            }
        }
        Ok(())
    }

    // Every list of qualifiers is an independent implicit AND.
    fn clauses(&self, clauses: &[query::Predicate], input: Option<&query::Query<'_>>) -> error::Result<()> {
        for predicate in clauses {
            let expanded = input.and_then(|source| prune::expand_filter(predicate, source, 0));
            if self.predicate(expanded.as_ref().unwrap_or(predicate))?.truth() == Some(values::Truth::False) {
                break;
            }
        }
        Ok(())
    }

    fn column(&self, var: &query::Var) -> error::Result<Folded> {
        let query::ColumnIdentity::Output(slot) = var.identity else {
            return Ok(Folded::runtime(var.catalog_id().is_some() && !var.column_type.nullable));
        };
        let Some(query::RangeTableEntry::Derived { query, lateral: false, .. }) =
            self.scope.relations.get(var.relation.0) else { return Ok(Folded::Unknown) };
        // An outer join can introduce NULL even for a constant projection.
        if full::nulls_relation(self.scope, var.relation)
            || query.limit.is_some() || !query.order.is_empty() || query.grouping.is_some()
            || !query.having.is_empty() || query.set.is_some() || query.lock.is_some()
            || query.options.distinct || !query.common_tables.is_empty()
            || query.projection.iter().any(|item| {
                let e = &item.expression;
                e.is_volatile() || e.contains_aggregate() || e.contains_window() || e.contains_set_returning_call()
            })
        {
            return Ok(Folded::Unknown);
        }
        let Some(item) = query.projection.get(slot.0) else { return Ok(Folded::Unknown) };
        Self { scope: query, ..*self }.check(&item.expression)
    }

    fn check(&self, expr: &Expr) -> error::Result<Folded> {
        if matches!(expr, Expr::Case(_) | Expr::Coalesce { .. } | Expr::Predicate(_)) {
            return self.simplify(expr);
        }
        if let Expr::Column(ColumnRef::Column(var)) = expr { return self.column(var); }
        if !expr.depends_on_row() && expr.is_immutable() {
            if let Ok(program) = codegen::row_expression(expr, &[]) {
                if let Some(value) = self.fold(&program)? { return Ok(Folded::Constant(value)); }
            }
        }
        self.simplify(expr)
    }

    fn compare(
        &self, op: query::SubjectComparison, comparison: query::ComparisonType,
        left: (&Expr, Option<&ScalarValue>), right: (&Expr, Option<ScalarValue>),
    ) -> error::Result<Option<values::Truth>> {
        let (Some(subject), Some(value), Some(lhs), Some(rhs)) =
            (left.1, right.1, left.0.try_return_type(), right.0.try_return_type()) else { return Ok(None) };
        if !op.is_immutable() { return Ok(None); }
        let cmp = codegen::prepare_subject_comparison(op, comparison, lhs, rhs)?;
        match cmp.test(subject, || Ok(value), lhs, rhs, self.eval) {
            Ok(truth) => Ok(Some(truth)),
            Err(scalar::Error::MissingInput) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn predicate(&self, p: &query::Predicate) -> error::Result<Folded> {
        use query::{LogicalOperator, Predicate};
        use values::Truth;
        match p {
            Predicate::Logical { operator, operands } if *operator != LogicalOperator::Xor => {
                let stop = if *operator == LogicalOperator::And { Truth::False } else { Truth::True };
                let mut remaining = None;
                let mut null = false;
                for input in operands {
                    let value = self.check(input)?;
                    match value.truth() {
                        Some(v) if v == stop => return Ok(value),
                        Some(Truth::Unknown) => null = true,
                        Some(_) => (),
                        None => remaining = Some(if remaining.is_none() { value } else { Folded::Unknown }),
                    }
                }
                return Ok(match (remaining, null) {
                    (Some(_), true) => Folded::Unknown,
                    (Some(value), false) => value,
                    (None, true) => Folded::Constant(ScalarValue::NULL),
                    (None, false) => Folded::Constant(ScalarValue::boolean(stop == Truth::False)),
                });
            }
            Predicate::NullTest { operand, negated, row_width: None } => {
                let input = self.check(operand)?;
                return Ok(if input.non_null() {
                    Folded::Constant(ScalarValue::boolean(*negated))
                } else if matches!(input, Folded::Constant(_)) {
                    Folded::Constant(ScalarValue::boolean(!*negated))
                } else {
                    Folded::NonNull
                });
            }
            // EXISTS can discard an ordinary SELECT list: only its row
            // count matters. Still plan the predicates of the child query.
            Predicate::Exists { query: Expr::Subquery { index, .. }, .. } => {
                let query = self.scope.subqueries.get(*index).ok_or_else(sql_error::unsupported)?;
                if query.can_simplify_exists() {
                    Self { scope: query, ..*self }.qualifiers(query, Self::singleton(query))?;
                    return Ok(Folded::Unknown);
                }
            }
            Predicate::Not(value) => {
                let input = self.check(value)?;
                return Ok(match input.truth() {
                    Some(Truth::True) => Folded::Constant(ScalarValue::boolean(false)),
                    Some(Truth::False) => Folded::Constant(ScalarValue::boolean(true)),
                    _ => input,
                });
            }
            Predicate::Truth(value) => return self.check(value),
            Predicate::Compare { left, right, operator, comparison_type }
                if left.depends_on_row() || right.depends_on_row() => {
                // A derived column may reduce to a constant in its own scope.
                let lhs = self.check(left)?.value();
                let rhs = self.check(right)?.value();
                let truth = self.compare((*operator).into(), *comparison_type, (left, lhs.as_ref()), (right, rhs))?;
                return Ok(match truth {
                    Some(Truth::Unknown) => Folded::Constant(ScalarValue::NULL),
                    Some(v) => Folded::Constant(ScalarValue::boolean(v == Truth::True)),
                    None => Folded::runtime(matches!(operator, query::ComparisonOperator::BooleanTest)),
                });
            }
            _ => (),
        }
        if !p.any_child(Expr::depends_on_row) && p.is_immutable() {
            if let Ok(program) = codegen::row_predicate(p) {
                if let Some(value) = self.fold(&program)? { return Ok(Folded::Constant(value)); }
            }
        }
        p.try_for_each_child(|v| self.child(v))?;
        Ok(Folded::runtime(matches!(p, Predicate::NullTest { .. } |
            Predicate::Compare { operator: query::ComparisonOperator::BooleanTest, .. })))
    }

    fn child(&self, expr: &Expr) -> error::Result<()> {
        match expr {
            Expr::Column(_) | Expr::Literal(_) | Expr::Null | Expr::Boolean(_)
            | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } | Expr::Parameter(_) => Ok(()),
            _ => self.check(expr).map(|_| ()),
        }
    }

    // A selected constant can simplify its parent as well. Once any
    // earlier arm may win, the value is no longer known at plan time.
    fn simplify(&self, expr: &Expr) -> error::Result<Folded> {
        match expr {
            // Only plan subqueries reached by this expression. A discarded
            // CASE arm or COALESCE tail must not start another planning pass.
            Expr::Subquery { index, .. } => {
                let query = self.scope.subqueries.get(*index).ok_or_else(sql_error::unsupported)?;
                Self { scope: query, ..*self }.query()?;
            }
            Expr::Case(case) => {
                let mut known = true;
                let mut non_null = true;
                let selector = case.operand.as_ref().map(|v| self.check(v)).transpose()?.and_then(Folded::value);
                for (index, [condition, result]) in case.arms.iter().enumerate() {
                    let truth = if let Some(input) = &case.operand {
                        let value = self.check(condition)?.value();
                        let op = *case.comparisons.get(index).ok_or_else(sql_error::unsupported)?;
                        self.compare(op, query::ComparisonType::Value, (input, selector.as_ref()), (condition, value))?
                    } else {
                        self.check(condition)?.truth()
                    };
                    match truth {
                        Some(values::Truth::True) => {
                            let value = self.check(result)?;
                            return Ok(if known { value } else { Folded::runtime(non_null && value.non_null()) });
                        }
                        Some(_) => (),
                        None => {
                            known = false;
                            non_null &= self.check(result)?.non_null();
                        }
                    }
                }
                let value = self.check(&case.otherwise)?;
                return Ok(if known { value } else { Folded::runtime(non_null && value.non_null()) });
            }
            Expr::Coalesce { operands, .. } => {
                let mut known = true;
                for operand in operands {
                    match self.check(operand)? {
                        Folded::Constant(v) if v.is_null() => (),
                        value if value.non_null() => return Ok(if known { value } else { Folded::NonNull }),
                        _ => known = false,
                    }
                }
                return Ok(if known { Folded::Constant(ScalarValue::NULL) } else { Folded::Unknown });
            }
            Expr::Call { function: query::Function::NullIf(op), operands, .. } => {
                let [lhs, rhs] = operands.as_ref() else { return Err(sql_error::unsupported()) };
                let left = self.check(lhs)?;
                let right = self.check(rhs)?;
                let strict = match op {
                    query::ComparisonOperator::Catalog(proc) => proc.null_behavior.is_strict(),
                    query::ComparisonOperator::Native(query::Comparison::Eq) => true,
                    _ => false,
                };
                if strict && matches!(right, Folded::Constant(v) if v.is_null()) { return Ok(left); }
            }
            Expr::Call { function: query::Function::MinMax { .. }, operands, .. } => {
                let mut non_null = false;
                for arg in operands { non_null |= self.check(arg)?.non_null(); }
                return Ok(Folded::runtime(non_null));
            }
            Expr::Predicate(p) => return self.predicate(p),
            _ => expr.try_for_each_child(|child| self.child(child))?,
        }
        Ok(Folded::runtime(matches!(expr, Expr::Call { function: query::Function::ArrayConstructor, .. })))
    }
}

pub(crate) enum ReadSource<T, V = Table> {
    Base(ReadTable<T>),
    View(V),
}

/// A relation can occur both directly and through a view in one statement.
/// Its effective role, and therefore its allowed columns, can differ.
#[derive(Default)]
pub(crate) struct ColumnChecks {
    pub(crate) definition: bool,
    returning: bool,
    permissions: BTreeMap<(Option<catalog_types::Oid>, catalog_types::Oid), ::catalog::ColumnAccess>,
}

impl ColumnChecks {
    pub fn add(&mut self, relation: &::catalog::ResolvedRelation<'_, '_>, actor: catalog_types::Oid,
        via: Option<catalog_types::Oid>) -> error::Result<()> {
        // A stored view may be defined before its owner receives SELECT.
        // The expanded query checks current grants each time the view runs.
        if self.definition { return Ok(()); }
        let grants = if self.returning && via.is_none() {
            relation.returning_grants(actor)?
        } else {
            relation.column_access(actor, via, sql_types::postgres::acl::Privileges::SELECT, false)?
        };
        if let Some(access) = grants {
            self.permissions.insert((via, relation.oid()), access);
        }
        Ok(())
    }

    fn enforce(self, query: &query::Query<'_>) -> error::Result<()> {
        if self.permissions.is_empty() { return Ok(()); }
        let mut denied = None;
        let visit = |via, oid, id| {
            if let Some(access) = self.permissions.get(&(via, oid)) {
                denied = access.require_select(id).err();
            }
            denied.is_some()
        };
        let stopped = if self.returning {
            query.visit_returning_columns(visit)
        } else {
            query.visit_selected_columns(visit)
        };
        if let Some(error) = denied { return Err(error.into()); }
        if stopped { return Err(sql_error::invalid_row()); }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ScanParameters<'a> {
    Describe,
    Execute(&'a [ScalarValue]),
}

/// Schema lookup and explicit authorization against one statement catalog.
pub(crate) trait ReadCatalog {
    fn transaction_micros(&self) -> Option<i64> { None }
    fn input_settings(&self) -> Option<&variables::SessionSettings> { None }
    fn languages(&self) -> crate::LanguageRegistry { Default::default() }
    type Metadata;
    type Table;
    type Index;

    fn lookup_source(&mut self, source: TableReference<'_>, checks: &mut ColumnChecks)
        -> error::Result<Option<ReadSource<Self::Metadata>>>;
    fn stored_source(
        &mut self,
        _: &RelationRef<'_>,
        _via: Option<catalog_types::Oid>,
        _checks: &mut ColumnChecks,
    ) -> error::Result<ReadSource<Self::Metadata, Box<query::Query<'static>>>> {
        Err(sql_error::unsupported())
    }
    fn catalog_index(&self, _table: &Self::Table, _encoding: row_store::IndexEncoding, _slots: &[usize])
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn authorize_select(&mut self, _metadata: &Self::Metadata) -> error::Result<()> { Ok(()) }
    fn is_working_table(&self, _: &Self::Table) -> bool { false }

    fn prepare_scan(&mut self, metadata: Self::Metadata, instance: usize, only: bool,
        filters: &[query::Predicate], virtuals: query::VirtualColumns, parameters: ScanParameters<'_>) -> error::Result<Self::Table>;
    fn partition_lock_columns(&self, _: &Self::Table) -> error::Result<Option<Vec<u64>>> { Ok(None) }
    fn require_base_storage(&mut self, table: &Self::Table) -> error::Result<()>;
    fn fulltext_indexes(&mut self, table: &Self::Table) -> error::Result<Vec<FulltextIndex>>;
    fn full_bitmap_index(&self, _: &Self::Table) -> error::Result<Option<Self::Index>> { Ok(None) }
    fn bitmap_key(&self, _: &Self::Table, _: u64, _range: bool) -> error::Result<Option<Self::Index>> { Ok(None) }
    fn covering_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.distinct_index(table, keys, required)
    }
    fn strict_point_index(&self, table: &Self::Table, key: u64)
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.covering_index(table, &[key], &[key])
    }
    fn required_input(&self, _table: &Self::Table, _slot: usize) -> error::Result<bool> {
        Ok(false)
    }
    fn record_equality_index(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<(Self::Index, Vec<sql_types::SqlType>)>> { Ok(None) }
    fn partial_join_index(&self, _table: &Self::Table, _key: u64, _filters: &[query::Predicate])
        -> error::Result<Option<(Self::Index, executor::plan::IndexSearch)>> { Ok(None) }
    fn positive_key_index(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn probe_partitions(&self, _: &Self::Table, _: &Self::Table)
        -> error::Result<Vec<(Self::Table, Self::Table, f32)>> { Ok(Vec::new()) }
    fn covering_scans_enabled(&self) -> bool { false }
    fn stored_column(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<u64>> { Ok(None) }
    fn complete_parent(&self, _leaves: &[&Self::Table]) -> error::Result<Option<Self::Table>> { Ok(None) }
    fn leaf_covering_index(&self, _table: &Self::Table, _keys: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> { Ok(None) }
    fn leaf_key(&self, _table: &Self::Table, _column: u64)
        -> error::Result<(Option<f32>, Option<Self::Index>)> { Ok((None, None)) }
    fn expression_partitions(&self, _tables: [&Self::Table; 2], _expressions: &[[&query::Expr; 2]])
        -> error::Result<Vec<[(Self::Table, f32); 2]>> { Ok(Vec::new()) }
    fn leaf_frequencies(&self, _: &Self::Table, _: u64)
        -> error::Result<Vec<(i64, f32)>> { Ok(vec![]) }
    fn leaf_fraction(&self, _: &Self::Table, _: u64, _: &[(i64,i64)])
        -> error::Result<Option<f32>> { Ok(None) }
    fn partition_slot(&self, _: &Self::Table) -> error::Result<Option<usize>> { Ok(None) }
    fn join_subtrees(&self, _tables: [&Self::Table; 2], _keys: &[[u64; 2]],
        _filters: [&[query::Predicate]; 2], _bounds: Option<query::PartitionJoinBounds>) -> error::Result<Vec<[Vec<(Self::Table, f32)>; 2]>> { Ok(Vec::new()) }
    fn aligned_partitions(&self, _tables: [&Self::Table; 2], _columns: [u64; 2],
        _keys: std::ops::RangeInclusive<i64>)
        -> error::Result<Vec<[(Self::Table, f32); 2]>> { Ok(Vec::new()) }
    fn join_partitions(&self, _tables: [&Self::Table; 3], _columns: [u64; 3], _separate: bool)
        -> error::Result<Vec<codegen::JoinPartition<Self::Table, Self::Index>>> { Ok(Vec::new()) }
    fn partition_aggregation_enabled(&self) -> bool { false }
    fn partition_parallelism(&self, _: &Self::Table, _: &[Vec<(Self::Table,f32)>])
        -> error::Result<Option<codegen::PartitionParallelism>> { Ok(None) }
    fn grouping_partitions(&self, _: &Self::Table, _: &[query::Expr])
        -> error::Result<Option<Vec<Vec<(Self::Table, f32)>>>> { Ok(None) }
    fn aggregation_partitions(&self, _table: &Self::Table)
        -> error::Result<Vec<(Self::Table, f32)>> { Ok(Vec::new()) }
    fn extremum_leaves(&self, _table: &Self::Table, _column: u64)
        -> error::Result<Vec<codegen::ExtremumPath<Self::Table, Self::Index>>> { Ok(Vec::new()) }
    fn ordered_leaves(&self, _table: &Self::Table, _key: &query::Expr)
        -> error::Result<Vec<(Self::Table, Option<Self::Index>)>> { Ok(Vec::new()) }
    fn parameter_index(&self, _table: &Self::Table, _key: &query::Expr)
        -> error::Result<Option<(Self::Index, usize)>> { Ok(None) }
    fn distinct_index(&self, _table: &Self::Table, _keys: &[u64], _required: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> { Ok(None) }
    fn parallel_aggregate_index(&self, _table: &Self::Table, _slot: usize, _scan: &mut codegen::ParallelScan)
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn parallel_scan(&self, _table: &Self::Table, _index: bool, _first: bool, _branches: usize)
        -> error::Result<Option<codegen::ParallelScan>> { Ok(None) }
    fn sort_enabled(&self) -> bool { true }
    fn seqscan_enabled(&self) -> bool { true }
    fn memoize_enabled(&self) -> bool { true }
    fn work_mem_bytes(&self) -> Option<usize> { None }
    fn debug_worker(&self, _root: &PhysicalNode<Self::Table, Self::Index>) -> bool { false }
    fn presorted_aggregate_enabled(&self) -> bool { true }
    fn incremental_sort_enabled(&self) -> bool { true }
    fn eager_aggregate_enabled(&self) -> bool { true }
    fn hash_aggregation_enabled(&self) -> bool { true }
    fn tuple_index(
        &mut self, _table: &Self::Table, _filter: &[query::Predicate], _order: &[u64], _bounded: bool,
    ) -> error::Result<Option<(Self::Index, executor::plan::TupleSearch)>> { Ok(None) }
    fn find_index<V>(
        &mut self, table: &Self::Table,
        allowed: impl Fn(&[u8]) -> bool,
        match_column: impl FnMut(u64, bool) -> Option<V>,
    ) -> error::Result<Option<(Self::Index, V)>>;
}

/// Resolved table and the snapshot offered to the binder.
pub(crate) struct ReadTable<T> {
    pub virtuals: query::VirtualColumns,
    pub handle: T,
    pub name: Vec<u8>,
    pub columns: Table,
    pub slots: Vec<u64>,
    pub primary_key: Option<u64>,
    pub row_key: Vec<u64>,
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

#[derive(Clone)]
pub struct SelectColumn {
    pub(crate) procedure_labels: Option<std::sync::Arc<crate::relation_names::ProcedureLabels>>,
    pub descriptor: ColumnDesc,
    pub display_length: Option<u32>,
    pub computed: bool,
    pub primary_key: bool,
    pub schema: Vec<u8>,
    pub table: Vec<u8>,
    pub original_table: Vec<u8>,
    pub name: Vec<u8>,
    pub original_name: Vec<u8>,
}

impl SelectColumn {
    pub fn procedure_label(&self, oid: sql_types::Oid) -> error::Result<std::borrow::Cow<'_, str>> {
        Ok(self.procedure_labels.as_ref().ok_or_else(sql_error::invalid_row)?.label(oid))
    }
}

pub(crate) struct CompiledQuery<T, I> {
    pub(crate) scalar_safety: Option<query::ParallelSafety>,
    pub(crate) requires_transaction: bool,
    pub(crate) locks_rows: bool,
    pub(crate) expanded: bool,
    pub(crate) retained_ctes: Option<Vec<(usize, PhysicalPlan<T, I>)>>,
    plan: PhysicalPlan<T, I>,
    parameter_types: BTreeMap<usize, SqlType>,
    columns: Vec<SelectColumn>,
    timeout_hint_us: Option<u64>,
}

pub(crate) struct SelectExplanation<'a, T> {
    pub table: &'a T,
    pub access: &'static [u8],
    pub key: Option<&'a [u8]>,
}

impl<T, I> CompiledQuery<T, I> {
    pub(crate) fn into_physical(self) -> PhysicalPlan<T, I> { self.plan }

    pub(crate) fn supports_backward_scan(&self) -> bool {
        let mut node = &self.plan.root;
        while let PhysicalNode::Projection { input, .. }
            | PhysicalNode::Filter { input, .. }
            | PhysicalNode::Limit { input, .. } = node
        {
            node = input;
        }
        matches!(node, PhysicalNode::Scan { .. } | PhysicalNode::FunctionScan { .. }
            | PhysicalNode::Values { .. } | PhysicalNode::Sort { .. })
    }

    pub(crate) fn materialized(columns: Vec<SelectColumn>, values: Vec<Vec<ScalarValue>>) -> error::Result<Self> {
        let mut rows = Vec::with_capacity(values.len());
        for row in values {
            if row.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            rows.push(row.into_iter().zip(&columns).map(|(value, column)| {
                scalar::PhysicalExpr::constant(value, column.descriptor.sql_type.clone())
            }).collect());
        }
        let output = sql_types::RowLayout::new(columns.iter().map(|c| c.descriptor.clone()).collect());
        Ok(Self {
            plan: PhysicalPlan { root: PhysicalNode::Values { rows }, output },
            columns, scalar_safety: None, requires_transaction: false, expanded: false, locks_rows: false, retained_ctes: None,
            parameter_types: BTreeMap::new(), timeout_hint_us: None,
        })
    }

}
impl<T, I> CompiledQuery<T, I> {
    pub(crate) fn root_mut(&mut self) -> &mut PhysicalNode<T, I> {
        &mut self.plan.root
    }

    pub(crate) fn root(&self) -> &PhysicalNode<T, I> {
        &self.plan.root
    }

    pub fn timeout_hint_us(&self) -> Option<u64> {
        self.timeout_hint_us
    }

    pub fn columns(&self) -> &[SelectColumn] {
        &self.columns
    }

    pub(crate) fn into_parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    pub(crate) fn parameter_type(&self, slot: usize) -> Option<&SqlType> {
        self.parameter_types.get(&slot)
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_type(slot).cloned()).collect()
    }

    pub fn explain<'a>(
        &'a self, index_name: impl FnOnce(&'a I) -> &'a [u8],
    ) -> Option<SelectExplanation<'a, T>> {
        let (table, access) = self.scan()?;
        let (access, key) = scan_explanation(access, index_name);
        Some(SelectExplanation { table, access, key })
    }

    pub(crate) fn streaming_scan(&self) -> Option<&T> {
        self.plan.streaming_scan()
    }

    /// Specialize a fresh plan only. A NULL key must retain the executor's
    /// empty-scan semantics, and the residual filter still sees the parameter.
    pub(crate) fn specialize_primary_key(&mut self, values: &[ScalarValue]) {
        use executor::plan::PrimaryKeyOperand;
        let mut node = &mut self.plan.root;
        while let PhysicalNode::Projection { input, .. } | PhysicalNode::Filter { input, .. } = node {
            node = input;
        }
        let PhysicalNode::Scan { access: ScanAccess::Table(PrimaryScan::Serial(selection)), .. } = node else { return };
        let specialize = |operand: &mut PrimaryKeyOperand| {
            if let PrimaryKeyOperand::Parameter(index) = *operand {
                if let Some(value) = values.get(index).and_then(|v| v.as_i64().ok().flatten()) {
                    *operand = PrimaryKeyOperand::Signed(value);
                }
            }
        };
        match selection {
            PrimaryKeySelection::Point(key) => specialize(key),
            PrimaryKeySelection::Range { lower, upper } => {
                use std::ops::Bound::{Excluded, Included};
                for bound in [lower, upper] {
                    if let Included(key) | Excluded(key) = bound { specialize(key); }
                }
            }
            PrimaryKeySelection::Full => {}
        }
    }

    pub fn primary_point_table(&self) -> Option<&T> {
        if self.expanded {
            return None;
        }
        let (table, access) = self.scan()?;
        matches!(access, ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(_))))
            .then_some(table)
    }

    pub(crate) fn sequential_scan(&self) -> Option<&T> {
        Self::plain_scan(&self.plan.root)
    }

    fn plain_scan(mut node: &PhysicalNode<T, I>) -> Option<&T> {
        while matches!(node, PhysicalNode::Projection { .. } | PhysicalNode::Filter { .. }) {
            node = node.unary_input()?;
        }
        match node {
            PhysicalNode::Scan { table, access: ScanAccess::Table(
                PrimaryScan::Serial(PrimaryKeySelection::Full)) } => Some(table),
            _ => None,
        }
    }

    fn scan(&self) -> Option<(&T, &ScanAccess<I>)> {
        let mut node = &self.plan.root;
        while let Some(input) = node.unary_input() {
            node = input;
        }
        let PhysicalNode::Scan { table, access } = node else { return None };
        Some((table, access))
    }

    pub fn explain_extended<'a>(
        &'a self, table_name: impl Fn(&'a T) -> &'a [u8], index_name: impl Fn(&'a I) -> &'a [u8],
    ) -> String {
        let mut description = String::new();
        describe_node(&mut description, &self.plan.root, 0, &table_name, &index_name).unwrap();
        description
    }

    /// Only the main scan is supplied by the writer. Nested reads, including
    /// reads of the same relation, retain the original statement snapshot.
    pub(crate) fn returning_input(&mut self, joined_ranges: usize) -> error::Result<&mut Vec<Vec<ScalarValue>>> {
        let PhysicalNode::Projection { input, .. } = &mut self.plan.root else {
            return Err(sql_error::unsupported());
        };
        let PhysicalNode::ScalarApply { outer, .. } = input.as_mut() else {
            return Err(sql_error::unsupported());
        };
        if !matches!(outer.as_ref(), PhysicalNode::Images { .. }) {
            // The writer supplies the target, captured source fields, then
            // OLD/NEW aliases. Only replace this exact input shape.
            let mut input = outer.as_ref();
            for _ in 0..joined_ranges {
                let PhysicalNode::Join { outer, inner: executor::plan::Inner::Table(_), .. } = input else {
                    return Err(sql_error::unsupported());
                };
                input = outer;
            }
            if !matches!(input, PhysicalNode::Scan { .. }) { return Err(sql_error::unsupported()); }
            **outer = PhysicalNode::Images { rows: Vec::new() };
        }
        let PhysicalNode::Images { rows } = outer.as_mut() else {
            return Err(sql_error::unsupported());
        };
        Ok(rows)
    }

    pub fn execute<R>(
        &self, parameters: &[ScalarValue], reader: &R, control: ExecContext<'_>,
        eval: scalar::EvalContext<'_>,
        consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        executor::execute(&self.plan, parameters, reader, control, eval, consume)
    }
}

fn scan_explanation<'a, I>(
    access: &'a ScanAccess<I>, index_name: impl FnOnce(&'a I) -> &'a [u8],
) -> (&'static [u8], Option<&'a [u8]>) {
    match access {
        ScanAccess::BitmapOr(_) | ScanAccess::BitmapProbes { .. } => (b"BITMAP HEAP SCAN", None),
        ScanAccess::Fulltext(search) => (b"FULLTEXT INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Ann(search) => (b"HNSW INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Table(PrimaryScan::ParallelRanges(_)) => (b"PARALLEL TABLE SCAN", None),
        ScanAccess::Table(PrimaryScan::Point(_) | PrimaryScan::Serial(PrimaryKeySelection::Point(_))) => (b"PRIMARY KEY LOOKUP", Some(b"PRIMARY")),
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Range { .. })) => (b"PRIMARY KEY RANGE SCAN", Some(b"PRIMARY")),
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => (b"TABLE SCAN", None),
        ScanAccess::Secondary { index, key: executor::plan::IndexSearch::SignedRange { .. } } =>
            (b"SECONDARY INDEX RANGE SCAN", Some(index_name(index))),
        ScanAccess::Secondary { index, .. } => (b"SECONDARY INDEX LOOKUP", Some(index_name(index))),
    }
}

// HashPairs describes logical left/right rows. EXPLAIN presents the
// probe input first, so building the left input reverses the labels.
pub(crate) fn hash_pair_type(output: executor::plan::JoinOutput, right_preserved: bool, build_left: bool) -> &'static str {
    use executor::plan::JoinOutput::*;
    match (output, right_preserved, build_left) {
        (Matches, false, _) => "Inner",
        (PreserveLeft { .. }, true, _) => "Full",
        (PreserveLeft { .. }, false, false) | (Matches, true, true) => "Left",
        (PreserveLeft { .. }, false, true) | (Matches, true, false) => "Right",
        (Semi, _, false) => "Semi",
        (Semi, _, true) => "Right Semi",
        (Anti, _, false) => "Anti",
        (Anti, _, true) => "Right Anti",
    }
}

// The physical fallback also reaches clients via EXPLAIN. Debug-printing a
// compiled expression exposes addresses and can expand cached execution state.
fn describe_routines(description: &mut String, expr: &scalar::PhysicalExpr) {
    expr.visit_functions(&mut |oid| {
        write!(description, " function_oid: {oid:?}").expect("writing to a String cannot fail");
    });
}

fn describe_keys(description: &mut String, keys: &[executor::plan::SortKey]) -> std::fmt::Result {
    use sql_types::query::SortComparison;
    for key in keys {
        let comparison = match key.comparison {
            SortComparison::Default => "",
            SortComparison::TextPattern => " text pattern",
            SortComparison::RecordImage => " record image",
        };
        let direction = if key.descending { "DESC" } else { "ASC" };
        let nulls = if key.nulls_first { "FIRST" } else { "LAST" };
        write!(description, " (slot {}{comparison} {direction} NULLS {nulls})", key.slot.0)?;
    }
    Ok(())
}

fn describe_window(
    description: &mut String,
    partition: &[executor::plan::SortKey],
    peers: &[executor::plan::SortKey],
) -> std::fmt::Result {
    if !partition.is_empty() {
        description.push_str(" PARTITION BY");
        describe_keys(description, partition)?;
    }
    if !peers.is_empty() {
        description.push_str(" ORDER BY");
        describe_keys(description, peers)?;
    }
    Ok(())
}

fn describe_node<'a, T, I>(
    description: &mut String, node: &'a PhysicalNode<T, I>, indent: usize,
    table_name: &impl Fn(&'a T) -> &'a [u8], index_name: &impl Fn(&'a I) -> &'a [u8],
) -> std::fmt::Result {
    let inner_plan = |description: &mut String, inner: &'a executor::plan::Inner<T, I>, probe: bool| {
        writeln!(description)?;
        match inner {
            executor::plan::Inner::Table(table) => write!(description, "{:width$}{} on {}", "",
                if probe { "PRIMARY KEY PROBE" } else { "TABLE SCAN" },
                String::from_utf8_lossy(table_name(table)), width = indent + 2),
            executor::plan::Inner::Query(plan) =>
                describe_node(description, &plan.root, indent + 2, table_name, index_name),
        }
    };
    let name = |bytes| String::from_utf8_lossy(bytes);
    write!(description, "{:indent$}", "")?;
    match node {
        PhysicalNode::Gather { keys, .. } =>
            write!(description, "{}", if keys.is_empty() { "Gather" } else { "Gather Merge" }),
        PhysicalNode::Recursive { .. } => write!(description, "Recursive Union"),
        PhysicalNode::Sample { block, .. } => write!(description, "Sample Scan ({})", if *block { "system" } else { "bernoulli" }),
        PhysicalNode::OneRow => write!(description, "One row"),
        PhysicalNode::Images { .. } => write!(description, "Returning rows"),
        PhysicalNode::Values { rows } => write!(description, "Values ({} rows)", rows.len()),
        PhysicalNode::BindOuter { .. } => write!(description, "Correlated input"),
        PhysicalNode::FunctionScan { .. } => write!(description, "Function scan"),
        PhysicalNode::ProjectSet { .. } => write!(description, "ProjectSet"),
        PhysicalNode::MergeAppend { children, .. } => {
            description.push_str("Merge Append");
            for child in children.iter() {
                description.push('\n');
                describe_node(description, child, indent + 2, table_name, index_name)?;
            }
            Ok(())
        }
        PhysicalNode::Append { children } | PhysicalNode::ValueRows { children } => {
            let label = if matches!(node, PhysicalNode::ValueRows { .. }) { "Values Scan" } else { "Append" };
            description.push_str(label);
            for child in children {
                description.push('\n');
                describe_node(description, child, indent + 2, table_name, index_name)?;
            }
            Ok(())
        }
        PhysicalNode::ScalarApply { outer, probes } => {
            writeln!(description, "Scalar subqueries")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            for probe in probes {
                description.push('\n');
                describe_node(description, &probe.input, indent + 2, table_name, index_name)?;
            }
            Ok(())
        }
        PhysicalNode::ScalarSubquery { .. } => write!(description, "Scalar subquery"),
        PhysicalNode::Scan { table, access } => {
            let (access, key) = scan_explanation(access, index_name);
            write!(description, "{} on {}", name(access), name(table_name(table)))?;
            if let Some(key) = key {
                write!(description, " using {}", name(key))?;
            }
            Ok(())
        }
        PhysicalNode::Filter { predicates, .. } => {
            write!(description, "Filter ({} predicates)", predicates.len())?;
            for predicate in predicates {
                describe_routines(description, predicate);
            }
            Ok(())
        }
        PhysicalNode::Projection { expressions: Projection::Expressions { items, .. }, .. } => {
            write!(description, "Projection ({} columns)", items.len())?;
            for item in items {
                if let executor::plan::ProjectionItem::Compute { expr, .. } = item {
                    describe_routines(description, expr);
                }
            }
            Ok(())
        }
        PhysicalNode::Projection { expressions: Projection::Prefix(width), .. } =>
            write!(description, "Projection (first {width} columns)"),
        PhysicalNode::Sort { keys, .. } => {
            description.push_str("Sort");
            describe_keys(description, keys)
        }
        PhysicalNode::SetOp { operator, hashed, .. } => write!(description, "{}SetOp {}", if *hashed { "Hash" } else { "" }, operator.command()),
        PhysicalNode::Distinct { keys, .. } => {
            description.push_str("Distinct");
            describe_keys(description, keys)
        }
        PhysicalNode::Aggregate { keys, expressions, hashed, sets, .. } => {
            let strategy = if *hashed { "HashAggregate" } else { "Aggregate" };
            write!(description, "{strategy} ({} expressions)", expressions.len())?;
            if !sets.is_empty() {
                write!(description, " ({} grouping sets)", sets.len())?;
            }
            describe_keys(description, keys)
        }
        PhysicalNode::WindowAggregates { partition, peers, outputs, .. } => {
            write!(description, "Window aggregates ({} outputs)", outputs.len())?;
            describe_window(description, partition, peers)
        }
        PhysicalNode::WindowRows { partition, peers, outputs, .. } => {
            match outputs.as_slice() {
                [(slot, executor::plan::WindowValue::RowNumber)] => write!(description, "Row number into slot {}", slot.0)?,
                _ => write!(description, "Window rows ({} outputs)", outputs.len())?,
            }
            describe_window(description, partition, peers)
        }
        PhysicalNode::LockRows { .. } => write!(description, "LockRows"),
        PhysicalNode::Page { count, offset, .. } => match offset {
            Some(offset) => write!(description, "Limit {count} Offset {offset}"),
            None => write!(description, "Limit {count}"),
        },
        PhysicalNode::Limit { count, offset, .. } => match (*count, *offset) {
            (_, 0) => write!(description, "Limit {count}"),
            (u64::MAX, _) => write!(description, "Offset {offset}"),
            _ => write!(description, "Limit {count} Offset {offset}"),
        },
        PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            writeln!(description, "Subquery filter")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            inner_plan(description, inner, false)
        }
        PhysicalNode::Join { outer, inner, method, condition } => {
            use executor::plan::JoinMethod;
            let hash_label;
            let (label, probe) = match method {
                JoinMethod::NestedLoop { probe } => ("Nested loop join", probe.is_some()),
                JoinMethod::Hash { .. } | JoinMethod::RecordHash { .. } => ("Hash Join", false),
                JoinMethod::HashPairs { build_left, .. } => {
                    let kind = hash_pair_type(condition.output, condition.left_nulls.is_some(), *build_left);
                    if kind == "Inner" {
                        ("Hash Join", false)
                    } else {
                        hash_label = format!("Hash {kind} Join");
                        (hash_label.as_str(), false)
                    }
                }
                JoinMethod::CountedHash { .. } => ("Hash Join",false),
                JoinMethod::HashRightSemi { .. } => ("Hash Right Semi Join",false),
                JoinMethod::MergeRightAnti { .. } => ("Merge Right Anti Join", false),
                JoinMethod::ConstantFull { .. } => ("Merge Full Join", false),
                JoinMethod::Merge { .. } | JoinMethod::RecordMerge { .. } | JoinMethod::MergeUsing { .. } | JoinMethod::MergeFromRight { .. } | JoinMethod::MergeDescending { .. } | JoinMethod::OrderedFull { .. } => ("Merge Join", false),
            };
            write!(description, "{label}")?;
            if matches!(method, JoinMethod::HashPairs { build_left: true, .. }) {
                inner_plan(description, inner, false)?;
                writeln!(description)?;
                describe_node(description, outer, indent + 2, table_name, index_name)
            } else {
                writeln!(description)?;
                describe_node(description, outer, indent + 2, table_name, index_name)?;
                inner_plan(description, inner, probe)
            }
        }
        PhysicalNode::IndexNestedLoopJoin(join) => {
            writeln!(description, "Index nested loop join (outer slot {})", join.outer_slot.0)?;
            describe_node(description, &join.outer, indent + 2, table_name, index_name)?;
            write!(description, "\n{:width$}INDEX PROBE on {} using {}", "", name(table_name(&join.inner.table)),
                name(index_name(&join.inner.index)), width = indent + 2)
        }
    }?;
    if let Some(input) = node.unary_input() {
        description.push('\n');
        describe_node(description, input, indent + 2, table_name, index_name)?;
    }
    Ok(())
}

pub(crate) enum SelectPurpose<'a> {
    Returning { parameters: binding::state::Parameters<'a>, insert: bool },
    /// The first range supplies an internal locator. Check SELECT on
    /// explicit target references and all independent source ranges.
    JoinedWrite(binding::state::Parameters<'a>),
    WriteSource(binding::state::Parameters<'a>),
    Execute(binding::state::Parameters<'a>),
    Explain(binding::state::Parameters<'a>),
    View,
}

enum StoredAccess {
    Caller,
    Owner(catalog_types::Oid),
}

pub(crate) struct AnalyzedSelect<'sql, C: ReadCatalog> {
    pub(crate) query: query::Query<'sql>,
    pub(crate) write_input: Option<crate::write::WriteInput>,
    stored_access: Option<StoredAccess>,
    views: std::collections::BTreeSet<catalog_types::Oid>,
    catalog: C,
    tables: Vec<ReadTable<C::Metadata>>,
    parallel: bool,
    index_scan: bool,
    joins: codegen::JoinMethods,
    collapse: crate::settings::CollapseLimits,
    timeout_hint_us: Option<u64>,
}

impl AnalyzedSelect<'_, &crate::rows::Access<'_>> {
    pub(crate) fn cursor_locator(&mut self) -> error::Result<Option<::catalog::RelationVersion>> {
        let [table] = self.tables.as_slice() else { return Ok(None) };
        let query = &mut self.query;
        let Some(key) = table.primary_key else { return Ok(None) };
        if !matches!(&table.handle, crate::rows::Source::Stored(..))
            || !matches!(query.relations.as_slice(), [query::RangeTableEntry::Table(_)])
            || query.options.distinct || query.set.is_some() || query.grouping.is_some()
            || !query.having.is_empty() || !query.order.is_empty()
            || query.projection.iter().any(|item| {
                item.expression.contains_aggregate() || item.expression.contains_window()
                    || item.expression.contains_set_returning_call()
            })
        {
            return Ok(None);
        }
        let column = table.columns.columns.iter().find(|column| column.id == key)
            .ok_or_else(sql_error::invalid_row)?;
        let var = query::Var {
            relation: query::RelationIndex(0),
            identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(column.id)),
            column_type: column.column_type.clone(),
            width: column.width,
            generated: false,
        };
        query.projection.push(query::TargetEntry {
            sql_type: Some(column.column_type.sql_type.clone()),
            expression: query::Expr::Column(query::ColumnRef::Column(var)),
            source_name: Default::default(), original_name: None, display_name: Default::default(),
            from_star: false, explicit_alias: false, parameter_template: None,
        });
        Ok(Some(::catalog::RelationVersion {
            oid: table.columns.id,
            revision: table.columns.version,
        }))
    }
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn can_inline_cte(&self) -> bool {
        self.views.is_empty() && !self.query.locks_rows() && !self.query.contains_volatile_calls()
    }
    pub(crate) fn range_slots(&self, range: usize) -> Option<&[u64]> {
        let query::RangeTableEntry::Table(reference) = self.query.relations.get(range)? else { return None };
        Some(&self.tables.iter().find(|t| t.columns.id == reference.id)?.slots)
    }

    pub(crate) fn single_base_table(&self) -> Option<&ReadTable<C::Metadata>> {
        match self.tables.as_slice() {
            [table] if self.views.is_empty() => Some(table),
            _ => None,
        }
    }
}

struct SelectCatalog<'a, C: ReadCatalog> {
    binder: Binder<'a>,
    returning: bool,
    sources: RefCell<ReadSources<C>>,
}

struct ReadSources<C: ReadCatalog> {
    catalog: C,
    tables: Vec<ReadTable<C::Metadata>>,
    views: BTreeSet<catalog_types::Oid>,
    checks: ColumnChecks,
}

impl<C: ReadCatalog> StatementCatalog for SelectCatalog<'_, C> {
    fn binder(&self) -> &Binder<'_> {
        &self.binder
    }

    fn lookup_source(&self, name: &TableName<'_>) -> error::Result<RelationLookup> {
        let mut sources = self.sources.borrow_mut();
        let ReadSources { catalog, tables, views, checks } = &mut *sources;
        let reference = TableReference {
            schema: name.schema_explicit.then_some(name.schema),
            name: name.name,
        };
        let Some(source) = catalog.lookup_source(reference, checks)? else {
            return Ok(RelationLookup::Missing);
        };
        let schema = match source {
            ReadSource::Base(mut table) => {
                if self.returning {
                    table.columns.columns.push(catalog_types::Column {
                        id: catalog::XMAX_COLUMN,
                        name: b"xmax".to_vec(),
                        visibility: catalog_types::ColumnVisibility::Hidden,
                        width: catalog_types::ColumnWidth::Default,
                        not_null_for_read: true,
                        auto_increment: false,
                        generated: false,
                        column_type: binding::column_type(sql_types::Oid::XID.sql_type(), false)?,
                    });
                    table.slots.push(catalog::XMAX_COLUMN);
                }
                let schema = table.columns.clone();
                tables.push(table);
                schema
            }
            ReadSource::View(schema) => {
                views.insert(schema.id);
                schema
            }
        };
        Ok(RelationLookup::Table(schema))
    }
}

mod inline;

/// Resolve and authorize one SELECT. A view stores this tree before rewrite.
pub(crate) fn analyze_select<'sql, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    schema: &'sql [u8],
    query: QuerySource<'sql>,
    purpose: SelectPurpose<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<AnalyzedSelect<'sql, C>> {
    let QuerySource {
        node,
        source: sql,
        settings,
    } = query;
    let query = node.as_query().ok_or_else(sql_error::unsupported)?;
    let (parallel, timeout_hint_us) =
        binding::native_read_options(query).ok_or_else(sql_error::unsupported)?;
    let mut context = settings.binding(schema, parallel);
    context.retain_column_labels = matches!(purpose, SelectPurpose::Explain(_));
    let parameters = match purpose {
        SelectPurpose::Returning { parameters, .. } | SelectPurpose::Execute(parameters)
        | SelectPurpose::Explain(parameters) | SelectPurpose::WriteSource(parameters)
        | SelectPurpose::JoinedWrite(parameters) => parameters,
        SelectPurpose::View => {
            context.view_definition = true;
            binding::state::Parameters::Simple
        }
    };
    let catalog = catalog()?;
    let input = match parameters {
        binding::state::Parameters::Bound(_, _) => None,
        _ => catalog.input_settings().zip(catalog.transaction_micros())
            .map(|(settings, transaction)| crate::temporal::Input::new(settings, transaction)),
    };
    let languages = catalog.languages();
    let statement = SelectCatalog {
        binder: Binder::new(resolver, parameters)
            .with_temporal_input(input.as_ref().map(|i| i as &dyn binding::TemporalConverter))
            .with_language_errors(move |call, name, ty| {
                match languages.handler(call.language) {
                    Ok(handler) => handler.unresolved_argument(name, ty),
                    Err(error) => error,
                }
            }),
        returning: matches!(purpose, SelectPurpose::Returning { .. }),
        sources: RefCell::new(ReadSources {
            catalog,
            tables: Vec::new(),
            views: BTreeSet::new(),
            checks: ColumnChecks {
                definition: matches!(purpose, SelectPurpose::View),
                returning: matches!(purpose, SelectPurpose::Returning { insert: true, .. } | SelectPurpose::JoinedWrite(_)),
                ..ColumnChecks::default()
            },
        }),
    };
    let bound = if matches!(purpose, SelectPurpose::WriteSource(_) | SelectPurpose::JoinedWrite(_)) {
        binding::bind_write_source(node, sql, context, &statement)
    } else {
        binding::bind_native_read(node, sql, context, &statement)
    };
    let ReadSources { mut catalog, tables, views, checks } = statement.sources.into_inner();
    // Check privilege even when binding rejected a column on a table it resolved.
    for table in &tables {
        catalog.authorize_select(&table.handle)?;
    }
    let mut bound = bound?.ok_or_else(sql_error::unsupported)?;
    checks.enforce(&bound)?;
    if matches!(purpose, SelectPurpose::Execute(_) | SelectPurpose::Explain(_)) {
        values_array::plan(&mut bound);
        scalar_source::fold(&mut bound);
        if let [source] = &mut bound.relations[..] {
            if let Some(derived) = inline::expand(resolver, settings, source) {
                *source = derived;
            }
        }
    }
    Ok(AnalyzedSelect {
        query: bound,
        write_input: None,
        stored_access: None,
        views,
        catalog,
        tables,
        parallel: parallel && settings.parallel_scan,
        index_scan: settings.index_scan,
        joins: settings.joins,
        collapse: settings.collapse,
        timeout_hint_us,
    })
}

/// Admit the SQL clauses implemented by the native read pipeline.
/// Compile a SELECT against catalog metadata and the caller's SELECT privileges.
pub fn prepare_select<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    schema: &[u8],
    query: QuerySource<'_>,
    parameters: binding::state::Parameters<'_>,
    scans: ScanParameters<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let analyzed = analyze_select(resolver, schema, query, SelectPurpose::Execute(parameters), catalog)?;
    plan_observing_rewrite(resolver, analyzed, scans, |_| Ok(()))
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn plan(self, resolver: ::catalog::Resolver<'_, '_>) -> error::Result<CompiledQuery<C::Table, C::Index>> {
        plan_observing_rewrite(resolver, self, ScanParameters::Execute(&[]), |_| Ok(()))
    }
}

/// Stored rules have no live table handles. Reopen all referenced relations
/// using the rule owner's permissions before planning the refresh.
pub(crate) fn plan_stored<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, owner: catalog_types::Oid, query: query::Query<'static>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    stored_definition(resolver, catalog, owner, query)?.plan(resolver)
}

pub(crate) fn stored_definition<'q, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, owner: catalog_types::Oid, query: query::Query<'q>,
) -> error::Result<AnalyzedSelect<'q, C>> {
    plan_definition(resolver, catalog, StoredAccess::Owner(owner), query)
}

pub(crate) fn plan_policy<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, query: query::Query<'static>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_definition(resolver, catalog, StoredAccess::Caller, query)?.plan(resolver)
}

fn plan_definition<'q, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, access: StoredAccess, query: query::Query<'q>,
) -> error::Result<AnalyzedSelect<'q, C>> {
    for oid in query.called_functions() {
        resolver.require_execute(oid)?;
    }
    Ok(AnalyzedSelect {
        query, catalog, write_input: None, stored_access: Some(access), views: Default::default(), tables: Vec::new(),
        parallel: false, index_scan: true, joins: codegen::JoinMethods::default(), collapse: Default::default(), timeout_hint_us: None,
    })
}

/// Locking clauses require UPDATE on at least one column of each
/// named target, and the same right through each view owner.
fn authorize_row_locks(
    resolver: ::catalog::Resolver<'_, '_>, query: &mut query::Query<'_>, via: Option<catalog_types::Oid>,
) -> error::Result<()> {
    use query::RangeTableEntry;
    if query.lock.is_some() {
        for (slot, source) in query.relations.iter().enumerate() {
            if !query.lock_targets.is_empty() && !query.lock_targets.contains(&query::RelationIndex(slot)) { continue; }
            let table = match source {
                RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => table,
                _ => continue,
            };
            if table.id == catalog_types::Oid::INVALID { continue; }
            let relation = resolver.relation(::catalog::TableName {
                schema: std::str::from_utf8(&table.schema)?, table: std::str::from_utf8(&table.name)?,
            })?.ok_or(::catalog::Error::TableNotFound)?;
            relation.column_access(resolver.current_role()?, via,
                sql_types::postgres::acl::Privileges::UPDATE, false)?;
        }
        // Move a single unfiltered lock into the view's scan. Never lock
        // the entire inner relation on behalf of a filtered outer query.
        if query.filter.is_empty() && query.limit.is_none() {
            if let [RangeTableEntry::View { query: child, .. }] = &mut query.relations[..] {
                if child.lock.is_none() {
                    child.lock = query.lock.take();
                    query.lock_targets.clear();
                }
            }
        }
    }
    for child in &mut query.subqueries { authorize_row_locks(resolver, child, via)?; }
    for cte in &mut query.common_tables { authorize_row_locks(resolver, &mut cte.query, via)?; }
    for source in &mut query.relations {
        match source {
            RangeTableEntry::Derived { query, .. } => authorize_row_locks(resolver, query, via)?,
            RangeTableEntry::View { table, query } => authorize_row_locks(resolver, query, Some(table.id))?,
            _ => (),
        }
    }
    Ok(())
}

/// A direct call on simple attributes can be cheaper than one operator.
/// Never move an untrusted expression ahead of a security barrier.
pub(crate) fn inexpensive_filter(predicate: &query::Predicate, barrier: bool) -> bool {
    // A direct built-in integer comparison can be used as an index
    // qualification even across a security barrier.
    if let query::Predicate::Compare { operator,
        left: Expr::Column(ColumnRef::Column(var)), right: Expr::SignedInteger { .. }, ..
    } = predicate {
        return var.column_type.sql_type.is_signed_integer() && codegen::key_comparison(*operator).is_some();
    }
    if let query::Predicate::Compare { operator,
        left: Expr::Column(ColumnRef::Column(var)),
        right: Expr::Call { function: query::Function::Cast | query::Function::CatalogCast { .. },
            operands, return_type, .. }, ..
    } = predicate {
        return var.column_type.sql_type.is_floating() && return_type.is_floating()
            && matches!(operands.as_ref(), [Expr::SignedInteger { .. }])
            && codegen::key_comparison(*operator).is_some();
    }
    let (query::Predicate::Truth(expr) | query::Predicate::Not(expr)) = predicate else { return false };
    let Expr::Call { sql: Some(def), operands, .. } = expr else { return false };
    def.cost < 1.0 && (!barrier || def.leakproof)
        && operands.iter().all(|arg| matches!(arg, Expr::Column(ColumnRef::Column(_))))
}

fn order_view_filters(
    resolver: ::catalog::Resolver<'_, '_>, query: &mut query::Query<'_>,
) -> error::Result<()> {
    let [query::RangeTableEntry::View { table, query: child }] = &mut query.relations[..] else { return Ok(()) };
    if query.filter.is_empty() || query.lock.is_some() || child.lock.is_some()
        || child.limit.is_some() || child.grouping.is_some() || child.set.is_some() || child.options.distinct
        || child.relations.len() != 1 {
        return Ok(());
    }
    let barrier = resolver.security_barrier(table.id)?;
    let unfiltered = child.filter.is_empty();
    if unfiltered {
        // Move a comparison through a plain projection only if it cannot
        // change a row count, cross a barrier or suppress volatile effects.
        if barrier || query.filter.len() != 1 || !query.subqueries.is_empty()
            || !child.having.is_empty() || !child.order.is_empty() || !child.subqueries.is_empty()
            || !matches!(child.relations.as_slice(), [query::RangeTableEntry::Table(_)])
            || child.projection.iter().any(|e| {
                let expr = &e.expression;
                !expr.is_immutable() || expr.contains_window() || expr.contains_aggregate()
                    || expr.contains_set_returning_call()
            })
        {
            return Ok(());
        }
    } else if !child.projection.iter().all(|e|
        matches!(e.expression, Expr::Column(_) | Expr::Subquery { kind: query::SubqueryKind::Scalar, .. }))
    {
        return Ok(());
    }
    let mut early = Vec::new();
    query.filter.retain(|predicate| {
        if unfiltered {
            if !matches!(predicate, query::Predicate::Compare { .. }) || !predicate.is_immutable() {
                return true;
            }
        } else if !inexpensive_filter(predicate, barrier) { return true; }
        let mut pushed = predicate.clone();
        let mut invalid = false;
        pushed.substitute_columns(&mut |var, level| {
            let field = var.catalog_id().and_then(|id| id.0.checked_sub(1))
                .and_then(|slot| child.projection.get(slot as usize))
                .filter(|entry| matches!(entry.expression, Expr::Column(_)));
            invalid |= level != 0 || var.relation.0 != 0 || field.is_none();
            Some(field?.expression.clone())
        });
        if invalid { return true; }
        early.push(pushed);
        false
    });
    child.filter.splice(..0, early);
    Ok(())
}

mod set_inputs;
pub(crate) mod values_array;

/// A non-null constant or a local NOT NULL column contributes exactly
/// one row. Don't discard computations, outer references, join-nullable
/// columns, DISTINCT inputs or ordering requirements.
fn simplify_count(resolver: ::catalog::Resolver<'_, '_>, bound: &mut query::Query<'_>) -> error::Result<()> {
    use query::Expr;
    use sql_types::postgres::builtins::procedure as proc;

    let plain = matches!(bound.relations.as_slice(), [query::RangeTableEntry::Table(_)]);
    let mut supported = None;
    for target in &mut bound.projection {
        let Expr::Aggregate(call) = &mut target.expression else { continue };
        let Some(function) = &mut call.function else { continue };
        if function.oid != proc::COUNT_ANY || call.distinct || !call.order.is_empty() { continue; }
        let [arg] = call.arguments.as_slice() else { continue };
        if !matches!(arg, Expr::Literal(_) | Expr::Boolean(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
            && !(plain && matches!(arg, Expr::Column(_)) && !arg.nullable())
        {
            continue;
        }
        if supported.is_none() {
            let input = resolver.aggregate(proc::COUNT_ANY)?;
            let star = resolver.aggregate(proc::COUNT_STAR)?;
            supported = Some(resolver.routine_support(proc::COUNT_ANY)? == proc::INT8INC_SUPPORT
                && input.transition == proc::INT8INC_ANY && star.transition == proc::INT8INC
                && input.initial_value == star.initial_value && input.final_function == star.final_function);
        }
        if supported == Some(true) {
            function.oid = proc::COUNT_STAR;
            call.arguments.clear();
        }
    }
    Ok(())
}

/// EXPLAIN can inspect the actual expanded tree before optimization consumes it.
pub(crate) fn plan_observing_rewrite<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    scans: ScanParameters<'_>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_with_origins(resolver, analyzed, scans, None, observe)
}

/// Only EXPLAIN observes the input boundaries erased by lowering.
pub(crate) trait PlanOrigins<T, I> {
    fn target_observer(&self) -> codegen::TargetObserver;
    fn retained_definitions(&mut self, owner: &query::Query<'_>);
    fn partition(&self, parent: &T, leaf: &T);
    fn complete_parent(&self, leaves: &[&T], parent: &T);
    fn partition_pairs(&self, parents: [&T; 2], pairs: &[[(T, f32); 2]]) {
        for pair in pairs {
            for (parent, (leaf, _)) in parents.into_iter().zip(pair) {
                self.partition(parent, leaf);
            }
        }
    }
    fn work_table(&mut self, key: &std::sync::Arc<scalar::PhysicalExpr>,
        work: &optimizer::WorkTable<'_>, columns: &[query::TargetEntry<'_>]);
    fn function(&mut self, function: &std::sync::Arc<scalar::PhysicalExpr>, argument: &query::Expr,
        alias: &[u8], columns: &[Vec<u8>]);
    fn rebind_function(&mut self, old: &std::sync::Arc<scalar::PhysicalExpr>,
        new: &std::sync::Arc<scalar::PhysicalExpr>);
    fn root(&mut self, replaced_aggregate: bool);
    fn rejected(&mut self, gate: &std::sync::Arc<scalar::PhysicalExpr>, query: &query::Query<'_>,
        resolver: catalog::Resolver<'_, '_>);
    fn empty_join(&mut self, gate: &std::sync::Arc<scalar::PhysicalExpr>, input: &executor::plan::PhysicalNode<T, I>,
        lateral: Option<&executor::plan::Projection>);
    fn expanded(&mut self, query: &query::Query<'_>, resolver: catalog::Resolver<'_, '_>) -> error::Result<()>;
    fn scan(&mut self, scan: &ScanTable<T>, labels: Option<&query::ColumnLabels<'_>>);
    fn inline(&mut self, origin: &ColumnOrigin, input: &executor::plan::Inner<T, I>,
        columns: &[query::TargetEntry<'_>], aliases: &[std::borrow::Cow<'_, [u8]>]);
}

pub(crate) fn plan_with_origins<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    scans: ScanParameters<'_>,
    mut origins_observer: Option<&mut dyn PlanOrigins<C::Table, C::Index>>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let AnalyzedSelect {
        query: mut bound,
        write_input,
        stored_access,
        views,
        mut catalog,
        mut tables,
        parallel,
        index_scan,
        joins,
        collapse,
        timeout_hint_us,
    } = analyzed;
    let stored_owner = match stored_access { Some(StoredAccess::Owner(oid)) => Some(oid), _ => None };
    let expanded = stored_access.is_some() || !views.is_empty();
    if expanded {
        let mut references = 0usize;
        let mut checks = ColumnChecks::default();
        rewrite::expand::<error::Error>(&mut bound, &mut |reference, stack| {
            if stored_access.is_none() && stack.is_empty() && !views.contains(&reference.id) {
                return Ok(None);
            }
            if stack.contains(&reference.id) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_RECURSION,
                    "infinite recursion detected in rules for relation",
                )
                .into());
            }
            references += 1;
            if stack.len() >= 32 || references > 4096 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "view nesting limit exceeded",
                )
                .into());
            }
            match catalog.stored_source(reference, stack.last().copied().or(stored_owner), &mut checks)? {
                ReadSource::Base(table) => {
                    catalog.authorize_select(&table.handle)?;
                    tables.push(table);
                    Ok(None)
                }
                ReadSource::View(query) => Ok(Some(query)),
            }
        })?;
        checks.enforce(&bound)?;
        order_view_filters(resolver, &mut bound)?;
        if let Some(observer) = &mut origins_observer { observer.expanded(&bound, resolver)?; }
    }
    authorize_row_locks(resolver, &mut bound, stored_owner)?;
    let has_write_target = write_input.is_some();
    if let Some(input) = write_input {
        input.project(&mut bound)?;
    }
    rewrite::expand_virtuals(&mut bound, tables.iter().filter(|table| !table.virtuals.is_empty()).map(|table| {
        // A physical key (or tableoid on a keyless source) is never NULL
        // on a real tuple, even if every user column can be NULL.
        let columns = &table.columns.columns;
        let presence = columns.iter().find(|c| Some(&c.id) == table.row_key.first())
            .or_else(|| columns.iter().find(|c| c.id == catalog::TABLE_OID_COLUMN))
            .map(|column| query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(column.id)),
                column_type: column.column_type.clone(),
                generated: false, width: column.width,
            });
        (table.columns.id, (&table.virtuals, presence))
    }));
    debug_assert!(bound.has_valid_conditions(), "invalid condition before rewrite");
    rewrite::query(&mut bound);
    debug_assert!(bound.has_valid_conditions(), "invalid condition after rewrite");
    simplify_count(resolver, &mut bound)?;
    set_inputs::plan(resolver, &mut bound)?;
    let mut discarded = Vec::new();
    let retained = optimizer::prune_scalar_outputs(&mut bound, &mut discarded);
    optimizer::collapse_from(&mut bound, collapse.from);
    prune::suffix(resolver, &mut bound, &mut discarded, has_write_target)?;
    if bound.relations.len() <= collapse.join {
        if !has_write_target { joins::reorder(resolver, &mut bound)?; }
        associate::left_inputs(&mut bound);
    }
    for child in &mut bound.subqueries {
        if child.relations.len() <= collapse.join && associate::has_outer_gate(child) {
            associate::left_inputs(child);
        }
    }
    associate::post_filter(&mut bound);
    if let Some(threshold) = collapse.geqo_threshold.filter(|_| !has_write_target) {
        geqo::reorder(resolver, &mut bound, threshold, collapse.join)?;
        for child in &mut bound.subqueries {
            geqo::reorder(resolver, child, threshold, collapse.join)?;
        }
    }
    full::validate(&bound)?;
    observe(&bound)?;
    presence::guard(&mut bound, &tables);
    if let ScanParameters::Execute(params) = scans {
        use variables::{Key, Value};
        let settings = catalog.input_settings();
        let order = match settings.and_then(|s| s.get(Key::DateStyle)) {
            Some(Value::Text(style)) => sql_types::postgres::DateOrder::from_style(style),
            _ => sql_types::postgres::DateOrder::Mdy,
        };
        let clock = match settings.and_then(|s| s.get(Key::TimeZone)) {
            Some(Value::TimeZone(zone)) => crate::StatementClock(zone.clone()),
            _ => crate::StatementClock::UTC,
        };
        sql_function::with_input_context(order, &clock, catalog.transaction_micros(), |functions| {
            let state = scalar::ExpressionState::default();
            let eval = scalar::EvalContext::new(functions, &state, scalar::ExecControl::default());
            // A generic plan must not depend on this execution's values.
            let params = if matches!(settings.and_then(|s| s.get(Key::PlanCacheMode)),
                Some(Value::Text(mode)) if mode == "force_generic_plan") { &[][..] } else { params };
            ConditionalPlanner::fold_limits(&mut bound, eval, params);
            let planner = ConditionalPlanner { params, scope: &bound, eval };
            if bound.relations.is_empty() && bound.filter.is_empty() && bound.having.is_empty()
                && bound.limit.is_none() && bound.grouping.is_none() && bound.order.is_empty() && bound.set.is_none()
            {
                bound.projection.iter().try_for_each(|target| planner.unconditional(&target.expression))
            } else {
                planner.query()
            }
        })?;
    }
    let reject = prune::empty_filter(&bound).then(|| {
        let gate = scalar::PhysicalExpr::constant(scalar::ScalarValue::boolean(false),
            sql_types::Oid::BOOL.sql_type());
        if let Some(observer) = &mut origins_observer {
            observer.rejected(&gate, &bound, resolver);
        }
        gate
    });
    let scalar_safety = scalar_function_safety(&bound);
    let requires_transaction = bound.requires_transaction();
    let locks_rows = bound.locks_rows();
    let mut storage = StorageCatalog { resolver, scans, locks_rows, origins_observer, catalog: &mut catalog, tables, index_scan, joins };
    let mut init_plans = None;
    if let Some(indices) = retained {
        let [query::RangeTableEntry::Derived { query, .. }] = bound.relations.as_mut_slice() else {
            return Err(sql_error::invalid_row());
        };
        if let Some(observer) = &mut storage.origins_observer {
            observer.retained_definitions(query);
        }
        let mut plans = Vec::new();
        // Pull-based definitions have no remaining readers. Compile them
        // normally for EXPLAIN, without opening a scan at execution.
        for &i in indices.iter().rev() {
            let definition = query.common_tables.remove(i);
            let optimized = optimizer::optimize(definition.query)?;
            discarded.extend(optimized.unused_sources);
            let (lowered, _) = codegen::generate(optimized.plan, &mut storage, parallel)?;
            plans.push((i, lowered.plan));
        }
        plans.reverse();
        init_plans = Some(plans);
    }
    let optimizer::OptimizedQuery { plan: logical, unused_sources } = optimizer::optimize(bound)?;
    for source in unused_sources.into_iter().chain(discarded) {
        storage.take_handle(&source)?;
    }
    let (mut physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if let Some(gate) = reject {
        if let Some(observer) = &mut storage.origins_observer {
            observer.empty_join(&gate, &physical.plan.root, None);
        }
        physical.plan.root = executor::plan::PhysicalNode::Filter {
            input:Box::new(executor::plan::PhysicalNode::OneRow),
            predicates:vec![gate],
        };
    }
    if !storage.tables.is_empty() { return Err(sql_error::unsupported()); }
    let mut plan = make_plan(physical, origins)?;
    plan.retained_ctes = init_plans;
    if index_scan && joins.nested_loop {
        catalog_paths::restrict(&catalog, plan.root_mut())?;
    }
    if !locks_rows && !requires_transaction && plan.retained_ctes.is_none() && catalog.debug_worker(plan.root()) {
        let root = plan.root_mut();
        let child = std::mem::replace(root, PhysicalNode::OneRow);
        *root = PhysicalNode::Gather {
            input: Box::new(child), mode: executor::plan::GatherMode::SingleCopy, splits: vec![], leader_end: None, keys: vec![],
        };
    }
    plan.scalar_safety = scalar_safety;
    plan.requires_transaction = requires_transaction;
    plan.locks_rows = locks_rows;
    plan.expanded = expanded;
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

struct StorageCatalog<'a, 'b, C: ReadCatalog> {
    locks_rows: bool,
    origins_observer: Option<&'b mut dyn PlanOrigins<C::Table, C::Index>>,
    scans: ScanParameters<'a>,
    resolver: ::catalog::Resolver<'a, 'a>,
    index_scan: bool,
    joins: codegen::JoinMethods,
    catalog: &'a mut C,
    tables: Vec<ReadTable<C::Metadata>>,
}

impl<C: ReadCatalog> StorageCatalog<'_, '_, C> {
    fn take_handle(&mut self, source: &RelationRef<'_>) -> error::Result<ReadTable<C::Metadata>> {
        let index = self.tables.iter().position(|t| t.columns.id == source.id && t.columns.version == source.version)
            .ok_or_else(sql_error::unsupported)?;
        Ok(self.tables.remove(index))
    }
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, '_, C> {
    fn function_type(&self, oid: sql_types::Oid) -> error::Result<SqlType> { Ok(self.resolver.function_type(oid)?) }
    type Table = C::Table;
    type Index = C::Index;
    type Error = error::Error;

    fn observe_work_table(&mut self, key: &std::sync::Arc<scalar::PhysicalExpr>,
        work: &optimizer::WorkTable<'_>, columns: &[query::TargetEntry<'_>]) {
        if let Some(observer) = &mut self.origins_observer { observer.work_table(key, work, columns); }
    }

    fn observe_function(&mut self, function: &std::sync::Arc<scalar::PhysicalExpr>,
        argument: &query::Expr, alias: &[u8], columns: &[Vec<u8>]) {
        if let Some(observer) = &mut self.origins_observer { observer.function(function, argument, alias, columns); }
    }

    fn rebind_function(&mut self, old: &std::sync::Arc<scalar::PhysicalExpr>,
        new: &std::sync::Arc<scalar::PhysicalExpr>) {
        if let Some(observer) = &mut self.origins_observer { observer.rebind_function(old, new); }
    }

    fn observe_empty_join(&mut self, gate: &std::sync::Arc<scalar::PhysicalExpr>,
        input: &executor::plan::PhysicalNode<Self::Table, Self::Index>,
        lateral: Option<&executor::plan::Projection>) {
        if let Some(observer) = &mut self.origins_observer { observer.empty_join(gate, input, lateral); }
    }

    fn retain_probe_layouts(&self) -> bool {
        self.origins_observer.is_some()
    }

    fn target_observer(&self) -> Option<codegen::TargetObserver> {
        self.origins_observer.as_ref().map(|observer| observer.target_observer())
    }

    fn observe_root(&mut self, replaced_aggregate: bool) {
        if let Some(observer) = &mut self.origins_observer { observer.root(replaced_aggregate); }
    }

    fn observe_inline(&mut self, origin: &ColumnOrigin, input: &executor::plan::Inner<Self::Table, Self::Index>,
        columns: &[query::TargetEntry<'_>], aliases: &[std::borrow::Cow<'_, [u8]>]) {
        if let Some(observer) = &mut self.origins_observer { observer.inline(origin, input, columns, aliases); }
    }

    fn routine_support(&self, oid: sql_types::Oid) -> error::Result<sql_types::Oid> {
        Ok(self.resolver.routine_support(oid)?)
    }

    fn user_aggregate(
        &self, oid: sql_types::Oid, inputs: &[sql_types::SqlType], moving: bool,
    ) -> error::Result<std::sync::Arc<executor::plan::Transition>> {
        use binding::state::{Binder, Parameters};
        use sql_types::Oid;
        let def = self.resolver.user_aggregate(oid, moving, inputs)?;
        let state = match def.state {
            Oid::ANYELEMENT | Oid::ANYARRAY => inputs.first().ok_or_else(sql_error::unsupported)?.clone(),
            oid => self.resolver.aggregate_type(oid)?,
        };
        let binder = Binder::new(self.resolver, Parameters::Simple);
        let program = |oid, types: &[sql_types::SqlType]| -> error::Result<_> {
            use sql_types::postgres::builtins::procedure;
            if procedure::signature(oid).is_some_and(|s| s.support_only) {
                // Support-only functions have pg_proc rows but no scalar SQL routine.
                let sig = self.resolver.aggregate_support_signature(oid)?;
                self.resolver.require_execute(oid)?;
                let [state, input] = types else { return Err(sql_error::unsupported()) };
                if sig.args != [Oid::ANYARRAY, Oid::ANYARRAY] || sig.result != Oid::ANYARRAY
                    || !sig.null_behavior.is_strict() || state.oid() != input.oid()
                {
                    return Err(sql_error::unsupported());
                }
                let greatest = procedure::extremum(oid).ok_or_else(sql_error::unsupported)?;
                if !sql_types::postgres::Array::supports_order(state.oid()) && state.oid() != Oid::RECORD_ARRAY {
                    return Err(sql_error::unsupported());
                }
                // Strict transition processing already excluded NULLs. PostgreSQL
                // chooses the second argument on ties, MinMax retains its first.
                use scalar::{InputSlot, PhysicalExpr, PhysicalExprKind};
                let inputs = vec![
                    PhysicalExpr::input(InputSlot(1), input.clone()),
                    PhysicalExpr::input(InputSlot(0), state.clone()),
                ];
                return Ok(PhysicalExpr::try_new(
                    PhysicalExprKind::MinMax { inputs, greatest, collation: None }, state.clone(),
                )?);
            }
            let callback = self.resolver.aggregate_callback(oid)?;
            let expr = binding::aggregate_callback(&binder, callback, types)?;
            let ids = (1..=types.len() as u64).collect::<Vec<_>>();
            Ok(codegen::session_expression(&expr, &ids)?)
        };
        let mut args = vec![state.clone()];
        args.extend_from_slice(inputs);
        use executor::plan::{Transition, TransitionPhase};
        let mut transition = Transition {
            phase: TransitionPhase::Serial,
            step_oid: def.step,
            state_oid: state.oid(),
            arity: inputs.len(),
            step: program(def.step, &args)?,
            strict: self.resolver.routine_strict(def.step)?,
            inverse: (def.inverse != Oid::INVALID).then(|| program(def.inverse, &args)).transpose()?,
            finish: (def.finish != Oid::INVALID).then(|| program(def.finish, &args[..1])).transpose()?,
            initial: match def.initial {
                Some(s) if state.oid() == Oid::RECORD_ARRAY => scalar::record::anonymous_array_input(&s)?,
                Some(s) if state.record_element().is_some() || state.is_composite() => {
                    let expr = binding::aggregate_seed(&binder, s, state)?;
                    codegen::row_expression(&expr, &[])?.evaluate(&[])?
                }
                Some(s) => crate::postgres_input(s, state.oid(), -1)?,
                None => values::ScalarValue::NULL,
            },
        };
        // Worker calls must be independent of session state. A by-value
        // integer state can cross Gather directly, without a serializer.
        // Combination and finalization both run on the leader.
        if !moving && def.combine != Oid::INVALID && args[0].is_signed_integer()
            && self.resolver.routine_parallel_safe(oid)? && def.step.0 < Oid::FIRST_USER.0
        {
            let combine = Transition {
                phase: TransitionPhase::Combine,
                step_oid: def.combine,
                state_oid: transition.state_oid,
                arity: 1,
                step: program(def.combine, &[args[0].clone(), args[0].clone()])?,
                strict: self.resolver.routine_strict(def.combine)?,
                inverse: None,
                finish: transition.finish.clone(),
                initial: transition.initial.clone(),
            };
            transition.phase = TransitionPhase::Splittable(std::sync::Arc::new(combine));
        }
        Ok(std::sync::Arc::new(transition))
    }

    fn aggregate(
        &self,
        function: query::ProcedureRef,
    ) -> error::Result<sql_types::postgres::routines::AggregateDefinition> {
        if function.operator.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(self.resolver.aggregate(function.oid)?)
    }

    fn hashable_record(&self, oid: sql_types::Oid) -> error::Result<bool> {
        Ok(self.resolver.composite_fields(oid)?.iter().all(|(_, ty)|
            executor::plan::hashable_group_column(ty) && ty.oid().array_element().is_none()))
    }

    fn foreign_join(&self, child: &RelationRef<'_>, parent: &RelationRef<'_>, pairs: &[(u64,u64)])
        -> error::Result<bool> {
        Ok(self.resolver.foreign_join(child.id, parent.id, pairs)?)
    }

    fn strict_join_columns(&self, source: &RelationRef<'_>, columns: &[u64]) -> error::Result<bool> {
        Ok(self.resolver.strict_join_key(source.id, source.only, columns)?)
    }

    fn scan_slot(&self, source: &RelationRef<'_>, column: u64) -> Option<usize> {
        self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)?
            .slots.iter().position(|&id| id == column)
    }

    fn strict_join_key(&self, source: &RelationRef<'_>, column: u64) -> error::Result<bool> {
        self.strict_join_columns(source, &[column])
    }

    fn grouping_key(&self, source: &RelationRef<'_>, columns: &[u64]) -> error::Result<Option<Vec<u64>>> {
        Ok(self.resolver.grouping_key(source.id, source.only, columns)?)
    }

    fn estimated_payload(&self, source: &RelationRef<'_>) -> error::Result<i64> {
        Ok(self.resolver.estimated_payload(source.id)?)
    }

    fn estimated_join_keys(&self, source: &RelationRef<'_>, column: u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_join_keys(source.id, column)?)
    }

    fn nonnull_fraction(&self, source: &RelationRef<'_>, column: u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.nonnull_fraction(source.id, column)?)
    }

    fn estimated_groups(&self, source: &RelationRef<'_>, column: u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_groups(source.id, column)?)
    }

    fn product_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        if let Some(rows) = self.estimated_rows(source)? { return Ok(Some(rows)); }
        // A product needs a relative size even when a heap has variable
        // length columns. Estimate 32 bytes per unmeasured varlena.
        let Some(table) = self.tables.iter().find(|t| t.columns.id == source.id) else {
            return Ok(None);
        };
        let mut bytes = 28;
        for column in &table.columns.columns {
            if column.visibility == catalog_types::ColumnVisibility::Hidden { continue; }
            let width = column.column_type.sql_type.oid().len_bytes();
            bytes += if width > 0 { i32::from(width) } else { 32 };
        }
        Ok(Some((10 * ((8192 - 24) / bytes).max(1)) as f32))
    }

    fn scan_layout(&self, source: &RelationRef<'_>) -> Option<Vec<sql_types::ColumnDesc>> {
        let t = self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)?;
        t.slots.iter().map(|id| Some(t.columns.columns.iter().find(|c| c.id == *id)?.column_type.clone())).collect()
    }

    fn scan_width(&self, source: &RelationRef<'_>) -> Option<usize> {
        self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)
            .map(|table| table.slots.len())
    }

    fn analyzed_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_rows(source.id)?)
    }

    fn estimated_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        if let Some(rows) = self.analyzed_rows(source)? {
            return Ok(Some(rows));
        }
        // Without ANALYZE, estimate heap density over ten initial pages.
        // Leave variable-length layouts to the default join order.
        let Some(table) = self.tables.iter().find(|t| t.columns.id == source.id) else {
            return Ok(None);
        };
        let mut bytes = 24 + 4; // aligned heap tuple header and item pointer
        for column in &table.columns.columns {
            if column.visibility == catalog_types::ColumnVisibility::Hidden { continue; }
            let width = column.column_type.sql_type.oid().len_bytes();
            if width <= 0 { return Ok(None); }
            bytes += i32::from(width);
        }
        Ok(Some((10 * ((8192 - 24) / bytes).max(1)) as f32))
    }

    fn covering_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.catalog.covering_index(table, keys, required)
    }
    fn strict_point_index(&self, table: &Self::Table, key: u64)
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.catalog.strict_point_index(table, key)
    }
    fn required_input(&self, table: &Self::Table, slot: usize) -> error::Result<bool> {
        self.catalog.required_input(table, slot)
    }
    fn record_equality_index(&self, table: &Self::Table, slot: usize)
        -> error::Result<Option<(Self::Index, Vec<sql_types::SqlType>)>> {
        self.catalog.record_equality_index(table, slot)
    }
    fn partial_join_index(&self, table: &Self::Table, key: u64, filters: &[query::Predicate])
        -> error::Result<Option<(Self::Index, executor::plan::IndexSearch)>> {
        self.catalog.partial_join_index(table, key, filters)
    }

    fn positive_key_index(&self, table: &Self::Table, slot: usize)
        -> error::Result<Option<Self::Index>> {
        self.catalog.positive_key_index(table, slot)
    }

    fn probe_partitions(&self, table: &Self::Table, probe: &Self::Table)
        -> error::Result<Vec<(Self::Table, Self::Table, f32)>> {
        let probes = self.catalog.probe_partitions(table, probe)?;
        if let Some(observer) = &self.origins_observer {
            for (leaf, _, _) in &probes {
                observer.partition(table, leaf);
            }
        }
        Ok(probes)
    }
    fn covering_scans_enabled(&self) -> bool { self.catalog.covering_scans_enabled() }
    fn stored_column(&self, table: &Self::Table, slot: usize) -> error::Result<Option<u64>> {
        self.catalog.stored_column(table, slot)
    }
    fn complete_parent(&self, leaves: &[&Self::Table]) -> error::Result<Option<Self::Table>> {
        let table = self.catalog.complete_parent(leaves)?;
        if let (Some(observer), Some(parent)) = (&self.origins_observer, &table) {
            observer.complete_parent(leaves, parent);
        }
        Ok(table)
    }
    fn leaf_covering_index(&self, table: &Self::Table, keys: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.catalog.leaf_covering_index(table, keys)
    }
    fn leaf_key(&self, table: &Self::Table, column: u64)
        -> error::Result<(Option<f32>, Option<Self::Index>)> {
        self.catalog.leaf_key(table, column)
    }
    fn expression_partitions(&self, tables: [&Self::Table; 2], expressions: &[[&query::Expr; 2]])
        -> error::Result<Vec<[(Self::Table, f32); 2]>> {
        let pairs = self.catalog.expression_partitions(tables, expressions)?;
        if let Some(observer) = &self.origins_observer {
            observer.partition_pairs(tables, &pairs);
        }
        Ok(pairs)
    }
    fn leaf_frequencies(&self, table: &Self::Table, column: u64) -> error::Result<Vec<(i64, f32)>> {
        self.catalog.leaf_frequencies(table, column)
    }
    fn leaf_fraction(&self, table: &Self::Table, key: u64, ranges: &[(i64,i64)])
        -> error::Result<Option<f32>> {
        self.catalog.leaf_fraction(table, key, ranges)
    }
    fn partition_slot(&self, table: &Self::Table) -> error::Result<Option<usize>> {
        self.catalog.partition_slot(table)
    }
    fn join_subtrees(&self, tables: [&Self::Table; 2], keys: &[[u64; 2]],
        filters: [&[query::Predicate]; 2], bounds: Option<query::PartitionJoinBounds>) -> error::Result<Vec<[Vec<(Self::Table, f32)>; 2]>> {
        let groups = self.catalog.join_subtrees(tables, keys, filters, bounds)?;
        if let Some(observer) = &self.origins_observer {
            for pair in &groups {
                for (parent, members) in tables.into_iter().zip(pair) {
                    for (leaf, _) in members {
                        observer.partition(parent, leaf);
                    }
                }
            }
        }
        Ok(groups)
    }
    fn aligned_partitions(&self, tables: [&Self::Table; 2], columns: [u64; 2],
        keys: std::ops::RangeInclusive<i64>)
        -> error::Result<Vec<[(Self::Table, f32); 2]>> {
        let pairs = self.catalog.aligned_partitions(tables, columns, keys)?;
        if let Some(observer) = &self.origins_observer {
            observer.partition_pairs(tables, &pairs);
        }
        Ok(pairs)
    }
    fn join_partitions(&self, tables: [&Self::Table; 3], columns: [u64; 3])
        -> error::Result<Vec<codegen::JoinPartition<Self::Table, Self::Index>>> {
        let groups = self.catalog.join_partitions(tables, columns, self.origins_observer.is_some())?;
        if let Some(observer) = &self.origins_observer {
            for group in &groups {
                for (parent, leaf) in tables.into_iter().zip([&group.keys, &group.left, &group.right]) {
                    observer.partition(parent, leaf);
                }
            }
        }
        Ok(groups)
    }
    fn partition_aggregation_enabled(&self) -> bool { self.catalog.partition_aggregation_enabled() }
    fn partition_parallelism(&self, table: &Self::Table, groups: &[Vec<(Self::Table,f32)>])
        -> error::Result<Option<codegen::PartitionParallelism>> {
        self.catalog.partition_parallelism(table, groups)
    }
    fn grouping_partitions(&self, table: &Self::Table, keys: &[query::Expr])
        -> error::Result<Option<Vec<Vec<(Self::Table, f32)>>>> {
        let groups = self.catalog.grouping_partitions(table, keys)?;
        if let (Some(observer), Some(groups)) = (&self.origins_observer, &groups) {
            for (leaf, _) in groups.iter().flatten() {
                observer.partition(table, leaf);
            }
        }
        Ok(groups)
    }
    fn aggregation_partitions(&self, table: &Self::Table)
        -> error::Result<Vec<(Self::Table, f32)>> {
        let leaves = self.catalog.aggregation_partitions(table)?;
        if let Some(observer) = &self.origins_observer {
            for (leaf, _) in &leaves {
                observer.partition(table, leaf);
            }
        }
        Ok(leaves)
    }

    fn extremum_leaves(&self, table: &Self::Table, column: u64)
        -> error::Result<Vec<codegen::ExtremumPath<Self::Table, Self::Index>>> {
        let leaves = self.catalog.extremum_leaves(table, column)?;
        if let Some(observer) = &self.origins_observer {
            for leaf in &leaves {
                observer.partition(table, &leaf.table);
            }
        }
        Ok(leaves)
    }

    fn ordered_leaves(&self, table: &Self::Table, key: &query::Expr)
        -> error::Result<Vec<(Self::Table, Option<Self::Index>)>> {
        let paths = self.catalog.ordered_leaves(table, key)?;
        if let Some(observer) = &self.origins_observer {
            for (leaf, _) in &paths {
                observer.partition(table, leaf);
            }
        }
        Ok(paths)
    }

    fn parameter_index(&self, table: &Self::Table, key: &query::Expr)
        -> error::Result<Option<(Self::Index, usize)>> {
        self.catalog.parameter_index(table, key)
    }

    fn distinct_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<codegen::OrderedIndex<Self::Index>>> {
        self.catalog.distinct_index(table, keys, required)
    }

    fn parallel_aggregate_index(&self, table: &Self::Table, slot: usize, scan: &mut codegen::ParallelScan)
        -> error::Result<Option<Self::Index>> {
        self.catalog.parallel_aggregate_index(table, slot, scan)
    }

    fn parallel_scan(&self, table: &Self::Table, index: bool, first: bool, branches: usize)
        -> error::Result<Option<codegen::ParallelScan>> {
        self.catalog.parallel_scan(table, index, first, branches)
    }

    fn comparison_function(&self, oid: sql_types::Oid) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
        Ok(Some(self.resolver.comparison_function(oid)?))
    }

    fn parallel_safe(&self, oid: sql_types::Oid) -> error::Result<bool> {
        Ok(self.resolver.routine_parallel_safe(oid)?)
    }

    fn sort_enabled(&self) -> bool { self.catalog.sort_enabled() }
    fn seqscan_enabled(&self) -> bool { self.catalog.seqscan_enabled() }

    fn memoize_enabled(&self) -> bool { self.catalog.memoize_enabled() }
    fn work_mem_bytes(&self) -> Option<usize> { self.catalog.work_mem_bytes() }
    fn presorted_aggregate_enabled(&self) -> bool {
        self.catalog.presorted_aggregate_enabled()
    }
    fn incremental_sort_enabled(&self) -> bool { self.catalog.incremental_sort_enabled() }
    fn eager_aggregate_enabled(&self) -> bool { self.catalog.eager_aggregate_enabled() }
    fn hash_aggregation_enabled(&self) -> bool {
        self.catalog.hash_aggregation_enabled()
    }

    fn full_bitmap_index(&self, table: &Self::Table) -> error::Result<Option<Self::Index>> {
        self.catalog.full_bitmap_index(table)
    }

    fn bitmap_key(&self, table: &Self::Table, key: u64, range: bool) -> error::Result<Option<Self::Index>> {
        self.catalog.bitmap_key(table, key, range)
    }
    fn index_scans_enabled(&self) -> bool {
        self.index_scan
    }

    fn is_working_table(&self, table: &Self::Table) -> bool {
        self.catalog.is_working_table(table)
    }

    fn join_methods(&self) -> codegen::JoinMethods {
        self.joins
    }

    fn take_table(&mut self, source: &RelationRef<'_>, filters: &[query::Predicate]) -> error::Result<ScanTable<C::Table>> {
        let table = self.take_handle(source)?;
        // take_handle consumes one entry per range. The remaining count
        // identifies this instance even for two references to the same CTE.
        let handle = self.catalog.prepare_scan(table.handle, self.tables.len(), source.only, filters, table.virtuals, self.scans)?;
        let partition_key = if self.locks_rows { self.catalog.partition_lock_columns(&handle)? } else { None };
        let row_key = partition_key.unwrap_or(table.row_key).into_iter().map(|id| {
            let column = table.columns.columns.iter().find(|c| c.id == id).ok_or_else(sql_error::invalid_row)?;
            Ok((id, column.column_type.sql_type.clone()))
        }).collect::<error::Result<_>>()?;
        let scan = ScanTable {
            handle, slots: table.slots, ordinary: table.ordinary_columns,
            columns: table.columns.columns,
            fulltext: table.fulltext_columns,
            origin: ColumnOrigin {
                schema: table.columns.schema, table: table.name, primary_key: table.primary_key, row_key,
                alias: source.alias.as_deref().unwrap_or(&source.name).to_vec(),
            },
        };
        if let Some(observer) = &mut self.origins_observer { observer.scan(&scan, source.column_labels.as_deref()); }
        Ok(scan)
    }

    fn require_base(&mut self, table: &C::Table) -> error::Result<()> {
        self.catalog.require_base_storage(table)
    }

    fn fulltext(&mut self, table: &C::Table) -> error::Result<Vec<FulltextIndex>> {
        self.catalog.fulltext_indexes(table)
    }

    fn tuple_index(
        &mut self, table: &C::Table, filter: &[query::Predicate], order: &[u64], bounded: bool,
    ) -> error::Result<Option<(C::Index, executor::plan::TupleSearch)>> {
        self.catalog.tuple_index(table, filter, order, bounded)
    }

    fn index<V>(&mut self, table: &C::Table, allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64, bool) -> Option<V>) -> error::Result<Option<(C::Index, V)>> {
        if !self.index_scan { return Ok(None); }
        self.catalog.find_index(table, allowed, key)
    }
}

fn make_plan<T, I>(
    codegen::LoweredQuery { plan, parameter_types, output_columns }: codegen::LoweredQuery<'_, T, I>,
    origins: ColumnOrigins,
) -> error::Result<CompiledQuery<T, I>> {
    let columns = output_columns.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = plan.output.column(slot).ok_or_else(sql_error::unsupported)?;
        let empty = ColumnOrigin::default();
        let ColumnOrigin { schema, alias, table, row_key, .. } =
            origins.get(item.source_relation()).unwrap_or(&empty);
        let catalog_id = match &item.expression {
            Expr::Column(ColumnRef::Column(column)) => column.catalog_id(),
            _ => None,
        };
        let display_length = match &item.expression {
            Expr::Predicate(_) => u32::try_from(item.expression.precision()).ok(),
            _ => None,
        };
        let computed = !matches!(item.expression, Expr::Column(_) | Expr::OutputRef { .. });
        let original_name = item.original_name.map_or_else(Vec::new, |name| name.into_owned());
        Ok(SelectColumn {
            procedure_labels: None,
            descriptor: descriptor.clone(),
            display_length,
            computed,
            primary_key: !matches!(row_key.first(), Some((catalog::TABLE_OID_COLUMN, _)))
                && catalog_id.is_some_and(|CatalogColumnId(id)| row_key.iter().any(|(key, _)| id == *key)),
            schema: schema.clone(),
            table: alias.clone(),
            original_table: table.clone(),
            name: item.display_name.into_owned(),
            original_name,
        })
    }).collect::<error::Result<_>>()?;
    Ok(CompiledQuery { scalar_safety: None, requires_transaction: false, locks_rows: false, expanded: false, retained_ctes: None, plan, parameter_types, columns, timeout_hint_us: None })
}

// Only a single, uncorrelated routine projection can use the debug worker.
// Unclassified expressions stay on the ordinary execution path.
pub(crate) fn scalar_function_safety(query: &query::Query<'_>) -> Option<query::ParallelSafety> {
    use query::{Function, ParallelSafety};

    fn inspect(expr: &Expr, safety: &mut Option<ParallelSafety>) -> Option<()> {
        let operands = match expr {
            Expr::Null | Expr::Boolean(_) | Expr::Literal(_) | Expr::Parameter(_)
                | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } => return Some(()),
            Expr::Call { function: Function::Sql { .. }, sql: Some(def), operands, .. }
                if def.uses_block() && !def.returns_set && !def.result.is_composite()
                    && !def.result.is_domain() && def.result.oid() != sql_types::Oid::RECORD => {
                *safety = Some(safety.map_or(def.parallel, |other| other.max(def.parallel)));
                operands
            }
            Expr::Call { function: Function::Cast | Function::AssignmentCast, operands, .. } => operands,
            _ => return None,
        };
        operands.iter().try_for_each(|operand| inspect(operand, safety))
    }

    if !query.relations.is_empty() || query.lock.is_some()
        || !query.filter.is_empty() || !query.order.is_empty() || query.limit.is_some()
        || !query.subqueries.is_empty() || !query.common_tables.is_empty() || query.set.is_some()
        || query.options.distinct || query.grouping.is_some() || !query.having.is_empty()
    {
        return None;
    }
    let mut safety = None;
    for target in &query.projection {
        inspect(&target.expression, &mut safety)?;
    }
    safety
}
