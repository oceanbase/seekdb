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

//! Apply resolved signatures and construct typed expressions.

mod identity;

use query::{Function, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_function::resolve::{self, ArgumentConversion, FunctionMatch, ResolutionError, ResolvedFunction};
use sql_error::{Diagnostic, SqlState};
use ::sql_types::{ColumnDesc, SqlType};
use ::sql_types::postgres::routines::{
    CallName, Coercion, ProcedureKind, ResultCollation, ResultNullability, Routine,
};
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

fn apply_conversion(
    catalog: &dyn Builtins,
    conversion: ArgumentConversion,
    value: Expr,
) -> error::Result<Expr> {
    match conversion {
        ArgumentConversion::Any => {
            if let Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) = &value {
                catalog.parameter_inference().record_untyped(*index);
            }
            Ok(value)
        }
        ArgumentConversion::Exact => Ok(value),
        ArgumentConversion::Unknown(target) => coerce(catalog, value, &target.sql_type(), Coercion::Implicit),
        ArgumentConversion::Cast(cast) => {
            let result = result_collation(cast.target.sql_type(), std::iter::once(&value))?;
            Ok(call(Function::CatalogCast(cast), vec![value], result))
        }
    }
}

fn resolution_error(
    error: ResolutionError<error::Error>,
    name: CallName<'_>,
    inputs: &[Option<Oid>],
) -> error::Error {
    let (state, reason) = match error {
        ResolutionError::Catalog(error) => return error,
        ResolutionError::Unsupported => return sql_error::unsupported(),
        ResolutionError::Undefined => (SqlState::UNDEFINED_FUNCTION, "does not exist"),
        ResolutionError::Ambiguous => (SqlState::AMBIGUOUS_FUNCTION, "is not unique"),
    };
    let (kind, name) = match name {
        CallName::Function(name) => ("function", name),
        CallName::Operator(name) => ("operator", name),
    };
    let types = inputs
        .iter()
        .map(|input| input.map_or("unknown", Oid::name))
        .collect::<Vec<_>>()
        .join(", ");
    Diagnostic::error(state, format!("{kind} {name}({types}) {reason}")).into()
}

