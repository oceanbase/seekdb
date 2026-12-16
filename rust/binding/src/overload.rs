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
use ::sql_types::{ColumnDesc, SqlType};
use ::sql_types::postgres::routines::{CallName, Coercion, Implementation, Routine};
use ::sql_types::postgres::Oid;

fn input(expr: &Expr) -> error::Result<Option<Oid>> {
    if matches!(expr, Expr::Literal(lit) if lit.form == LiteralForm::Text) {
        return Ok(None);
    }
    // Keep unknown literals distinct from registered types that lack kernels.
    expr.sql_type()
        .map(|ty| ty.builtin().ok_or_else(sql_error::unsupported))
        .transpose()
}

fn allowed(
    catalog: &dyn Builtins,
    from: Oid,
    to: Oid,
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
    inputs: &[Option<Oid>],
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
        if proc.args.len() != inputs.len()
            || !proc.result.is_builtin()
            || proc.args.iter().any(|arg| !arg.is_builtin())
        {
            return Err(sql_error::unsupported());
        }
        let mut score = (0, 0);
        for (&source, &target) in inputs.iter().zip(proc.args) {
            let Some(source) = source else { continue };
            if target == Oid::ANY {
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
        .map(|t| t.map_or("unknown", Oid::name))
        .collect::<Vec<_>>()
        .join(", ");
    let (state, reason) = if matches.is_empty() {
        (SqlState::UNDEFINED_FUNCTION, "does not exist")
    } else {
        (SqlState::AMBIGUOUS_FUNCTION, "is not unique")
    };
    Err(Diagnostic::error(state, format!("{kind} {name}({types}) {reason}")).into())
}

fn call(function: Function, operands: Vec<Expr>, return_type: SqlType) -> Expr {
    let nullable = matches!(function, Function::NullIf(_)) || operands.iter().any(Expr::nullable);
    Expr::Call {
        function,
        operands: operands.into(),
        return_type,
        nullable,
    }
}

pub(crate) fn null_if(catalog: &dyn Builtins, mut values: Vec<Expr>) -> error::Result<Expr> {
    let [left, right] = values.as_mut_slice() else { return Err(sql_error::unsupported()) };
    // NULLIF returns the left argument after operator coercion, including a
    // varchar-to-text relabel that an index predicate can usually elide.
    let op = bind_comparison(catalog, ::sql_types::postgres::Comparison::Eq, left, right, false)?;
    let result = left.sql_type().ok_or_else(sql_error::unsupported)?;
    Ok(call(Function::NullIf(op), values, result))
}

pub(crate) fn collate(catalog: &dyn Builtins, mut value: Expr, name: &[u8]) -> error::Result<Expr> {
    let name = match charset::TextCollation::from_sql_name(name) {
        Some(rule) => rule.sql_name(),
        None => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
    };
    let oid = catalog.collation_oid(name)?.ok_or_else(sql_error::unsupported)?;
    if matches!(value, Expr::Null | Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. })) {
        value = coerce(catalog, value, &Oid::TEXT.sql_type(), Coercion::Implicit)?;
    }
    let target = value.sql_type().and_then(|ty| {
        let target = ty.with_collation_oid(oid)?;
        let same_charset = ty.text_collation().map(|rule| rule.charset())
            == target.text_collation().map(|rule| rule.charset());
        same_charset.then_some(target)
    })
        .ok_or_else(|| Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            "collations are not supported by this type",
        ))?;
    Ok(Expr::Collate {
        value: Box::new(value),
        target: query::CollationTarget::Known(target),
    })
}

