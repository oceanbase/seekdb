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
pub(crate) fn target_name<'a>(node: &'a parser::Node, expr: &query::Expr) -> &'a [u8] {
    if let (Some((base, _)), query::Expr::Call { operands, .. }) = (node.array_subscripts(), expr) {
        if let Some(source) = operands.first() { return target_name(base, source); }
    }
    if let query::Expr::Call { function: query::Function::ArrayElement, operands, .. } = expr {
        if let (Some((_, [array, _])), Some(source)) = (node.unqualified_function(), operands.first()) {
            if source.try_return_type().is_some_and(|t| t.enum_element().is_some()) {
                return target_name(array, source);
            }
        }
    }
    let mut input = node;
    let array_label = input.array_cast_label();
    let mut cast_name = None;
    loop {
        if let Some((operand, _)) = input.explicit_collation() {
            input = operand;
        } else if let Some((operand, _, name, _)) = input.named_cast() {
            cast_name.get_or_insert(name);
            input = operand;
        } else if let Some(otherwise) = input.case_expression().and_then(|case| case.otherwise()) {
            // PostgreSQL gives a strong name from the ELSE expression
            // precedence over the weak default "case".
            input = otherwise;
        } else {
            break;
        }
    }
    if matches!(input.kind(), NodeKind::Function | NodeKind::WindowFunction | NodeKind::SqlJson)
        && matches!(input.as_text(), b"json_objectagg" | b"json_arrayagg") {
        return input.as_text();
    }
    if let Some((opt, ..)) = input.sql_json() {
        return match opt.op {
            sql_types::postgres::sql_json::Operation::IsJson => b"?column?",
            _ => opt.name().as_bytes(),
        };
    }
    if input.json_array().is_some() { return b"json_array"; }
    if input.array_constructor_elements().is_some() || input.array_literal_elements().is_some() {
        return b"array";
    }
    if input.row_expression().is_some() {
        return b"row";
    }
    if input.exists_query().is_some() {
        return b"exists";
    }
    if let Some((_, name)) = input.record_field() {
        return name.as_bytes();
    }
    if let Some(name) = input.column_path().or_else(|| input.wildcard_path()).and_then(|path| path.last()) {
        return name.as_text();
    }
    // These spellings share a timestamp expression after binding, but each
    // supplies its own column name, including through a cast or a derived table.
    let call = input.unparenthesized();
    if call.kind() == NodeKind::CurrentTimestamp {
        return parser::expression::call_name(call).as_bytes();
    }
    if let Some(call) = input.function_syntax() {
        return call.name.as_bytes();
    }
    if matches!(expr, query::Expr::Call { function: query::Function::EnumCast(_) | query::Function::DomainCast(..), .. })
        || matches!(expr, query::Expr::Literal(lit) if matches!(lit.form, query::LiteralForm::EnumMember(_) | query::LiteralForm::EnumArray))
    {
        if let Some(name) = cast_name {
            if expr.try_return_type().is_some_and(|ty| ty.enum_element().is_some()) {
                return name.strip_prefix('_').unwrap_or(name).as_bytes();
            }
            return name.as_bytes();
        }
    }
    if let Some(name) = array_label {
        return name.as_bytes();
    }
    // A conversion to the expression's own type can disappear during binding.
    // Keep its weak name when the operand supplies no stronger label.
    match (implicit_name(expr), cast_name) {
        ("?column?", Some(name)) => name.as_bytes(),
        (label, _) => label.as_bytes(),
    }
}

/// Anonymous SELECT expressions need stable attribute names. Never turn
/// source SQL (including whitespace or quoting) into a catalog identifier.
fn implicit_name(mut expr: &query::Expr) -> &'static str {
    use query::{Expr, Function};
    while let Expr::Collate { value, .. } = expr {
        expr = value;
    }
    match expr {
        Expr::Call {
            function: Function::Procedure(p),
            ..
        } if p.operator.is_none() => {
            ::sql_types::postgres::routines::routine(p.oid).map_or("?column?", |r| r.name)
        }
        Expr::Call {
            function: Function::Cast | Function::CatalogCast { .. } | Function::RegclassLiteral | Function::RegprocLiteral,
            return_type,
            ..
        } => return_type.builtin().map_or("?column?", |ty| ty.name().strip_prefix('_').unwrap_or(ty.name())),
        Expr::Call { function: Function::MinMax { greatest }, .. } => {
            if *greatest { "greatest" } else { "least" }
        }
        Expr::Call {
            function: Function::NullIf(_),
            ..
        } => "nullif",
        Expr::Case(_) => "case",
        Expr::Coalesce { .. } => "coalesce",
        _ => "?column?",
    }
}
