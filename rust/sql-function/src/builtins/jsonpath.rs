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

//! PostgreSQL item sequences. An empty sequence, a JSON null and a
//! suppressed error have distinct SQL results.
use crate::{FunctionCall, FunctionContext, FunctionError as Error, SetRows};
use json::postgres::{
    self as pg,
    jsonb::Node as Document,
    jsonpath::{
        self,
        program::{Access, Node, Op, Program, Ranges, Steps},
        ParseError,
    },
    quote,
};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::builtins::procedure::*, Oid};
use std::{borrow::Cow, cell::Cell};
use values::{Decimal, ScalarValue};

mod datetime;
mod methods;
mod predicate;
pub(crate) mod sql_json;
mod volatility;
mod walk;

const MAX_EXECUTION_DEPTH: usize = 128;

type Result<T> = std::result::Result<T, Error>;
type Emit<'a, 'd> = dyn FnMut(Item<'d>) -> Result<bool> + 'a;

fn fail(code: SqlState, message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(code, message.into())))
}
fn soft(e: &Error) -> bool {
    matches!(e, Error::DivisionByZero)
        || matches!(e, Error::Function(d) if d.state.code().starts_with("22"))
}
fn decode(s: &str) -> Result<String> {
    pg::unquote(s).map(Cow::into_owned).map_err(invalid)
}

fn input_detail(code: SqlState, message: &str, detail: impl Into<String>) -> Error {
    let mut d = Diagnostic::error(code, message);
    d.detail = Some(detail.into());
    Error::Function(Box::new(d))
}