/// A collatable result inherits its inputs' collation. Explicit COLLATE wins,
/// and a nondefault column collation takes precedence over the database default.
fn result_collation<'a>(
    result: SqlType,
    inputs: impl Iterator<Item = &'a Expr> + Clone,
) -> error::Result<SqlType> {
    if result.collation_oid() == Oid::INVALID {
        return Ok(result);
    }
    let collation = crate::type_rules::explicit_collation(inputs.clone())?.or_else(|| {
        inputs.filter_map(Expr::sql_type)
            .map(|ty| ty.collation_oid())
            .find(|oid| !matches!(*oid, Oid::INVALID | Oid::DEFAULT_COLLATION))
    });
    match collation {
        Some(oid) => result.with_collation_oid(oid).ok_or_else(sql_error::unsupported),
        None => Ok(result),
    }
}

/// As in select_common_type, ignore unknowns until a typed expression
/// selects a category. A one-way implicit cast can advance the candidate.
pub(crate) fn common<'a>(
    catalog: &dyn Builtins,
    values: impl IntoIterator<Item = &'a mut Expr>,
    construct: &str,
) -> error::Result<ColumnDesc> {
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
        nullable |= expr.nullable();
        let Some(next) = input(expr)? else { continue };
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
    let target = candidate.unwrap_or(Oid::TEXT);
    let first = values.first().and_then(|v| v.sql_type());
    // Collation is selected independently. Different input collations alone
    // do not discard a common varchar length.
    let preserve = values.iter().all(|v| {
        let ty = v.sql_type();
        ty == first || first.as_ref().is_some_and(|expected| {
            ty.and_then(|ty| ty.with_collation_oid(expected.collation_oid())).as_ref() == Some(expected)
        })
    });
    let result = first.filter(|_| preserve).unwrap_or_else(|| target.sql_type());
    let result = result_collation(result, values.iter().map(|v| &**v))?;
    for expr in &mut values {
        if let Some(from) = input(expr)? {
            if !allowed(catalog, from, target, Coercion::Implicit)? {
                return Err(mismatch().into());
            }
        }
        let value = std::mem::replace(*expr, Expr::Null);
        **expr = coerce(catalog, value, &result, Coercion::Implicit)?;
        if expr.sql_type().as_ref() != Some(&result) {
            let value = std::mem::replace(*expr, Expr::Null);
            **expr = call(Function::Cast, vec![value], result.clone());
        }
    }
    Ok(ColumnDesc::new(result, nullable))
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: &SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    let to = target.builtin().ok_or_else(sql_error::unsupported)?;
    if matches!(to, Oid::REGTYPE | Oid::REGPROC) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            let number = Expr::SignedInteger {
                value: oid.into(),
                length: 10,
                precision: 10,
            };
            return Ok(call(Function::Cast, vec![number], target.clone()));
        }
    }
    if let Expr::Parameter(BoundParameter::Prepare {
        sql_type,
        index,
    }) = &mut value
    {
        if sql_type.is_none() {
            // The slot has a base type. Each occurrence can still have its
            // own cast, e.g. $1::numeric(9,2) and $1::numeric(10,3).
            let inferred = to.sql_type();
            catalog.infer_parameter(*index, &inferred)?;
            *sql_type = Some(inferred);
        }
    }
    if let Some(from) = input(&value)? {
        if from == to
            && ((context != Coercion::Explicit && target.typmod() == -1)
                || value.sql_type().as_ref() == Some(target))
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
    } else if context != Coercion::Explicit && value.sql_type().as_ref() == Some(target) {
        return Ok(value);
    }
    Ok(call(Function::Cast, vec![value], target.clone()))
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
    let oid = catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        )
    })?;
    let builtin = oid.as_builtin().ok_or_else(sql_error::unsupported)?;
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
    let target = match (builtin, sizes.as_slice()) {
        (Oid::BPCHAR, []) if name == "char" => builtin.declared(1),
        (_, []) => Some(builtin.sql_type()),
        (Oid::VARCHAR | Oid::BPCHAR, [n]) => {
            builtin.declared(u32::try_from(*n).map_err(|_| invalid())?)
        }
        (Oid::NUMERIC, [p] | [p, _]) => {
            let precision = u16::try_from(*p).map_err(|_| invalid())?;
            let scale = i16::try_from(sizes.get(1).copied().unwrap_or(0)).map_err(|_| invalid())?;
            SqlType::numeric(precision, scale)
        }
        _ => None,
    }.ok_or_else(invalid)?;
    let target = result_collation(target, std::iter::once(&value))?;
    coerce(catalog, value, &target, Coercion::Explicit)
}

