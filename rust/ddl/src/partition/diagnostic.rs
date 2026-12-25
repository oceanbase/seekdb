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

//! Translate catalog validation results back to the original bound syntax.
use catalog::{partition::{Conflict, Datum, PartitionMap}, Resolver};
use parser::{Node, PartitionBoundSyntax};
use sql_error::{Diagnostic, SqlState};

pub(super) fn cast(
    error: error::Error, resolver: Resolver<'_, '_>, map: &PartitionMap, i: usize, item: &Node,
) -> error::Error {
    if !error
        .downcast_ref::<Diagnostic>()
        .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)
    {
        return error;
    }
    let ty = map.key_type(i);
    let target = if ty.is_named_enum() {
        let Ok(name) = resolver.format_type(ty.oid(), None) else { return error };
        name
    } else {
        map.types()[i].display_name().to_owned()
    };
    let key = map.column_name(i).map_or_else(
        || format!("partition key expression {}", i + 1),
        |name| format!("column \"{name}\""),
    );
    Diagnostic::error(
        SqlState::DATATYPE_MISMATCH,
        format!("specified value cannot be cast to type {target} for {key}"),
    )
    .at_offset(item.span().start)
    .into()
}

pub(super) fn empty_range(
    name: &str,
    map: &PartitionMap,
    lo: &[Datum],
    hi: &[Datum],
    offset: usize,
) -> error::Error {
    let mut d = Diagnostic::error(
        SqlState::INVALID_OBJECT_DEFINITION,
        format!("empty range bound specified for partition \"{name}\""),
    );
    if let (Ok(a), Ok(b)) = (map.bound_tuple(lo), map.bound_tuple(hi)) {
        d.detail = Some(format!(
            "Specified lower bound ({a}) is greater than or equal to upper bound ({b})."
        ));
    }
    d.at_offset(offset).into()
}

pub(super) fn partition(
    error: error::Error,
    resolver: Resolver<'_, '_>,
    child: &str,
    node: &Node,
) -> error::Error {
    let Some(problem) = error.downcast_ref::<catalog::Error>() else {
        return error;
    };
    let conflict = match problem {
        catalog::Error::InvalidPartitionData(id) => {
            let Ok(name) = resolver.partition_name(*id) else { return error };
            return Diagnostic::error(SqlState::CHECK_VIOLATION, format!(
                r#"partition constraint of relation "{name}" is violated by some row"#,
            )).into();
        }
        catalog::Error::DefaultPartitionViolation(id) => {
            let Ok(name) = resolver.partition_name(*id) else {
                return error;
            };
            return Diagnostic::error(SqlState::CHECK_VIOLATION, format!(
                "updated partition constraint for default partition \"{name}\" would be violated by some row")).into();
        }
        catalog::Error::PartitionOverlap(conflict) => conflict,
        _ => return error,
    };
    let (id, position) = match (conflict, node.partition_bound()) {
        (Conflict::Modulus { existing, modulus }, Some(PartitionBoundSyntax::Hash(m, _))) => {
            let Ok(name) = resolver.partition_name(*existing) else {
                return error;
            };
            let relation = if m < u64::from(*modulus) {
                "a factor of"
            } else {
                "divisible by"
            };
            let mut d = Diagnostic::error(
                SqlState::INVALID_OBJECT_DEFINITION,
                "every hash partition modulus must be a factor of the next larger modulus",
            );
            d.detail = Some(format!("The new modulus {m} is not {relation} {modulus}, the modulus of existing partition \"{name}\"."));
            return d.into();
        }
        (Conflict::List { existing, index }, Some(PartitionBoundSyntax::List(items))) => {
            (existing, items.get(*index).unwrap_or(node))
        }
        (
            Conflict::Range {
                existing,
                upper,
                index,
            },
            Some(PartitionBoundSyntax::Range(lo, hi)),
        ) => (
            existing,
            (if *upper { hi } else { lo }).get(*index).unwrap_or(node),
        ),
        (Conflict::Hash(id) | Conflict::Default(id), _) => (id, node),
        _ => return error,
    };
    let Ok(name) = resolver.partition_name(*id) else {
        return error;
    };
    let description = if matches!(conflict, Conflict::Default(_)) {
        "conflicts with existing default partition"
    } else {
        "would overlap partition"
    };
    Diagnostic::error(
        SqlState::INVALID_OBJECT_DEFINITION,
        format!("partition \"{child}\" {description} \"{name}\""),
    )
    .at_offset(position.span().start)
    .into()
}
