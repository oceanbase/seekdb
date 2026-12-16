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

use parser::{query::Projection, LiteralKind, NodeKind};

pub(crate) struct ProjectionNames<'a> {
    pub expression: &'a [u8],
    pub alias: &'a [u8],
    pub explicit_alias: &'a [u8],
    pub has_alias: bool,
}

pub(crate) fn names<'a>(
    projection: Projection<'a>,
    expression_source: &'a [u8],
    null_template: bool,
) -> ProjectionNames<'a> {
    let mut expression_node = projection.expression();
    while let Some(inner) = expression_node.parenthesized() {
        expression_node = inner;
    }
    let explicit_alias = projection.alias();
    let expression = if null_template {
        b"NULL"
    } else if explicit_alias.is_none() {
        expression_node
            .literal()
            .filter(|literal| literal.kind == LiteralKind::String)
            .map_or(expression_source, |literal| {
                &literal.text[..literal.first_part_length]
            })
    } else {
        expression_source
    };
    let alias = if expression_node.kind() == NodeKind::Null {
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

/// Resolve before set-operation output slots replace the original expressions.
pub(crate) fn view_name<'a>(node: &'a parser::Node, expr: &query::Expr) -> &'a [u8] {
    let mut input = node;
    while let Some((operand, _, _, _)) = input.named_cast() {
        input = operand;
    }
    if let Some(name) = input.column_path().and_then(|path| path.last()) {
        return name.as_text();
    }
    if let Some((_, name, _)) = input.function_call() {
        return name.as_bytes();
    }
    implicit_name(expr).as_bytes()
}

/// Anonymous SELECT expressions need stable attribute names. Never turn
/// source SQL (including whitespace or quoting) into a catalog identifier.
fn implicit_name(expr: &query::Expr) -> &'static str {
    use query::{AggregateFunction as Agg, Expr, Function};
    match expr {
        Expr::Call {
            function: Function::Procedure(p),
            ..
        } if p.operator.is_none() => {
            ::sql_types::postgres::routines::routine(p.oid).map_or("?column?", |r| r.name)
        }
        Expr::Call {
            function: Function::Cast | Function::CatalogCast(_),
            return_type,
            ..
        } => return_type.builtin().map_or("?column?", |ty| ty.name()),
        Expr::Call {
            function: Function::NullIf(_),
            ..
        }
        | Expr::NullIf { .. } => "nullif",
        Expr::Call {
            function: Function::TypeOf(..),
            ..
        } => "pg_typeof",
        Expr::Case(_) => "case",
        Expr::Coalesce { .. } => "coalesce",
        Expr::Aggregate(agg) => match agg.function {
            query::BoundFunction::Catalog(procedure) => ::sql_types::postgres::routines::routine(procedure.oid)
                .map_or("?column?", |routine| routine.name),
            query::BoundFunction::Native(function) => match function {
                Agg::Count => "count",
                Agg::Sum => "sum",
                Agg::Avg => "avg",
                Agg::Min => "min",
                Agg::Max => "max",
                Agg::Stddev => "stddev",
                Agg::StddevPop => "stddev_pop",
                Agg::StddevSamp => "stddev_samp",
                Agg::Variance => "variance",
                Agg::VarPop => "var_pop",
                Agg::VarSamp => "var_samp",
                Agg::BitAnd => "bit_and",
                Agg::BitOr => "bit_or",
                Agg::BitXor => "bit_xor",
            },
        },
        _ => "?column?",
    }
}