pub(crate) fn comparison(
    catalog: &dyn Builtins,
    op: ::sql_types::postgres::Comparison,
    left: &mut Expr,
    right: &mut Expr,
) -> error::Result<::sql_types::postgres::Comparison> {
    bind_comparison(catalog, op, left, right, true)
}

fn bind_comparison(
    catalog: &dyn Builtins,
    op: ::sql_types::postgres::Comparison,
    left: &mut Expr,
    right: &mut Expr,
    predicate: bool,
) -> error::Result<::sql_types::postgres::Comparison> {
    let signature = [input(left)?, input(right)?];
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
    // The catalog represents VARCHAR BINARY as VARCHAR. Keep the original
    // bytes of direct column operands when comparing them with CHAR.
    let stored = |value: &Expr| matches!(value,
        Expr::Column(query::ColumnRef::Column(var)) if var.catalog_id().is_some()
    );
    let stored_pair = stored(left) && stored(right);
    for ((value, source), &ty) in [left, right].into_iter().zip(signature).zip(proc.args) {
        if predicate {
            match (source, ty) {
                (Some(Oid::VARCHAR), Oid::BPCHAR) if stored_pair => continue,
                (Some(Oid::VARCHAR), Oid::TEXT) | (Some(Oid::REGPROC), Oid::OID) => continue,
                (None, Oid::NAME | Oid::CHAR) if matches!(value, Expr::Literal(_)) => continue,
                (Some(Oid::INT4 | Oid::INT8), Oid::OID)
                    if matches!(value, Expr::SignedInteger { value, .. }
                    if u32::try_from(*value).is_ok()) =>
                {
                    continue
                }
                _ => {}
            }
        }
        let expr = std::mem::replace(value, Expr::Null);
        *value = coerce(catalog, expr, &ty.sql_type(), Coercion::Implicit)?;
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
    let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
    let candidates = catalog.candidates(name, &inputs)?;
    // Exact pg_proc signatures precede the type-name form of a cast.
    if let (CallName::Function(name), [input]) = (name, inputs.as_slice()) {
        let exact = candidates.iter().any(|p| p.args.first().copied() == *input);
        if !exact {
            if let Some(ty) = catalog.lookup_type(name)?.filter(|ty| !ty.pseudo()) {
                let ty = ty.as_builtin().ok_or_else(sql_error::unsupported)?;
                let target = result_collation(ty.sql_type(), values.iter())?;
                return coerce(
                    catalog,
                    values.into_iter().next().unwrap(),
                    &target,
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
                return_type: Oid::TEXT.sql_type(),
            })),
            None => Expr::Null,
        };
        return Ok(call(Function::SessionSchema, vec![value], proc.result.sql_type()));
    }
    if proc.implementation == Implementation::TypeOf {
        let source = inputs[0].unwrap_or(Oid::UNKNOWN);
        if source == Oid::UNKNOWN && matches!(values[0], Expr::Parameter(_)) {
            return Err(Diagnostic::error(
                SqlState::INDETERMINATE_DATATYPE,
                "could not determine data type of parameter",
            )
            .into());
        }
        return Ok(call(
            Function::TypeOf(source),
            values,
            proc.result.sql_type(),
        ));
    }
    let result = result_collation(proc.result.sql_type(), values.iter())?;
    let operands = values
        .into_iter()
        .zip(proc.args)
        .map(|(value, target)| {
            let target = result_collation(target.sql_type(), std::iter::once(&value))?;
            coerce(catalog, value, &target, Coercion::Implicit)
        })
        .collect::<error::Result<_>>()?;
    Ok(call(Function::from(proc), operands, result))
}
