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
pub enum ConversionPath {
    Identity,
    Catalog(Cast),
    Relabel,
    Array,
    InputOutput,
}

pub fn conversion_path<C: FunctionCatalog + ?Sized>(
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
    if let Some(rule) = catalog.cast(from, to)?.filter(|rule| rule.context <= context) {
        return Ok(Some(ConversionPath::Catalog(rule)));
    }
    if from == Oid::INT2_VECTOR && to == Oid::INT2_ARRAY {
        return Ok(Some(ConversionPath::Relabel));
    }
    // The array kernel accepts canonical element text for these destinations.
    // Vector types have a distinct external representation.
    let array = (to == Oid::TEXT_ARRAY && !matches!(from, Oid::INT2_VECTOR | Oid::OID_VECTOR))
        || (matches!(to, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY)
            && matches!(from, Oid::TEXT_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY));
    if array {
        if let (Some(src), Some(dst)) = (from.array_element(), to.array_element()) {
            return Ok(conversion_path(catalog, src, dst, context)?.map(|_| ConversionPath::Array));
        }
    }
    let io = (context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
        || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S');
    Ok(io.then_some(ConversionPath::InputOutput))
}
