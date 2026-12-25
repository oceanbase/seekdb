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

mod procedure;
pub use procedure::bind_procedure;

mod identity;
mod polymorphic;
pub use identity::{registered_object, procedure_input, procedure_name_input, regtype_input, type_input};

mod record;
pub(crate) mod sql_json;
pub(crate) use record::{anonymous as anonymous_record, bind_json_rows, whole_row};

use query::{Candidate, Function, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_function::resolve::{self, ArgumentConversion, FunctionMatch, ResolutionError, ResolvedFunction};
use sql_error::{Diagnostic, SqlState};
use ::sql_types::{ColumnDesc, SqlType};
use ::sql_types::postgres::routines::{
    CallName, Cast, Coercion, Implementation, ProcedureKind, ResultNullability, Routine,
};
use ::sql_types::postgres::Oid;

/// Preserve input identity until the consuming construct supplies a target.
/// A named user type is known even if it has no built-in execution kernel.
pub(super) enum InputType<'a> {
    Known(&'a SqlType),
    String(&'a [u8]),
    Null,
    Parameter(usize),
    Row,
    Unresolved,
}

impl<'a> InputType<'a> {
    pub(super) fn of(expr: &'a Expr) -> Self {
        match expr {
            Expr::Literal(lit) if lit.form == LiteralForm::Text => Self::String(&lit.bytes),
            Expr::Collate { value, target } => match Self::of(value) {
                unknown @ (Self::String(_) | Self::Null) => unknown,
                _ => Self::Known(target),
            },
            Expr::Null => Self::Null,
            Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) => Self::Parameter(*index),
            Expr::Row(_) => Self::Row,
            Expr::Call { function: Function::Record, return_type, .. }
                if return_type.record_fields().is_some() => Self::Row,
            Expr::Quantified { query, .. } => Self::of(query),
            _ => expr.try_return_type().map_or(Self::Unresolved, Self::Known),
        }
    }

    fn base_oid(&self) -> Option<Oid> {
        match self {
            Self::Known(ty) => Some(ty.base_type().oid()),
            Self::Row => Some(Oid::RECORD),
            Self::Null | Self::String(_) | Self::Parameter(_) => None,
            Self::Unresolved => Some(Oid::INVALID),
        }
    }
}

pub(super) fn input(expr: &Expr) -> Option<Oid> {
    InputType::of(expr).base_oid()
}

pub fn can_assign(catalog: &dyn Builtins, from: Oid, to: Oid) -> error::Result<bool> {
    allowed(catalog, from, to, Coercion::Assignment)
}

pub(super) fn allowed(catalog: &dyn Builtins, from: Oid, to: Oid, context: Coercion) -> error::Result<bool> {
    Ok(resolve::conversion_path(catalog, from, to, context)?.is_some())
}

fn apply_conversion(
    catalog: &dyn Builtins,
    conversion: ArgumentConversion,
    value: Expr,
) -> error::Result<Expr> {
    match conversion {
        ArgumentConversion::Any => {
            if let InputType::Parameter(index) = InputType::of(&value) {
                catalog.parameter_inference().record_untyped(index);
            }
            Ok(value)
        }
        ArgumentConversion::Exact => Ok(value),
        ArgumentConversion::Unknown(target) if !target.is_builtin() && catalog.is_enum(target)? => {
            coerce(catalog, value, catalog.enum_type(target)?, Coercion::Implicit)
        }
        ArgumentConversion::Unknown(target) | ArgumentConversion::Derived(target) if !target.is_builtin() => {
            coerce(catalog, value, catalog.declaration(target)?, Coercion::Implicit)
        }
        ArgumentConversion::Derived(target) | ArgumentConversion::Unknown(target) => {
            let ty = result_collation(target.sql_type(), std::iter::once(&value))?;
            coerce(catalog, value, ty, Coercion::Implicit)
        }
        ArgumentConversion::Cast(cast) => {
            let result = result_collation(cast.target.sql_type(), std::iter::once(&value))?;
            if cast.sql_function().is_some() {
                return sql_cast(catalog, cast, value, result, Coercion::Implicit);
            }
            checked_call(catalog, Function::CatalogCast { cast, context: Coercion::Implicit }, value, result)
        }
    }
}

enum NoMatch {
    SearchPath,
    Name,
    Arity,
    Types,
}

fn resolution_error(
    catalog: &dyn Builtins,
    error: ResolutionError<error::Error>,
    name: CallName<'_>,
    inputs: &[Option<Oid>],
    miss: NoMatch,
) -> error::Error {
    let (state, reason) = match error {
        ResolutionError::Catalog(error) => return error,
        ResolutionError::Unsupported => return sql_error::unsupported(),
        ResolutionError::Undefined => (SqlState::UNDEFINED_FUNCTION, "does not exist"),
        ResolutionError::Ambiguous => (SqlState::AMBIGUOUS_FUNCTION, "is not unique"),
    };
    let label = |ty: &Option<Oid>| match ty {
        Some(oid) if !oid.is_builtin() => catalog.type_label(*oid)
            .unwrap_or_else(|_| oid.display_name().into()),
        Some(oid) => oid.display_name().to_owned(),
        None => "unknown".into(),
    };
    if let (CallName::Operator(symbol), [left, right]) = (name, inputs) {

        let mut report = Diagnostic::error(
            state,
            format!("operator {reason}: {} {symbol} {}", label(left), label(right)),
        );
        report.detail = Some(if state == SqlState::AMBIGUOUS_FUNCTION {
            "Could not choose a best candidate operator.".into()
        } else {
            "No operator of that name accepts the given argument types.".into()
        });
        report.hint = Some("You might need to add explicit type casts.".into());
        return report.into();
    }
    let (kind, name) = match name {
        CallName::Function(name) => ("function", name),
        CallName::Operator(name) => ("operator", name),
    };
    let types = inputs
        .iter()
        .map(label)
        .collect::<Vec<_>>()
        .join(", ");
    let mut report = Diagnostic::error(state, format!("{kind} {name}({types}) {reason}"));
    if state == SqlState::UNDEFINED_FUNCTION {
        report.detail = Some(match miss {
            NoMatch::SearchPath => format!("A {kind} of that name exists, but it is not in the search_path."),
            NoMatch::Name => format!("There is no {kind} of that name."),
            NoMatch::Arity => format!("No {kind} of that name accepts the given number of arguments."),
            NoMatch::Types => {
                report.hint = Some("You might need to add explicit type casts.".into());
                format!("No {kind} of that name accepts the given argument types.")
            }
        });
    }
    report.into()
}

fn resolve_operator(
    catalog: &dyn Builtins,
    symbol: &str,
    inputs: &[Option<Oid>],
) -> error::Result<ResolvedFunction> {
    let selected = resolve::operator(catalog, symbol, inputs)
        .map_err(|error| resolution_error(catalog, error, CallName::Operator(symbol), inputs, NoMatch::Types))?;
    catalog.require_execute(selected.routine.oid)?;
    Ok(selected)
}

pub(crate) fn call(function: Function, operands: Vec<Expr>, result: SqlType) -> error::Result<Expr> {
    let nullable = matches!(function, Function::NullIf(_) | Function::ArraySubscript(_) | Function::ArrayElement) || matches!(
        function.implementation(),
        Some(Implementation::Session(_) | Implementation::ViewDefinition | Implementation::SerialSequence)
    ) || operands.iter().any(|v| v.nullable());

    Ok(Expr::Call { sql: None, function, operands: operands.into(), return_type: result, nullable })
}

pub fn column_type(result: SqlType, nullable: bool) -> error::Result<ColumnDesc> {
    Ok(ColumnDesc { sql_type: result, nullable })
}

// Look up exact user signatures before overload resolution strips domains.
pub(super) fn exact_comparison(
    catalog: &dyn Builtins, op: query::Comparison, left: &Expr, right: &Expr,
) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
    let (Some(a), Some(b)) = (left.sql_type(), right.sql_type()) else { return Ok(None) };
    if a.oid().is_builtin() && b.oid().is_builtin() { return Ok(None); }
    let Some((_, Candidate::Sql(def))) = catalog.operator_function(None, op.symbol(), a.oid(), b.oid())? else {
        return Ok(None);
    };
    if def.result.oid() != Oid::BOOL || def.returns_set { return Err(sql_error::unsupported()); }
    catalog.require_execute(def.oid)?;
    Ok(Some(def))
}

pub(crate) fn null_if(catalog: &dyn Builtins, mut values: Vec<Expr>) -> error::Result<Expr> {
    let [left, right] = values.as_mut_slice() else {
        return Err(sql_error::unsupported());
    };
    let op = match exact_comparison(catalog, query::Comparison::Eq, left, right)? {
        Some(def) => query::ComparisonOperator::UserComparison(def.oid),
        None => bind_comparison(catalog, query::Comparison::Eq, left, right, false)?,
    };
    let result = left.sql_type().ok_or_else(sql_error::unsupported)?;
    call(Function::NullIf(op), values, result)
}

pub(crate) fn collate(
    catalog: &dyn Builtins,
    mut value: Expr,
    name: &[u8],
    offset: usize,
) -> error::Result<Expr> {
    let name = name.strip_prefix(b"pg_catalog.").unwrap_or(name);
    let name = match charset::TextCollation::from_sql_name(name) {
        Some(rule) => rule.sql_name(),
        None => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
    };
    let oid = catalog.collation_oid(name)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!("collation \"{name}\" does not exist"))
    })?;
    if matches!(value, Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. })) {
        value = coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Implicit)?;
    }
    let source = if matches!(value, Expr::Null) {
        Oid::TEXT.sql_type()
    } else {
        value.sql_type().ok_or_else(sql_error::unsupported)?
    };
    let target = source.with_collation_oid(oid).ok_or_else(|| {
        let name = source.builtin().map_or("this type", |ty| ty.display_name());
        Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!("collations are not supported by type {name}"))
            .at_offset(offset)
    })?;
    Ok(Expr::Collate { value: Box::new(value), target })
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
        inputs
            .filter_map(Expr::sql_type)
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
    common_at(catalog, &mut values, construct, |_| None)
}

// IN can fall back to individual operators. Finish type selection and
// verification before changing operands, so each pair keeps its input types.
fn common_target<'a>(
    catalog: &dyn Builtins, inputs: impl Iterator<Item = &'a Expr> + Clone,
) -> error::Result<Result<Oid, (Oid, Oid, usize)>> {
    let mut candidate = None;
    for (index, expr) in inputs.clone().enumerate() {
        let Some(next) = input(expr) else { continue };
        let Some(current) = candidate else {
            candidate = Some(next);
            continue;
        };
        candidate = resolve::common_candidate(catalog, current, next)?;
        if candidate.is_none() { return Ok(Err((current, next, index))); }
    }
    let target = candidate.unwrap_or(Oid::TEXT);
    for (index, expr) in inputs.enumerate() {
        if let Some(from) = input(expr) {
            if !allowed(catalog, from, target, Coercion::Implicit)? {
                return Ok(Err((from, target, index)));
            }
        }
    }
    Ok(Ok(target))
}

pub(super) fn common_at(
    catalog: &dyn Builtins,
    values: &mut [&mut Expr],
    construct: &str,
    position: impl Fn(usize) -> Option<usize>,
) -> error::Result<ColumnDesc> {
    let target = match common_target(catalog, values.iter().map(|v| &**v))? {
        Ok(target) => target,
        Err((a, b, index)) => {
            let message = format!("{construct} types {} and {} cannot be matched",
                catalog.type_label(a)?, catalog.type_label(b)?);
            let diagnostic = Diagnostic::error(SqlState::DATATYPE_MISMATCH, message);
            return Err(crate::diagnostic::locate(diagnostic.into(), position(index)));
        }
    };
    apply_common(catalog, values, target, position)
}

