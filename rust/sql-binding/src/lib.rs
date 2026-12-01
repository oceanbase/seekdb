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

mod bridge;

use sql_parser::{LiteralKind, Node};

#[derive(Clone, Copy, Default)]
pub struct QueryContext {
    pub decimal_integers: bool,
}

pub struct BoundQuery<'sql> {
    pub projection: Vec<OutputColumn<'sql>>,
}

pub struct OutputColumn<'sql> {
    pub expression: Expression,
    pub source_name: &'sql [u8],
    pub display_name: &'sql [u8],
    pub explicit_alias: bool,
}

pub enum Expression {
    Null,
    SignedInteger {
        value: i64,
        length: i16,
        precision: i16,
    },
    UnsignedInteger {
        value: u64,
        length: i16,
        precision: i16,
    },
}

#[derive(Debug)]
pub enum BindError {
    InvalidSourceSpan,
}

/// Binds a query using the original SQL for field names.
/// During migration, unsupported query shapes return `Ok(None)`.
pub fn bind_query<'sql>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext,
) -> Result<Option<BoundQuery<'sql>>, BindError> {
    let Some(query) = syntax.as_query().filter(|query| query.is_projection_only()) else {
        return Ok(None);
    };
    let mut projection = Vec::with_capacity(query.projections().len());
    for item in query.projections() {
        let Some(expression) = bind_literal(item.expression(), context) else {
            return Ok(None);
        };
        let span = item.expression().span();
        let source = original_sql
            .get(span.start..span.end)
            .ok_or(BindError::InvalidSourceSpan)?;
        let names = sql_parser::projection_names(item, source, None, false);
        projection.push(OutputColumn {
            expression,
            source_name: names.expression,
            display_name: if names.has_alias {
                names.explicit_alias
            } else {
                names.alias
            },
            explicit_alias: names.has_alias,
        });
    }
    Ok(Some(BoundQuery { projection }))
}

fn bind_literal(node: &Node, context: QueryContext) -> Option<Expression> {
    let literal = node.literal().filter(|literal| !literal.hidden)?;
    match literal.kind {
        LiteralKind::Null if literal.integer == 0 => Some(Expression::Null),
        LiteralKind::Integer | LiteralKind::Unsigned => {
            let length = i16::try_from(literal.text.len()).ok()?;
            let precision = if context.decimal_integers { 20 } else { length };
            if literal.kind == LiteralKind::Integer {
                Some(Expression::SignedInteger {
                    value: literal.integer as i64,
                    length,
                    precision,
                })
            } else {
                Some(Expression::UnsignedInteger {
                    value: literal.integer,
                    length,
                    precision,
                })
            }
        }
        _ => None,
    }
}
