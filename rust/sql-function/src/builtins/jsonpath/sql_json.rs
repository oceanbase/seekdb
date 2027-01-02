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
use super::walk::{Projection, MAX_DIRECT_STEPS};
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

    /// Consume the same binary program and budget as a decoded first-item call.
    pub fn first_packed_scalar<'a>(
        &self, data: &'a [u8], code: &'a [u8], ctx: FunctionContext<'_>,
    ) -> Result<Option<&'a str>> {
        let result = JsonPathInput::project_bytes(ctx, data, None, self.object.as_ref(), code)?;
        JsonPathInput::scalar_result(result, 0)
    }

    pub fn input<'a>(&'a self, doc: &'a ScalarValue, path: &'a ScalarValue) -> JsonPathInput<'a> {
        JsonPathInput {
            doc,
            position: None,
            path,
            vars: self.object.as_ref(),
            passing: &self.arguments,
        }
    }
}

#[derive(Clone, Copy)]
pub struct JsonPathInput<'a> {
    pub(super) doc: &'a ScalarValue,
    pub(super) position: Option<pg::jsonb::Position>,
    pub(super) path: &'a ScalarValue,
    pub(super) vars: Option<&'a ScalarValue>,
    pub(super) passing: &'a [(String, Argument)],
}

/// Distinguish an empty sequence from a path requiring full evaluation.
pub enum FirstDocument<'a> {
    Row(JsonTableRow<'a>),
    Empty,
    Evaluate,
}

impl<'a> JsonPathInput<'a> {
    fn is_null(self) -> bool {
        self.doc.is_null() || self.path.is_null() || self.vars.is_some_and(ScalarValue::is_null)
    }

