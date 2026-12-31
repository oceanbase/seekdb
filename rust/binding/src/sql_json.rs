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

//! Lower scalar paths and JSON_TABLE columns to the same typed operations.
use crate::{catalog::Builtins, Expr};
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{
        routines::Coercion,
        sql_json::{Behavior, Encoding, Operation, Options, Wrapper},
    },
    Oid, SqlType,
};

fn call(opt: Options, values: Vec<Expr>, return_type: SqlType) -> Expr {
    Expr::Call {
        function: query::Function::SqlJson(opt),
        operands: values.into(),
        return_type,
        sql: None,
        nullable: !matches!(opt.op, Operation::Array | Operation::Object),
    }
}

fn input(catalog: &dyn Builtins, value: &mut Expr, target: Oid) -> error::Result<()> {
    if value.sql_type().and_then(|t| t.builtin()) != Some(target) {
        *value = crate::overload::coerce(
            catalog,
            std::mem::replace(value, Expr::Null),
            target.sql_type(),
            Coercion::Explicit,
        )?;
    }
    Ok(())
}

fn context(
    catalog: &dyn Builtins,
    values: &mut [Expr],
    document_node: &Node,
    path_node: &Node,
) -> error::Result<()> {
    let [doc, path, vars, ..] = values else {
        return Err(sql_error::syntax());
    };
    input(catalog, doc, Oid::JSONB).map_err(|error| {
        crate::diagnostic::locate(error, Some(crate::boolean::offset(document_node)))
    })?;
    let source = path.sql_type();
    if let Err(error) = input(catalog, path, Oid::JSONPATH) {
        if let Some(source) = source {
            if Diagnostic::from_error(&error).is_some_and(|d| d.state == SqlState::CANNOT_COERCE) {
                let label = catalog.type_label(source.oid())?;
                let position = crate::boolean::offset(path_node);
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("JSON path expression must be of type jsonpath, not of type {label}"),
                )
                .at_offset(position)
                .into());
            }
        }
        return Err(error);
    }
    input(catalog, vars, Oid::JSONB)
}

type Fields = Vec<(String, SqlType)>;

fn columns(layout: &[Node], values: &[Expr]) -> error::Result<Fields> {
    let mut fields = vec![];
    for (node, value) in layout.iter().zip(values) {
        let ty = value.sql_type().ok_or_else(sql_error::unsupported)?;
        if matches!(
            node.sql_json(),
            Some((
                Options {
                    op: Operation::Nested,
                    ..
                },
                ..
            ))
        ) {
            fields.extend_from_slice(ty.record_fields().ok_or_else(sql_error::unsupported)?);
        } else {
            let name = charset::decode_utf8(node.as_text()).map_err(|_| sql_error::syntax())?;
            fields.push((name.to_owned(), ty));
        }
    }
    Ok(fields)
}

fn check_names<'a>(
    layout: &'a [Node],
    names: &mut std::collections::HashSet<&'a [u8]>,
) -> error::Result<()> {
    let mut ordinal = false;
    for column in layout {
        let name = column.as_text();
        if !name.is_empty() && !names.insert(name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_ALIAS,
                format!(
                    "duplicate JSON_TABLE column or path name: {}",
                    String::from_utf8_lossy(name)
                ),
            )
            .at_offset(column.span().start)
            .into());
        }
        let (opt, _, args) = column.sql_json().ok_or_else(sql_error::syntax)?;
        match opt.op {
            Operation::Nested => check_names(&args[1..], names)?,
            Operation::Ordinality if ordinal => {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "only one FOR ORDINALITY column is allowed",
                )
                .at_offset(column.span().start)
                .into())
            }
            Operation::Ordinality => ordinal = true,
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn table(
    catalog: &dyn Builtins,
    mut values: Vec<Expr>,
    layout: &[Node],
    behavior: Behavior,
    syntax: &Node,
) -> error::Result<(Expr, Fields)> {
    let table = syntax.as_json_table().ok_or_else(sql_error::syntax)?;
    context(catalog, &mut values, table.document, table.path)?;
    check_names(
        layout,
        &mut std::collections::HashSet::from([syntax.as_text()]),
    )?;
    let fields = columns(layout, &values[3..])?;
    let result = SqlType::anonymous_record(fields.clone()).ok_or_else(sql_error::unsupported)?;
    let mut opt = Options::new(Operation::Table);
    match behavior {
        Behavior::Implicit | Behavior::EmptyArray => {}
        Behavior::Error => opt.error = Behavior::Error,
        _ => {
            let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid ON ERROR behavior");
            report.detail = Some(
                "Only EMPTY [ ARRAY ] or ERROR is allowed in the top-level ON ERROR clause.".into(),
            );
            return Err(report.at_offset(syntax.span().start).into());
        }
    }
    Ok((call(opt, values, result), fields))
}

