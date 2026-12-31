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

//! SQL/JSON consumes the same path item sequence for scalar calls and columns.
//! A DEFAULT result selects an unevaluated child in the physical expression.
use super::*;
use crate::{conversion::input_value, JsonInput};
use sql_types::{
    postgres::sql_json::{Behavior, Operation, Options, Wrapper},
    SqlType,
};

pub use super::volatility::immutable_json_path;

pub enum JsonResult {
    Value(ScalarValue),
    OnEmpty,
    OnError,
}

fn recoverable(e: &Error, ty: &SqlType) -> bool {
    soft(e)
        || ty.base_type().oid() == Oid::JSONPATH
            && matches!(e, Error::Function(d) if d.state == SqlState::SYNTAX_ERROR)
        || matches!(e,Error::Function(d) if d.state.code().starts_with("23"))
        || matches!(
            e,
            Error::InvalidText
                | Error::InvalidIntegerText
                | Error::InvalidTemporal
                | Error::TemporalFieldOverflow
                | Error::SignedOutOfRange { .. }
                | Error::InvalidIntegerLiteral(..)
                | Error::InputOutOfRange
                | Error::FloatOutOfRange
                | Error::Decimal(_)
                | Error::StringTooLong
        )
}

/// SQL PASSING variables are separate items. Packing them into a JSON
/// object would erase temporal types and require session-only constructors
/// during index builds. Native jsonb values keep their existing storage.
#[derive(Default)]
pub struct JsonVariables {
    object: Option<ScalarValue>,
    arguments: Vec<(String, Argument)>,
}

pub(super) enum Argument {
    Scalar(String, Option<datetime::Temporal>),
    Document(ScalarValue),
}

impl Argument {
    pub(super) fn item(&self) -> Result<Item<'_>> {
        match self {
            Self::Scalar(raw, date) => {
                let mut item = Item::new(raw.as_str());
                item.date = *date;
                Ok(item)
            }
            Self::Document(value) => {
                let bytes = value.packed_json(Oid::JSONB).ok_or(Error::InvalidProgram)?;
                Item::from_node(Document::root(bytes).map_err(invalid)?)
            }
        }
    }
}

impl JsonVariables {
    pub fn packed(object: ScalarValue) -> Self {
        Self {
            object: Some(object),
            arguments: Vec::new(),
        }
    }

    pub fn push(
        &mut self,
        name: String,
        value: ScalarValue,
        ty: Oid,
        ctx: FunctionContext<'_>,
    ) -> Result<()> {
        use sql_types::postgres::routines::SessionFunction;
        use values::text_output::type_output;
        ctx.control.check()?;
        let arg = match ty {
            _ if value.is_null() => Argument::Scalar("null".into(), None),
            Oid::BOOL => Argument::Scalar((value.as_i64()? == Some(1)).to_string(), None),
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8 => {
                let raw = type_output(&value, ty)?;
                Argument::Scalar(
                    if matches!(raw.as_str(), "NaN" | "Infinity" | "-Infinity") {
                        quote(&raw)
                    } else {
                        raw
                    },
                    None,
                )
            }
            Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::UNKNOWN => {
                Argument::Scalar(quote(&type_output(&value, ty)?), None)
            }
            Oid::DATE
            | Oid::TIME
            | Oid::TIME_WITH_TIME_ZONE
            | Oid::TIMESTAMP
            | Oid::TIMESTAMPTZ => {
                let date = datetime::Temporal::from_sql(&value, ty)?;
                Argument::Scalar(quote(&date.render()), Some(date))
            }
            _ => {
                let value = if matches!(ty, Oid::JSONB | Oid::JSON) {
                    value
                } else {
                    ctx.services
                        .call(SessionFunction::ToJsonb(Some(ty)), &[value])?
                };
                Argument::Document(if value.packed_json(Oid::JSONB).is_some() {
                    value
                } else {
                    ScalarValue::from_json_storage(
                        Oid::JSONB,
                        value.json_storage(Oid::JSONB)?.into_owned(),
                    )?
                })
            }
        };
        self.arguments.push((name, arg));
        Ok(())
    }

    pub fn input<'a>(&'a self, doc: &'a ScalarValue, path: &'a ScalarValue) -> JsonPathInput<'a> {
        JsonPathInput {
            doc,
            path,
            vars: self.object.as_ref(),
            passing: &self.arguments,
        }
    }
}

#[derive(Clone, Copy)]
pub struct JsonPathInput<'a> {
    pub(super) doc: &'a ScalarValue,
    pub(super) path: &'a ScalarValue,
    pub(super) vars: Option<&'a ScalarValue>,
    pub(super) passing: &'a [(String, Argument)],
}

impl JsonPathInput<'_> {
    fn is_null(self) -> bool {
        self.doc.is_null() || self.path.is_null() || self.vars.is_some_and(ScalarValue::is_null)
    }
}