    fn projection_root(self) -> Result<Option<Document<'a>>> {
        let Some(data) = self.doc.packed_json(Oid::JSONB) else {
            return Ok(None);
        };
        Self::checked_root(data, self.position, self.vars)
    }

    fn checked_root(
        data: &'a [u8], position: Option<pg::jsonb::Position>, vars: Option<&ScalarValue>,
    ) -> Result<Option<Document<'a>>> {
        // SQL/JSON supplies an empty object when PASSING is omitted.
        // These steps never read variables, but the object requirement
        // applies even then. Leave invalid or textual inputs to execute.
        if let Some(vars) = vars {
            let Some(bytes) = vars.packed_json(Oid::JSONB) else {
                return Ok(None);
            };
            if Document::root(bytes).map_err(invalid)?.kind() != "object" {
                return Ok(None);
            }
        }
        document_root(data, position).map(Some)
    }

    /// Borrow a single scalar when the existing JSONPath projection can
    /// prove its cardinality. Mode::First charges only the scalar spelling.
    pub fn first_scalar(self, ctx: FunctionContext<'_>) -> Result<Option<&'a str>> {
        self.projected_scalar(ctx, 0)
    }

    // Mode::Rows also charges its output slot. Both modes validate vars.
    fn projected_scalar(self, ctx: FunctionContext<'_>, overhead: usize) -> Result<Option<&'a str>> {
        Self::scalar_result(self.projected(ctx)?, overhead)
    }

    fn scalar_result(
        projected: Option<(Projection<'a, '_>, usize, bool)>, overhead: usize,
    ) -> Result<Option<&'a str>> {
        let Some((Projection::Single(node), remaining, _)) = projected else {
            return Ok(None);
        };
        let raw = node.scalar().map_err(invalid)?;
        if raw.is_some_and(|s| s.len() + overhead > remaining) {
            return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
        }
        Ok(raw)
    }

    /// A downstream lookup may borrow the result of query_first. Charge
    /// the same logical result as first_node even when no copy is made.
    pub fn first_document(self, ctx: FunctionContext<'_>) -> Result<FirstDocument<'a>> {
        let Some((projection, remaining, lax)) = self.projected(ctx)? else {
            return Ok(FirstDocument::Evaluate);
        };
        let node = match projection {
            Projection::Single(node) => node,
            Projection::Elements(array) if array.count() == 0 => return Ok(FirstDocument::Empty),
            Projection::Elements(array) => array.child(0).map_err(invalid)?,
            Projection::Filter(array, steps) if lax => {
                let data = self.doc.packed_json(Oid::JSONB).ok_or(Error::InvalidProgram)?;
                let code = self.path.packed_json(Oid::JSONPATH).ok_or(Error::InvalidProgram)?;
                match scan::first_match(array, steps, data, code, ctx)? {
                    Some(Lookup::Found(node)) => node,
                    Some(Lookup::Empty) => return Ok(FirstDocument::Empty),
                    None => return Ok(FirstDocument::Evaluate),
                }
            }
            Projection::Filter(..) => return Ok(FirstDocument::Evaluate),
        };
        if !matches!(node.kind(), "array" | "object") {
            return Ok(FirstDocument::Evaluate);
        }
        if node.encoded_len().max(node.text_len().map_err(invalid)?) > remaining {
            return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
        }
        Ok(FirstDocument::Row(JsonTableRow { doc: self.doc, node }))
    }

    fn projected(self, ctx: FunctionContext<'_>) -> Result<Option<(Projection<'a, 'a>, usize, bool)>> {
        let Some(code) = self.path.packed_json(Oid::JSONPATH) else {
            return Ok(None);
        };
        let Some(data) = self.doc.packed_json(Oid::JSONB) else { return Ok(None) };
        Self::project_bytes(ctx, data, self.position, self.vars, code)
    }

    fn project_bytes(
        ctx: FunctionContext<'_>, data: &'a [u8], position: Option<pg::jsonb::Position>,
        vars: Option<&ScalarValue>, code: &'a [u8],
    ) -> Result<Option<(Projection<'a, 'a>, usize, bool)>> {
        ctx.control.check()?;
        let remaining = ctx
            .control
            .memory_budget_bytes()
            .checked_sub(code.len())
            .ok_or_else(|| fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"))?;
        let path = Program::read(code).map_err(invalid)?;
        let Some(root) = Self::checked_root(data, position, vars)? else {
            return Ok(None);
        };
        Ok(walk::project_root(root, path.expr)?.map(|projection| (projection, remaining, path.lax)))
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
    typed(raw.into(), false, ty, ctx)
}

fn typed(
    raw: Cow<'_, str>,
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
    } else if matches!(base.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8) {
        super::super::cast::input_integer(&raw, base)
    } else {
        input_value(Some(&ctx), raw.into_owned(), base)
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
    let (mut raw, count, temporal) = if let Some(scalar) = input.projected_scalar(ctx, size_of::<ScalarValue>())? {
        (Cow::Borrowed(scalar), 1, None)
    } else {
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
        (Cow::Owned(raw), count, temporal)
    };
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
        raw.to_mut().insert(0, '[');
        raw.to_mut().push(']');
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
            && (temporal.is_some() || matches!(raw.as_ref(), "true" | "false"))
            && ctx.services.domain_has_constraints(ty.oid())?
        {
            if temporal.is_some() {
                raw = decode(&raw)?.into();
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
        match raw.as_ref() {
            "true" => raw = "t".into(),
            "false" => raw = "f".into(),
            _ if raw.starts_with('"') => raw = decode(&raw)?.into(),
            _ => {}
        }
    } else if opt.omit_quotes && raw.starts_with('"') {
        raw = decode(&raw)?.into();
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

mod scan;
pub(super) use scan::{filtered_array, first_filtered};

#[inline]
pub(super) fn document_root(
    image: &[u8],
    position: Option<pg::jsonb::Position>,
) -> Result<Document<'_>> {
    match position {
        Some(pos) => pos.resume(image),
        None => Document::root(image),
    }
    .map_err(invalid)
}

/// Keep the immutable owner and the absolute offset together. A nested
/// path changes its context root without copying or rebasing the subtree.
pub struct JsonTableItem {
    doc: ScalarValue,
    position: Option<pg::jsonb::Position>,
}

impl JsonTableItem {
    #[inline]
    fn borrowed(doc: &ScalarValue, node: Document<'_>) -> Option<Self> {
        let data = doc.packed_json(Oid::JSONB)?;
        Some(Self {
            doc: doc.clone(),
            position: Some(node.position(data).ok()?),
        })
    }

    pub(super) fn from_item(
        doc: &ScalarValue,
        item: &Item<'_>,
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let data = match item.value {
            Content::Container(node) => {
                if let Some(row) = Self::borrowed(doc, node) {
                    return Ok(row);
                }
                // PASSING and generated values can belong to another image.
                held.add(node.encoded_len())?;
                node.to_bytes()
            }
            _ => {
                let data = pg::jsonb::encode(&item.text()?).map_err(invalid)?;
                held.add(data.len())?;
                data
            }
        };
        Ok(Self {
            doc: ScalarValue::from_json_storage(Oid::JSONB, data)?,
            position: None,
        })
    }

    pub fn view(&self) -> Result<JsonTableRow<'_>> {
        let data = self
            .doc
            .packed_json(Oid::JSONB)
            .ok_or(Error::InvalidProgram)?;
        Ok(JsonTableRow {
            doc: &self.doc,
            node: document_root(data, self.position)?,
        })
    }
}

/// Valid until the cursor advances. Project all columns from this decoded
/// node and retain a position only when a later sibling needs the parent.
#[derive(Clone, Copy)]
pub struct JsonTableRow<'a> {
    doc: &'a ScalarValue,
    node: Document<'a>,
}

/// A field borrowed only for the current expression. Unlike a table
/// cursor it does not need an owner to resume the scan later.
#[derive(Clone, Copy)]
pub struct JsonField<'a>(Document<'a>);

impl<'a> JsonField<'a> {
    pub fn read(data: &'a [u8]) -> Option<Self> {
        Document::root(data).ok().map(Self)
    }

    pub fn member(self, key: &[u8]) -> Option<Self> {
        self.0.member(key).ok()?.map(Self)
    }

    pub fn element(self, index: i64) -> Option<Self> {
        self.0.get(pg::Subscript::Element(index)).ok()?.map(Self)
    }

    pub fn scalar(self) -> Option<&'a str> {
        self.0.scalar().ok().flatten()
    }
}

impl<'d> JsonTableRow<'d> {
    pub fn field(self) -> JsonField<'d> {
        JsonField(self.node)
    }

    pub fn retain(self) -> Result<JsonTableItem> {
        JsonTableItem::borrowed(self.doc, self.node).ok_or(Error::InvalidProgram)
    }

    pub fn input<'a>(
        &'a self,
        vars: &'a JsonVariables,
        path: &'a ScalarValue,
    ) -> Result<JsonPathInput<'a>> {
        let data = self
            .doc
            .packed_json(Oid::JSONB)
            .ok_or(Error::InvalidProgram)?;
        Ok(JsonPathInput {
            position: Some(self.node.position(data).map_err(invalid)?),
            ..vars.input(self.doc, path)
        })
    }
}

