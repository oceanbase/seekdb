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

//! Derive inclusive storage bounds without discarding residual filters.

use query::{BoundParameter, BoundWrite, ColumnRef, Comparison, ComparisonOperator, ComparisonType, Expr, Predicate, RelationIndex, Var};

#[derive(Clone, Copy)]
pub enum PrimaryKeyOperand {
    Signed(i64),
    Parameter(usize),
}

#[derive(Clone, Copy)]
pub enum PrimaryKeySelection {
    Full,
    Point(PrimaryKeyOperand),
    Range { lower: PrimaryKeyOperand, upper: PrimaryKeyOperand },
}

/// Only literals with a validated storage representation reach codegen.
pub enum IndexKey {
    Signed(i64),
    Name(std::sync::Arc<[u8]>),
}

impl IndexKey {
    pub fn name(ty: &sql_types::SqlType, bytes: &[u8]) -> Option<Self> {
        (ty.oid() == sql_types::Oid::NAME && ty.accepts_bytes(bytes)).then(|| Self::Name(bytes.into()))
    }
}

pub struct TupleSearch {
    pub comparison: Comparison,
    pub bound: Vec<IndexKey>,
    pub bitmap: bool,
}

pub enum IndexSearch {
    Tuple(TupleSearch),
    Point(IndexKey),
    CoveringPoint { column: u64, value: IndexKey },
    SignedRange { lower: i64, upper: i64 },
}

/// Deterministic fallback when cardinality estimates are unavailable.
/// A primary point read bypasses candidate enumeration entirely.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    UniqueEquality,
    BoundedPrimary,
    Equality,
    OpenPrimary,
    IndexRange,
    FullScan,
}

pub struct IndexColumn {
    pub id: u64,
    pub unique: bool,
    pub signed: bool,
    pub use_range: bool,
}

impl IndexColumn {
    pub fn equality_rank(&self) -> Rank {
        if self.unique {
            Rank::UniqueEquality
        } else {
            Rank::Equality
        }
    }
}

/// Recognize a scan-local comparison while preserving the original relation ID.
pub(crate) fn local_relation(predicate: &Predicate) -> Option<RelationIndex> {
    match predicate {
        Predicate::Compare {
            comparison_type: ComparisonType::Value,
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            ..
        } if v.column_type.sql_type.is_signed_integer() => Some(v.relation),
        _ => None,
    }
}

struct SearchKey<'a> {
    column: &'a Var,
    strategy: Comparison,
    value: &'a Expr,
}

/// Native key probes rely on the comparison's original ordering. A remapped
/// operator must still execute as a filter, even if its SQL spelling is unchanged.
pub fn key_comparison(operator: ComparisonOperator) -> Option<Comparison> {
    match operator {
        ComparisonOperator::Native(comparison) => Some(comparison),
        ComparisonOperator::Catalog(procedure) => {
            use sql_types::postgres::builtins::{operator, OperatorName};
            let original = operator(procedure.operator?)?;
            let OperatorName::Comparison(operation) = original.name else {
                return None;
            };
            (original.procedure.oid == procedure.oid).then_some(operation)
        }
    }
}