fn apply_common(
    catalog: &dyn Builtins, values: &mut [&mut Expr], target: Oid,
    position: impl Fn(usize) -> Option<usize>,
) -> error::Result<ColumnDesc> {
    let nullable = values.iter().any(|expr| expr.nullable());
    let first = values.first().and_then(|v| v.sql_type());
    // Preserve a domain or typmod only for identical declarations. A user
    // type cannot be reconstructed from the static built-in OID table.
    let preserve = values.iter().all(|v| {
        let ty = v.sql_type();
        ty == first
            || first.as_ref().is_some_and(|expected| {
                ty.and_then(|ty| ty.with_collation_oid(expected.collation_oid())).as_ref() == Some(expected)
            })
    });
    // Different anonymous records share RECORDOID, but a single static
    // descriptor cannot describe every row. Keep each input layout at runtime.
    let result = first.filter(|_| preserve).or_else(|| {
        if target == Oid::RECORD {
            return SqlType::anonymous_record(Vec::new());
        }
        values.iter().filter_map(|v| v.try_return_type())
            .map(SqlType::base_type)
            .find(|ty| ty.oid() == target && ty.builtin().is_none())
            .map(|ty| ty.without_typmod())
    }).unwrap_or_else(|| target.sql_type());
    let result = result_collation(result, values.iter().map(|v| &**v))?;
    for (index, expr) in values.iter_mut().enumerate() {
        validate_literal(expr, target, -1, position(index), None)?;
        coerce_common(catalog, expr, &result)?;
    }
    column_type(result, nullable)
}

pub(super) fn coerce_common(catalog: &dyn Builtins, expr: &mut Expr, result: &SqlType) -> error::Result<()> {
    let value = std::mem::replace(expr, Expr::Null);
    *expr = coerce(catalog, value, result.clone(), Coercion::Implicit)?;
    if expr.sql_type().as_ref() != Some(result) {
        let value = std::mem::replace(expr, Expr::Null);
        *expr = call(Function::Cast, vec![value], result.clone())?;
    }
    Ok(())
}

pub(crate) fn object_literal(oid: sql_types::postgres::Oid, target: SqlType) -> error::Result<Expr> {
    let number = Expr::SignedInteger { value: oid.into(), length: 10, precision: 10 };
    let function = if target.builtin() == Some(Oid::REGCLASS) {
        Function::RegclassLiteral
    } else if target.builtin() == Some(Oid::REGPROC) && oid != sql_types::postgres::Oid::INVALID {
        Function::RegprocLiteral
    } else {
        Function::Cast
    };
    call(function, vec![number], target)
}

pub fn aggregate_seed(catalog: &dyn Builtins, text: String, target: SqlType) -> error::Result<Expr> {
    let literal = Expr::Literal(Box::new(query::Literal {
        bytes: text.into_bytes().into(), form: LiteralForm::Text, return_type: Oid::TEXT.sql_type(),
    }));
    coerce(catalog, literal, target, Coercion::Explicit)
}

/// Bind a catalog-resolved support function over a (state, input) row.
/// Final functions receive only the first column.
pub fn aggregate_callback(
    catalog: &dyn Builtins, callback: Candidate, types: &[SqlType],
) -> error::Result<Expr> {
    let values = types.iter().enumerate().map(|(i, ty)| {
        Expr::Column(query::ColumnRef::Column(query::Var {
            relation: query::RelationIndex(0),
            identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(i as u64 + 1)),
            generated: false,
            column_type: ColumnDesc { sql_type: ty.clone(), nullable: true },
            width: catalog_types::ColumnWidth::Default,
        }))
    }).collect::<Vec<_>>();
    match callback {
        Candidate::Sql(def) => sql_call(catalog, def, values),
        Candidate::Builtin(proc) => {
            catalog.require_execute(proc.oid)?;
            call(proc.into(), values, proc.result.sql_type())
        }
        Candidate::Aggregate { .. } => Err(sql_error::unsupported()),
    }
}

pub(super) fn sql_call(
    catalog: &dyn Builtins,
    def: std::sync::Arc<query::SqlFunction>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    catalog.require_execute(def.oid)?;
    let supplied = values.len();
    let mut values = values;
    if !values.is_empty() && def.args.iter().all(|ty| ty.oid() == Oid::ANYCOMPATIBLE) {
        common(catalog, values.iter_mut(), "function")?;
    }
    let array = def.args.iter().zip(&values).find_map(|(ty, value)| {
        (matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY)).then(|| value.sql_type()).flatten()
            .map(|t| t.base_type().oid()).filter(|id| id.array_element().is_some())
    });
    if array.is_none() && def.args.iter().any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY)) {
        return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
            "could not determine polymorphic type because input has type unknown").into());
    }
    let mut element = array.and_then(Oid::array_element).map(Oid::sql_type);
    if def.args.iter().any(|ty| matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE))
        && matches!(def.body, query::FunctionBody::SqlQuery { .. } | query::FunctionBody::Native { .. } | query::FunctionBody::Wasm { .. })
    {
        for (arg, ty) in values.iter().zip(&def.args) {
            if matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) {
                let actual = arg.argument_type();
                if actual.oid() == Oid::UNKNOWN { continue; }
                if element.replace(actual.clone()).is_some_and(|t| t.oid() != actual.oid()) {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        "arguments declared anyelement are not all alike").into());
                }
            }
        }
        if element.is_none() {
            return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown").into());
        }
    }
    let enum_type = def.args.iter().zip(&values).filter(|(ty, _)| ty.oid() == Oid::ANYENUM)
        .find_map(|(_, v)| v.sql_type().filter(SqlType::is_named_enum));
    let mut operands = values
        .into_iter()
        .zip(&def.args)
        .map(|(v, ty)| {
            if ty.oid() == Oid::ANYENUM {
                let actual = enum_type.clone().ok_or_else(|| Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH, "could not determine polymorphic type because input has type unknown"))?;
                coerce(catalog, v, actual, Coercion::Implicit)
            } else if matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY) {
                coerce(catalog, v, array.ok_or_else(sql_error::unsupported)?.sql_type(), Coercion::Implicit)
            } else if ty.is_domain() && v.sql_type().as_ref() != Some(ty) {
                let base = coerce(catalog, v, ty.base_type().clone(), Coercion::Implicit)?;
                call(Function::DomainCast(ty.oid(), None), vec![base], ty.clone())
            } else if matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) && element.is_some() {
                coerce(catalog, v, element.clone().ok_or_else(sql_error::unsupported)?, Coercion::Implicit)
            } else if matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) && v.sql_type().is_some() { Ok(v) }
            else { coerce(catalog, v, ty.clone(), Coercion::Implicit) }
        })
        .collect::<error::Result<Vec<_>>>()?;
    let defaults = def.omitted_arguments(supplied).ok_or_else(sql_error::unsupported)?;
    let body = match &def.body {
        query::FunctionBody::Window { .. } => return Err(sql_error::unsupported()),
        query::FunctionBody::Expression(expr) => Some(expr.as_ref()),
        query::FunctionBody::Block { .. } | query::FunctionBody::SqlQuery { .. } | query::FunctionBody::Native { .. } | query::FunctionBody::Wasm { .. } => None,
    };
    for expr in defaults.iter().chain(body) {
        for oid in expr.called_functions() {
            catalog.require_execute(oid)?;
        }
    }
    operands.extend_from_slice(defaults);
    let result = if matches!(def.result.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY) {
        array.ok_or_else(sql_error::unsupported)?.sql_type()
    } else if matches!(def.result.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) {
        element.ok_or_else(sql_error::unsupported)?
    } else {
        def.result.clone()
    };
    Ok(Expr::Call {
        function: Function::Sql { oid: def.oid, supplied, operator: None },
        return_type: result,
        operands: operands.into(),
        nullable: true,
        sql: Some(def),
    })
}

// Keep a domain's declared identity when it has an explicit catalog edge.
// Only a typed source needs a cast path. Unknowns use destination input.
fn conversion_path(
    catalog: &dyn Builtins, value: &Expr, to: Oid, context: Coercion,
) -> error::Result<Option<resolve::ConversionPath>> {
    use resolve::ConversionPath;
    let Some(ty) = value.sql_type() else { return Ok(None) };
    if matches!(InputType::of(value), InputType::String(_)) {
        return Ok(None);
    }
    if ty.is_domain() && ty.oid() != to {
        if let Some(rule) = catalog.cast(ty.oid(), to)?.filter(|c| c.context <= context) {
            return Ok(Some(ConversionPath::Catalog(rule)));
        }
    }
    resolve::conversion_path(catalog, ty.base_type().oid(), to, context)
}

fn checked_call(
    catalog: &dyn Builtins,
    function: Function,
    value: Expr,
    target: SqlType,
) -> error::Result<Expr> {
    let expr = call(function, vec![value], target)?;
    if let Some(oid) = expr.called_function() {
        catalog.require_execute(oid)?;
    }
    Ok(expr)
}