fn resolve_operator(
    catalog: &dyn Builtins,
    symbol: &str,
    inputs: &[Option<Oid>],
) -> error::Result<ResolvedFunction> {
    resolve::operator(catalog, symbol, inputs)
        .map_err(|error| resolution_error(error, CallName::Operator(symbol), inputs))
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
        target,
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

pub(crate) fn membership(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    subject: &mut Expr,
    values: &mut [Expr],
) -> error::Result<query::ComparisonOperator> {
    if let [item] = values {
        return comparison(catalog, operator, subject, item);
    }
    // The common list type can differ from the winning operator's inputs
    // (e.g. regtype compared by oideq). Keep its conversions on every operand.
    let column = common(catalog, std::iter::once(&mut *subject).chain(&mut *values), "IN")?;
    let source = Some(column.sql_type.oid());
    let selected = comparison_candidate(catalog, operator, [source; 2])?;
    let apply = |index, value: &mut Expr| -> error::Result<()> {
        if !value.comparison_relabel(source, selected.routine.argument_type(index), false) {
            *value = apply_conversion(catalog, selected.conversions[index], std::mem::replace(value, Expr::Null))?;
        }
        Ok(())
    };
    apply(0, subject)?;
    for item in values {
        apply(1, item)?;
    }
    Ok(query::ComparisonOperator::Catalog(selected.routine.into()))
}

pub(crate) fn comparison_routine(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    signature: [Option<Oid>; 2],
) -> error::Result<Routine> {
    Ok(comparison_candidate(catalog, operator, signature)?.routine)
}

fn comparison_candidate(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    signature: [Option<Oid>; 2],
) -> error::Result<ResolvedFunction> {
    let selected = resolve_operator(catalog, operator.symbol(), &signature)?;
    if selected.routine.operator.is_none() || selected.routine.comparison.is_none() {
        return Err(sql_error::unsupported());
    }
    Ok(selected)
}

fn comparison_operands(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    left: &Expr,
    right: &Expr,
    predicate: bool,
) -> error::Result<ResolvedFunction> {
    let signature = [input(left)?, input(right)?];
    let mut selected = comparison_candidate(catalog, operator, signature)?;
    // The catalog represents VARCHAR BINARY as VARCHAR. Keep the original
    // bytes of direct column operands when comparing them with CHAR.
    let stored = |value: &Expr| matches!(value,
        Expr::Column(query::ColumnRef::Column(var)) if var.catalog_id().is_some()
    );
    let stored_pair = stored(left) && stored(right);
    for (index, value) in [left, right].into_iter().enumerate() {
        let target = selected.routine.argument_type(index);
        if predicate && value.comparison_relabel(signature[index], target, stored_pair) {
            selected.conversions[index] = ArgumentConversion::Exact;
        }
    }
    Ok(selected)
}

fn bind_comparison(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    left: &mut Expr,
    right: &mut Expr,
    predicate: bool,
) -> error::Result<query::ComparisonOperator> {
    let selected = comparison_operands(catalog, operator, left, right, predicate)?;
    for (index, value) in [left, right].into_iter().enumerate() {
        let expr = std::mem::replace(value, Expr::Null);
        *value = apply_conversion(catalog, selected.conversions[index], expr)?;
    }
    Ok(query::ComparisonOperator::Catalog(selected.routine.into()))
}

/// Select against the original typed subject, keeping only the conversion
/// for this comparison. A later bound must not observe a widened first value.
pub(super) fn subject_comparison(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    subject: &Expr,
    other: &mut Expr,
) -> error::Result<query::SubjectComparison> {
    crate::type_rules::explicit_collation([subject, other])?;
    let selected = comparison_operands(catalog, operator, subject, other, true)?;
    let cast = match selected.conversions[0] {
        ArgumentConversion::Exact => None,
        ArgumentConversion::Cast(cast) => Some(cast),
        _ => return Err(sql_error::unsupported()),
    };
    *other = apply_conversion(catalog, selected.conversions[1], std::mem::replace(other, Expr::Null))?;
    Ok(query::SubjectComparison {
        operator: query::ComparisonOperator::Catalog(selected.routine.into()),
        cast,
    })
}

pub(crate) fn unary_operator(catalog: &dyn Builtins, symbol: &str, value: Expr) -> error::Result<Expr> {
    bind_operator(catalog, symbol, vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    bind_operator(catalog, name, vec![left, right])
}

pub(super) enum BoundCall {
    Scalar(Expr),
    Aggregate(Routine, Vec<Expr>),
    Window(Routine, Vec<Expr>),
}

fn bind_operator(catalog: &dyn Builtins, symbol: &str, values: Vec<Expr>) -> error::Result<Expr> {
    let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
    let selected = resolve_operator(catalog, symbol, &inputs)?;
    if selected.routine.kind != ProcedureKind::Function {
        return Err(sql_error::unsupported());
    }
    let arguments = bind_arguments(catalog, selected.conversions, values)?;
    scalar_call(selected.routine, arguments)
}

pub(super) fn bind_function(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    values: Vec<Expr>,
) -> error::Result<BoundCall> {
    let name = syntax.name;
    let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
    let resolved = resolve::function(catalog, name, &inputs, syntax.scalar_arguments().is_some())
        .map_err(|error| resolution_error(error, CallName::Function(name), &inputs))?;
    let selected = match resolved {
        FunctionMatch::TypeCast(target) => {
            let builtin = target.as_builtin().ok_or_else(sql_error::unsupported)?;
            let target = result_collation(builtin.sql_type(), values.iter())?;
            let value = values.into_iter().next().ok_or_else(sql_error::unsupported)?;
            return coerce(catalog, value, &target, Coercion::Explicit).map(BoundCall::Scalar);
        }
        FunctionMatch::Routine(selected) => selected,
    };
    let routine = selected.routine;
    if routine.kind == ProcedureKind::Procedure {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into());
    }
    let arguments = bind_arguments(catalog, selected.conversions, values)?;
    Ok(match routine.kind {
        ProcedureKind::Aggregate => BoundCall::Aggregate(routine, arguments),
        ProcedureKind::Window => BoundCall::Window(routine, arguments),
        ProcedureKind::Function => BoundCall::Scalar(scalar_call(routine, arguments)?),
        ProcedureKind::Procedure => unreachable!(),
    })
}

fn bind_arguments(
    catalog: &dyn Builtins,
    conversions: Vec<ArgumentConversion>,
    values: Vec<Expr>,
) -> error::Result<Vec<Expr>> {
    crate::type_rules::explicit_collation(&values)?;
    debug_assert_eq!(conversions.len(), values.len());
    conversions.into_iter().zip(values)
        .map(|(conversion, value)| apply_conversion(catalog, conversion, value))
        .collect()
}

fn scalar_call(routine: Routine, arguments: Vec<Expr>) -> error::Result<Expr> {
    let result = routine.result.sql_type();
    let return_type = match routine.collation {
        ResultCollation::FromArguments => result_collation(result, arguments.iter())?,
        ResultCollation::Default => result,
    };
    Ok(Expr::Call {
        function: routine.into(),
        nullable: nullable(routine, &arguments),
        operands: arguments.into(),
        return_type,
    })
}

pub(super) fn nullable(routine: Routine, arguments: &[Expr]) -> bool {
    match routine.nullability {
        ResultNullability::Never => false,
        ResultNullability::Propagate => arguments.iter().any(Expr::nullable),
        ResultNullability::Always => true,
    }
}