// JSON_TABLE decides whether a column is scalar or formatted from its
// resolved output type. Only then can we validate the response alternatives.
fn check_responses(node: &Node, opt: Options) -> error::Result<()> {
    for (error, behavior) in [(false, opt.empty), (true, opt.error)] {
        if matches!(behavior, Behavior::Implicit | Behavior::Error) {
            continue;
        }
        let (allowed, kind) = match opt.op {
            Operation::Exists => {
                if matches!(
                    behavior,
                    Behavior::True | Behavior::False | Behavior::Unknown
                ) {
                    continue;
                }
                ("ERROR, TRUE, FALSE, or UNKNOWN", "EXISTS columns")
            }
            Operation::Value | Operation::Query => {
                if matches!(behavior, Behavior::Default | Behavior::Null) {
                    continue;
                }
                if opt.op == Operation::Query {
                    if matches!(behavior, Behavior::EmptyArray | Behavior::EmptyObject) {
                        continue;
                    }
                    (
                        "ERROR, NULL, EMPTY ARRAY, EMPTY OBJECT, or DEFAULT expression",
                        "formatted columns",
                    )
                } else {
                    ("ERROR, NULL, or DEFAULT expression", "scalar columns")
                }
            }
            _ => continue,
        };
        let clause = if error { "ON ERROR" } else { "ON EMPTY" };
        let mut message = format!("invalid {clause} behavior");
        let target = if opt.column {
            message.push_str(&format!(
                r#" for column "{}""#,
                String::from_utf8_lossy(node.as_text())
            ));
            kind.to_owned()
        } else {
            format!("{}()", opt.name().to_ascii_uppercase())
        };
        let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, message);
        report.detail = Some(format!(
            "Only {allowed} is allowed in {clause} for {target}."
        ));
        let position = node
            .json_response_position(error)
            .unwrap_or(node.span().start);
        return Err(report.at_offset(position).into());
    }
    Ok(())
}

fn json_string_type(oid: Oid) -> bool {
    oid.category() == "S" || oid == Oid::BYTEA
}

