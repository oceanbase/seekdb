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

use sql_parser::{query::NamedTable, BinaryOperator, LiteralKind, Node, Parsed};

/// Names from the supported single-parameter prepared SELECT shape.
pub struct PreparedPoint<'a> {
    pub source: NamedTable<'a>,
    pub key: &'a [u8],
    pub payload: &'a [u8],
    pub alias: Option<&'a Node>,
}

pub fn prepared_point(statement: &Parsed) -> Option<PreparedPoint<'_>> {
    let query = statement.root().as_query()?;
    if !query.has_only_projection_source_filter()
        || statement.parameters() != 1
        || !statement.has_ordinal_parameters()
        || statement.named_parameters()
    {
        return None;
    }
    let [source] = query.sources() else {
        return None;
    };
    let source = source.as_named_table()?;
    let (BinaryOperator::Equal, left, right) =
        query.filter().and_then(Node::binary_expression)?
    else {
        return None;
    };
    let key_node = match (placeholder(left), placeholder(right)) {
        (true, false) => right,
        (false, true) => left,
        _ => return None,
    };
    let mut projections = query.projections();
    if projections.len() != 1 {
        return None;
    }
    let projection = projections.next()?;
    let key_name = unqualified_column_name(key_node)?;
    let payload_name = unqualified_column_name(projection.expression())?;

    Some(PreparedPoint { source, key: key_name, payload: payload_name, alias: projection.alias() })
}

fn placeholder(node: &Node) -> bool {
    node.literal().is_some_and(|literal| literal.kind == LiteralKind::Placeholder)
}

fn unqualified_column_name(node: &Node) -> Option<&[u8]> {
    let [name] = node.column_path()? else { return None };
    Some(name.as_text())
}