fn sql_cast(
    catalog: &dyn Builtins,
    cast: Cast,
    value: Expr,
    target: SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    let function = catalog.cast_function(cast.function)?;
    let mut args = vec![value];
    if function.args.len() >= 2 {
        args.push(Expr::SignedInteger { value: target.typmod().into(), length: 10, precision: 10 });
    }
    if function.args.len() == 3 {
        args.push(Expr::Boolean(context == Coercion::Explicit));
    }
    let converted = sql_call(catalog, function, args)?;
    if target.typmod() != -1 && converted.sql_type().as_ref() != Some(&target) {
        return call(Function::Cast, vec![converted], target);
    }
    Ok(converted)
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    if target.collation_oid() == Oid::INVALID
        && matches!(InputType::of(&value), InputType::String(_) | InputType::Null)
    {
        while let Expr::Collate { value: inner, .. } = value {
            value = *inner;
        }
    }
    // Anonymous rows share RECORDOID but carry their own field layout.
    // An identical layout needs no lookup of a named composite.
    if (target.builtin() == Some(Oid::RECORD) || target.record_fields() == Some(&[]))
        && value.sql_type().is_some_and(|ty| ty.record_fields().is_some())
    {
        return Ok(value);
    }
    // An unknown NULL can acquire the anonymous descriptor directly.
    // There is no catalog cast to the RECORD pseudo-type.
    if target.record_fields().is_some() && matches!(value, Expr::Null) {
        return call(Function::Cast, vec![value], target);
    }
    if target.record_fields().is_some() && value.sql_type().as_ref() == Some(&target) {
        return Ok(value);
    }
    if target.oid().is_multirange() || target.builtin().is_none() && target.range_subtype().is_some() {
        if let Some(range)=catalog.multirange_owner(target.oid())? {
            if input(&value)==Some(range) {
                return call(Function::RangeConstructor(target.oid()), vec![value],target)
            }
        }
    }
    // Built-in int4range uses its canonicalizing input function. User-defined
    // integer ranges keep their declared inclusive and exclusive endpoints.
    if target.builtin().is_none() && target.range_subtype().is_some() {
        if value.sql_type().as_ref() == Some(&target) { return Ok(value); }
        if matches!(value, Expr::Null) { return Ok(value); }
        if let Expr::Literal(text) = &value {
            let subtype = target.range_subtype().ok_or_else(sql_error::invalid_row)?;
            let declaration = catalog.declaration(subtype)?;
            if declaration.base_type().oid() != Oid::INT4 || catalog.multirange_owner(target.oid())?.is_some() {
                let range = catalog.multirange_owner(target.oid())?.unwrap_or(target.oid());
                let base = declaration.base_type().oid();
                if !base.is_builtin() {return Err(sql_error::unsupported())}
                let raw = std::str::from_utf8(&text.bytes).map_err(|_| sql_error::invalid_row())?;
                sql_function::range_input(None,range,base,range!=target.oid(),raw).map_err(|error| match error {
                    sql_function::FunctionError::Function(d) => error::Error::from(*d),
                    _ => sql_error::invalid_row(),
                })?;
                return call(Function::RangeConstructor(target.oid()), vec![value], target);
            }
            let input = std::str::from_utf8(&text.bytes).map_err(|_| sql_error::invalid_row())?;
            if input == "empty" {
                return call(Function::Range, vec![], target);
            }
            if let Some((lo, hi, flags)) = sql_types::postgres::range_bounds(input) {
                let endpoint = |n: Option<i32>| n.map_or(Expr::Null, |value| Expr::SignedInteger {
                    value: value.into(), length: 11, precision: 10,
                });
                let flags = crate::scalar::text_literal(flags.to_vec().into(),
                    Oid::TEXT.sql_type().text_collation().ok_or_else(sql_error::invalid_row)?, LiteralForm::Text)
                    .ok_or_else(sql_error::invalid_row)?;
                return call(Function::Range, vec![endpoint(lo), endpoint(hi), flags], target);
            }
        }
        return Err(sql_error::unsupported());
    }
    if target.is_domain() {
        if value.sql_type().as_ref() == Some(&target) { return Ok(value); }
        return coerce(catalog, value, target.base_type().clone(), context);
    }
    if context == Coercion::Explicit && target.oid() == Oid::TEXT_ARRAY
        && value.try_return_type().is_some_and(|ty| ty.enum_element().is_some())
    {
        return call(Function::Cast, vec![value], target);
    }
    let path = conversion_path(catalog, &value, target.oid(), context)?;
    let rule = match path {
        Some(resolve::ConversionPath::Catalog(rule)) => Some(rule),
        _ => None,
    };
    if let Some(cast) = rule.filter(|cast| cast.sql_function().is_some()) {
        return sql_cast(catalog, cast, value, target, context);
    }
    if target.range_subtype().is_some() && value.sql_type().as_ref() == Some(&target) {
        return Ok(value);
    }
    if let Some(element) = target.enum_element() {
        return enum_array_input(catalog, value, &target, element);
    }
    if let Some(element) = target.record_element() {
        return record::array(catalog, value, target, element, context);
    }
    if target.is_named_enum() {
        if let Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) = &value {
            catalog.parameter_inference().infer(*index, &target)?;
            return Ok(Expr::Parameter(BoundParameter::Prepare { index: *index, sql_type: Some(target) }));
        }
        if value.sql_type().as_ref() == Some(&target) {
            return Ok(value);
        }
        if let InputType::String(bytes) = InputType::of(&value) {
            let label = std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
            let member = catalog.enum_input(&target, label)?;
            return Ok(Expr::Literal(Box::new(query::Literal {
                bytes: Box::default(),
                form: LiteralForm::EnumMember(member),
                return_type: target,
            })));
        }
        return call(Function::EnumCast(target.oid()), vec![value], target);
    }
    let Some(to) = target.builtin() else {
        return record::cast(catalog, value, target.oid(), context);
    };
    if !to.supports_value() {
        return Err(sql_error::unsupported());
    }
    if matches!(to, Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY) {
        if let Expr::Literal(literal) = &mut value {
            if literal.form == LiteralForm::Text {
                let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
                let ids = crate::catalog::object_array_input(raw, |s| {
                    if to == Oid::REGTYPE_ARRAY { identity::regtype_input(catalog, s) }
                    else { catalog.regclass_input(s) }
                })?;
                value = crate::scalar::text_literal(
                    ids.into_bytes().into(), literal.return_type.text_collation().ok_or_else(sql_error::invalid_row)?, LiteralForm::Text,
                ).ok_or_else(sql_error::invalid_row)?;
            }
        }
    }
    if matches!(to, Oid::REGTYPE | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGCLASS
        | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGDATABASE | Oid::REGCOLLATION
        | Oid::REGOPER | Oid::REGOPERATOR | Oid::REGDICTIONARY) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            return object_literal(oid, target);
        }
    }
    if let Expr::Parameter(BoundParameter::Prepare { sql_type, index }) = &mut value {
        if sql_type.is_none() {
            catalog.parameter_inference().infer(*index, &to.sql_type())?;
        }
        sql_type.get_or_insert(to.sql_type());
    }
    if let Some(from) = input(&value) {
        // Anonymous rows use TEXT as their carrier. Keep an explicit cast so
        // predicates on the resulting string do not inspect the row fields.
        if context == Coercion::Explicit && from == Oid::TEXT && to == Oid::TEXT
            && matches!(value, Expr::Call { function: Function::Record, .. })
        {
            return call(Function::Cast, vec![value], target);
        }
        if from == to
            && ((context != Coercion::Explicit && target.typmod() == -1)
                || value.sql_type() == Some(target.clone()))
        {
            return Ok(value);
        }
        if path.is_none() && from != to {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            return Err(Diagnostic::error(
                state,
                format!("cannot cast type {} to {}", from.display_name(), to.display_name()),
            )
            .into());
        }
    } else if context != Coercion::Explicit && value.sql_type() == Some(target.clone()) {
        return Ok(value);
    }
    let function = if let Some(cast) = rule {
        Function::CatalogCast { cast, context }
    } else if context == Coercion::Assignment && value.sql_type().is_some() {
        Function::AssignmentCast
    } else {
        Function::Cast
    };
    // The integer-to-bit conversion needs the requested width to choose
    // the low bits and sign-extend. Resizing the default one-bit result loses data.
    if to == Oid::BIT && matches!(input(&value), Some(Oid::INT4 | Oid::INT8)) {
        return checked_call(catalog, function, value, target);
    }
    // An interval's trailing field determines the units of an unadorned
    // number, so its input routine must see the destination typmod.
    if to == Oid::INTERVAL && input(&value) != Some(to) {
        return checked_call(catalog, function, value, target);
    }
    // Keep the base conversion and each occurrence's typmod separate.
    if target.typmod() != -1 {
        if input(&value) != Some(to) {
            value = checked_call(catalog, function, value, target.without_typmod())?;
        }
        if let Some(modifier) = catalog.cast(to, to)? {
            return checked_call(catalog, Function::CatalogCast { cast: modifier, context }, value, target);
        }
        return call(Function::Cast, vec![value], target);
    }
    checked_call(catalog, function, value, target)
}

fn enum_array_input(
    catalog: &dyn Builtins, value: Expr, target: &SqlType, element: &SqlType,
) -> error::Result<Expr> {
    if value.try_return_type() == Some(target) { return Ok(value); }
    if matches!(value, Expr::Null) {
        return call(Function::Cast, vec![value], target.clone());
    }
    let InputType::String(text) = InputType::of(&value) else { return Err(sql_error::unsupported()) };
    let raw = std::str::from_utf8(text)?;
    let mut array = sql_types::postgres::Array::parse(raw, Oid::TEXT_ARRAY)
        .ok_or_else(|| Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"malformed array literal: "{raw}""#)))?;
    for label in array.elements.iter_mut().flatten() {
        *label = catalog.enum_input(element, label)?.0.to_string();
    }
    Ok(Expr::Literal(Box::new(query::Literal {
        bytes: array.to_string().into_bytes().into_boxed_slice(),
        return_type: target.clone(),
        form: LiteralForm::EnumArray,
    })))
}

pub(crate) fn cast_type_oid(catalog: &dyn Builtins, schema: Option<&str>, name: &str) -> error::Result<Oid> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist")).into()
    })
}

/// Validate immutable built-in input functions, even for dead branches.
/// Keep the original expression for deparsing and dependency tracking.
pub(crate) fn validate_literal(
    expr: &Expr, target: Oid, modifier: i32, position: Option<usize>, temporal: Option<&dyn crate::TemporalConverter>,
) -> error::Result<()> {
    if target.range_family().is_none() && !target.is_true_array() && !matches!(target, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) && !matches!(target, Oid::BOOL | Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::BYTEA
        | Oid::XID | Oid::XID8 | Oid::OID8 | Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT
        | Oid::OID | Oid::OID_VECTOR | Oid::INT2_VECTOR | Oid::PG_NDISTINCT | Oid::PG_DEPENDENCIES
        | Oid::FLOAT4 | Oid::FLOAT8 | Oid::NUMERIC | Oid::MONEY | Oid::PG_LSN | Oid::UUID | Oid::TID | Oid::JSON | Oid::JSONB | Oid::TSVECTOR | Oid::TSQUERY | Oid::JSONPATH | Oid::REGCONFIG
        | Oid::INTERVAL | Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::BIT | Oid::VARBIT | Oid::MACADDR | Oid::MACADDR8 | Oid::POINT | Oid::LINE | Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON | Oid::CIRCLE)
    {
        return Ok(());
    }
    let InputType::String(bytes) = InputType::of(expr) else { return Ok(()) };
    let text = std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
    let result = if target.is_true_array() {
        sql_function::conversion::validate_array_syntax(text, target)
    } else if matches!(target, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
        let Some(converter) = temporal else { return Ok(()) };
        if target == Oid::DATE {
            sql_function::conversion::validate_date(text, converter.date_order())
        } else {
            sql_function::conversion::validate_timestamp(text, target, converter.date_order(), converter.has_zone_history())
        }
    } else {
        let modifier = if target == Oid::INTERVAL { modifier } else { -1 };
        sql_function::conversion::postgres_input(text.to_owned(), target, modifier).map(|_| ())
    };
    match result {
        Ok(_) => Ok(()),
        Err(sql_function::FunctionError::Function(report)) => Err(match position {
            Some(offset) => report.at_offset(offset).into(),
            None => (*report).into(),
        }),
        Err(_) => Err(sql_error::invalid_row()),
    }
}

pub(crate) fn builtin_declaration(builtin: Oid, name: &str, sizes: &[i32]) -> error::Result<SqlType> {
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier");
    match (builtin, sizes) {
        (Oid::INTERVAL, [n]) => builtin.declared(*n as u32),
        (Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ, [n]) if (0..=6).contains(n) => SqlType::from_catalog(builtin, *n, builtin.default_collation()),
        (Oid::BIT, []) if name == "bit" => builtin.declared(1),
        (Oid::BIT | Oid::VARBIT, [n]) => {
            if !(1..=SqlType::MAX_BITS).contains(n) {
                let limit = if *n < 1 { "must be at least 1".into() }
                    else { format!("cannot exceed {}", SqlType::MAX_BITS) };
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                    format!("length for type {} {limit}", builtin.name())).into());
            }
            builtin.declared(*n as u32)
        }
        (Oid::BPCHAR, []) if name == "char" => builtin.declared(1),
        (_, []) => Some(builtin.sql_type()),
        (Oid::VARCHAR | Oid::BPCHAR | Oid::VARCHAR_ARRAY | Oid::BPCHAR_ARRAY, [n]) => {
            let label = if matches!(builtin, Oid::BPCHAR | Oid::BPCHAR_ARRAY) { "char" } else { "varchar" };
            if !(1..=SqlType::MAX_CHARACTERS).contains(n) {
                let limit = if *n < 1 { "must be at least 1".into() }
                    else { format!("cannot exceed {}", SqlType::MAX_CHARACTERS) };
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                    format!("length for type {label} {limit}")).into());
            }
            builtin.declared(*n as u32)
        }
        (Oid::NUMERIC | Oid::NUMERIC_ARRAY, [p] | [p, _]) => {
            let scale = sizes.get(1).copied().unwrap_or(0);
            if !(1..=1000).contains(p) {
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                    format!("NUMERIC precision {p} must be between 1 and 1000")).into());
            }
            if !(-1000..=1000).contains(&scale) {
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                    format!("NUMERIC scale {scale} must be between -1000 and 1000")).into());
            }
            SqlType::numeric(*p as u16, scale as i16).and_then(|number| {
                SqlType::from_catalog(builtin, number.typmod(), builtin.default_collation())
            })
        }
        (Oid::NUMERIC | Oid::NUMERIC_ARRAY, _) => return Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE, "invalid NUMERIC type modifier").into()),
        _ => None,
    }.ok_or_else(|| invalid().into())
}