/// Decode the column's path and response policy once per open scan.
/// Only an exact lookup can bypass SQL/JSON coercion and error handling.
pub struct JsonTablePath {
    fields: Members,
    code_len: usize,
    target: Target,
    missing_is_empty: bool,
}

enum Target {
    Root,
    Array,
    Exists,
    Value(Oid),
}

enum Lookup<'a> {
    Found(Document<'a>),
    Empty,
}

// A root or a single field needs no program lookup on each row.
enum Members {
    Root,
    Field(Box<str>),
    Chain {
        path: ScalarValue,
        spans: Box<[std::ops::Range<usize>]>,
    },
}

impl JsonTablePath {
    pub fn prepare(
        path: &ScalarValue,
        vars: &JsonVariables,
        opt: Options,
        ty: &SqlType,
    ) -> Option<Self> {
        if ty.is_domain() {
            return None;
        }
        let target = match (opt.op, ty.oid()) {
            (Operation::Table, _) => Target::Root,
            (Operation::Nested, _) => Target::Array,
            (Operation::Exists, Oid::BOOL) => Target::Exists,
            (
                Operation::Value,
                oid @ (Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::TEXT | Oid::BOOL),
            ) => Target::Value(oid),
            _ => return None,
        };
        Self::prepare_lookup(path, vars, target, matches!(opt.empty, Behavior::Implicit | Behavior::Null))
    }

    /// A successful exact integer lookup is also a JSONB integer cast.
    /// Missing items and conversion failures still need the calling
    /// function's own strict, silent and numeric rounding policies.
    pub fn first_integer(path: &ScalarValue, vars: &JsonVariables, target: Oid) -> Option<Self> {
        if !matches!(target, Oid::INT2 | Oid::INT4 | Oid::INT8) {
            return None;
        }
        Self::prepare_lookup(path, vars, Target::Value(target), false)
    }