fn null(ty: &SqlType, ctx: FunctionContext<'_>) -> Result<ScalarValue> {
    if ty.is_domain() {
        ctx.services.json_input(JsonInput::Null, ty)
    } else {
        Ok(ScalarValue::NULL)
    }
}

fn boolean(value: bool, ty: &SqlType, ctx: FunctionContext<'_>) -> Result<ScalarValue> {
    if ty.oid() == Oid::BOOL {
        return Ok(ScalarValue::boolean(value));
    }
    let raw = if ty.base_type().oid() == Oid::INT4 {
        u8::from(value).to_string()
    } else {
        value.to_string()
    };
    typed(raw, false, ty, ctx)
}

fn typed(
    raw: String,
    document: bool,
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<ScalarValue> {
    let base = ty.base_type();
    if ty.is_domain()
        || base.is_named_enum()
        || base.is_composite()
        || base.array_element_oid().is_some()
    {
        let input = if document {
            JsonInput::Document(&raw)
        } else {
            JsonInput::Text(&raw)
        };
        ctx.services.json_input(input, ty)
    } else {
        input_value(Some(&ctx), raw, base)
    }
}

fn sequence(
    opt: Options,
    column: Option<&str>,
    input: JsonPathInput<'_>,
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<Option<ScalarValue>> {
    if input.is_null() {
        return null(ty, ctx).map(Some);
    }
    if opt.op == Operation::Exists {
        let found = execute(input, ctx, Mode::Exists, true, false)?;
        return boolean(found.as_i64()? == Some(1), ty, ctx).map(Some);
    }
    let mut raw = String::new();
    let mut count = 0;
    let mut temporal = None;
    let mut append = |value: &str, date| {
        count += 1;
        if count == 1 {
            temporal = date;
        }
        if count == 1 || opt.wrapper != Wrapper::Without {
            if count > 1 {
                raw.push_str(", ")
            }
            raw.push_str(value);
        }
        Ok(())
    };
    execute(input, ctx, Mode::Rows(&mut append), true, false)?;
    if count == 0 {
        return Ok(None);
    }
    let cardinality_error = |state, function: &str, requirement: &str| {
        let origin = match column {
            Some(name) => format!(r#"for column "{name}""#),
            None => format!("in {function}"),
        };
        let mut report = Diagnostic::error(
            state,
            format!("JSON path expression {origin} must return {requirement}"),
        );
        if opt.op == Operation::Query {
            report.hint =
                Some("Use the WITH WRAPPER clause to wrap SQL/JSON items into an array.".into());
        }
        Error::Function(Box::new(report))
    };
    let scalar = !raw.starts_with(['[', '{']);
    if opt.op == Operation::Value {
        if count != 1 || !scalar {
            let state = if count > 1 {
                SqlState::MORE_THAN_ONE_SQL_JSON_ITEM
            } else {
                SqlState::SQL_JSON_SCALAR_REQUIRED
            };
            return Err(cardinality_error(state, "JSON_VALUE", "single scalar item"));
        }
        if raw == "null" {
            return null(ty, ctx).map(Some);
        }
    } else if opt.wrapper == Wrapper::Unconditional
        || opt.wrapper == Wrapper::Conditional && count > 1
    {
        raw.insert(0, '[');
        raw.push(']');
    } else if count != 1 {
        return Err(cardinality_error(
            SqlState::MORE_THAN_ONE_SQL_JSON_ITEM,
            "JSON_QUERY",
            "single item when no wrapper is requested",
        ));
    }
    let target = ty.base_type().oid();
    if opt.op == Operation::Value && !matches!(target, Oid::JSON | Oid::JSONB) {
        // A constrained domain uses the JSON scalar spelling as input.
        // Otherwise JSON_VALUE casts the typed SQL item to the base type.
        if ty.is_domain()
            && (temporal.is_some() || matches!(raw.as_str(), "true" | "false"))
            && ctx.services.domain_has_constraints(ty.oid())?
        {
            if temporal.is_some() {
                raw = decode(&raw)?;
            }
            return typed(raw, false, ty, ctx).map(Some);
        }
        if let Some(date) = temporal.filter(|_| {
            matches!(
                target,
                Oid::DATE
                    | Oid::TIME
                    | Oid::TIME_WITH_TIME_ZONE
                    | Oid::TIMESTAMP
                    | Oid::TIMESTAMPTZ
                    | Oid::TEXT
                    | Oid::VARCHAR
                    | Oid::BPCHAR
                    | Oid::NAME
            )
        }) {
            let (source, value) = date.sql_datum()?;
            let result =
                crate::conversion::convert_value(&ctx, value, &source.sql_type(), ty.base_type())?;
            return Ok(Some(result));
        }
        match raw.as_str() {
            "true" => raw = "t".into(),
            "false" => raw = "f".into(),
            _ if raw.starts_with('"') => raw = decode(&raw)?,
            _ => {}
        }
    } else if opt.omit_quotes && raw.starts_with('"') {
        raw = decode(&raw)?;
    }
    typed(raw, opt.op == Operation::Query && !opt.omit_quotes, ty, ctx).map(Some)
}

/// Select a single response clause. Errors evaluating a response must never
/// re-enter the path's ON ERROR policy.
pub fn sql_json(
    opt: Options,
    column: Option<&str>,
    input: JsonPathInput<'_>,
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<JsonResult> {
    match sequence(opt, column, input, ty, ctx) {
        Ok(Some(value)) => Ok(JsonResult::Value(value)),
        Ok(None) if opt.empty == Behavior::Error => {
            let mut message = String::from("no SQL/JSON item found for specified path");
            if let Some(name) = column {
                message.push_str(&format!(r#" of column "{name}""#));
            }
            Err(fail(SqlState::NO_SQL_JSON_ITEM, message))
        }
        Ok(None) => Ok(JsonResult::OnEmpty),
        Err(e) if opt.error != Behavior::Error && recoverable(&e, ty) => Ok(JsonResult::OnError),
        Err(e) => Err(e),
    }
}

pub fn json_response(
    action: Behavior,
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<ScalarValue> {
    match action {
        Behavior::True | Behavior::False => boolean(action == Behavior::True, ty, ctx),
        Behavior::EmptyArray => typed("[]".into(), true, ty, ctx),
        Behavior::EmptyObject => typed("{}".into(), true, ty, ctx),
        Behavior::Null | Behavior::Unknown => null(ty, ctx),
        _ => Err(Error::InvalidProgram),
    }
}

/// A final [*] after object member lookups can read array elements by
/// index. Other paths reuse the general visitor and its error policies.
pub struct JsonDocuments(Source);
enum Source {
    Array {
        value: ScalarValue,
        next: usize,
        count: usize,
    },
    Matches(std::vec::IntoIter<ScalarValue>),
}

impl JsonDocuments {
    pub fn open(input: JsonPathInput<'_>, strict: bool, ctx: FunctionContext<'_>) -> Result<Self> {
        ctx.control.check()?;
        if input.is_null() {
            return Ok(Self(Source::Matches(Vec::new().into_iter())));
        }
        if let Some(source) = Self::array(input.doc, input.path, ctx)? {
            return Ok(Self(source));
        }
        let mut rows = Vec::new();
        execute(
            input,
            ctx,
            Mode::Documents(&mut |v| {
                rows.push(v);
                Ok(())
            }),
            true,
            !strict,
        )?;
        Ok(Self(Source::Matches(rows.into_iter())))
    }

    fn array(
        doc: &ScalarValue,
        path: &ScalarValue,
        ctx: FunctionContext<'_>,
    ) -> Result<Option<Source>> {
        let path = path.json_storage(Oid::JSONPATH)?;
        let budget = ctx.control.memory_budget_bytes();
        if path.len() > budget {
            return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
        }
        let program = Program::read(&path).map_err(invalid)?;
        let Op::Chain(base, mut steps) = program.expr.read().map_err(invalid)? else {
            return Ok(None);
        };
        if !matches!(base.read().map_err(invalid)?, Op::Root) {
            return Ok(None);
        }
        let bytes = doc.json_storage(Oid::JSONB)?;
        let mut node = Document::root(&bytes).map_err(invalid)?;
        let mut root = true;
        while let Some((access, tail)) = steps.split_first().map_err(invalid)? {
            match access {
                Access::Field(key) if node.kind() == "object" => {
                    let Some(child) = node.at(key).map_err(invalid)? else {
                        return Ok(None);
                    };
                    node = child;
                    root = false;
                }
                Access::Elements
                    if node.kind() == "array" && tail.split_first().map_err(invalid)?.is_none() =>
                {
                    let value = if root && doc.packed_json(Oid::JSONB).is_some() {
                        doc.clone()
                    } else {
                        if bytes.len() > budget {
                            return Err(fail(
                                SqlState::OUT_OF_MEMORY,
                                "query memory limit exceeded",
                            ));
                        }
                        ScalarValue::from_json_storage(Oid::JSONB, node.to_bytes())?
                    };
                    return Ok(Some(Source::Array {
                        value,
                        next: 0,
                        count: node.count(),
                    }));
                }
                _ => return Ok(None),
            }
            steps = tail;
        }
        Ok(None)
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            Source::Array { next, count, .. } => next == count,
            Source::Matches(values) => values.len() == 0,
        }
    }
}

impl Iterator for JsonDocuments {
    type Item = Result<ScalarValue>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Source::Matches(rows) => rows.next().map(Ok),
            Source::Array { value, next, count } => {
                if *next == *count {
                    return None;
                }
                let index = *next;
                *next += 1;
                Some((|| {
                    let data = value.packed_json(Oid::JSONB).ok_or(Error::InvalidProgram)?;
                    let child = Document::root(data)
                        .and_then(|n| n.child(index))
                        .map_err(invalid)?;
                    Ok(ScalarValue::from_json_storage(
                        Oid::JSONB,
                        child.to_bytes(),
                    )?)
                })())
            }
        }
    }
}