/// Keep the original predicates on the plan for rechecking.
fn search_keys(filter: &[Predicate]) -> Vec<SearchKey<'_>> {
    let mut keys = Vec::new();
    for predicate in filter {
        match predicate {
            Predicate::Compare {
                operator,
                left,
                right,
                ..
            } => {
                let Some(strategy) = key_comparison(*operator) else {
                    continue;
                };
                if let Expr::Column(ColumnRef::Column(column)) = left {
                    keys.push(SearchKey {
                        column,
                        strategy,
                        value: right,
                    });
                }
                if let Expr::Column(ColumnRef::Column(column)) = right {
                    let strategy = match strategy {
                        Comparison::Ge => Comparison::Le,
                        Comparison::Gt => Comparison::Lt,
                        Comparison::Le => Comparison::Ge,
                        Comparison::Lt => Comparison::Gt,
                        other => other,
                    };
                    keys.push(SearchKey {
                        column,
                        strategy,
                        value: left,
                    });
                }
            }
            Predicate::Between {
                subject: Expr::Column(ColumnRef::Column(column)),
                lower,
                upper,
                operators,
                negated: false,
                ..
            } => {
                for (comparison, value) in operators.iter().zip([lower, upper]) {
                    if comparison.cast.is_some() {
                        continue;
                    }
                    if let Some(strategy) = key_comparison(comparison.operator) {
                        keys.push(SearchKey {
                            column,
                            strategy,
                            value,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    keys
}

fn matching_keys<'a>(
    keys: &'a [SearchKey<'a>],
    id: u64,
    strategy: Comparison,
) -> impl Iterator<Item = (&'a Var, &'a Expr)> {
    keys.iter()
        .filter(move |key| {
            key.strategy == strategy && key.column.catalog_id() == Some(query::CatalogColumnId(id))
        })
        .map(|key| (key.column, key.value))
}

fn key_operand(expression: &Expr) -> Option<PrimaryKeyOperand> {
    match expression {
        Expr::SignedInteger { value, .. } => Some(PrimaryKeyOperand::Signed(*value)),
        Expr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) => {
            Some(PrimaryKeyOperand::Parameter(*index))
        }
        _ => None,
    }
}

fn primary_access(keys: &[SearchKey<'_>], key_id: Option<u64>) -> PrimaryKeySelection {
    let Some(id) = key_id else {
        return PrimaryKeySelection::Full;
    };
    let operand = |strategy| matching_keys(keys, id, strategy).find_map(|(_, value)| key_operand(value));
    if let Some(key) = operand(Comparison::Eq) {
        PrimaryKeySelection::Point(key)
    } else if let (Some(lower), Some(upper)) = (operand(Comparison::Ge), operand(Comparison::Le)) {
        PrimaryKeySelection::Range { lower, upper }
    } else {
        PrimaryKeySelection::Full
    }
}

pub(crate) fn equalities(filter: &[Predicate], id: u64) -> impl Iterator<Item = (&Var, &Expr)> {
    search_keys(filter)
        .into_iter()
        .filter(move |key| {
            key.strategy == Comparison::Eq && key.column.catalog_id() == Some(query::CatalogColumnId(id))
        })
        .map(|key| (key.column, key.value))
}

pub fn signed_range(filter: &[Predicate], column_id: u64) -> Option<(i64, i64)> {
    range(&search_keys(filter), column_id)
}

fn range(keys: &[SearchKey<'_>], column_id: u64) -> Option<(i64, i64)> {
    let mut lower = i64::MIN;
    let mut upper = i64::MAX;
    let mut found = false;
    for key in keys {
        if !key.column.column_type.sql_type.is_signed_integer()
            || key.column.catalog_id() != Some(query::CatalogColumnId(column_id))
        {
            continue;
        }
        let Some(PrimaryKeyOperand::Signed(value)) = key_operand(key.value) else {
            continue;
        };
        match key.strategy {
            Comparison::Gt => lower = lower.max(value.saturating_add(1)),
            Comparison::Ge => lower = lower.max(value),
            Comparison::Lt => upper = upper.min(value.saturating_sub(1)),
            Comparison::Le => upper = upper.min(value),
            _ => continue,
        }
        found = true;
    }
    // The executor rechecks the predicates, including strict bounds at
    // either end of the signed key space.
    found.then_some((lower, upper))
}

/// Collect literal bounds only for reads. Keep the write path and parameter
/// resolution unchanged. Residual predicates still check the exact endpoints.
pub fn read_primary(filter: &[Predicate], key: Option<u64>) -> PrimaryKeySelection {
    let keys = search_keys(filter);
    let base = primary_access(&keys, key);
    if matches!(
        base,
        PrimaryKeySelection::Point(_)
            | PrimaryKeySelection::Range {
                lower: PrimaryKeyOperand::Parameter(_),
                ..
            }
            | PrimaryKeySelection::Range {
                upper: PrimaryKeyOperand::Parameter(_),
                ..
            }
    ) {
        return base;
    }
    match key.and_then(|id| range(&keys, id)) {
        Some((lower, upper)) if lower == upper => {
            PrimaryKeySelection::Point(PrimaryKeyOperand::Signed(lower))
        }
        Some((lower, upper)) => PrimaryKeySelection::Range {
            lower: PrimaryKeyOperand::Signed(lower),
            upper: PrimaryKeyOperand::Signed(upper),
        },
        None => base,
    }
}

/// Writes retain their parameterized bounds. Read-only range tightening
/// must not change which rows a mutating statement will visit.
pub struct OptimizedWrite {
    pub statement: BoundWrite,
    pub selection: PrimaryKeySelection,
}

pub fn optimize_write(statement: BoundWrite, primary: Option<u64>) -> OptimizedWrite {
    let selection = match &statement {
        BoundWrite::Insert(_) => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            primary_access(&search_keys(filter), primary)
        }
    };
    OptimizedWrite { statement, selection }
}