    fn prepare_lookup(
        path: &ScalarValue, vars: &JsonVariables, target: Target, null_on_empty: bool,
    ) -> Option<Self> {
        let nested = matches!(target, Target::Array);
        if let Some(object) = &vars.object {
            if Document::root(object.packed_json(Oid::JSONB)?).ok()?.kind() != "object" {
                return None;
            }
        }
        let code = path.packed_json(Oid::JSONPATH)?;
        let program = Program::read(code).ok()?;
        let mut first: Option<&str> = None;
        let mut spans = Vec::new();
        match program.expr.read().ok()? {
            Op::Root if !nested => {}
            _ if matches!(target, Target::Root) => return None,
            Op::Chain(base, mut steps) if matches!(base.read().ok()?, Op::Root) => {
                // Keep spans in the immutable program rather than copying
                // each key. The final wildcard also consumes a depth slot.
                while let Some((Access::Field(key), tail)) = steps.split_first().ok()? {
                    if let Some(head) = first {
                        if spans.is_empty() {
                            spans.push(code.subslice_range(head.as_bytes())?.into());
                        }
                        if spans.len() + usize::from(nested) >= MAX_DIRECT_STEPS {
                            return None;
                        }
                        spans.push(code.subslice_range(key.as_bytes())?.into());
                    } else {
                        first = Some(key);
                    }
                    steps = tail;
                }
                if nested {
                    let (Access::Elements, tail) = steps.split_first().ok()?? else {
                        return None;
                    };
                    steps = tail;
                }
                if steps.split_first().ok()?.is_some() {
                    return None;
                }
            }
            _ => return None,
        }
        let fields = match first {
            None => Members::Root,
            Some(key) if spans.is_empty() => Members::Field(key.into()),
            Some(_) => Members::Chain {
                path: path.clone(),
                spans: spans.into_boxed_slice(),
            },
        };
        Some(Self {
            fields,
            code_len: code.len(),
            target,
            missing_is_empty: program.lax && null_on_empty,
        })
    }

    /// A root row path emits one item. Match the document visitor's
    /// reservation and borrow only containers, which retain the input image.
    pub fn root_field<'a>(&self, data: &'a [u8], budget: usize) -> Option<JsonField<'a>> {
        if !matches!(self.target, Target::Root)
            || budget.checked_sub(self.code_len)? < size_of::<JsonTableItem>()
        {
            return None;
        }
        let node = Document::root(data).ok()?;
        matches!(node.kind(), "object" | "array").then_some(JsonField(node))
    }

    // A missing key on an object is an empty sequence in lax mode.
    // An array at the same step can require unwrapping into many items.
    #[inline]
    fn project<'a>(&self, mut node: Document<'a>) -> Option<Lookup<'a>> {
        let member = |node: Document<'a>, key: &[u8]| match node.member(key).ok()? {
            Some(value) => Some(Lookup::Found(value)),
            None if self.missing_is_empty && node.kind() == "object" => Some(Lookup::Empty),
            None => None,
        };
        match &self.fields {
            Members::Root => {}
            Members::Field(key) => return member(node, key.as_bytes()),
            Members::Chain { path, spans } => {
                let code = path.packed_json(Oid::JSONPATH)?;
                for key in spans {
                    match member(node, code.get(key.clone())?)? {
                        Lookup::Found(value) => node = value,
                        Lookup::Empty => return Some(Lookup::Empty),
                    }
                }
            }
        }
        Some(Lookup::Found(node))
    }

    #[inline]
    pub fn column(&self, item: JsonTableRow<'_>, budget: usize) -> Option<ScalarValue> {
        self.field_column(item.field(), budget)
    }

    #[inline]
    pub fn field_column(&self, field: JsonField<'_>, budget: usize) -> Option<ScalarValue> {
        let remaining = budget.checked_sub(self.code_len)?;
        let result = self.project(field.0)?;
        if matches!(self.target, Target::Exists) {
            return Some(ScalarValue::boolean(matches!(result, Lookup::Found(_))));
        }
        let Target::Value(oid) = self.target else {
            return None;
        };
        let Lookup::Found(node) = result else {
            return Some(ScalarValue::NULL);
        };
        let raw = node.scalar().ok()??;
        if raw.len() + size_of::<ScalarValue>() > remaining {
            return None;
        }
        match (oid, raw) {
            (_, "null") => Some(ScalarValue::NULL),
            (Oid::BOOL, "true") => Some(ScalarValue::boolean(true)),
            (Oid::BOOL, "false") => Some(ScalarValue::boolean(false)),
            (Oid::TEXT, _) if raw.starts_with('"') => {
                let text = pg::unquote(raw).ok()?;
                ScalarValue::from_bytes(&oid.sql_type(), text.as_bytes()).ok()
            }
            (Oid::INT2, _) => raw.parse().ok().map(ScalarValue::smallint),
            (Oid::INT4, _) => raw.parse().ok().map(ScalarValue::integer),
            (Oid::INT8, _) => raw.parse().ok().map(ScalarValue::bigint),
            _ => None,
        }
    }

    #[inline]
    pub fn array<'a>(&self, item: JsonTableRow<'a>, budget: usize) -> Option<JsonTableArray<'a>> {
        if self.code_len > budget {
            return None;
        }
        let Lookup::Found(node) = self.project(item.node)? else {
            return None;
        };
        (node.kind() == "array").then_some(JsonTableArray(JsonTableRow {
            doc: item.doc,
            node,
        }))
    }
}