/// Resolve the target before evaluating the input function. An unknown
/// type or invalid modifier is a statement error, not a rejected value.
pub fn input_type(catalog: &dyn Builtins, raw: &str) -> error::Result<(Oid, i32)> {
    let spec = parser::postgres_type_name(raw).map_err(|span| {
        if raw.trim().is_empty() {
            return Diagnostic::error(SqlState::SYNTAX_ERROR, format!(r#"invalid type name "{raw}""#));
        }
        let token = raw.get(span.start..span.end).unwrap_or_default();
        let message = if token.is_empty() { "syntax error at end of input".to_owned() }
            else { format!(r#"syntax error at or near "{token}""#) };
        let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, message);
        report.context = Some(format!(r#"invalid type name "{raw}""#));
        report.position = raw.get(..span.start).map(|prefix| prefix.chars().count() + 1);
        report
    })?;
    let schema = spec.schema.as_deref();
    let oid = cast_type_oid(catalog, schema, &spec.name)?;
    // Only the SQL keyword BIT implies length one. A quoted or qualified
    // catalog name denotes the underlying type without a length modifier.
    let modifier = if oid == Oid::BIT && spec.modifiers.is_empty()
        && (schema.is_some() || raw.trim_start().starts_with('"'))
    {
        -1
    } else if let Some(builtin) = Oid::as_builtin(oid) {
        builtin_declaration(builtin, &spec.name, &spec.modifiers)?.typmod()
    } else if spec.modifiers.is_empty() {
        -1
    } else {
        return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier").into());
    };
    if !spec.array {
        return Ok((oid, modifier));
    }
    let array = catalog.array_type_oid(oid)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!(r#"type "{raw}" does not exist"#))
    })?;
    Ok((array, modifier))
}

// Array and record text input can invoke a domain's checks while decoding
// individual fields. Only an input literal owns this error position.
pub(crate) fn container_input(
    catalog: &dyn Builtins, value: Expr, target: SqlType, context: Coercion, offset: usize,
) -> error::Result<Expr> {
    let literal = matches!(&value, Expr::Literal(lit) if lit.form == LiteralForm::Text);
    let position = (literal && target.is_composite()).then_some(offset);
    let mut result = coerce(catalog, value, target, context)
        .map_err(|error| crate::diagnostic::locate(error, position))?;
    if literal {
        if let Expr::Call { function: Function::RecordLiteral | Function::ArrayConstructor, operands, .. } = &mut result {
            for field in operands {
                if let Expr::Call { function: Function::DomainCast(_, position), .. } = field {
                    *position = Some(offset);
                }
            }
        }
    }
    Ok(result)
}

pub(crate) fn explicit(
    catalog: &dyn Builtins,
    value: Expr,
    schema: Option<&str>,
    name: &str,
    modifiers: &[parser::Node],
    offset: usize,
    type_offset: Option<usize>,
    temporal: Option<&dyn crate::TemporalConverter>,
) -> error::Result<Expr> {
    let oid = cast_type_oid(catalog, schema, name)?;
    let Some(builtin) = Oid::as_builtin(oid) else {
        if !modifiers.is_empty() {
            return Err(sql_error::unsupported());
        }
        if let Some(ty) = catalog.range_type(oid)? {
            return coerce(catalog, value, ty, Coercion::Explicit)
                .map_err(|err| crate::diagnostic::locate(err, Some(offset)));
        }
        if let Some(domain) = catalog.domain_type(oid)? {
            // User base types share the domain storage representation but
            // only actual domains have constraints to check on a null input.
            if matches!(value, Expr::Null) && catalog.is_base_definition(oid)? {
                return call(Function::Cast, vec![value], domain);
            }
            if let Some(resolve::ConversionPath::Catalog(cast)) =
                conversion_path(catalog, &value, oid, Coercion::Explicit)?
            {
                if cast.method == sql_types::postgres::routines::CastMethod::Binary {
                    let function = Function::CatalogCast { cast, context: Coercion::Explicit };
                    return checked_call(catalog, function, value, domain);
                }
            }
            let input = coerce(catalog, value, domain.base_type().clone(), Coercion::Explicit)?;
            return call(Function::DomainCast(oid, None), vec![input], domain);
        }
        if let Some(ty) = catalog.enum_array_type(oid)? {
            return coerce(catalog, value, ty, Coercion::Explicit);
        }
        if let Some(target) = catalog.named_array_type(oid)? {
            return container_input(catalog, value, target, Coercion::Explicit, offset);
        }
        if catalog.is_enum(oid)? {
            let result = catalog.enum_type(oid)?;
            if let InputType::String(bytes) = InputType::of(&value) {
                let label = std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
                let member = catalog.enum_input(&result, label).map_err(|error| {
                    match error.downcast::<Diagnostic>() {
                        Ok(report) => error::Error::from(report.at_offset(offset)),
                        Err(other) => other,
                    }
                })?;
                return Ok(Expr::Literal(Box::new(query::Literal {
                    bytes: Box::default(),
                    form: LiteralForm::EnumMember(member),
                    return_type: result,
                })));
            }
            return call(Function::EnumCast(oid), vec![value], result);
        }
        let target = SqlType::composite(oid).ok_or_else(sql_error::unsupported)?;
        return container_input(catalog, value, target, Coercion::Explicit, offset);
    };
    // A polymorphic scalar cast preserves the concrete input type. Never
    // manufacture a physical value whose type is the pseudo-type itself.
    if modifiers.is_empty() && matches!(builtin, Oid::ANYELEMENT | Oid::ANYCOMPATIBLE) {
        return Ok(value);
    }
    if builtin == Oid::RECORD && modifiers.is_empty() && matches!(value, Expr::Null) {
        let record = SqlType::anonymous_record(Vec::new()).ok_or_else(sql_error::unsupported)?;
        return call(Function::Cast, vec![value], record);
    }
    if builtin == Oid::RECORD && modifiers.is_empty()
        && value.sql_type().is_some_and(|ty| ty.record_fields().is_some() || ty.is_composite())
    {
        return Ok(value);
    }
    // An explicit unknown literal is still awaiting its surrounding
    // type context, including the final text coercion of view outputs.
    if builtin == Oid::UNKNOWN && modifiers.is_empty() && value.argument_type().oid() == Oid::UNKNOWN {
        return Ok(value);
    }
    if builtin.pseudo() {
        return Err(sql_error::unsupported());
    }
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier");
    let sizes = modifiers
        .iter()
        .map(|m| {
            std::str::from_utf8(m.as_text()).ok().and_then(|s| s.parse::<i32>().ok()).ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let target = builtin_declaration(builtin, name, &sizes)
        .map_err(|err| crate::diagnostic::locate(err, type_offset))?;
    if let Expr::Literal(literal) = &value {
        if target.oid() == Oid::ACLITEM && literal.form == LiteralForm::Text {
            let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
            raw.parse::<sql_types::postgres::acl::AclItem>().map_err(|message| {
                Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, message).at_offset(offset)
            })?;
        }
    }
    let target = result_collation(target, std::iter::once(&value))?;
    validate_literal(&value, builtin, target.typmod(), Some(offset), temporal)?;
    coerce(catalog, value, target, Coercion::Explicit)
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
) -> error::Result<Option<query::ComparisonOperator>> {
    if let Some(ty) = subject.sql_type().filter(SqlType::is_composite) {
        for value in values.iter_mut() {
            if let Expr::Row(fields) = value {
                *value = anonymous_record(std::mem::take(fields))?;
            }
            if let Some(candidate) = value.sql_type().filter(|ty| ty.record_fields().is_some()) {
                record::check_comparable(catalog, &ty, &candidate)?;
            }
            *value = record::cast(
                catalog,
                std::mem::replace(value, Expr::Null),
                ty.oid(),
                Coercion::Implicit,
            )?;
        }
        return Ok(Some(query::ComparisonOperator::Native(operator)));
    }
    if values.len() < 2 { return Ok(None); }
    let Ok(target) = common_target(catalog, std::iter::once(&*subject).chain(values.iter()))? else {
        return Ok(None);
    };
    // The common list type can differ from the winning operator's inputs
    // (e.g. regtype compared by oideq). Keep its conversions on every operand.
    let mut operands: Vec<_> = std::iter::once(&mut *subject).chain(&mut *values).collect();
    let column = apply_common(catalog, &mut operands, target, |_| None)?;
    if let Some(def) = exact_comparison(catalog, operator, subject, &values[0])? {
        // PG19 hashes constant scalar-array comparisons from nine items on.
        if values.len() >= 9 && def.volatility == sql_types::postgres::routines::Volatility::Immutable
            && column.sql_type.base_type().oid() == Oid::INT4
            && values.iter().all(|v| v.is_immutable() && !v.depends_on_row() && !v.uses_parameter())
        {
            let negated = operator == query::Comparison::Ne;
            if let Some((equality, hash)) = catalog.int4_membership(def.args[0].oid(), def.oid, negated)? {
                catalog.require_execute(equality)?;
                catalog.require_execute(hash)?;
                return Ok(Some(query::ComparisonOperator::HashedMembership { comparison: def.oid, equality, hash }));
            }
        }
        return Ok(Some(query::ComparisonOperator::UserComparison(def.oid)));
    }
    let source = Some(column.sql_type.base_type().oid());
    let selected = comparison_candidate(catalog, operator, [source; 2])?;
    let apply = |index, value: &mut Expr| -> error::Result<()> {
        if !value.comparison_relabel(source, selected.routine.argument_type(index)) {
            *value = apply_conversion(catalog, selected.conversions[index], std::mem::replace(value, Expr::Null))?;
        }
        Ok(())
    };
    apply(0, subject)?;
    for item in values {
        apply(1, item)?;
    }
    Ok(Some(query::ComparisonOperator::Catalog(selected.routine.into())))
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
    let signature = [input(left), input(right)];
    let mut selected = comparison_candidate(catalog, operator, signature)?;
    if selected.routine.args == [Oid::ANYARRAY, Oid::ANYARRAY] {
        let array = signature[0].or(signature[1]).ok_or_else(sql_error::unsupported)?;
        for (index, source) in signature.iter().enumerate() {
            selected.conversions[index] = if source.is_some() {
                ArgumentConversion::Exact
            } else {
                ArgumentConversion::Unknown(array)
            };
        }
    }
    for (index, value) in [left, right].into_iter().enumerate() {
        let target = selected.routine.argument_type(index);
        if predicate && value.comparison_relabel(signature[index], target) {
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
    if let (
        Expr::Call { function: Function::Record, operands: a, return_type: at, .. },
        Expr::Call { function: Function::Record, operands: b, return_type: bt, .. },
    ) = (&mut *left, &mut *right) {
        if at.record_fields().is_some() && bt.record_fields().is_some() {
            if a.is_empty() && b.is_empty() {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "cannot compare rows of zero length",
                )
                .into());
            }
            if a.len() != b.len() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                    "unequal number of entries in row expressions").into());
            }
            for (l, r) in a.iter_mut().zip(b.iter_mut()) {
                bind_comparison(catalog, operator, l, r, predicate)?;
            }
            return Ok(query::ComparisonOperator::Native(operator));
        }
    }
    // A row constructor compared to a named record must acquire the
    // record descriptor before the expression is persisted in an index.
    if matches!(operator, sql_types::postgres::Comparison::Eq | sql_types::postgres::Comparison::Ne) {
        let align = |known: &Expr, other: &mut Expr| -> error::Result<()> {
            if let Some(ty) = known.try_return_type().filter(|ty| ty.is_composite()) {
                if matches!(InputType::of(other), InputType::Row) {
                    *other = record::cast(catalog, std::mem::replace(other, Expr::Null), ty.oid(), Coercion::Implicit)?;
                }
            }
            Ok(())
        };
        align(left, right)?;
        align(right, left)?;
    }
    if let (Some(a), Some(b)) = (left.sql_type(), right.sql_type()) {
        if a.is_composite() && b.is_composite()
            || a.record_fields().is_some() && b.record_fields().is_some()
        {
            if !a.is_composite()
                || !b.is_composite()
                || !(left.uses_parameter() || right.uses_parameter())
            {
                record::check_comparable(catalog, &a, &b)?;
            }
            return Ok(query::ComparisonOperator::Native(operator));
        }
    }
    let selected = match comparison_operands(catalog, operator, left, right, predicate) {
        Ok(selected) => selected,
        Err(error) => {
            // A user operator can relate two built-in types without
            // providing a built-in comparison or a B-tree strategy.
            if let (Some(a), Some(b)) = (left.sql_type(), right.sql_type()) {
                if let Some((_, Candidate::Sql(def))) = catalog.operator_function(None, operator.symbol(), a.oid(), b.oid())? {
                    if !def.returns_set && def.result.oid() == Oid::BOOL {
                        catalog.require_execute(def.oid)?;
                        return Ok(query::ComparisonOperator::UserComparison(def.oid));
                    }
                }
            }
            return Err(error);
        }
    };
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
    if operator == query::Comparison::Eq {
        if let Some(def) = exact_comparison(catalog, operator, subject, other)? {
            return Ok(query::ComparisonOperator::UserComparison(def.oid).into());
        }
    }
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

pub(crate) fn array_constructor(catalog: &dyn Builtins, mut values: Vec<Expr>, offset: usize) -> error::Result<Expr> {
    if values.is_empty() {
        let mut report = Diagnostic::error(SqlState::INDETERMINATE_DATATYPE,
            "cannot determine type of empty array");
        report.hint = Some("Explicitly cast to the desired type, for example ARRAY[]::integer[].".into());
        return Err(report.at_offset(offset).into());
    }
    let record = values.iter().filter_map(Expr::try_return_type)
        .find(|ty| ty.is_composite()).map(SqlType::oid);
    let anonymous = |expr: &Expr| expr.sql_type().is_some_and(|ty| ty.record_fields().is_some());
    let return_type = if values.iter().any(anonymous)
        && values.iter().all(|v| matches!(v, Expr::Null) || anonymous(v))
    {
        // RECORD[] carries a descriptor on each row, not a single named element type.
        Oid::RECORD_ARRAY.sql_type()
    } else if let Some(ty) = values.first().and_then(Expr::sql_type)
        .filter(|ty| (ty.is_domain() || ty.record_element().is_some())
            && values.iter().all(|v| v.sql_type().as_ref() == Some(ty)))
    {
        if ty.is_domain() {
            let array = catalog.array_type_oid(ty.oid())?.ok_or_else(sql_error::unsupported)?;
            catalog.named_array_type(array)?.ok_or_else(sql_error::unsupported)?
        } else {
            ty
        }
    } else if let Some(element) = record {
        // Named records have no static built-in array OID. Keep NULLs and
        // unknown literals in the same element type as the typed operands.
        let array = catalog.array_type_oid(element)?.ok_or_else(sql_error::unsupported)?;
        for item in &mut values {
            if item.try_return_type().is_some_and(|ty| ty.oid() == element) {
                continue;
            }
            if !matches!(item, Expr::Null) && !matches!(item, Expr::Literal(lit) if lit.form == LiteralForm::Text) {
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, "ARRAY types cannot be matched").into());
            }
            let value = std::mem::replace(item, Expr::Null);
            *item = record::cast(catalog, value, element, Coercion::Implicit)?;
        }
        SqlType::record_array(array, element).ok_or_else(sql_error::unsupported)?
    } else {
        let ty = common(catalog, &mut values, "ARRAY")?;
        if ty.sql_type.oid().is_true_array() {
            ty.sql_type.oid().sql_type()
        } else {
            ty.sql_type.oid().array_type().ok_or_else(sql_error::unsupported)?.sql_type()
        }
    };
    Ok(Expr::Call {
        function: Function::ArrayConstructor,
        operands: values.into(),
        return_type,
        nullable: false,
        sql: None,
    })
}

pub(crate) fn infer_array_member(
    catalog: &dyn Builtins,
    array: &mut Expr,
    member: &mut Expr,
) -> error::Result<()> {
    infer_comparison_array(catalog, array, member)?;
    if input(member).is_none() {
        let element = array.sql_type().and_then(|ty| ty.oid().array_element())
            .ok_or_else(|| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                "op ANY/ALL (array) requires array on right side"))?;
        *member = coerce(catalog, std::mem::replace(member, Expr::Null), element.sql_type(), Coercion::Implicit)?;
    }
    Ok(())
}

