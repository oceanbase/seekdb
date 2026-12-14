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

use parser::Node;

use crate::BoundExpr;
use crate::array::{collection_type, constructor_type};
use crate::types::{ArrayElement, ColumnType, ScalarType};

pub use crate::bound::MapFunction;

pub(crate) trait BindMap: Sized {
    fn read(node: &Node) -> Option<(Self, &[Node])>;
}

impl BindMap for MapFunction {
    fn read(node: &Node) -> Option<(Self, &[Node])> {
        if let Some(entries) = node.map_literal_entries() {
            return Some((Self::Construct, entries));
        }
        let (name, arguments) = node.unqualified_function()?;
        if arguments.len() != 1 {
            return None;
        }
        if name.eq_ignore_ascii_case("map_keys") {
            Some((Self::Keys, arguments))
        } else if name.eq_ignore_ascii_case("map_values") {
            Some((Self::Values, arguments))
        } else {
            None
        }
    }
}

pub(crate) fn bind_map_call(function: MapFunction, operands: Vec<BoundExpr>) -> BoundExpr {
    let result_column_type = match function {
        MapFunction::Construct => constructor_result_type(&operands),
        MapFunction::Keys | MapFunction::Values => component_type(function, &operands[0]),
    };
    BoundExpr::MapCall {
        function,
        operands: operands.into_boxed_slice(),
        result_column_type,
    }
}

fn constructor_result_type(operands: &[BoundExpr]) -> Option<ColumnType> {
    let (key, key_depth) = constructor_type(operands.iter().step_by(2))?;
    if key_depth != 1 || matches!(key, ArrayElement::Vector(_)) {
        return None;
    }
    let (value, value_depth) = constructor_type(operands.iter().skip(1).step_by(2))?;
    Some(ColumnType {
        scalar: ScalarType::Map {
            key,
            value,
            value_depth,
        },
        ..collection_type(value, value_depth, false)
    })
}

fn component_type(function: MapFunction, map: &BoundExpr) -> Option<ColumnType> {
    let map_type = map.scalar_type()?;
    let ScalarType::Map {
        key,
        value,
        value_depth,
    } = map_type.scalar
    else {
        return None;
    };
    let (element, depth) = if function == MapFunction::Keys {
        (key, 1)
    } else {
        (value, value_depth)
    };
    Some(collection_type(element, depth, map_type.nullable))
}