/// The caller can project an only child immediately or keep the array
/// across subsequent pulls without resolving the member path again.
#[derive(Clone, Copy)]
pub struct JsonTableArray<'a>(JsonTableRow<'a>);

impl<'a> JsonTableArray<'a> {
    #[inline]
    pub fn count(self) -> usize {
        self.0.node.count()
    }

    #[inline]
    pub fn first(self) -> Result<JsonTableRow<'a>> {
        Ok(JsonTableRow {
            doc: self.0.doc,
            node: self.0.node.child(0).map_err(invalid)?,
        })
    }

    #[inline]
    pub fn elements(self) -> Result<JsonDocuments> {
        Ok(JsonDocuments(Source::Elements {
            parent: self.0.retain()?,
            indices: 0..self.count(),
            code_len: 0,
        }))
    }
}

pub struct JsonDocuments(Source);
enum Source {
    Scan(Box<scan::Scan>),
    Elements {
        parent: JsonTableItem,
        indices: std::ops::Range<usize>,
        code_len: usize,
    },
    Matches {
        rows: std::vec::IntoIter<JsonTableItem>,
        current: Option<JsonTableItem>,
    },
}

impl JsonDocuments {
    pub fn open(input: JsonPathInput<'_>, strict: bool, ctx: FunctionContext<'_>) -> Result<Self> {
        ctx.control.check()?;
        if input.is_null() {
            return Ok(Self::matches(Vec::new()));
        }
        if let Some(scan) = scan::Scan::open(input, strict, true, ctx)? {
            return scan.into_documents();
        }
        let mut rows = Vec::new();
        let outcome = execute(
            input,
            ctx,
            Mode::Documents(&mut |v| {
                rows.push(v);
                Ok(())
            }),
            true,
            false,
        );
        if let Err(error) = outcome {
            if strict || !soft(&error) {
                return Err(error);
            }
            // EMPTY ON ERROR applies to the entire row path, including
            // any siblings already visited before a structural error.
            rows.clear();
        }
        Ok(Self::matches(rows))
    }

    fn matches(rows: Vec<JsonTableItem>) -> Self {
        Self(Source::Matches {
            rows: rows.into_iter(),
            current: None,
        })
    }

    /// The array view borrows the stored image for a whole pull. Advancing
    /// the range commits one item at a time, so a nested path or LIMIT can
    /// suspend the scan without consuming the next sibling.
    #[inline]
    pub fn batch(&mut self, ctx: FunctionContext<'_>) -> Result<JsonDocumentBatch<'_>> {
        Ok(JsonDocumentBatch(match &mut self.0 {
            Source::Elements {
                parent,
                indices,
                code_len,
            } => {
                if *code_len > ctx.control.memory_budget_bytes() {
                    return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
                }
                Batch::Elements(parent.view()?, indices)
            }
            Source::Scan(scan) => Batch::Scan(scan),
            Source::Matches { rows, current } => Batch::Matches(rows, current),
        }))
    }
}

pub struct JsonDocumentBatch<'a>(Batch<'a>);

