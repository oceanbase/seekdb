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

use parser::{LiteralKind, NodeKind, ParameterEffects, query::Projection};

pub(crate) struct ProjectionNames<'a> {
    pub expression: &'a [u8],
    pub alias: &'a [u8],
    pub explicit_alias: &'a [u8],
    pub has_alias: bool,
}

pub(crate) fn names<'a>(
    projection: Projection<'a>,
    expression_source: &'a [u8],
    effects: Option<&ParameterEffects>,
    null_template: bool,
) -> ProjectionNames<'a> {
    let mut expression_node = projection.expression();
    while expression_node.kind() == NodeKind::Parenthesized {
        expression_node = parser::expression::parenthesized_expression(expression_node);
    }
    let explicit_alias = projection.alias();
    let expression = if null_template {
        b"NULL"
    } else if explicit_alias.is_none() {
        expression_node.literal()
            .filter(|literal| literal.kind == LiteralKind::String)
            .map_or(expression_source, |literal| &literal.text[..literal.first_part_length])
    } else {
        expression_source
    };
    let alias = if expression_node.kind() == NodeKind::Null
        && effects.and_then(|effects| effects.binding(expression_node)).is_none()
    {
        b"NULL"
    } else {
        expression
    };
    ProjectionNames {
        expression,
        alias,
        explicit_alias: explicit_alias.map_or(&[], parser::Node::as_text),
        has_alias: explicit_alias.is_some(),
    }
}