fn infer_comparison_array(
    catalog: &dyn Builtins,
    array: &mut Expr,
    left: &Expr,
) -> error::Result<()> {
    if matches!(array, Expr::Null | Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. }))
        || matches!(array, Expr::Literal(lit) if lit.form == LiteralForm::Text)
    {
        let element = input(left).unwrap_or(Oid::TEXT);
        let ty = element.array_type().ok_or_else(sql_error::unsupported)?;
        *array = coerce(catalog, std::mem::replace(array, Expr::Null), ty.sql_type(), Coercion::Implicit)?;
    }
    Ok(())
}

pub(crate) fn array_comparison(
    catalog: &dyn Builtins,
    symbol: &str,
    all: bool,
    operands: Vec<Expr>,
) -> error::Result<Expr> {
    let [left, mut array] = <[_; 2]>::try_from(operands).map_err(|_| sql_error::unsupported())?;
    infer_comparison_array(catalog, &mut array, &left)?;
    if let Some(element) = array.sql_type().and_then(|ty| ty.record_element()) {
        if !left.sql_type().is_some_and(|ty| ty.oid() == element) {
            return Err(sql_error::unsupported());
        }
        let selected = resolve_operator(catalog, symbol, &[Some(Oid::RECORD); 2])?;
        if selected.routine.args != [Oid::RECORD, Oid::RECORD]
            || selected.routine.result != Oid::BOOL {
            return Err(sql_error::unsupported());
        }
        return call(Function::ArrayComparison { procedure: selected.routine.into(), all },
            vec![left, array], Oid::BOOL.sql_type());
    }
    if let Some(element) = array.sql_type().and_then(|ty| ty.enum_element().cloned()) {
        let selected = resolve_operator(catalog, symbol, &[input(&left), Some(element.oid())])?;
        if selected.routine.args != [Oid::ANYENUM, Oid::ANYENUM] || selected.routine.comparison.is_none() {
            return Err(sql_error::unsupported());
        }
        let left = apply_conversion(catalog, selected.conversions[0], left)?;
        return call(Function::ArrayComparison { procedure: selected.routine.into(), all },
            vec![left, array], Oid::BOOL.sql_type());
    }
    let element = array.sql_type().and_then(|ty| ty.oid().array_element())
        .ok_or_else(|| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            "op ANY/ALL (array) requires array on right side"))?;
    // Resolve the scalar operator once, retaining its coercion of the left operand.
    let mut probe = call(Function::Cast, vec![Expr::Null], element.sql_type())?;
    if all && symbol == "<>" && matches!(element, Oid::TEXT | Oid::UUID | Oid::INT2 | Oid::INT4 | Oid::INT8)
        && input(&left).is_none_or(|oid| oid == element) {
        // Preserve the hashed membership path for exact comparisons.
        let mut value = left;
        comparison(catalog, sql_types::postgres::Comparison::Ne, &mut value, &mut probe)?;
        let member = call(Function::ArrayMember, vec![array, value], Oid::BOOL.sql_type())?;
        return Ok(Expr::Predicate(Box::new(query::Predicate::Not(member))));
    }
    let operation = operator(catalog, symbol, left, probe)?;
    if operation.sql_type().is_none_or(|t| t.oid() != Oid::BOOL) {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            "op ANY/ALL (array) requires operator to yield boolean").into());
    }
    let Expr::Call { function: Function::Procedure(procedure), operands, .. } = operation
        else { return Err(sql_error::unsupported()) };
    let [left, pattern] = <[_; 2]>::try_from(operands.into_vec()).map_err(|_| sql_error::unsupported())?;
    let target = pattern.sql_type().ok_or_else(sql_error::unsupported)?.oid();
    if element != target {
        let ty = target.array_type().ok_or_else(sql_error::unsupported)?;
        array = coerce(catalog, array, ty.sql_type(), Coercion::Implicit)?;
    }
    Ok(Expr::Call {
        function: Function::ArrayComparison { procedure, all },
        operands: Box::new([left, array]),
        return_type: Oid::BOOL.sql_type(),
        nullable: true,
        sql: None,
    })
}

/// GREATEST and LEAST select a common type before comparing values.
/// A named record or enum needs its own ordering, not its text encoding.
pub(crate) fn min_max(
    catalog: &dyn Builtins,
    greatest: bool,
    mut values: Vec<Expr>,
) -> error::Result<Expr> {
    if values.is_empty() {
        return Err(sql_error::syntax());
    }
    if values.iter().filter_map(Expr::sql_type)
        .any(|ty| !ty.is_null() && ty.base_type().builtin().is_none())
    {
        return Err(sql_error::unsupported());
    }
    let name = if greatest { "GREATEST" } else { "LEAST" };
    let return_type = common(catalog, &mut values, name)?.sql_type;
    let base = return_type.base_type();
    if !(base.is_numeric() || base.text_collation().is_some()
        || matches!(base.builtin(), Some(
            Oid::BOOL | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::BYTEA
        )))
    {
        return Err(sql_error::unsupported());
    }
    Ok(Expr::Call {
        function: Function::MinMax { greatest },
        nullable: values.iter().all(Expr::nullable),
        return_type,
        operands: values.into(),
        sql: None,
    })
}

pub(crate) fn unary_operator(catalog: &dyn Builtins, symbol: &str, value: Expr) -> error::Result<Expr> {
    bind_operator(catalog, symbol, vec![value], &[])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    qualified_operator(catalog, None, name, left, right, &[])
}

pub(crate) fn qualified_operator(
    catalog: &dyn Builtins,
    schema: Option<&str>,
    symbol: &str,
    left: Expr,
    right: Expr,
    positions: &[usize],
) -> error::Result<Expr> {
    let schema = schema.filter(|name| !name.is_empty());
    if matches!(symbol,"~<~" | "~<=~" | "~>~" | "~>=~" | "~~")
        && [&left, &right].iter().all(|value| matches!(value, Expr::Call {function: Function::Record,return_type,..} if return_type.record_fields().is_some()))
    {
        let op = match symbol {
            "~<~" => query::Comparison::Lt,
            "~<=~" => query::Comparison::Le,
            "~>~" => query::Comparison::Gt,
            "~>=~" => query::Comparison::Ge,
            _ => {
                let mut error = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,format!("could not determine interpretation of row comparison operator {symbol}"));
                error.hint = Some("Row comparison operators must be associated with btree operator families.".into());
                return Err(error.into());
            }
        };
        let (mut left,mut right) = (left,right);
        let operator = comparison(catalog, op, &mut left,&mut right)?;
        return Ok(Expr::Predicate(Box::new(query::Predicate::Compare {
            operator, comparison_type:query::ComparisonType::Text(charset::TextCollation::C), left, right
        })));
    }
    if matches!(symbol, "*=" | "*<>" | "*<" | "*<=" | "*>" | "*>=") {
        // An operator between two uncast ROW constructors is resolved on
        // the corresponding fields. A cast makes it a record operator.
        if let (Expr::Call { function: Function::Record, operands: a, return_type: at, .. },
            Expr::Call { function: Function::Record, operands: b, return_type: bt, .. }) = (&left, &right)
        {
            if at.record_fields().is_some() && bt.record_fields().is_some() {
                if a.len() != b.len() {
                    return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                        "unequal number of entries in row expressions").into());
                }
                for (x, y) in a.iter().zip(b.iter()) {
                    resolve_operator(catalog, symbol, &[input(x), input(y)])?;
                }
            }
        }
    }
    if let (Some(lhs), Some(rhs)) = (left.sql_type(), right.sql_type()) {
        if let Some((oid, def)) = catalog.operator_function(schema, symbol, lhs.oid(), rhs.oid())? {
            return match def {
                Candidate::Aggregate { .. } => Err(sql_error::unsupported()),
                Candidate::Sql(def) => {
                    let mut call = sql_call(catalog, def, vec![left, right])?;
                    if let Expr::Call { function: Function::Sql { operator, .. }, .. } = &mut call {
                        *operator = Some(oid);
                    }
                    Ok(call)
                }
                Candidate::Builtin(proc) => {
                    catalog.require_execute(proc.oid)?;
                    call(proc.into(), vec![left, right], proc.result.sql_type())
                }
            };
        }
    }
    if !catalog.builtin_namespace(schema)? {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("operator {}.{symbol} does not exist", schema.unwrap_or_default()),
        ).into());
    }
    bind_operator(catalog, symbol, vec![left, right], positions)
}