enum Batch<'a> {
    Elements(JsonTableRow<'a>, &'a mut std::ops::Range<usize>),
    Scan(&'a mut scan::Scan),
    Matches(
        &'a mut std::vec::IntoIter<JsonTableItem>,
        &'a mut Option<JsonTableItem>,
    ),
}

impl JsonDocumentBatch<'_> {
    #[inline]
    pub fn next_document(
        &mut self,
        vars: &JsonVariables,
        ctx: FunctionContext<'_>,
    ) -> Result<Option<JsonTableRow<'_>>> {
        match &mut self.0 {
            Batch::Matches(rows, current) => {
                **current = rows.next();
                current.as_ref().map(JsonTableItem::view).transpose()
            }
            Batch::Elements(array, indices) => {
                let Some(i) = indices.next() else {
                    return Ok(None);
                };
                Ok(Some(JsonTableRow {
                    doc: array.doc,
                    node: array.node.child(i).map_err(invalid)?,
                }))
            }
            Batch::Scan(scan) => Ok(scan
                .next(vars, ctx)?
                .map(|(doc, node)| JsonTableRow { doc, node })),
        }
    }
}

/// Own arguments across fetches. Borrow statement services again on each
/// pull so a suspended statement never stores the caller's context.
pub struct JsonPathRows(PathRows);

enum PathRows {
    Scan(scan::Scan, JsonVariables),
    Buffered(std::vec::IntoIter<ScalarValue>),
}

impl JsonPathRows {
    pub fn open(
        args: &[ScalarValue],
        tz: bool,
        ctx: FunctionContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Self> {
        if args.iter().any(ScalarValue::is_null) {
            return Ok(Self(PathRows::Buffered(Vec::new().into_iter())));
        }
        let (doc, path, vars, silent) = match args {
            [doc, path] => (doc, path, JsonVariables::default(), true),
            [doc, path, vars, silent] => (
                doc,
                path,
                JsonVariables::packed(vars.clone()),
                silent.as_i64()? == Some(1),
            ),
            _ => return Err(Error::InvalidProgram),
        };
        let rows = match scan::Scan::open(vars.input(doc, path), !silent, tz, ctx)? {
            Some(scan) => PathRows::Scan(scan, vars),
            // Preserve the SRF's partial results for silent strict paths.
            // JSON_TABLE has a different EMPTY ON ERROR contract.
            None => PathRows::Buffered(jsonb_path_values(args, tz, ctx, reserve)?.into_iter()),
        };
        Ok(Self(rows))
    }

    #[inline]
    /// Advance the same cursor as next_value without exporting matched
    /// nodes. This still evaluates every predicate and visits repeated items.
    pub fn count_batch(
        &mut self,
        limit: std::num::NonZeroUsize,
        ctx: FunctionContext<'_>,
    ) -> Result<usize> {
        for i in 0..limit.get() {
            if i.is_multiple_of(64) {
                ctx.control.check()?;
            }
            let found = match &mut self.0 {
                PathRows::Scan(scan, vars) => scan.next(vars, ctx)?.is_some(),
                PathRows::Buffered(rows) => rows.next().is_some(),
            };
            if !found {
                return Ok(i);
            }
        }
        Ok(limit.get())
    }

    pub fn next_value(&mut self, ctx: FunctionContext<'_>) -> Result<Option<ScalarValue>> {
        ctx.control.check()?;
        match &mut self.0 {
            PathRows::Scan(scan, vars) => scan
                .next(vars, ctx)?
                .map(|(_, node)| {
                    // Escaping SQL values must not pin the entire input document.
                    // Scalars already carry their canonical bytes. Short
                    // values fit inline without a Vec or a shared owner.
                    match node.scalar().map_err(invalid)? {
                        Some(raw) => output(raw),
                        None => Ok(ScalarValue::from_json_storage(Oid::JSONB, node.to_bytes())?),
                    }
                })
                .transpose(),
            PathRows::Buffered(rows) => Ok(rows.next()),
        }
    }
}
