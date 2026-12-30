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

//! Snapshot-only conversion search. Candidate ranking and expression binding
//! must agree, without invoking functions or assigning parameter types here.
use super::{Cast, Coercion, FunctionCatalog, Oid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::overload) enum ConversionPath {
    Identity,
    Catalog(Cast),
    Relabel,
    ParentRow,
    Array,
    InputOutput,
}

pub(in crate::overload) fn conversion_path<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    from: Oid,
    to: Oid,
    context: Coercion,
) -> Result<Option<ConversionPath>, C::Error> {
    if from == Oid::INVALID || to == Oid::INVALID {
        return Ok(None);
    }
    if from == to {
        return Ok(Some(ConversionPath::Identity));
    }
    if let Some(rule) = catalog
        .cast(from, to)?
        .filter(|rule| rule.context <= context)
    {
        return Ok(Some(ConversionPath::Catalog(rule)));
    }
    if !from.is_builtin() && !to.is_builtin() && catalog.inherits_row_type(from, to)? {
        return Ok(Some(ConversionPath::ParentRow));
    }
    if from == Oid::INT2_VECTOR && to == Oid::INT2_ARRAY {
        return Ok(Some(ConversionPath::Relabel));
    }
    if context == Coercion::Explicit && !to.is_builtin() && from.is_true_array() {
        if let (Some(src), Some(dst)) = (from.array_element(), catalog.executable_array(to)?) {
            if let Some(element) = dst.enum_element().filter(|ty| ty.is_named_enum()) {
                return Ok(conversion_path(catalog, src, element.oid(), context)?.map(|_| ConversionPath::Array));
            }
        }
    }
    // The array kernel accepts canonical element text for these destinations.
    // Vector types have a distinct external representation.
    let array = (from.is_calendar_array() && (to.is_calendar_array() || to == Oid::TIME_ARRAY))
        || (to == Oid::REGTYPE_ARRAY && matches!(from, Oid::OID_VECTOR | Oid::OID_ARRAY | Oid::INT4_ARRAY | Oid::TEXT_ARRAY))
        || (from.array_element().is_some_and(Oid::is_reg_type) && to == Oid::OID_ARRAY)
        || (matches!(to, Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY | Oid::NUMERIC_ARRAY)
            && matches!(from, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::NUMERIC_ARRAY | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY))
        || (from == Oid::TEXT_ARRAY && matches!(to, Oid::INTERVAL_ARRAY | Oid::TIMESTAMPTZ_ARRAY | Oid::TIMESTAMP_ARRAY | Oid::DATE_ARRAY | Oid::TIME_ARRAY | Oid::XID_ARRAY | Oid::INT2_VECTOR_ARRAY | Oid::OID_VECTOR_ARRAY | Oid::BOX_ARRAY))
        || (matches!(to, Oid::TEXT_ARRAY | Oid::NAME_ARRAY | Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY) && !matches!(from, Oid::INT2_VECTOR | Oid::OID_VECTOR))
        || (matches!(to, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY)
            && matches!(
                from,
                Oid::TEXT_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY
            ));
    if array {
        if let (Some(src), Some(dst)) = (from.array_element(), to.array_element()) {
            return Ok(conversion_path(catalog, src, dst, context)?.map(|_| ConversionPath::Array));
        }
    }
    let io = (context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
        || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S');
    Ok(io.then_some(ConversionPath::InputOutput))
}

/// One step of PostgreSQL's select_common_type. Check the entire set
/// for coercibility once the final candidate is known.
pub(in crate::overload) fn common_candidate<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    current: Oid,
    next: Oid,
) -> Result<Option<Oid>, C::Error> {
    if current == next {
        return Ok(Some(current));
    }
    let (category, preferred) = catalog.preference(current)?;
    if category != catalog.preference(next)?.0 {
        return Ok(None);
    }
    let advance = !preferred
        && conversion_path(catalog, current, next, Coercion::Implicit)?.is_some()
        && conversion_path(catalog, next, current, Coercion::Implicit)?.is_none();
    Ok(Some(if advance { next } else { current }))
}

/// Extract actual element types from both scalar and array positions.
/// PostgreSQL's compatible family permits widening, unlike anyarray.
pub(in crate::overload) fn compatible_array<C: FunctionCatalog + ?Sized>(
    catalog: &C,
    args: &[Oid],
    inputs: &[Option<Oid>],
) -> Result<Option<Oid>, C::Error> {
    // Preserve a domain when every known input agrees. Once two types
    // differ, select a common type using their bases, as for scalar inputs.
    let mut element = None;
    for (&declared, &actual) in args.iter().zip(inputs) {
        let Some(actual) = actual else { continue };
        let next = match declared {
            Oid::ANYCOMPATIBLEARRAY => {
                let Some(ty) = catalog.element_oid(actual)? else { return Ok(None) };
                ty
            }
            Oid::ANYCOMPATIBLE => actual,
            _ => continue,
        };
        element = match element {
            Some(current) if current != next => common_candidate(
                catalog, catalog.base_type_oid(current)?, catalog.base_type_oid(next)?,
            )?,
            _ => Some(next),
        };
        if element.is_none() { return Ok(None); }
    }
    let element = element.unwrap_or(Oid::TEXT);
    let Some(array) = catalog.array_type_oid(element)? else { return Ok(None) };
    for (&declared, &actual) in args.iter().zip(inputs) {
        let Some(actual) = actual else { continue };
        let (source, target) = match declared {
            Oid::ANYCOMPATIBLEARRAY if actual != array => {
                let Some(item) = catalog.element_oid(actual)? else { return Ok(None) };
                let Some(base) = catalog.array_type_oid(catalog.base_type_oid(item)?)? else { return Ok(None) };
                (base, array)
            }
            Oid::ANYCOMPATIBLE if actual != element => (catalog.base_type_oid(actual)?, element),
            _ => continue,
        };
        if conversion_path(catalog, source, target, Coercion::Implicit)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(array))
}
