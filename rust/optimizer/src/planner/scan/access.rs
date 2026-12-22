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

use query::{BoundParameter, BoundWrite, ColumnRef, Comparison, ComparisonOperator, Expr, Predicate, Var};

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