pub(super) enum BoundCall {
    Scalar(Expr),
    Aggregate(query::ProcedureRef, Vec<Expr>, SqlType, bool),
    Window(Routine, Vec<Expr>, Option<Oid>),
}

#[derive(Clone)]
struct Signature(Candidate, Option<(usize, Oid)>, Option<sql_types::postgres::polymorphic::PolymorphicTypes>);

/// Resolve expanded variadic arguments by element type. The selected
/// signature receives a single packed array at execution, just like a
/// call with explicit VARIADIC. Builtins have their own calling convention.
fn variadic_tail(candidate: &Candidate) -> Option<(usize,Oid)> {
    let (len, element) = match candidate {
        Candidate::Sql(def) => (def.args.len(), def.variadic),
        Candidate::Aggregate { inputs, variadic, .. } => (inputs.len(), *variadic),
        Candidate::Builtin(_) => return None,
    };
    (element != Oid::INVALID && element != Oid::ANY).then_some((len.checked_sub(1)?,element))
}

impl Signature {
    fn expanded(&self, index: usize) -> Option<Oid> {
        self.1.filter(|(start,_)| index >= *start).map(|(_,oid)|oid)
    }
}

impl resolve::Signature for Signature {
    fn builtin(&self) -> Option<Routine> {
        match &self.0 {
            Candidate::Builtin(routine) => Some(*routine),
            Candidate::Sql(_) | Candidate::Aggregate {..} => None,
        }
    }

    fn accepts(&self, count: usize) -> bool {
        if let Some((start,_)) = self.1 { return count > start; }
        match &self.0 {
            Candidate::Builtin(routine) => routine.accepts_arity(count),
            Candidate::Sql(def) => def.omitted_arguments(count).is_some(),
            Candidate::Aggregate {inputs,..} => count == inputs.len(),
        }
    }

    fn expands_variadic(&self) -> bool {
        self.1.is_some() || self.builtin().is_some_and(Routine::expands_variadic)
    }

    fn checked_polymorphic(&self) -> bool {
        self.2.is_some()
    }

    fn input_type(&self, index: usize) -> Oid {
        if let Some(element) = self.expanded(index) { return element; }
        match &self.0 {
            Candidate::Builtin(routine) => routine.argument_type(index),
            Candidate::Sql(def) => def.args[index].oid(),
            Candidate::Aggregate {inputs,..} => inputs[index].oid(),
        }
    }

    fn category_type(&self, index: usize) -> Oid {
        self.expanded(index).unwrap_or_else(|| self.0.category_type(index))
    }

    fn coercion_type(&self, index: usize) -> Oid {
        if let Some(element) = self.expanded(index) { return element; }
        match &self.0 {
            Candidate::Builtin(routine) => routine.argument_type(index),
            Candidate::Sql(def) => def.args[index].base_type().oid(),
            Candidate::Aggregate {inputs,..} => inputs[index].base_type().oid(),
        }
    }
}

fn bind_operator(catalog: &dyn Builtins, symbol: &str, values: Vec<Expr>, positions: &[usize]) -> error::Result<Expr> {
    // anyrange and anyelement must agree on the actual domain OID.
    let has_range = values.iter().any(|v| v.sql_type().is_some_and(|ty| ty.range_subtype().is_some()));
    let inputs = values.iter().map(|v| {
        if has_range && v.sql_type().is_some_and(|ty| ty.is_domain() && ty.base_type().range_subtype().is_none()) {
            v.sql_type().map(|ty| ty.oid())
        } else { input(v) }
    }).collect::<Vec<_>>();
    let selected = resolve_operator(catalog, symbol, &inputs)?;
    // Unknown literals pass through the chosen type's input function at
    // analysis time, even in defaults that are not evaluated until INSERT.
    for ((value, conversion), &pos) in values.iter().zip(&selected.conversions).zip(positions) {
        if let ArgumentConversion::Unknown(target) = conversion {
            validate_literal(value, *target, -1, Some(pos), None)?;
        }
    }
    if selected.routine.kind != ProcedureKind::Function {
        return Err(sql_error::unsupported());
    }
    let BoundCall::Scalar(value) = apply_signature(catalog, selected, values, &inputs, None)? else {
        return Err(sql_error::unsupported());
    };
    Ok(value)
}

pub(crate) fn function(catalog: &dyn Builtins, name: &str, values: Vec<Expr>) -> error::Result<Expr> {
    let syntax = crate::function::CallInput::keyword(name);
    let BoundCall::Scalar(value) = bind_function(catalog, &syntax, values)? else {
        return Err(sql_error::unsupported());
    };
    Ok(value)
}

fn argument_slots(function: &str, names: &[&str], values: Vec<Expr>, source: &[parser::Node]) -> error::Result<Vec<Option<Expr>>> {
    let mut slots = vec![None; names.len()];
    let mut named = false;
    for (i, value) in values.into_iter().enumerate() {
        let slot = if let Some((name, _)) = source.get(i).and_then(parser::Node::named_argument) {
            named = true;
            names.iter().position(|n| n.as_bytes() == name)
        } else {
            if named {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                    "positional argument cannot follow named argument").into());
            }
            Some(i)
        };
        let Some(slot) = slot.filter(|i| *i < names.len()) else {
            return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                format!("function {function} with the given arguments does not exist")).into());
        };
        if slots[slot].replace(value).is_some() {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                format!(r#"argument name "{}" used more than once"#, names[slot])).into());
        }
    }
    Ok(slots)
}

fn interval_arguments(values: Vec<Expr>, source: &[parser::Node]) -> error::Result<Vec<Expr>> {
    const NAMES: [&str; 7] = ["years", "months", "weeks", "days", "hours", "mins", "secs"];
    let slots = argument_slots("make_interval", &NAMES, values, source)?;
    Ok(slots.into_iter().map(|item| item.unwrap_or(Expr::SignedInteger {
        value: 0, length: 1, precision: 1,
    })).collect())
}

fn bind_window_alias(
    catalog:&dyn Builtins, syntax:&crate::function::CallInput<'_>,
    def:&query::SqlFunction, values:Vec<Expr>,
) -> error::Result<BoundCall> {
    let query::FunctionBody::Window {implementation,names} = &def.body else {return Err(sql_error::unsupported())};
    catalog.require_execute(def.oid)?;
    let kernel=sql_types::postgres::routines::routine(*implementation).ok_or_else(sql_error::unsupported)?;
    let names=names.iter().map(String::as_str).collect::<Vec<_>>();
    let args=argument_slots(syntax.name,&names,values,syntax.source)?;
    let first=def.args.len()-def.defaults.len();
    let mut bound=Vec::with_capacity(def.args.len());
    for (i,(value,ty)) in args.into_iter().zip(&def.args).enumerate(){
        let value=value.or_else(||def.defaults.get(i.checked_sub(first)?).cloned()).ok_or_else(||
            Diagnostic::error(SqlState::UNDEFINED_FUNCTION,format!("function {} with the given arguments does not exist",syntax.name)))?;
        if ty.oid()==Oid::ANYELEMENT {
            if input(&value).is_none(){
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                    "could not determine polymorphic type because input has type unknown").into());
            }
            bound.push(value);
        }else{
            bound.push(coerce(catalog,value,ty.clone(),Coercion::Implicit)?);
        }
    }
    Ok(BoundCall::Window(kernel,bound,Some(def.oid)))
}

