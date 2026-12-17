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

fn coercion(
    catalog: &dyn Builtins,
    from: Oid,
    to: Oid,
    context: Coercion,
) -> error::Result<Option<Function>> {
    if from == to {
        return Ok(Some(Function::Cast));
    }
    if let Some(cast) = catalog.cast(from, to)?.filter(|cast| cast.context <= context) {
        return Ok(Some(Function::CatalogCast(cast)));
    }
    // PostgreSQL also permits assignment to strings and explicit conversion
    // from strings through the destination input function.
    let via_io = (context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
        || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S');
    Ok(via_io.then_some(Function::Cast))
}

fn allowed(
    catalog: &dyn Builtins,
    from: Oid,
    to: Oid,
    context: Coercion,
) -> error::Result<bool> {
    Ok(coercion(catalog, from, to, context)?.is_some())
}

/// PostgreSQL func_select_candidate evaluates all unknown positions against
/// the same candidate set. A category conflict cancels the entire pass.
fn prefer_unknown_arguments(
    catalog: &dyn Builtins,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<Routine>,
) -> error::Result<()> {
    let mut keep = vec![true; candidates.len()];
    for (index, input) in inputs.iter().enumerate() {
        if input.is_some() {
            continue;
        }
        let types = candidates
            .iter()
            .map(|candidate| catalog.preference(candidate.argument_type(index)))
            .collect::<error::Result<Vec<_>>>()?;
        let category = if types.iter().any(|t| t.0 == b'S') {
            b'S'
        } else if types.iter().all(|t| t.0 == types[0].0) {
            types[0].0
        } else {
            return Ok(());
        };
        let preferred = types.contains(&(category, true));
        for (retain, preference) in keep.iter_mut().zip(types) {
            *retain &= preference == (category, preferred);
        }
    }
    if keep.iter().any(|&retain| retain) {
        let mut keep = keep.into_iter();
        candidates.retain(|_| keep.next().unwrap());
    }
    Ok(())
}

fn select(
    catalog: &dyn Builtins,
    name: CallName<'_>,
    inputs: &[Option<Oid>],
    candidates: Vec<Routine>,
) -> error::Result<Routine> {
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for &proc in &candidates {
        if !proc.accepts_arity(inputs.len()) {
            return Err(sql_error::unsupported());
        }
        // A fixed signature in the same namespace hides an identical
        // expansion of a variadic function (e.g. jsonb_delete).
        if proc.expands_variadic() && candidates.iter().any(|other| {
            !other.expands_variadic() && other.args.len() == inputs.len()
                && other.args.iter().enumerate().all(|(i, &ty)| ty == proc.argument_type(i))
        }) {
            continue;
        }
        let mut score = (0, 0);
        for (index, &source) in inputs.iter().enumerate() {
            let target = proc.argument_type(index);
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
    if matches.len() > 1 && inputs.contains(&None) {
        prefer_unknown_arguments(catalog, inputs, &mut matches)?;
    }
    if matches.len() > 1 && inputs.contains(&None) {
        if let Some(known) = inputs.iter().flatten().copied().next() {
            if inputs.iter().flatten().all(|t| *t == known) {
                let mut viable = Vec::new();
                'outer: for p in &matches {
                    for index in 0..inputs.len() {
                        let arg = p.argument_type(index);
                        if arg != Oid::ANY && !allowed(catalog, known, arg, Coercion::Implicit)? {
                            continue 'outer;
                        }
                    }
                    viable.push(*p);
                }
                if viable.len() == 1 {
                    matches = viable;
                }
            }
        }
    }
    if let [only] = matches.as_slice() {
        // A declaration contributes to type resolution even without a kernel.
        // Only the winning signature must be executable.
        if only.implementation.is_none()
            || !only.result.supports_value()
            || only.args.iter().any(|argument| !argument.supports_value())
        {
            return Err(sql_error::unsupported());
        }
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
    let target = value.sql_type().and_then(|ty| ty.with_collation_oid(oid))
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
    let to = target.builtin().filter(|oid| oid.supports_value()).ok_or_else(sql_error::unsupported)?;
    if matches!(to, Oid::REGTYPE | Oid::REGPROC) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            value = Expr::SignedInteger {
                value: oid.into(),
                length: 10,
                precision: 10,
            };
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
            catalog.parameter_inference().infer(*index, &inferred)?;
            *sql_type = Some(inferred);
        }
    }
    let source = input(&value)?;
    if source == Some(Oid::REGPROC) && target.is_text() {
        catalog.require_procedure_labels();
    }
    let function = if let Some(from) = source {
        if from == to
            && ((context != Coercion::Explicit && target.typmod() == -1)
                || value.sql_type().as_ref() == Some(target))
        {
            return Ok(value);
        }
        coercion(catalog, from, to, context)?.ok_or_else(|| {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            Diagnostic::error(state, format!("cannot cast type {} to {}", from.name(), to.name()))
        })?
    } else if context != Coercion::Explicit && value.sql_type().as_ref() == Some(target) {
        return Ok(value);
    } else {
        Function::Cast
    };
    // A base conversion and a length/precision coercion have independent
    // pg_cast entries. The same parameter can have different typmods per use.
    if target.typmod() != -1 {
        if source != Some(to) {
            value = call(function, vec![value], target.without_typmod());
        }
        let modifier = catalog.cast(to, to)?.ok_or_else(sql_error::unsupported)?;
        return Ok(call(Function::CatalogCast(modifier), vec![value], target.clone()));
    }
    Ok(call(function, vec![value], target.clone()))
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
) -> error::Result<query::ComparisonOperator> {
    bind_comparison(catalog, op, left, right, true)
}

pub(crate) fn comparison_routine(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    signature: [Option<Oid>; 2],
) -> error::Result<Routine> {
    let name = CallName::Operator(operator.symbol());
    let procedure = select(catalog, name, &signature, catalog.candidates(name, &signature)?)?;
    if procedure.operator.is_none() || !matches!(procedure.implementation, Some(Implementation::Compare(_))) {
        return Err(sql_error::unsupported());
    }
    Ok(procedure)
}

fn bind_comparison(
    catalog: &dyn Builtins,
    op: ::sql_types::postgres::Comparison,
    left: &mut Expr,
    right: &mut Expr,
    predicate: bool,
) -> error::Result<query::ComparisonOperator> {
    let signature = [input(left)?, input(right)?];
    let proc = comparison_routine(catalog, op, signature)?;
    // The catalog represents VARCHAR BINARY as VARCHAR. Keep the original
    // bytes of direct column operands when comparing them with CHAR.
    let stored = |value: &Expr| matches!(value,
        Expr::Column(query::ColumnRef::Column(var)) if var.catalog_id().is_some()
    );
    let stored_pair = stored(left) && stored(right);
    for ((value, source), &ty) in [left, right].into_iter().zip(signature).zip(proc.args) {
        if predicate && value.comparison_relabel(source, ty, stored_pair) {
            continue;
        }
        let expr = std::mem::replace(value, Expr::Null);
        *value = coerce(catalog, expr, &ty.sql_type(), Coercion::Implicit)?;
    }
    Ok(query::ComparisonOperator::Catalog(proc.into()))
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

pub(crate) fn unary_operator(catalog: &dyn Builtins, symbol: &str, value: Expr) -> error::Result<Expr> {
    bind(catalog, CallName::Operator(symbol), vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    bind(catalog, CallName::Operator(name), vec![left, right])
}

fn bind(
    catalog: &dyn Builtins,
    name: CallName<'_>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
    let routine = select(catalog, name, &inputs, catalog.candidates(name, &inputs)?)?;
    scalar(catalog, routine, values)
}

pub(super) enum ResolvedCall {
    Scalar(Expr),
    Aggregate(Routine, Vec<Expr>),
    Window(Routine, Vec<Expr>),
}

/// One lookup for all named calls, before applying kind-specific syntax rules.
pub(super) fn resolve_call(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    values: Vec<Expr>,
) -> error::Result<ResolvedCall> {
    use ::sql_types::postgres::routines::ProcedureKind;
    let name = syntax.name;
    let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
    let candidates = catalog.candidates(CallName::Function(name), &inputs)?;
    // Exact pg_proc signatures precede the type-name form of a cast.
    if let [input] = inputs.as_slice() {
        let exact = candidates.iter().any(|p| p.args.first().copied() == *input);
        if syntax.scalar_arguments().is_some() && !exact {
            if let Some(ty) = catalog.lookup_type(name)?.filter(|ty| !ty.pseudo()) {
                let ty = ty.as_builtin().ok_or_else(sql_error::unsupported)?;
                let target = result_collation(ty.sql_type(), values.iter())?;
                return coerce(catalog, values.into_iter().next().unwrap(), &target, Coercion::Explicit)
                    .map(ResolvedCall::Scalar);
            }
        }
    }
    let routine = select(catalog, CallName::Function(name), &inputs, candidates)?;
    match routine.kind {
        ProcedureKind::Procedure => Err(
            Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into(),
        ),
        ProcedureKind::Function => scalar(catalog, routine, values).map(ResolvedCall::Scalar),
        ProcedureKind::Aggregate => Ok(ResolvedCall::Aggregate(routine, arguments(catalog, routine, values)?)),
        ProcedureKind::Window => Ok(ResolvedCall::Window(routine, arguments(catalog, routine, values)?)),
    }
}

fn arguments(
    catalog: &dyn Builtins,
    routine: Routine,
    values: Vec<Expr>,
) -> error::Result<Vec<Expr>> {
    values.into_iter().enumerate().map(|(index, value)| {
        let target = routine.argument_type(index);
        if target == Oid::ANY {
            if let Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) = &value {
                catalog.parameter_inference().record_untyped(*index);
            }
            Ok(value)
        } else {
            coerce(catalog, value, &target.sql_type(), Coercion::Implicit)
        }
    }).collect()
}

fn scalar(
    catalog: &dyn Builtins,
    proc: Routine,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    if proc.implementation == Some(Implementation::CurrentSchema) {
        let value = match catalog.current_schema()? {
            Some(schema) => Expr::Literal(Box::new(query::Literal {
                bytes: schema.as_bytes().into(),
                form: LiteralForm::Text,
                return_type: Oid::TEXT.sql_type(),
            })),
            None => Expr::Null,
        };
        return Ok(call(Function::SessionSchema(proc.into()), vec![value], proc.result.sql_type()));
    }
    if let Some(implementation @ (
        Implementation::TypeOf | Implementation::Charset | Implementation::CollationName
    )) = proc.implementation {
        let values = arguments(catalog, proc, values)?;
        let [argument] = values.as_slice() else { return Err(sql_error::unsupported()) };
        let source = input(argument)?.unwrap_or(Oid::UNKNOWN);
        if implementation == Implementation::TypeOf {
            return Ok(call(Function::TypeOf(proc.into(), source), values, proc.result.sql_type()));
        }
        // The result is a label in the database's default collation. A
        // non-collatable input may yield NULL even if its value is non-null.
        return Ok(Expr::Call {
            function: proc.into(),
            operands: values.into(),
            return_type: proc.result.sql_type(),
            nullable: true,
        });
    }
    if proc.implementation == Some(Implementation::ConcatValues)
        && values.iter().any(|arg| arg.sql_type().is_some_and(|ty| ty.oid() == Oid::REGPROC))
    {
        catalog.require_procedure_labels();
    }
    let result = result_collation(proc.result.sql_type(), values.iter())?;
    let operands = arguments(catalog, proc, values)?;
    Ok(call(Function::from(proc), operands, result))
}