pub(crate) fn bind(
    catalog: &dyn Builtins,
    node: &Node,
    mut values: Vec<Expr>,
    describe_only: bool,
) -> error::Result<Expr> {
    let (mut opt, target, syntax) = node.sql_json().ok_or_else(sql_error::syntax)?;
    let ty = target
        .map(|target| crate::declaration::input::record_column(catalog, target))
        .transpose()?;
    let (position, encoding_name) = node.json_format_location();
    if opt.op == Operation::Value && !opt.column && opt.format_json {
        return Err(Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            "cannot specify FORMAT JSON in RETURNING clause of JSON_VALUE()",
        )
        .at_offset(position)
        .into());
    }
    if opt.omit_quotes && opt.wrapper != Wrapper::Without {
        return Err(Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            "SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used",
        )
        .at_offset(node.span().start)
        .into());
    }
    if opt.encoding == Encoding::Invalid {
        return Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized JSON encoding: {encoding_name}"),
        )
        .at_offset(position)
        .into());
    }
    if opt.format_json && (opt.column || opt.op == Operation::Query) {
        if let Some(target) = &ty {
            let oid = target.base_type().oid();
            if !json_string_type(oid) && !matches!(oid, Oid::JSON | Oid::JSONB) {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "cannot use JSON format with non-string output types",
                )
                .at_offset(position)
                .into());
            }
        }
    }
    if opt.encoding != Encoding::Unspecified
        && opt.op != Operation::Parse
        && ty
            .as_ref()
            .is_none_or(|t| t.base_type().oid() != Oid::BYTEA)
    {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "cannot set JSON encoding for non-bytea output types",
        )
        .at_offset(position)
        .into());
    }
    if opt.op != Operation::Parse && matches!(opt.encoding, Encoding::Utf16 | Encoding::Utf32) {
        let mut report =
            Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "unsupported JSON encoding");
        report.hint = Some("Only UTF8 JSON encoding is supported.".into());
        return Err(report.at_offset(position).into());
    }
    if ty.as_ref().is_some_and(|t| t.oid().pseudo()) {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "returning pseudo-types is not supported in SQL/JSON functions",
        )
        .into());
    }
    if matches!(
        opt.op,
        Operation::Object | Operation::Array | Operation::ArrayQuery | Operation::Serialize
    ) {
        if let Some(target) = &ty {
            let oid = target.base_type().oid();
            if opt.op == Operation::Serialize && !json_string_type(oid) {
                let mut report = Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "cannot use type {} in RETURNING clause of JSON_SERIALIZE()",
                        catalog.type_label(target.oid())?
                    ),
                );
                report.hint = Some("Try returning a string type or bytea.".into());
                return Err(report.into());
            }
            if !json_string_type(oid) && !matches!(oid, Oid::JSON | Oid::JSONB) {
                return Err(Diagnostic::error(
                    SqlState::CANNOT_COERCE,
                    format!("cannot cast type json to {}", oid.display_name()),
                )
                .into());
            }
        }
    }
    let result = match opt.op {
        Operation::Ordinality => Oid::INT4.sql_type(),
        Operation::Nested => {
            input(catalog, &mut values[0], Oid::JSONPATH)?;
            SqlType::anonymous_record(columns(&syntax[1..], &values[1..])?)
                .ok_or_else(sql_error::unsupported)?
        }
        Operation::Value | Operation::Query | Operation::Exists => {
            if !opt.column
                && matches!(opt.op, Operation::Query | Operation::Exists)
                && ty.is_none()
                && values[0].sql_type().is_some_and(|t| t.oid() == Oid::JSONB)
            {
                if let Expr::Literal(path) = &values[1] {
                    opt.immutable = sql_function::immutable_json_path(&path.bytes, |name| {
                        let Expr::Call { operands, .. } = &values[2] else {
                            return None;
                        };
                        operands.as_chunks::<2>().0.iter().find_map(|[key, value]| {
                            let Expr::Literal(key) = key else { return None };
                            if key.bytes.as_ref() != name.as_bytes() {
                                return None;
                            }
                            Some(value.sql_type()?.base_type().oid())
                        })
                    });
                }
            }
            let first = if opt.column {
                input(catalog, &mut values[0], Oid::JSONPATH)?;
                1
            } else {
                let [document, path, ..] = syntax else {
                    return Err(sql_error::syntax());
                };
                context(catalog, &mut values, document, path)?;
                3
            };
            let result = ty.unwrap_or_else(|| {
                match opt.op {
                    Operation::Exists => Oid::BOOL,
                    Operation::Value => Oid::TEXT,
                    _ => Oid::JSONB,
                }
                .sql_type()
            });
            if opt.column
                && opt.op == Operation::Value
                && (opt.format_json
                    || opt.wrapper != Wrapper::Without
                    || opt.omit_quotes
                    || matches!(result.base_type().oid(), Oid::JSON | Oid::JSONB)
                    || result.base_type().is_composite()
                    || result.base_type().array_element_oid().is_some())
            {
                opt.op = Operation::Query;
            }
            check_responses(node, opt)?;
            opt.defer_defaults = describe_only && values.len() > first;
            for (value, source) in values[first..].iter().zip(&syntax[first..]) {
                let message = if value.contains_set_returning_call() {
                    "DEFAULT expression must not return a set"
                } else if value.contains_subquery()
                    || value.contains_window()
                    || value.contains_aggregate()
                    || matches!(
                        value,
                        Expr::Column(_)
                            | Expr::Parameter(_)
                            | Expr::OuterColumn { .. }
                            | Expr::Case(_)
                            | Expr::Coalesce { .. }
                    )
                {
                    "can only specify a constant, non-aggregate function, or operator expression for DEFAULT"
                } else if value.depends_on_row() {
                    "DEFAULT expression must not contain column references"
                } else {
                    if matches!(result.base_type().oid(), Oid::BIT | Oid::VARBIT) {
                        let Some(oid) = crate::operand::input(value)
                            .filter(|oid| !matches!(*oid, Oid::BIT | Oid::VARBIT))
                        else {
                            continue;
                        };
                        let from = catalog.type_label(oid)?;
                        let to = catalog.type_label(result.oid())?;
                        let mut report = Diagnostic::error(
                            SqlState::CANNOT_COERCE,
                            format!("cannot cast behavior expression of type {from} to {to}"),
                        );
                        report.hint = Some(format!(
                            "You will need to explicitly cast the expression to type {to}."
                        ));
                        return Err(report.at_offset(source.span().start).into());
                    }
                    continue;
                };
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, message)
                    .at_offset(source.span().start)
                    .into());
            }
            result
        }
        Operation::IsJson | Operation::Serialize | Operation::Parse => {
            let declared = values[0].sql_type();
            let source = declared
                .as_ref()
                .map_or(Oid::UNKNOWN, |ty| ty.base_type().oid());
            // A user-defined base type shares its storage codec with a built-in
            // type, but its SQL category and implicit casts are independent.
            let custom = match declared.as_ref() {
                Some(ty) if ty.is_domain() && catalog.is_base_definition(ty.oid())? => {
                    Some(ty.oid())
                }
                _ => None,
            };
            let string_input = match custom {
                Some(oid) => catalog.preference(oid)?.0 == b'S',
                None => source == Oid::UNKNOWN || json_string_type(source),
            };
            if custom.is_some() && string_input && (opt.op == Operation::IsJson || opt.unique) {
                let value = std::mem::replace(&mut values[0], Expr::Null);
                values[0] = crate::overload::coerce(
                    catalog,
                    value,
                    Oid::TEXT.sql_type(),
                    Coercion::Implicit,
                )
                .map_err(|e| crate::diagnostic::locate(e, Some(syntax[0].span().start)))?;
            }
            if opt.op == Operation::Parse {
                if opt.encoding != Encoding::Unspecified && source != Oid::BYTEA {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "JSON ENCODING clause is only allowed for bytea input type",
                    )
                    .at_offset(position)
                    .into());
                }
                if opt.unique && !string_input {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "cannot use non-string types with WITH UNIQUE KEYS clause",
                    )
                    .at_offset(node.span().start)
                    .into());
                }
                // PASSING parses formatted strings, but native SQL values
                // still go through the typed variable conversion.
                if node.json_input() == parser::JsonInput::Passing && !string_input {
                    return Ok(values.remove(0));
                }
                // FORMAT on an already structured argument preserves its type.
                // The JSON() constructor always returns json.
                if node.json_input() != parser::JsonInput::Constructor
                    && matches!(source, Oid::JSON | Oid::JSONB)
                {
                    return Ok(values.remove(0));
                }
            }
            if !string_input && !matches!(source, Oid::JSON | Oid::JSONB) {
                if opt.op == Operation::IsJson {
                    let declared = declared.as_ref().map_or(source, SqlType::oid);
                    let label = catalog.type_label(declared)?;
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        format!("cannot use type {label} in IS JSON predicate"),
                    )
                    .at_offset(syntax[0].span().start)
                    .into());
                }
                let start = syntax[0].span().start;
                let (state, message, offset) = if opt.op == Operation::Serialize {
                    (
                        SqlState::DATATYPE_MISMATCH,
                        "cannot use non-string types with implicit FORMAT JSON clause".into(),
                        start,
                    )
                } else if node.json_input() == parser::JsonInput::Value {
                    (
                        SqlState::DATATYPE_MISMATCH,
                        "cannot use non-string types with explicit FORMAT JSON clause".into(),
                        position,
                    )
                } else {
                    let target = if node.json_input() == parser::JsonInput::Document {
                        "jsonb"
                    } else {
                        "json"
                    };
                    (
                        SqlState::CANNOT_COERCE,
                        format!(
                            "cannot cast type {} to {target}",
                            catalog.type_label(custom.unwrap_or(source))?
                        ),
                        start,
                    )
                };
                return Err(Diagnostic::error(state, message).at_offset(offset).into());
            }
            match opt.op {
                Operation::IsJson => Oid::BOOL.sql_type(),
                Operation::Serialize => ty.unwrap_or_else(|| Oid::TEXT.sql_type()),
                _ => Oid::JSON.sql_type(),
            }
        }
        Operation::Array | Operation::Object => ty.unwrap_or_else(|| {
            let object = opt.op == Operation::Object;
            if values
                .iter()
                .skip(usize::from(object))
                .step_by(if object { 2 } else { 1 })
                .any(|e| e.sql_type().is_some_and(|t| t.oid() == Oid::JSONB))
            {
                Oid::JSONB.sql_type()
            } else {
                Oid::JSON.sql_type()
            }
        }),

        _ => ty.unwrap_or_else(|| Oid::JSON.sql_type()),
    };
    Ok(call(opt, values, result))
}