pub(super) fn bind_function(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    values: Vec<Expr>,
) -> error::Result<BoundCall> {
    let name = syntax.name;
    // Procedure defaults and the named-argument path must agree on
    // both position and type, including an omitted jsonb vars argument.
    let named_defaults = || {
        use sql_types::postgres::{builtins::procedure, routines};
        procedure::PROCEDURES.iter().filter(|p| p.name() == name).find_map(|p|
            routines::argument_names(p.oid).map(|names| (names, routines::trailing_defaults(p.oid))))
    };
    let named = syntax.source.iter().any(|node| node.named_argument().is_some());
    let named_defaults = named.then(named_defaults).flatten();
    let values = if matches!(syntax.schema, None | Some("pg_catalog")) && name == "make_interval" {
        interval_arguments(values, syntax.source)?
    } else if matches!(syntax.schema, None | Some("pg_catalog"))
        && named_defaults.is_some() {
        let (names, defaults) = named_defaults.ok_or_else(sql_error::unsupported)?;
        let required = names.len() - defaults.len();
        let slots = argument_slots(name, names, values, syntax.source)?;
        slots.into_iter().enumerate().map(|(i, value)| {
            value.or_else(|| defaults.get(i.checked_sub(required)?).copied().map(query::codec::builtin_default))
                .ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                    format!("function {name} with the given arguments does not exist")).into())
        }).collect::<error::Result<Vec<_>>>()?
    } else if matches!(syntax.schema, None | Some("pg_catalog")) && name == "parse_ident"
        && syntax.source.iter().any(|node| node.named_argument().is_some()) {
        let slots = argument_slots(name, &["str", "strict"], values, syntax.source)?;
        if slots[0].is_none() {
            return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                "function parse_ident with the given arguments does not exist").into());
        }
        slots.into_iter().flatten().collect()
    } else {
        if syntax.source.iter().any(|node| node.named_argument().is_some()) {
            let candidates = catalog.function_candidates(syntax.schema,name,&vec![None;values.len()])?;
            if let [Candidate::Sql(def)] = candidates.as_slice() {
                if matches!(def.body,query::FunctionBody::Window{..}) {
                    return bind_window_alias(catalog,syntax,def,values);
                }
            }
            return Err(sql_error::unsupported());
        }
        values
    };
    // An exact overload on the declared type wins before considering
    // its storage representation or any implicit cast.
    if values.iter().any(|v| v.sql_type().is_some_and(|ty| ty.is_domain())) {
        let declared = values.iter().map(|v| v.sql_type().map(|ty| ty.oid())).collect::<Vec<_>>();
        if declared.iter().all(Option::is_some) {
            for candidate in catalog.function_candidates(syntax.schema, name, &declared)? {
                if let Candidate::Sql(def) = candidate {
                    if def.args.iter().map(|arg| Some(arg.oid())).eq(declared.iter().copied()) {
                        return sql_call(catalog, def, values).map(BoundCall::Scalar);
                    }
                }
            }
        }
    }
    let inputs = values.iter().map(input).collect::<Vec<_>>();
    let array_arg = syntax.source.last().and_then(parser::Node::variadic_argument);
    let available = catalog.function_candidates(syntax.schema, name, &inputs)?;
    if let [Candidate::Sql(def)] = available.as_slice() {
        if matches!(def.body,query::FunctionBody::Window{..}) {
            return bind_window_alias(catalog,syntax,def,values);
        }
    }
    let missing_arity = available.is_empty();
    let wrong_arity = array_arg.is_some() && available.iter().any(|candidate| {
        matches!(candidate, Candidate::Builtin(r) if r.variadic != Oid::INVALID && r.args.len() != inputs.len())
    });
    let signatures = available.into_iter().filter(|candidate| {
            let Candidate::Builtin(routine) = candidate else {
                return array_arg.is_none() || variadic_tail(candidate).is_some_and(|(i,_)|i+1==inputs.len())
            };
            if array_arg.is_some() && (routine.variadic == Oid::INVALID || routine.args.len() != inputs.len()) {
                return false;
            }
            routine.args.iter().zip(&values).all(|(&target, value)| {
                target != Oid::ANYENUM || input(value).is_none() || value.try_return_type().is_some_and(SqlType::is_named_enum)
            })
        }).map(|mut candidate| {
            // VARIADIC supplies the declared array as one input. Keep the
            // catalog signature for execution but match the array here.
            if array_arg.is_some() {
                if let Candidate::Builtin(routine) = &mut candidate {
                    routine.variadic = Oid::INVALID;
                }
            }
            let expansion = variadic_tail(&candidate).filter(|_|array_arg.is_none());
            Signature(candidate, expansion, None)
        });
    let mut candidates = Vec::new();
    for mut signature in signatures {
        if signature.check_types(catalog, &inputs, &values)? {
            candidates.push(signature);
        }
    }
    if candidates.is_empty() && inputs.as_slice() == [None] && array_arg.is_none() {
        if let Some(oid) = catalog.call_type_oid(syntax.schema, name)? {
            if !oid.is_builtin() {
                if let Some(domain) = catalog.domain_type(oid)?.filter(|t| t.is_domain()) {
                    let value = values.into_iter().next().ok_or_else(sql_error::invalid_row)?;
                    let input = coerce(catalog, value, domain.base_type().clone(), Coercion::Explicit)?;
                    return call(Function::DomainCast(oid, None), vec![input], domain).map(BoundCall::Scalar);
                }
            }
        }
    }
    if candidates.is_empty() && array_arg.is_none() {
        if let Some(oid)=catalog.call_type_oid(syntax.schema,name)?.filter(|id|!id.is_builtin()) {
            if let Some(owner)=catalog.multirange_owner(oid)? {
                if inputs.iter().all(|t| t.is_none() || *t==Some(owner)){
                    let args=values.into_iter().map(|v|coerce(catalog,v,catalog.declaration(owner)?,Coercion::Implicit))
                        .collect::<error::Result<Vec<_>>>()?;
                    return call(Function::RangeConstructor(oid),args,catalog.declaration(oid)?).map(BoundCall::Scalar)
                }
                return Err(resolution_error(catalog, ResolutionError::Undefined,
                    CallName::Function(name), &inputs, NoMatch::Types));
            }
        }
    }
    let range = if candidates.is_empty() && array_arg.is_none() && matches!(values.len(), 0 | 2 | 3) {
        match catalog.call_type_oid(syntax.schema, name)? {
            Some(oid) if !oid.is_builtin() => catalog.range_type(oid)?,
            _ => None,
        }
    } else { None };
    if let Some(range) = range {
        let subtype = catalog.declaration(range.range_subtype().ok_or_else(sql_error::invalid_row)?)?;
        let native = subtype.base_type().oid() == Oid::INT4;
        let mut arguments = Vec::with_capacity(values.len());
        for (idx, value) in values.into_iter().enumerate() {
            let ty = if idx < 2 { subtype.base_type().clone() } else { Oid::TEXT.sql_type() };
            if let Some(source) = inputs[idx] {
                if !(source == Oid::RECORD && ty.is_composite())
                    && !allowed(catalog, source, ty.oid(), Coercion::Implicit)? {
                    return Err(resolution_error(
                        catalog, ResolutionError::Undefined, CallName::Function(name), &inputs, NoMatch::Types,
                    ));
                }
            }
            arguments.push(coerce(catalog, value, ty, Coercion::Implicit)?);
        }
        let function = if native || arguments.is_empty() {
            Function::Range
        } else {
            Function::RangeConstructor(range.oid())
        };
        return call(function, arguments, range).map(BoundCall::Scalar);
    }
    if let [Signature(Candidate::Builtin(proc), _, _)] = candidates.as_slice() {
        if proc.implementation == Implementation::ReferentialTrigger {
            return Err(Diagnostic::error(
                SqlState::TRIGGER_PROTOCOL_VIOLATED,
                format!(r#"function "{}" was not called by trigger manager"#, proc.name),
            ).into());
        }
    }
    let row_argument = match values.as_slice() {
        [Expr::Row(_)] => Some(Oid::RECORD.sql_type()),
        [value] => value
            .sql_type()
            .filter(|t| t.is_composite() || t.oid() == Oid::RECORD),
        _ => None,
    };
    let allow_type_name = row_argument.is_none()
        && array_arg.is_none()
        && syntax.scalar_arguments().is_some()
        && catalog.builtin_namespace(syntax.schema)?;
    let has_candidates = !candidates.is_empty();
    let resolution = resolve::function_candidates(catalog, name, &inputs, allow_type_name, candidates);
    // An unqualified field(row) may select a composite attribute when
    // routine lookup fails. Record-to-string I/O must not hide that field.
    if syntax.schema.is_none() && syntax.scalar_arguments().is_some()
        && matches!(&resolution, Err(ResolutionError::Undefined) | Ok(FunctionMatch::TypeCast(_)))
    {
        if let [value] = values.as_slice() {
            if let Some(ty) = value.try_return_type().filter(|ty| ty.base_type().is_composite()) {
                let fields = catalog.composite_fields(ty.base_type().oid())?;
                if let Some((slot, (_, result))) = fields.into_iter().enumerate().find(|(_, (field, _))| field == name) {
                    return call(Function::Field(slot), values, result).map(BoundCall::Scalar);
                }
            }
        }
    }
    let resolved = match resolution {
        Ok(resolved) => resolved,
        Err(error) => {
            if matches!(error, ResolutionError::Undefined) {
                procedure::check_function_context(catalog, syntax.schema, name, &inputs)?;
            }
            // The overload search is arity-filtered. Check all arities for the diagnostic.
            let miss = if has_candidates || !matches!(error, ResolutionError::Undefined) {
                NoMatch::Types
            } else if wrong_arity {
                NoMatch::Arity
            } else if catalog.procedure_oids(syntax.schema, name)?.is_empty() {
                if syntax.schema.is_none() && catalog.procedure_name_exists(name)? {
                    NoMatch::SearchPath
                } else {
                    NoMatch::Name
                }
            } else if missing_arity {
                NoMatch::Arity
            } else {
                NoMatch::Types
            };
            return Err(resolution_error(catalog, error, CallName::Function(name), &inputs, miss));
        }
    };
    let selected = match resolved {
        FunctionMatch::TypeCast(target) => {
            let builtin = target.as_builtin().ok_or_else(sql_error::unsupported)?;
            let target = result_collation(builtin.sql_type(), values.iter())?;
            let value = values.into_iter().next().ok_or_else(sql_error::unsupported)?;
            return coerce(catalog, value, target, Coercion::Explicit).map(BoundCall::Scalar)
                .map_err(|err| match err.downcast::<Diagnostic>() {
                    Ok(d) => d.at_offset(syntax.source[0].span().start).into(),
                    Err(err) => err,
                });
        }
        FunctionMatch::Routine(selected) => selected,
    };
    let mut signature = selected.routine;
    if let (Candidate::Sql(def), Some(types)) = (&mut signature.0, signature.2) {
        polymorphic::specialize(catalog, std::sync::Arc::make_mut(def), types, name)?;
    }
    let mut values = values;
    if let Some((start,element)) = signature.1 {
        let mut tail = values.split_off(start);
        if let (Candidate::Sql(def), Some(_)) = (&signature.0, signature.2) {
            let target = catalog.declaration(def.polymorphic.resolve(element))?;
            tail = tail.into_iter()
                .map(|value| coerce(catalog, value, target.clone(), Coercion::Implicit))
                .collect::<error::Result<Vec<_>>>()?;
        } else if element == Oid::ANYELEMENT {
            let mut types = tail.iter().filter_map(input);
            let first = types.next().ok_or_else(|| Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown"))?;
            if types.any(|ty| ty != first) {
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                    "arguments declared anyelement are not all alike").into());
            }
        } else if element != Oid::ANYCOMPATIBLE {
            for value in &mut tail {
                *value = coerce(catalog,value.clone(),element.sql_type(),Coercion::Implicit)?;
            }
        }
        values.push(array_constructor(catalog,tail,0)?);
    }
    let routine = match signature.0 {
        Candidate::Builtin(routine) => routine,
        Candidate::Aggregate {function,mut inputs,mut result,variadic} => {
            if variadic != Oid::INVALID {
                let last = inputs.last_mut().ok_or_else(sql_error::unsupported)?;
                if matches!(last.oid(),Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY) {
                    let array = values.last().and_then(Expr::sql_type).ok_or_else(sql_error::unsupported)?;
                    let element = array.oid().array_element().ok_or_else(|| Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,"VARIADIC argument must be an array"))?;
                    if result.oid() == variadic { result = element.sql_type(); }
                    else if result.oid() == last.oid() { result = array.clone(); }
                    *last = array;
                }
            }
            catalog.require_execute(function.oid)?;
            if inputs.iter().any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYELEMENT)) {
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                    "could not determine polymorphic type because input has type unknown").into());
            }
            let args = values.into_iter().zip(inputs)
                .map(|(value, ty)| if ty.oid() == Oid::ANY { Ok(value) }
                    else { coerce(catalog, value, ty, Coercion::Implicit) })
                .collect::<error::Result<Vec<_>>>()?;
            return Ok(BoundCall::Aggregate(function,args,result,true));
        }
        Candidate::Sql(def) => return sql_call(catalog, def, values).map(BoundCall::Scalar),
    };
    if routine.kind == ProcedureKind::Procedure {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into());
    }
    catalog.require_execute(routine.oid)?;
    // PostgreSQL's JSON categorization considers explicit casts to JSON
    // for user types, including when the requested output is JSONB.
    let mut values = values;
    if matches!(routine.implementation, Implementation::Session(
        sql_types::postgres::routines::SessionFunction::ToJson(_) | sql_types::postgres::routines::SessionFunction::ToJsonb(_)
    )) {
        if let [value] = values.as_mut_slice() {
            if let Some(ty) = value.sql_type().filter(|t| t.oid() >= Oid::FIRST_USER) {
                if let Some(cast) = catalog.cast(ty.oid(), Oid::JSON)?.filter(|c| c.sql_function().is_some()) {
                    let arg = std::mem::replace(value, Expr::Null);
                    *value = sql_cast(catalog, cast, arg, Oid::JSON.sql_type(), Coercion::Explicit)?;
                }
            }
        }
    }
    apply_signature(catalog, ResolvedFunction { routine, conversions: selected.conversions }, values, &inputs, Some(syntax))
}

