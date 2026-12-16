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
mod record;
pub(crate) use record::whole_row;

use query::{Candidate, Function, ArithmeticOperator, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_error::{Diagnostic, SqlState};
use sql_types::column::ColumnType;
use sql_types::postgres::routines::{CallName, Coercion, Implementation};
use sql_types::postgres::{Builtin, TypeRef};

fn input(expr: &Expr) -> Option<Builtin> {
    match expr {
        Expr::Literal(lit) if lit.form == LiteralForm::Text => None,
        _ => expr.logical_type()?.builtin(),
    }
}

pub fn can_assign(catalog: &dyn Builtins, from: Builtin, to: Builtin) -> error::Result<bool> {
    allowed(catalog, from, to, Coercion::Assignment)
}

fn allowed(
    catalog: &dyn Builtins,
    from: Builtin,
    to: Builtin,
    context: Coercion,
) -> error::Result<bool> {
    if from == to
        || (from == Builtin::Int2Vector && to == Builtin::Int2Array)
        || catalog.cast(from, to)?.is_some_and(|minimum| minimum <= context)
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
    candidates: Vec<Candidate>,
) -> error::Result<Candidate> {
    // The numeric subset alone cannot disambiguate two unknown operands.
    if matches!(name, CallName::Operator("+" | "-" | "*" | "/")) && inputs == [None, None] {
        return Err(
            Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION, "operator is not unique").into(),
        );
    }
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for proc in candidates {
        let mut array_type = None;
        let mut score = (0, 0);
        for (i, &source) in inputs.iter().enumerate() {
            let target = proc.category_type(i);
            let Some(source) = source else { continue };
            if target == Builtin::AnyArray {
                if source.category() != "A" || array_type.is_some_and(|ty| ty != source) {
                    continue 'candidate;
                }
                array_type = Some(source);
                continue;
            }
            if matches!(target, Builtin::Any | Builtin::AnyElement) || (target == Builtin::AnyNonArray && source.category() != "A")
                || (target == Builtin::AnyCompatibleArray && source.category() == "A") {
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
            .map(|p| catalog.preference(p.category_type(i)))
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
                    for i in 0..inputs.len() {
                        let arg = p.category_type(i);
                        if !allowed(catalog, known, arg, Coercion::Implicit)? {
                            continue 'outer;
                        }
                    }
                    viable.push(p.clone());
                }
                if let [only] = viable.as_slice() {
                    return Ok(only.clone());
                }
            }
        }
    }
    if let [only] = matches.as_slice() {
        return Ok(only.clone());
    }
    if let (CallName::Operator(symbol), [left, right], true) = (name, inputs, matches.is_empty()) {
        let label = |ty: &Option<Builtin>| ty.map_or("unknown", Builtin::display_name);
        let mut report = Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
            format!("operator does not exist: {} {symbol} {}", label(left), label(right)));
        report.detail = Some("No operator of that name accepts the given argument types.".into());
        report.hint = Some("You might need to add explicit type casts.".into());
        return Err(report.into());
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

pub(crate) fn call(
    function: Function,
    operands: Vec<Expr>,
    result: TypeRef,
) -> error::Result<Expr> {
    let nullable = matches!(function.implementation(), Some(Implementation::Session(_) | Implementation::ViewDefinition | Implementation::SerialSequence))
        || operands.iter().any(|v| v.scalar_type().is_none_or(|t| t.nullable));
    let ty = column_type(result, nullable)?;
    Ok(Expr::Call {
        sql: None,
        function,
        operands: operands.into(),
        result,
        ty,
    })
}

pub fn column_type(result: TypeRef, nullable: bool) -> error::Result<ColumnType> {
    result.column_type(nullable).ok_or_else(sql_error::unsupported)
}