fn parsed(raw: &str) -> Result<Vec<u8>> {
    jsonpath::parse(raw).map_err(|e| {
        use ParseError::*;
        match e {
            Syntax(s) if s.is_empty() => fail(
                SqlState::SYNTAX_ERROR,
                "syntax error at end of jsonpath input",
            ),
            Syntax(s) => fail(
                SqlState::SYNTAX_ERROR,
                format!(r#"syntax error at or near "{s}" of jsonpath input"#),
            ),
            Numeric(s) => fail(
                SqlState::SYNTAX_ERROR,
                format!(
                    r#"trailing junk after numeric literal at or near "{s}" of jsonpath input"#
                ),
            ),
            Last => fail(
                SqlState::SYNTAX_ERROR,
                "LAST is allowed only in array subscripts",
            ),
            Current => fail(
                SqlState::SYNTAX_ERROR,
                "@ is not allowed in root expressions",
            ),
            Invalid => Error::InvalidText,
            Range => fail(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                "value overflows numeric format",
            ),
            Depth => Error::ProgramLimit,
            Null => input_detail(
                SqlState::UNTRANSLATABLE_CHARACTER,
                "unsupported Unicode escape sequence",
                r"\u0000 cannot be converted to text.",
            ),
            HighSurrogate | LowSurrogate => input_detail(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "invalid input syntax for type jsonpath",
                if matches!(e, HighSurrogate) {
                    "Unicode high surrogate must not follow a high surrogate."
                } else {
                    "Unicode low surrogate must follow a high surrogate."
                },
            ),
            Escape(token) => fail(
                SqlState::SYNTAX_ERROR,
                format!(
                    r#"invalid Unicode escape sequence at or near "{token}" of jsonpath input"#
                ),
            ),
            Unterminated => fail(
                SqlState::SYNTAX_ERROR,
                "unterminated quoted string at end of jsonpath input",
            ),
            Flag(c) => input_detail(
                SqlState::SYNTAX_ERROR,
                "invalid input syntax for type jsonpath",
                format!(r#"Unrecognized flag character "{c}" in LIKE_REGEX predicate."#),
            ),
            Expanded => fail(
                SqlState::FEATURE_NOT_SUPPORTED,
                "XQuery \"x\" flag (expanded regular expressions) is not implemented",
            ),
        }
    })
}

pub(super) fn input(raw: &str) -> Result<ScalarValue> {
    let data = parsed(raw)?;
    let program = Program::read(&data).map_err(invalid)?;
    if program.has_regex {
        predicate::validate(program.expr)?;
    }
    Ok(ScalarValue::from_json_storage(Oid::JSONPATH, data)?)
}

fn invalid(_: pg::Error) -> Error {
    Error::InvalidText
}

#[derive(Clone)]
enum Content<'d> {
    Text(Cow<'d, str>),
    Container(Document<'d>),
    // keyvalue() can itself be traversed. Keep the original value borrowed.
    Pair(std::rc::Rc<Pair<'d>>),
}

struct Pair<'d> {
    id: u64,
    key: &'d str,
    value: Item<'d>,
}

#[derive(Clone)]
struct Item<'d> {
    value: Content<'d>,
    id: u64,
    date: Option<datetime::Temporal>,
}
impl<'d> Item<'d> {
    fn new(raw: impl Into<Cow<'d, str>>) -> Self {
        Self {
            value: Content::Text(raw.into()),
            id: 0,
            date: None,
        }
    }
    fn from_node(node: Document<'d>) -> Result<Self> {
        Ok(match node.scalar().map_err(invalid)? {
            Some(raw) => Self::new(raw),
            None => Self {
                value: Content::Container(node),
                id: 0,
                date: None,
            },
        })
    }

    fn retained(&self) -> usize {
        match &self.value {
            Content::Text(Cow::Owned(s)) => s.capacity(),
            Content::Pair(p) => size_of::<Pair>() + p.value.retained(),
            _ => 0,
        }
    }

    fn scalar(&self) -> Result<&str> {
        match &self.value {
            Content::Text(s) => Ok(s),
            _ => Err(Error::InvalidProgram),
        }
    }

    fn text(&self) -> Result<Cow<'_, str>> {
        match &self.value {
            Content::Text(s) => Ok(Cow::Borrowed(s)),
            Content::Container(n) => Ok(Cow::Owned(n.text().map_err(invalid)?)),
            Content::Pair(p) => Ok(Cow::Owned(format!(
                r#"{{"id": {}, "key": {}, "value": {}}}"#,
                p.id,
                quote(p.key),
                p.value.text()?
            ))),
        }
    }

    fn kind(&self) -> &'static str {
        let raw = match &self.value {
            Content::Container(node) => return node.kind(),
            Content::Pair(_) => return "object",
            Content::Text(s) => s,
        };
        match raw.as_bytes().first().copied().unwrap_or_default() {
            b'[' => "array",
            b'{' => "object",
            b'"' => "string",
            b'n' => "null",
            b't' | b'f' => "boolean",
            _ => "number",
        }
    }
    fn number(&self) -> Option<Decimal> {
        if self.kind() == "number" {
            Decimal::postgres_input(self.scalar().ok()?).ok()
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Scope<'a, 'd> {
    current: Option<&'a Item<'d>>,
    last: Option<i64>,
}

struct Execution<'a> {
    context: FunctionContext<'a>,
    root: Document<'a>,
    vars: Option<Document<'a>>,
    passing: &'a [(String, sql_json::Argument)],
    lax: bool,
    tz: bool,
    ids: bool,
    next_id: Cell<usize>,
    available: Cell<usize>,
    ticks: Cell<usize>,
    depth: Cell<usize>,
}

// Nested filters and recursive descent can compound even with a short path.
// Count active calls, not the number of siblings or additions to the result.
struct Frame<'a>(&'a Cell<usize>);

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

struct Reservation<'a> {
    available: &'a Cell<usize>,
    held: usize,
}
impl Reservation<'_> {
    fn add(&mut self, bytes: usize) -> Result<()> {
        let free = self
            .available
            .get()
            .checked_sub(bytes)
            .ok_or_else(|| fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"))?;
        self.available.set(free);
        self.held += bytes;
        Ok(())
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.available.set(self.available.get() + self.held);
    }
}

impl<'a> Execution<'a> {
    fn open(
        context: FunctionContext<'a>,
        path: &Program<'_>,
        root: Document<'a>,
        vars: Option<&'a [u8]>,
        passing: &'a [(String, sql_json::Argument)],
        tz: bool,
        available: usize,
    ) -> Result<Self> {
        let vars = vars.map(Document::root).transpose().map_err(invalid)?;
        if vars.is_some_and(|v| v.kind() != "object") {
            return Err(input_detail(
                SqlState::INVALID_PARAMETER_VALUE,
                r#""vars" argument is not an object"#,
                r#"Jsonpath parameters should be encoded as key-value pairs of "vars" object."#,
            ));
        }
        Ok(Self {
            context,
            root,
            vars,
            passing,
            lax: path.lax,
            tz,
            ids: path.needs_ids,
            next_id: Cell::new(1 + usize::from(vars.is_some()) + passing.len()),
            available: Cell::new(available),
            ticks: Cell::new(0),
            depth: Cell::new(0),
        })
    }