fn apply_signature(
    catalog: &dyn Builtins,
    selected: ResolvedFunction,
    values: Vec<Expr>,
    inputs: &[Option<Oid>],
    syntax: Option<&crate::function::CallInput<'_>>,
) -> error::Result<BoundCall> {
    let source = syntax.map_or(&[][..], |call| call.source);
    let proc = selected.routine;
    if proc.args.iter().any(|arg| matches!(*arg,Oid::ANY_RANGE | Oid::ANY_MULTIRANGE)) {
        let args = values.into_iter().zip(selected.conversions).map(|(v,c)|apply_conversion(catalog,c,v))
            .collect::<error::Result<Vec<_>>>()?;
        let i = proc.args.iter().position(|arg|matches!(*arg,Oid::ANY_RANGE|Oid::ANY_MULTIRANGE)).ok_or_else(sql_error::invalid_row)?;
        let actual=args[i].sql_type().ok_or_else(sql_error::unsupported)?.base_type().oid();
        let range = catalog.multirange_owner(actual)?.unwrap_or(actual);
        let result = match proc.result {
            Oid::ANY_RANGE=>range,
            Oid::ANY_MULTIRANGE if actual != range => actual,
            Oid::ANY_MULTIRANGE=>catalog.multirange_type(range)?.ok_or_else(sql_error::unsupported)?,
            Oid::ANYELEMENT=>catalog.range_subtype(range)?.ok_or_else(sql_error::unsupported)?,
            ty=>ty
        };
        if proc.kind==ProcedureKind::Aggregate {
            return Ok(BoundCall::Aggregate(proc.into(),args,catalog.declaration(result)?,true))
        }
        return call(proc.into(),args,catalog.declaration(result)?).map(BoundCall::Scalar)
    }
    use sql_types::postgres::builtins::procedure::{
        ARRAY_APPEND, ARRAY_PREPEND, RECORD_IMAGE_EQ, RECORD_IMAGE_GE, RECORD_IMAGE_GT,
        RECORD_IMAGE_LE, RECORD_IMAGE_LT, RECORD_IMAGE_NE,
    };
    if matches!(
        proc.oid,
        RECORD_IMAGE_EQ
            | RECORD_IMAGE_NE
            | RECORD_IMAGE_LT
            | RECORD_IMAGE_LE
            | RECORD_IMAGE_GT
            | RECORD_IMAGE_GE
    ) {
        if let [left, right] = values.as_slice() {
            if let (Some(a), Some(b)) = (left.sql_type(), right.sql_type()) {
                record::check_comparable(catalog, &a, &b)?;
            }
        }
    }
    let array_arg = source.last().and_then(parser::Node::variadic_argument);
    if let Some(arg) = array_arg {
        if values.last().and_then(Expr::sql_type).and_then(|ty| ty.base_type().oid().array_element()).is_none() {
            return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, "VARIADIC argument must be an array")
                .at_offset(arg.span().start).into());
        }
    }
    crate::type_rules::explicit_collation(&values)?;
    let array_type =
        proc.args
            .iter()
            .zip(inputs)
            .find_map(|(arg, input)| if *arg == Oid::ANYARRAY { *input } else { None });
    let mut values = values;
    if proc.result == Oid::ANYCOMPATIBLE {
        let args = values.iter_mut().enumerate().filter_map(|(i, arg)|
            (proc.argument_type(i) == Oid::ANYCOMPATIBLE).then_some(arg));
        common(catalog, args, proc.name)?;
    }
    let compatible = if proc.args.contains(&Oid::ANYCOMPATIBLEARRAY) {
        resolve::compatible_array(catalog, proc.args, inputs)?.ok_or_else(sql_error::unsupported)?
    } else { Oid::INVALID };
    if compatible != Oid::INVALID && !compatible.is_builtin() {
        if !matches!(proc.oid, ARRAY_APPEND | ARRAY_PREPEND) {
            return Err(sql_error::unsupported());
        }
        let array = catalog.named_array_type(compatible)?.ok_or_else(sql_error::unsupported)?;
        let item = array.record_element().ok_or_else(sql_error::unsupported)?;
        let element = match catalog.domain_type(item)? {
            Some(ty) => ty,
            None => SqlType::composite(item).ok_or_else(sql_error::unsupported)?,
        };
        let operands = values.into_iter().zip(proc.args).map(|(v, &kind)| {
            let ty = if kind == Oid::ANYCOMPATIBLEARRAY { &array } else { &element };
            coerce(catalog, v, ty.clone(), Coercion::Implicit)
        }).collect::<error::Result<Vec<_>>>()?;
        return call(proc.into(), operands, array).map(BoundCall::Scalar);
    }
    if proc.oid == sql_types::postgres::builtins::procedure::UNNEST {
        if let Some(element) = values
            .first()
            .and_then(Expr::sql_type)
            .and_then(|ty| ty.record_element())
        {
            return call(proc.into(), values, catalog.declaration(element)?).map(BoundCall::Scalar);
        }
    }
    let enum_array = if proc.result == Oid::ANYARRAY && proc.args.contains(&Oid::ANYENUM) {
        let element = values.iter().filter_map(Expr::sql_type).find(SqlType::is_named_enum)
            .ok_or_else(sql_error::unsupported)?;
        let array = catalog.array_type_oid(element.oid())?.ok_or_else(sql_error::unsupported)?;
        Some(SqlType::enum_array(array, element).ok_or_else(sql_error::unsupported)?)
    } else { None };
    if proc.oid == sql_types::postgres::builtins::procedure::UNNEST {
        if let Some(element) = values.first().and_then(Expr::sql_type).and_then(|t| t.base_type().record_element()) {
            return call(proc.into(), values, catalog.declaration(element)?).map(BoundCall::Scalar);
        }
    }
    let result = match proc.result {
        Oid::ANYARRAY if enum_array.is_some() => Oid::ANYARRAY,
        Oid::ANYARRAY if array_type.is_some() => array_type.unwrap(),
        Oid::ANYARRAY => inputs[0]
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "could not determine polymorphic type because input has type unknown",
                )
            })?
            .array_type()
            .ok_or_else(sql_error::unsupported)?,
        Oid::ANYELEMENT if proc.args == [Oid::ANY_RANGE] => {
            let range = inputs[0].ok_or_else(sql_error::unsupported)?;
            catalog.range_subtype(range)?.ok_or_else(sql_error::unsupported)?
        }
        Oid::ANYELEMENT if proc.args.first() == Some(&Oid::ANYELEMENT) => inputs[0].unwrap_or(Oid::UNKNOWN),
        Oid::ANYELEMENT => inputs[0].and_then(Oid::array_element).ok_or_else(sql_error::unsupported)?,
        Oid::ANYCOMPATIBLEARRAY => compatible,
        Oid::ANYCOMPATIBLE => values.iter().enumerate().find_map(|(i, arg)|
            (proc.argument_type(i) == Oid::ANYCOMPATIBLE).then(|| arg.sql_type().map(|ty| ty.oid())).flatten()
        ).ok_or_else(sql_error::unsupported)?,
        ty => ty,
    };
    let result_type = if proc.result == Oid::ANYELEMENT && proc.args == [Oid::ANYELEMENT] {
        if let [v @ Expr::Row(_)] = values.as_mut_slice() {
            let Expr::Row(fields) = std::mem::replace(v, Expr::Null) else {
                unreachable!()
            };
            *v = anonymous_record(fields)?;
        }
        values[0].sql_type().ok_or_else(|| {
            Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown",
            )
        })?
    } else if proc.result == Oid::ANYELEMENT
        && matches!(
            proc.implementation,
            Implementation::Session(
                sql_types::postgres::routines::SessionFunction::JsonPopulate { .. }
            )
        )
    {
        values
            .first()
            .and_then(Expr::sql_type)
            .ok_or_else(sql_error::unsupported)?
    } else if let Some(array) = enum_array {
        array
    } else if result == Oid::RECORD && proc.kind == ProcedureKind::Aggregate
        && matches!(proc.args, [Oid::RECORD] | [Oid::ANYELEMENT]) {
        if let [v @ Expr::Row(_)] = values.as_mut_slice() {
            let Expr::Row(fields) = std::mem::replace(v, Expr::Null) else { unreachable!() };
            *v = anonymous_record(fields)?;
        }
        values
            .first()
            .and_then(Expr::sql_type)
            .filter(|ty| ty.record_fields().is_some())
            .ok_or_else(sql_error::unsupported)?
    } else if proc.oid == sql_types::postgres::builtins::procedure::UNNEST && result == Oid::RECORD
    {
        match values.first() {
            Some(Expr::Call {
                function: Function::ArrayConstructor,
                operands,
                ..
            }) => operands
                .iter()
                .filter_map(Expr::sql_type)
                .find(|ty| ty.record_fields().is_some())
                .unwrap_or_else(|| Oid::RECORD.sql_type()),
            _ => Oid::RECORD.sql_type(),
        }
    } else if result == Oid::RECORD {
        let Implementation::Session(function) = proc.implementation else { return Err(sql_error::unsupported()) };
        let fields = function.output_fields().iter().map(|(n, t)| {
            let oid = if *t == Oid::ANYELEMENT {
                inputs.first().copied().flatten().and_then(Oid::array_element).ok_or_else(sql_error::unsupported)?
            } else { *t };
            Ok((n.to_string(), oid.sql_type()))
        }).collect::<error::Result<Vec<_>>>()?;
        SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?
    } else if result == Oid::ANYENUM {
        values.first().and_then(Expr::sql_type).filter(SqlType::is_named_enum)
            .ok_or_else(sql_error::unsupported)?
    } else {
        result_collation(result.sql_type(), values.iter())?
    };
    let mut arguments: Vec<_> = values.into_iter().enumerate()
        .map(|(i, value)| {
            let target = &proc.argument_type(i);
            if *target == Oid::ANYCOMPATIBLE && proc.result == Oid::ANYCOMPATIBLE {
                Ok(value)
            } else if *target == Oid::ANYCOMPATIBLE {
                let element = compatible.array_element().ok_or_else(sql_error::unsupported)?;
                coerce(catalog, value, element.sql_type(), Coercion::Implicit)
            } else if *target == Oid::ANYCOMPATIBLEARRAY {
                coerce(catalog, value, compatible.sql_type(), Coercion::Implicit)
            } else if *target == Oid::ANYELEMENT {
                if value.sql_type().is_none()
                    || matches!(&value, Expr::Literal(l) if l.form == LiteralForm::Text)
                {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "could not determine polymorphic type because input has type unknown",
                    )
                    .into());
                }
                if matches!(proc.implementation, Implementation::Session(
                    sql_types::postgres::routines::SessionFunction::QuoteLiteralAny
                    | sql_types::postgres::routines::SessionFunction::QuoteNullableAny
                )) {
                    return coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Assignment);
                }
                Ok(value)
            } else if *target == Oid::ANYNONARRAY {
                if proc.implementation == Implementation::ConcatWithCast {
                    coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Assignment)
                } else {
                    Ok(value)
                }
            } else if *target == Oid::ANYARRAY {
                let ty = array_type.ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "could not determine polymorphic type because input has type unknown",
                    )
                })?;
                coerce(catalog, value, ty.sql_type(), Coercion::Implicit)
            } else {
                // Unknown jsonpath literals are parsed during analysis, just
                // as for an explicit cast. Keep the offset of the SQL argument.
                if let ArgumentConversion::Unknown(Oid::JSONPATH) = selected.conversions[i] {
                    let offset = source.get(i).map(|arg| arg.span().start);
                    validate_literal(&value, Oid::JSONPATH, -1, offset, None)?;
                }
                apply_conversion(catalog, selected.conversions[i], value).map_err(|error| {
                    let Some(argument) = source.get(i).filter(|_| *target == Oid::REGCLASS) else {
                        return error;
                    };
                    match error.downcast::<Diagnostic>() {
                        Ok(report) => report.at_offset(argument.span().start).into(),
                        Err(other) => other,
                    }
                })
            }
        })
        .collect::<error::Result<_>>()?;
    if let Some(default) = proc.default_integer(arguments.len()) {
        let value = Expr::SignedInteger { value: default, length: 1, precision: 1 };
        arguments.push(coerce(catalog, value, proc.argument_type(arguments.len()).sql_type(), Coercion::Implicit)?);
    } else if arguments.len() < proc.args.len() {
        let defaults = sql_types::postgres::routines::trailing_defaults(proc.oid);
        let missing = proc.args.len() - arguments.len();
        let start = defaults.len().checked_sub(missing).ok_or_else(sql_error::unsupported)?;
        // Like supplied unknown literals, textual defaults must pass through
        // the declared argument's input function (notably jsonb vars).
        for default in defaults[start..].iter().copied() {
            let value = query::codec::builtin_default(default);
            let target = proc.argument_type(arguments.len());
            arguments.push(if matches!(default, sql_types::postgres::routines::ArgumentDefault::Text(_)) && target != Oid::TEXT {
                apply_conversion(catalog, ArgumentConversion::Unknown(target), value)?
            } else {
                value
            });
        }
    }
    Ok(match proc.kind {
        ProcedureKind::Aggregate => {
            let nullable = nullable(proc, &arguments);
            BoundCall::Aggregate(proc.into(), arguments, result_type, nullable)
        }
        ProcedureKind::Window => BoundCall::Window(proc, arguments, None),
        ProcedureKind::Function => BoundCall::Scalar(Expr::Call {
            function: Function::Procedure(query::ProcedureRef {
                variadic_array: array_arg.is_some(),
                at_local: syntax.is_some_and(|call| call.at_local),
                ..proc.into()
            }),
            sql: None,
            nullable: array_arg.is_some() || nullable(proc, &arguments),
            operands: arguments.into(),
            return_type: result_type,
        }),
        ProcedureKind::Procedure => unreachable!(),
    })
}

pub(super) fn nullable(routine: Routine, arguments: &[Expr]) -> bool {
    match routine.nullability {
        ResultNullability::Never => false,
        ResultNullability::Propagate => arguments.iter().any(Expr::nullable),
        ResultNullability::Always => true,
    }
}
