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

//! Select a concrete PostgreSQL signature once, before rewriting expressions.

mod identity;

use query::{Function, ArithmeticOperator, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_error::{Diagnostic, SqlState};
use sql_types::column::{ColumnType, ScalarType, BINARY_COLLATION};
use sql_types::postgres::routines::{CallName, Coercion, Implementation, Routine};
use sql_types::postgres::{Builtin, TypeRef};
use sql_types::{SqlType, TextCollation};

fn input(expr: &Expr) -> Option<Builtin> {
    match expr {
        Expr::Literal(lit) if lit.form == LiteralForm::Text => None,
        _ => expr.logical_type()?.builtin(),
    }
}

fn allowed(
    catalog: &dyn Builtins,
    from: Builtin,
    to: Builtin,
    context: Coercion,
) -> error::Result<bool> {
    if from == to
        || catalog
            .cast(from, to)?
            .is_some_and(|minimum| minimum <= context)
    {
        return Ok(true);
    }
    // PostgreSQL also permits assignment to strings and explicit conversion
    // from strings through the destination input function.
    Ok(
        (context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
            || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S'),
    )
}

fn select(
    catalog: &dyn Builtins,
    name: CallName<'_>,
    inputs: &[Option<Builtin>],
    candidates: Vec<Routine>,
) -> error::Result<Routine> {
    // The numeric subset alone cannot disambiguate two unknown operands.
    if matches!(name, CallName::Operator("+" | "-" | "*" | "/")) && inputs == [None, None] {
        return Err(
            Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION, "operator is not unique").into(),
        );
    }
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for proc in candidates {
        let mut score = (0, 0);
        for (&source, &target) in inputs.iter().zip(proc.args) {
            let Some(source) = source else { continue };
            if target == Builtin::Any {
                continue;
            }
            if source == target {
                score.0 += 1;
            } else if !allowed(catalog, source, target, Coercion::Implicit)? {
                continue 'candidate;
            } else if catalog.preference(target)? == (catalog.preference(source)?.0, true) {
                score.1 += 1;
            }
        }
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(proc);
        }
    }
    // For unknown arguments prefer the string category, otherwise require
    // agreement. Within that category prefer its preferred type.
    for (i, input) in inputs.iter().enumerate() {
        if matches.len() <= 1 || input.is_some() {
            continue;
        }
        let types = matches
            .iter()
            .map(|p| catalog.preference(p.args[i]))
            .collect::<error::Result<Vec<_>>>()?;
        let category = if types.iter().any(|t| t.0 == b'S') {
            b'S'
        } else if types.iter().all(|t| t.0 == types[0].0) {
            types[0].0
        } else {
            continue;
        };
        let preferred = types.contains(&(category, true));
        let mut it = types.into_iter();
        matches.retain(|_| it.next() == Some((category, preferred)));
    }
    if matches.len() > 1 && inputs.contains(&None) {
        if let Some(known) = inputs.iter().flatten().copied().next() {
            if inputs.iter().flatten().all(|t| *t == known) {
                let mut viable = Vec::new();
                'outer: for p in &matches {
                    for &arg in p.args {
                        if !allowed(catalog, known, arg, Coercion::Implicit)? {
                            continue 'outer;
                        }
                    }
                    viable.push(*p);
                }
                if let [only] = viable.as_slice() {
                    return Ok(*only);
                }
            }
        }
    }
    if let [only] = matches.as_slice() {
        return Ok(*only);
    }
    let (kind, name) = match name {
        CallName::Function(n) => ("function", n),
        CallName::Operator(n) => ("operator", n),
    };
    let types = inputs
        .iter()
        .map(|t| t.map_or("unknown", Builtin::name))
        .collect::<Vec<_>>()
        .join(", ");
    let (state, reason) = if matches.is_empty() {
        (SqlState::UNDEFINED_FUNCTION, "does not exist")
    } else {
        (SqlState::AMBIGUOUS_FUNCTION, "is not unique")
    };
    Err(Diagnostic::error(state, format!("{kind} {name}({types}) {reason}")).into())
}

fn call(
    function: Function,
    operands: Vec<Expr>,
    result: TypeRef,
) -> error::Result<Expr> {
    let nullable = operands
        .iter()
        .any(|v| v.scalar_type().is_none_or(|t| t.nullable));
    let ty = column_type(result, nullable)?;
    Ok(Expr::Call {
        function,
        operands: operands.into(),
        result,
        ty,
    })
}