    fn reserve(&self, n: usize) -> Result<Reservation<'_>> {
        let mut r = Reservation {
            available: &self.available,
            held: 0,
        };
        r.add(n)?;
        Ok(r)
    }
    fn enter(&self) -> Result<Frame<'_>> {
        self.check()?;
        if self.depth.get() >= MAX_EXECUTION_DEPTH {
            return Err(Error::ProgramLimit);
        }
        self.depth.set(self.depth.get() + 1);
        Ok(Frame(&self.depth))
    }

    fn check(&self) -> Result<()> {
        let tick = self.ticks.get().wrapping_add(1);
        self.ticks.set(tick);
        if tick.is_multiple_of(64) {
            self.context.control.check()?
        }
        Ok(())
    }
}

enum Mode<'a> {
    Exists,
    Match,
    First,
    Array,
    Documents(&'a mut dyn FnMut(sql_json::JsonTableItem) -> Result<()>),
    Rows(&'a mut dyn FnMut(&str, Option<datetime::Temporal>) -> Result<()>),
}

#[inline]
fn output(raw: &str) -> Result<ScalarValue> {
    Ok(ScalarValue::from_jsonb_text(raw)?)
}

fn first_node(node: Document<'_>, held: &mut Reservation<'_>) -> Result<ScalarValue> {
    if let Some(raw) = node.scalar().map_err(invalid)? {
        held.add(raw.len())?;
        return output(raw);
    }
    // A subsequent field access or path can consume the binary subtree
    // directly. Check both the image and its eventual display size.
    held.add(node.encoded_len().max(node.text_len().map_err(invalid)?))?;
    Ok(ScalarValue::from_json_storage(Oid::JSONB, node.to_bytes())?)
}

fn first_output(value: &Item<'_>, held: &mut Reservation<'_>) -> Result<ScalarValue> {
    if let Content::Container(node) = &value.value {
        return first_node(*node, held);
    }
    let raw = value.text()?;
    held.add(raw.len())?;
    output(&raw)
}

fn run(
    args: &[ScalarValue],
    context: FunctionContext<'_>,
    mode: Mode<'_>,
    tz: bool,
) -> Result<ScalarValue> {
    let (doc, path, vars, silent) = match args {
        [doc, path] => (doc, path, None, true),
        [doc, path, vars, silent] => (doc, path, Some(vars), silent.as_i64()? == Some(1)),
        _ => return Err(Error::InvalidProgram),
    };
    let input = sql_json::JsonPathInput {
        doc,
        position: None,
        path,
        vars,
        passing: &[],
    };
    execute(input, context, mode, tz, silent)
}

fn execute(
    input: sql_json::JsonPathInput<'_>,
    context: FunctionContext<'_>,
    mut mode: Mode<'_>,
    tz: bool,
    silent: bool,
) -> Result<ScalarValue> {
    context.control.check()?;
    let sql_json::JsonPathInput {
        doc,
        position,
        path,
        vars,
        passing,
    } = input;
    let budget = context.control.memory_budget_bytes();
    let bytes = path.json_storage(Oid::JSONPATH)?;
    if bytes.len() > budget {
        return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
    }
    let path = Program::read(&bytes).map_err(invalid)?;
    let document = doc.json_storage(Oid::JSONB)?;
    let vars = vars.map(|v| v.json_storage(Oid::JSONB)).transpose()?;
    let exec = Execution::open(
        context,
        &path,
        sql_json::document_root(&document, position)?,
        vars.as_deref(),
        passing,
        tz,
        budget - bytes.len(),
    )?;
    if matches!(mode, Mode::Array) {
        use walk::Projection;
        let projected = match walk::project_root(exec.root, path.expr)? {
            Some(Projection::Elements(array)) if array.text_len().map_err(invalid)? <= exec.available.get() => {
                // The wildcard preserves order and duplicates. A root array
                // can share its immutable owner with the result.
                if array.encoded_len() == document.len() && matches!(document, Cow::Borrowed(_)) {
                    Some(doc.clone())
                } else if array.encoded_len() <= exec.available.get() {
                    Some(ScalarValue::from_json_storage(Oid::JSONB, array.to_bytes())?)
                } else {
                    None
                }
            }
            Some(Projection::Filter(array, steps)) => {
                sql_json::filtered_array(&exec, array, steps, &document, &bytes)?
            }
            _ => None,
        };
        if let Some(result) = projected {
            context.control.check()?;
            return Ok(result);
        }
    }
    if matches!(mode, Mode::First | Mode::Exists) {
        use walk::Projection;
        let exists = matches!(mode, Mode::Exists);
        let result = match walk::project_root(exec.root, path.expr)? {
            Some(Projection::Filter(array, steps)) => {
                sql_json::first_filtered(&exec, array, steps, &document, &bytes, exists)?
            }
            Some(Projection::Single(node)) => Some(if exists {
                ScalarValue::boolean(true)
            } else {
                first_node(node, &mut exec.reserve(0)?)?
            }),
            Some(Projection::Elements(array)) => Some(if exists {
                ScalarValue::boolean(array.count() != 0)
            } else if array.count() == 0 {
                ScalarValue::NULL
            } else {
                let first = array.child(0).map_err(invalid)?;
                first_node(first, &mut exec.reserve(0)?)?
            }),
            None => None,
        };
        if let Some(value) = result {
            context.control.check()?;
            return Ok(value);
        }
    }
    if matches!(mode, Mode::Exists) {
        return match exec.exists(path.expr, Scope::default()) {
            Ok(found) => Ok(ScalarValue::boolean(found)),
            Err(e) if silent && soft(&e) => Ok(ScalarValue::NULL),
            Err(e) => Err(e),
        };
    }
    if matches!(mode, Mode::Match) {
        return exec.match_result(path.expr, silent);
    }
    let mut held = exec.reserve(0)?;
    let mut count = 0usize;
    let mut first = ScalarValue::NULL;
    let mut array = String::new();
    if matches!(mode, Mode::Array) {
        array.push('[')
    }
    let outcome = exec.visit(path.expr, Scope::default(), &mut |value| {
        count += 1;
        match &mut mode {
            Mode::First if count == 1 => {
                first = first_output(&value, &mut held)?;
            }
            Mode::Array => {
                let raw = value.text()?;
                held.add(raw.len() + 2)?;
                if count != 1 {
                    array.push_str(", ")
                }
                array.push_str(&raw);
            }
            Mode::Documents(push) => {
                held.add(size_of::<sql_json::JsonTableItem>())?;
                push(sql_json::JsonTableItem::from_item(doc, &value, &mut held)?)?;
            }
            Mode::Rows(push) => {
                let raw = value.text()?;
                held.add(size_of::<ScalarValue>() + raw.len())?;
                push(&raw, value.date)?;
            }
            _ => {}
        }
        Ok(false)
    });
    context.control.check()?;
    if let Err(e) = outcome {
        if !silent || !soft(&e) {
            return Err(e);
        }
    }
    let value = match mode {
        Mode::Documents(_) | Mode::Rows(_) => ScalarValue::NULL,
        Mode::Array => {
            array.push(']');
            output(&array)?
        }
        Mode::Exists | Mode::Match => unreachable!(),
        Mode::First => first,
    };
    Ok(value)
}

pub(crate) fn jsonb_path_operator(call: &FunctionCall<'_>) -> Result<ScalarValue> {
    let oid = call.info.description.function_oid;
    let mode = match oid {
        JSONB_PATH_EXISTS | JSONB_PATH_EXISTS_TZ | JSONB_PATH_EXISTS_OPR => Mode::Exists,
        JSONB_PATH_MATCH | JSONB_PATH_MATCH_TZ | JSONB_PATH_MATCH_OPR => Mode::Match,
        JSONB_PATH_QUERY_ARRAY | JSONB_PATH_QUERY_ARRAY_TZ => Mode::Array,
        JSONB_PATH_QUERY_FIRST | JSONB_PATH_QUERY_FIRST_TZ => Mode::First,
        _ => return Err(Error::InvalidProgram),
    };
    let tz = matches!(
        oid,
        JSONB_PATH_EXISTS_TZ
            | JSONB_PATH_MATCH_TZ
            | JSONB_PATH_QUERY_FIRST_TZ
            | JSONB_PATH_QUERY_ARRAY_TZ
    );
    run(call.arguments(), *call.context(), mode, tz)
}

pub fn jsonb_path_rows(
    args: &[ScalarValue],
    tz: bool,
    context: FunctionContext<'_>,
    reserve: &mut dyn FnMut(usize) -> bool,
) -> Result<SetRows> {
    let values = jsonb_path_values(args, tz, context, reserve)?;
    Ok(Box::new(values.into_iter().map(|value| Ok(vec![value]))))
}

fn jsonb_path_values(
    args: &[ScalarValue],
    tz: bool,
    context: FunctionContext<'_>,
    reserve: &mut dyn FnMut(usize) -> bool,
) -> Result<Vec<ScalarValue>> {
    let mut rows = Vec::new();
    let mut push = |raw: &str, _| {
        if !reserve(size_of::<ScalarValue>() + raw.len()) {
            return Err(fail(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
        }
        rows.push(output(raw)?);
        Ok(())
    };
    run(args, context, Mode::Rows(&mut push), tz)?;
    Ok(rows)
}
