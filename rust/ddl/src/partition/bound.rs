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

//! Resolve partition datums against the locked parent's key types.
use super::diagnostic;
use crate::host::StatementAccess;
use catalog::partition::{Bound, Datum, PartitionMap, Strategy};
use parser::{Node, PartitionBoundSyntax, PartitionDatumSyntax};
use sql_error::{Diagnostic, SqlState};

pub(super) fn bind(
    node: &Node,
    map: &PartitionMap,
    child: &str,
    access: &impl StatementAccess,
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
) -> error::Result<Bound> {
    use PartitionBoundSyntax::*;
    let evaluate = |item: &Node, i: usize| -> error::Result<Datum> {
        let lookup = binding::state::Binder::simple(resolver);
        let value = binding::bind_scalar_expression(item, context, &lookup, binding::ScalarUse::PartitionBound)?;
        if matches!(value, query::Expr::Null) {
            return Ok(Datum::Null);
        }
        let assigned = binding::assignment_expression(&lookup, value, map.key_type(i))
            .map_err(|error| diagnostic::cast(error, resolver, map, i, item))?;
        access.with_evaluator(|evaluator| Ok(Datum::from_value(&evaluator.scalar(&assigned)?)?))
    };
    let invalid =
        |message: &str| error::Error::from(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION, message));
    let tuple = |items: &[Node]| -> error::Result<Vec<Datum>> {
        items
            .iter()
            .enumerate()
            .map(|(i, item)| match item.partition_datum() {
                Some(PartitionDatumSyntax::Min) => Ok(Datum::Min),
                Some(PartitionDatumSyntax::Max) => Ok(Datum::Max),
                None => match evaluate(item, i)? {
                    Datum::Null => Err(Diagnostic::error(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        "cannot specify NULL in range bound",
                    )
                    .into()),
                    value => Ok(value),
                },
            })
            .collect()
    };
    let syntax = node.partition_bound().ok_or_else(sql_error::syntax)?;
    Ok(match (map.strategy(), syntax) {
        (Strategy::Hash, Default) => {
            return Err(invalid("a hash-partitioned table may not have a default partition"))
        }
        (_, Default) => Bound::Default,
        (Strategy::Range, Range(lo, hi)) => {
            for (label, tuple) in [("FROM", lo), ("TO", hi)] {
                if tuple.len() != map.types().len() {
                    return Err(invalid(&format!(
                        "{label} must specify exactly one value per partitioning column"
                    )));
                }
            }
            let lower = tuple(lo)?;
            let upper = tuple(hi)?;
            for (values, items) in [(&lower, lo), (&upper, hi)] {
                for (pair, item) in values.windows(2).zip(&items[1..]) {
                    let label = match pair[0] {
                        Datum::Min => "MINVALUE",
                        Datum::Max => "MAXVALUE",
                        _ => continue,
                    };
                    if pair[0] != pair[1] {
                        return Err(Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            format!("every bound following {label} must also be {label}"),
                        )
                        .at_offset(item.span().start)
                        .into());
                    }
                }
            }
            if !map.compare(&lower, &upper)?.is_lt() {
                return Err(diagnostic::empty_range(child, map, &lower, &upper, lo[0].span().start));
            }
            Bound::Range(lower, upper)
        }
        (Strategy::List, List(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                if item.partition_datum().is_some() {
                    return Err(Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "cannot use column reference in partition bound expression",
                    )
                    .at_offset(item.span().start)
                    .into());
                }
                let value = evaluate(item, 0)?;
                // The stored bound retains distinct representations (e.g.
                // numeric scales). Overlap with other partitions uses SQL order.
                if !values.contains(&value) {
                    values.push(value);
                }
            }
            Bound::List(values)
        }
        (Strategy::Hash, Hash(0, _)) => {
            return Err(invalid("modulus for hash partition must be an integer value greater than zero"))
        }
        (Strategy::Hash, Hash(m, r)) if r >= m => {
            return Err(invalid("remainder for hash partition must be less than modulus"))
        }
        (Strategy::Hash, Hash(m, r)) => Bound::Hash {
            modulus: m.try_into().map_err(|_| catalog::Error::InvalidPartition)?,
            remainder: r.try_into().map_err(|_| catalog::Error::InvalidPartition)?,
        },
        (strategy, _) => {
            let method = match strategy {
                Strategy::Range => "range",
                Strategy::List => "list",
                Strategy::Hash => "hash",
            };
            return Err(Diagnostic::error(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("invalid bound specification for a {method} partition"),
            )
            .at_offset(node.span().start)
            .into());
        }
    })
}