fn column_type(result: TypeRef, nullable: bool) -> error::Result<ColumnType> {
    let builtin = result.builtin().ok_or_else(sql_error::unsupported)?;
    let mut ty = crate::type_rules::string_parameter_type(TextCollation::Utf8mb4Bin.catalog_id());
    ty.nullable = nullable;
    match builtin.value_type() {
        SqlType::Integer(integer) => {
            ty.scalar = ScalarType::Integer(integer);
            ty.precision = sql_types::column::integer_display_precision(integer);
            ty.scale = 0;
            ty.length = i32::from(ty.precision);
            ty.collation = BINARY_COLLATION;
        }
        SqlType::Decimal(d) => {
            ty.scalar = ScalarType::Decimal;
            ty.precision = d.precision().into();
            ty.scale = d.scale().into();
            ty.collation = BINARY_COLLATION;
        }
        SqlType::Floating(_) => {
            ty.scalar = if builtin == Builtin::Float4 {
                ScalarType::Float32
            } else {
                ScalarType::Float64
            };
            ty.collation = BINARY_COLLATION;
        }
        SqlType::Varbinary(_) => ty.collation = BINARY_COLLATION,
        SqlType::Varchar(_) => {
            if result.typmod >= 4 {
                ty.length = result.typmod - 4;
            }
        }
        _ => return Err(sql_error::unsupported()),
    }
    Ok(ty)
}

pub(crate) fn null_if(
    op: sql_types::postgres::Comparison,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let result = values[0].logical_type().unwrap_or(Builtin::Text.type_ref());
    let ty = column_type(result, true)?;
    Ok(Expr::Call {
        function: Function::NullIf(op),
        operands: values.into(),
        result,
        ty,
    })
}

/// As in select_common_type, ignore unknowns until a typed expression
/// selects a category. A one-way implicit cast can advance the candidate.
pub(crate) fn common<'a>(
    catalog: &dyn Builtins,
    values: impl IntoIterator<Item = &'a mut Expr>,
    construct: &str,
) -> error::Result<ColumnType> {
    let mut values: Vec<_> = values.into_iter().collect();
    let mut candidate = None;
    let mut nullable = false;
    let mismatch = || {
        Diagnostic::error(
            if construct == "IN" {
                SqlState::UNDEFINED_FUNCTION
            } else {
                SqlState::DATATYPE_MISMATCH
            },
            format!("{construct} types cannot be matched"),
        )
    };
    for expr in &values {
        nullable |= expr.scalar_type().is_none_or(|t| t.nullable);
        let Some(next) = input(expr) else { continue };
        let Some(current) = candidate else {
            candidate = Some(next);
            continue;
        };
        if current == next {
            continue;
        }
        let (category, preferred) = catalog.preference(current)?;
        if category != catalog.preference(next)?.0 {
            return Err(mismatch().into());
        }
        if !preferred
            && allowed(catalog, current, next, Coercion::Implicit)?
            && !allowed(catalog, next, current, Coercion::Implicit)?
        {
            candidate = Some(next);
        }
    }
    let target = candidate.unwrap_or(Builtin::Text);
    let first = values.first().and_then(|v| v.logical_type());
    let preserve = values.iter().all(|v| v.logical_type() == first);
    let result = first.filter(|_| preserve).unwrap_or(target.type_ref());
    for expr in &mut values {
        if let Some(from) = input(expr) {
            if !allowed(catalog, from, target, Coercion::Implicit)? {
                return Err(mismatch().into());
            }
        }
        let value = std::mem::replace(*expr, Expr::Null);
        **expr = coerce(catalog, value, result, Coercion::Implicit)?;
        if expr.logical_type() != Some(result) {
            let value = std::mem::replace(*expr, Expr::Null);
            **expr = call(Function::Cast, vec![value], result)?;
        }
    }
    column_type(result, nullable)
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: TypeRef,
    context: Coercion,
) -> error::Result<Expr> {
    let to = target.builtin().ok_or_else(sql_error::unsupported)?;
    if matches!(to, Builtin::Regtype | Builtin::Regproc) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            let number = Expr::SignedInteger {
                value: oid.into(),
                length: 10,
                precision: 10,
            };
            return call(Function::Cast, vec![number], target);
        }
    }
    if let Expr::Parameter(BoundParameter::Prepare {
        expected,
        logical_type,
        index,
    }) = &mut value
    {
        if logical_type.is_none() {
            catalog.infer_parameter(*index, to)?;
        }
        let actual = logical_type.get_or_insert(to.type_ref());
        *expected = actual.builtin().map(Builtin::value_type);
    }
    if let Some(from) = input(&value) {
        if from == to
            && ((context != Coercion::Explicit && target.typmod == -1)
                || value.logical_type() == Some(target))
        {
            return Ok(value);
        }
        if !allowed(catalog, from, to, context)? {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            return Err(Diagnostic::error(
                state,
                format!("cannot cast type {} to {}", from.name(), to.name()),
            )
            .into());
        }
    } else if context != Coercion::Explicit && value.logical_type() == Some(target) {
        return Ok(value);
    }
    call(Function::Cast, vec![value], target)
}