pub(crate) fn null_if(
    op: sql_types::postgres::Comparison,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let result = values[0].logical_type().unwrap_or(Builtin::Text.type_ref());
    let ty = column_type(result, true)?;
    Ok(Expr::Call {
        sql: None,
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

pub(crate) fn object_literal(oid: sql_types::postgres::Oid, target: TypeRef) -> error::Result<Expr> {
    let number = Expr::SignedInteger { value: oid.into(), length: 10, precision: 10 };
    let function = if target.builtin() == Some(Builtin::Regclass) {
        Function::RegclassLiteral
    } else if target.builtin() == Some(Builtin::Regproc) && oid != sql_types::postgres::Oid::INVALID {
        Function::RegprocLiteral
    } else {
        Function::Cast
    };
    call(function, vec![number], target)
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: TypeRef,
    context: Coercion,
) -> error::Result<Expr> {
    let Some(to) = target.builtin() else {
        return record::cast(catalog, value, target.oid);
    };
    if matches!(to, Builtin::Regtype | Builtin::Regproc | Builtin::Regprocedure | Builtin::Regclass) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            return object_literal(oid, target);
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
    let conversion = if context == Coercion::Assignment && value.logical_type().is_some() {
        Function::AssignmentCast
    } else {
        Function::Cast
    };
    call(conversion, vec![value], target)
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
    let oid = catalog.type_oid(schema, canonical)?
        .ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!("type \"{name}\" does not exist"),
            )
        })?;
    let Some(builtin) = Builtin::from_oid(oid) else {
        if !modifiers.is_empty() {
            return Err(sql_error::unsupported());
        }
        if catalog.is_enum(oid)? {
            let result = TypeRef { oid, typmod: -1, collation: sql_types::postgres::Oid::INVALID, domain_base: None };
            return call(Function::EnumCast(oid), vec![value], result);
        }
        return record::cast(catalog, value, oid);
    };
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
        (Builtin::Timestamp, [n]) if (0..=6).contains(n) => *n,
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
    if let (Some(a), Some(b)) = (left.logical_type(), right.logical_type()) {
        if a == b && a.builtin().is_none() && matches!(op, sql_types::postgres::Comparison::Eq | sql_types::postgres::Comparison::Ne) {
            catalog.composite_fields(a.oid)?;
            return Ok(op);
        }
    }
    let signature = [input(left), input(right)];
    let name = CallName::Operator(op.symbol());
    let Candidate::Builtin(proc) = select(
        catalog,
        name,
        &signature,
        catalog.candidates(name, &signature)?.into_iter().map(Candidate::Builtin).collect(),
    )? else { return Err(sql_error::unsupported()) };
    let Implementation::Compare(operation) = proc.implementation else {
        return Err(sql_error::unsupported());
    };
    for (value, &ty) in [left, right].into_iter().zip(proc.args) {
        let ty = if ty == AnyArray { signature[0].or(signature[1]).ok_or_else(sql_error::unsupported)? } else { ty };
        // Keep direct index operands where the physical representation is identical.
        match (input(value), ty) {
            (Some(Varchar), Text) | (Some(Regproc | Regprocedure | Regoperator | Regclass), Oid) => continue,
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
    bind(catalog, None, CallName::Operator("-"), vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    bind(catalog, None, CallName::Operator(name), vec![left, right])
}

pub(crate) fn function(
    catalog: &dyn Builtins,
    name: &str,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    bind(catalog, None, CallName::Function(name), values)
}

pub(crate) fn bind(
    catalog: &dyn Builtins,
    schema: Option<&str>,
    name: CallName<'_>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let inputs: Vec<_> = values.iter().map(input).collect();
    let candidates = match name {
        CallName::Function(name) => {
            let mut candidates = catalog.function_candidates(schema, name, &inputs)?;
            candidates.retain(|candidate| {
                values.iter().enumerate().all(|(i, v)| {
                    let actual = v.logical_type().filter(|t| t.builtin().is_none());
                    match candidate {
                        Candidate::Sql(f) if f.args[i].builtin().is_none() => {
                            actual.is_some_and(|t| t.oid == f.args[i].oid) || matches!(v, Expr::Null)
                        }
                        Candidate::Sql(_) => actual.is_none(),
                        Candidate::Builtin(p) => actual.is_none() ||
                            matches!(p.args[i], Builtin::Any | Builtin::AnyElement | Builtin::AnyNonArray | Builtin::Record),
                    }
                })
            });
            candidates
        }
        CallName::Operator(_) => catalog.candidates(name, &inputs)?.into_iter().map(Candidate::Builtin).collect(),
    };
    // Exact pg_proc signatures precede the type-name form of a cast.
    if let (CallName::Function(name), [input]) = (name, inputs.as_slice()) {
        let exact = candidates.iter().any(|p| Some(p.category_type(0)) == *input);
        if !exact && catalog.builtin_namespace(schema)? {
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
    let proc = match select(catalog, name, &inputs, candidates)? {
        Candidate::Builtin(p) => p,
        Candidate::Sql(def) => {
            let operands = values.into_iter().zip(&def.args)
                .map(|(v, ty)| coerce(catalog, v, *ty, Coercion::Implicit))
                .collect::<error::Result<_>>()?;
            let result = def.result;
            return Ok(Expr::Call {
                function: Function::Sql(def.oid), result, operands,
                ty: column_type(result, true)?, sql: Some(def),
            });
        }
    };
    if proc.implementation == Implementation::ReferentialTrigger {
        return Err(Diagnostic::error(
            SqlState::TRIGGER_PROTOCOL_VIOLATED,
            format!(r#"function "{}" was not called by trigger manager"#, proc.name),
        ).into());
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
            Function::TypeOf(
                values[0]
                    .logical_type()
                    .filter(|ty| ty.domain_base.is_some())
                    .map_or(source.oid(), |ty| ty.oid),
            ),
            values,
            proc.result.type_ref(),
        );
    }
    let array_type = proc.args.iter().zip(&inputs)
        .find_map(|(arg, input)| if *arg == Builtin::AnyArray { *input } else { None });
    let result = match proc.result {
        Builtin::AnyArray => inputs[0]
            .ok_or_else(|| Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown"))?
            .array_type().ok_or_else(sql_error::unsupported)?,
        Builtin::AnyElement => inputs[0].and_then(Builtin::array_element).ok_or_else(sql_error::unsupported)?,
        Builtin::AnyCompatibleArray => {
            let ty = inputs.iter().copied().flatten().next().ok_or_else(sql_error::unsupported)?;
            if inputs.iter().flatten().any(|&t| t != ty) { return Err(sql_error::unsupported()); }
            ty
        }
        ty => ty,
    };
    let operands = values
        .into_iter()
        .zip(proc.args)
        .map(|(value, target)| {
            if *target == Builtin::AnyCompatibleArray {
                coerce(catalog, value, result.type_ref(), Coercion::Implicit)
            } else if *target == Builtin::AnyElement {
                if value.logical_type().is_none() || matches!(&value, Expr::Literal(l) if l.form == LiteralForm::Text) {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        "could not determine polymorphic type because input has type unknown").into());
                }
                Ok(value)
            } else if *target == Builtin::AnyNonArray {
                if proc.implementation == Implementation::ConcatWithCast {
                    coerce(catalog, value, Builtin::Text.type_ref(), Coercion::Assignment)
                } else {
                    Ok(value)
                }
            } else if *target == Builtin::AnyArray {
                let ty = array_type.ok_or_else(|| Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "could not determine polymorphic type because input has type unknown",
                ))?;
                coerce(catalog, value, ty.type_ref(), Coercion::Implicit)
            } else {
                coerce(catalog, value, target.type_ref(), Coercion::Implicit)
            }
        })
        .collect::<error::Result<_>>()?;
    if matches!(proc.implementation, Implementation::StringAgg | Implementation::ArrayAgg) {
        return Ok(Expr::Aggregate(Box::new(query::Aggregate {
            function: if proc.implementation == Implementation::StringAgg {
                query::AggregateFunction::StringAgg
            } else {
                query::AggregateFunction::ArrayAgg
            },
            distinct: false,
            arguments: operands,
            order: Vec::new(),
            ty: Some(column_type(result.type_ref(), true)?),
        })));
    }
    call(Function::from(proc), operands, result.type_ref())
}