pub(crate) fn explicit(
    catalog: &dyn Builtins,
    value: Expr,
    schema: Option<&str>,
    name: &str,
    modifiers: &[parser::Node],
) -> error::Result<Expr> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    let builtin = catalog.type_oid(schema, canonical)?.and_then(Builtin::from_oid)
        .ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!("type \"{name}\" does not exist"),
            )
        })?;
    if builtin.pseudo() {
        return Err(sql_error::unsupported());
    }
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier");
    let sizes = modifiers
        .iter()
        .map(|m| {
            std::str::from_utf8(m.as_text())
                .ok()
                .and_then(|s| s.parse::<i32>().ok())
                .ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut target = builtin.type_ref();
    target.typmod = match (builtin, sizes.as_slice()) {
        (Builtin::Bpchar, []) if name == "char" => 5,
        (_, []) => -1,
        (Builtin::Varchar | Builtin::Bpchar, [n]) if (1..=10_485_760).contains(n) => n + 4,
        (Builtin::Numeric, [p] | [p, _]) if (1..=65).contains(p) => {
            let scale = sizes.get(1).copied().unwrap_or(0);
            if scale > 30 || scale > *p {
                return Err(invalid().into());
            }
            (p << 16) + scale + 4
        }
        _ => return Err(invalid().into()),
    };
    coerce(catalog, value, target, Coercion::Explicit)
}

pub(crate) fn comparison(
    catalog: &dyn Builtins,
    op: sql_types::postgres::Comparison,
    left: &mut Expr,
    right: &mut Expr,
) -> error::Result<sql_types::postgres::Comparison> {
    use Builtin::*;
    let signature = [input(left), input(right)];
    let name = CallName::Operator(op.symbol());
    let proc = select(
        catalog,
        name,
        &signature,
        catalog.candidates(name, &signature)?,
    )?;
    let Implementation::Compare(operation) = proc.implementation else {
        return Err(sql_error::unsupported());
    };
    for (value, &ty) in [left, right].into_iter().zip(proc.args) {
        // Keep direct index operands where the physical representation is identical.
        match (input(value), ty) {
            (Some(Varchar), Text) | (Some(Regproc), Oid) => continue,
            (None, Name | Char | Bpchar) if matches!(value, Expr::Literal(_)) => continue,
            (Some(Int4 | Int8), Oid)
                if matches!(value, Expr::SignedInteger { value, .. }
                if u32::try_from(*value).is_ok()) =>
            {
                continue
            }
            _ => {}
        }
        let expr = std::mem::replace(value, Expr::Null);
        *value = coerce(catalog, expr, ty.type_ref(), Coercion::Implicit)?;
    }
    Ok(operation)
}

pub(crate) fn symbol(op: ArithmeticOperator) -> Option<&'static str> {
    use ArithmeticOperator::*;
    Some(match op {
        Add => "+",
        Subtract => "-",
        Multiply => "*",
        Divide => "/",
        Modulo => "%",
        IntegerDivide => return None,
    })
}

pub(crate) fn negate(catalog: &dyn Builtins, value: Expr) -> error::Result<Expr> {
    bind(catalog, CallName::Operator("-"), vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    bind(catalog, CallName::Operator(name), vec![left, right])
}

pub(crate) fn function(
    catalog: &dyn Builtins,
    name: &str,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    bind(
        catalog,
        CallName::Function(name),
        values,
    )
}

fn bind(
    catalog: &dyn Builtins,
    name: CallName<'_>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let inputs: Vec<_> = values.iter().map(input).collect();
    let candidates = catalog.candidates(name, &inputs)?;
    // Exact pg_proc signatures precede the type-name form of a cast.
    if let (CallName::Function(name), [input]) = (name, inputs.as_slice()) {
        let exact = candidates.iter().any(|p| Some(p.args[0]) == *input);
        if !exact {
            if let Some(ty) = catalog.lookup_type(name)?.filter(|ty| !ty.pseudo()) {
                return coerce(
                    catalog,
                    values.into_iter().next().unwrap(),
                    ty.type_ref(),
                    Coercion::Explicit,
                );
            }
        }
    }
    let proc = select(catalog, name, &inputs, candidates)?;
    if proc.implementation == Implementation::CurrentSchema {
        let value = match catalog.current_schema()? {
            Some(schema) => Expr::Literal(Box::new(query::Literal {
                bytes: schema.as_bytes().into(),
                form: LiteralForm::Text,
                ty: column_type(Builtin::Text.type_ref(), false)?,
            })),
            None => Expr::Null,
        };
        return call(Function::SessionSchema, vec![value], proc.result.type_ref());
    }
    if proc.implementation == Implementation::TypeOf {
        let source = inputs[0].unwrap_or(Builtin::Unknown);
        if source == Builtin::Unknown && matches!(values[0], Expr::Parameter(_)) {
            return Err(Diagnostic::error(
                SqlState::INDETERMINATE_DATATYPE,
                "could not determine data type of parameter",
            )
            .into());
        }
        return call(
            Function::TypeOf(source.oid()),
            values,
            proc.result.type_ref(),
        );
    }
    let operands = values
        .into_iter()
        .zip(proc.args)
        .map(|(value, target)| coerce(catalog, value, target.type_ref(), Coercion::Implicit))
        .collect::<error::Result<_>>()?;
    call(Function::from(proc), operands, proc.result.type_ref())
}
