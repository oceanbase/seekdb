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

//! PostgreSQL JSON path functions. Keep JSON null, an empty result and
//! SQL NULL separate until the caller's result contract is applied.
use crate::call::postgres_utf8;
use crate::{ExecutionControl, FunctionCall, FunctionError as Error};
use json::postgres::{
    self as pg,
    jsonpath::input::{parse, Expr, Step},
};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::builtins::procedure::*, Oid};
use std::cell::Cell;
use values::{Decimal, ScalarValue};

mod datetime;
mod query;
pub use query::sql_path_item;
pub(crate) use query::stored_path;
mod scalar;
mod methods;
mod mutability;
pub use mutability::path_is_mutable;
mod predicate;
mod walk;

type Result<T> = std::result::Result<T, Error>;

// PG19 executeKeyValueMethod reserves the low ten decimal digits for the
// position of an object inside a base document (a 32-bit offset).
const OBJECT_ID_STRIDE: u64 = 10_000_000_000;

#[derive(Clone)]
struct Item {
    raw: String,
    datetime: Option<datetime::Value>,
    id: u64,
}

impl From<String> for Item {
    fn from(raw: String) -> Self {
        Self {
            raw,
            datetime: None,
            id: 0,
        }
    }
}

impl std::ops::Deref for Item {
    type Target = str;
    fn deref(&self) -> &str {
        &self.raw
    }
}

#[derive(Default)]
struct Items {
    values: Vec<Item>,
    bytes: usize,
    // Only terminal EXISTS and MATCH can discard excess matches.
    limit: Option<usize>,
}

impl Items {
    fn full(&self) -> bool {
        self.limit.is_some_and(|limit| self.len() >= limit)
    }
}

impl std::ops::Deref for Items {
    type Target = [Item];
    fn deref(&self) -> &[Item] {
        &self.values
    }
}

impl Item {
    fn children(&self, with_ids: bool) -> Result<Vec<(Option<String>, Item)>> {
        if with_ids {
            return Ok(pg::binary_children(self, self.id)
                .map_err(|_| Error::InvalidText)?
                .into_iter()
                .map(|(key, raw, id)| {
                    (
                        key,
                        Item {
                            raw: raw.into(),
                            id,
                            datetime: None,
                        },
                    )
                })
                .collect());
        }
        if self.starts_with('[') {
            Ok(pg::array_elements(self)
                .map_err(|_| Error::InvalidText)?
                .into_iter()
                .map(|raw| (None, Item::from(raw.to_owned())))
                .collect())
        } else {
            pg::object_entries(self, pg::ObjectOutput::Jsonb)
                .map_err(|_| Error::InvalidText)?
                .into_iter()
                .map(|(key, raw)| Ok((Some(key), raw.ok_or(Error::InvalidText)?.into())))
                .collect()
        }
    }
}

fn report(code: SqlState, message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(code, message.into())))
}

fn input(value: &ScalarValue) -> Result<&str> {
    postgres_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
}

fn array(items: Vec<Item>) -> String {
    let mut result = String::from("[");
    for item in items {
        if result.len() > 1 {
            result.push_str(", ");
        }
        result.push_str(&item.raw);
    }
    result.push(']');
    result
}

fn output(value: &str) -> Result<ScalarValue> {
    Ok(ScalarValue::from_bytes(
        &Oid::JSONB.sql_type(),
        value.as_bytes(),
    )?)
}

fn kind(value: &str) -> &'static str {
    match value.as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        _ => "number",
    }
}

fn unquote(raw: &str) -> Result<String> {
    serde_json::from_str(raw).map_err(|_| Error::InvalidText)
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).expect("JSON string")
}

fn member(raw: &str, name: &str) -> Result<Option<String>> {
    pg::extract(raw, pg::Subscript::Field(name), false, true).map_err(|_| Error::InvalidText)
}

fn numeric(raw: &str) -> Option<Decimal> {
    (kind(raw) == "number")
        .then(|| Decimal::postgres_input(raw).ok())
        .flatten()
}

fn soft(err: &Error) -> bool {
    matches!(err, Error::DivisionByZero)
        || matches!(err,Error::Function(d) if d.state.code().starts_with("22"))
}

/// EXISTS needs one match, MATCH must distinguish one item from many.
/// MATCH applies its singleton check even after a suppressed path error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Exists,
    Match,
    Query,
    Table,
}

struct Context<'a> {
    root: &'a str,
    vars: Variables<'a>,
    lax: bool,
    tz: bool,
    control: &'a dyn ExecutionControl,
    services: &'a dyn crate::ExecutionServices,
    warn: &'a dyn Fn(String),
    with_ids: bool,
    generated: Cell<u64>,
    mode: Mode,
    silent: bool,
    ticks: Cell<usize>,
    method_cache: scalar::MethodCache,
}

#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    current: Option<&'a Item>,
    last: Option<i64>,
}

impl Context<'_> {
    fn poll(&self) -> Result<()> {
        let n = self.ticks.get();
        self.ticks.set(n.wrapping_add(1));
        if n % 128 == 0 {
            self.control.check()?;
        }
        Ok(())
    }

    fn push(&self, dest: &mut Items, item: impl Into<Item>) -> Result<()> {
        self.poll()?;
        if dest.full() {
            return Ok(());
        }
        let item = item.into();
        dest.bytes = dest
            .bytes
            .saturating_add(std::mem::size_of::<Item>())
            .saturating_add(item.raw.capacity());
        if dest.bytes > self.control.memory_budget_bytes() {
            return Err(report(
                SqlState::OUT_OF_MEMORY,
                "query memory limit exceeded",
            ));
        }
        dest.values.push(item);
        Ok(())
    }

    fn values(&self, expr: &Expr, scope: Scope<'_>, unwrap: bool) -> Result<Items> {
        self.evaluate(expr, scope, unwrap, false)
    }

    fn evaluate(
        &self,
        expr: &Expr,
        scope: Scope<'_>,
        unwrap: bool,
        terminal: bool,
    ) -> Result<Items> {
        self.poll()?;
        let result: Item = match expr {
            Expr::Root => self.root.to_owned().into(),
            Expr::Variable(name) => self.vars.lookup(name, self.with_ids)?,
            Expr::Current => scope.current.ok_or(Error::InvalidProgram)?.to_owned(),
            Expr::Last => scope.last.ok_or(Error::InvalidProgram)?.to_string().into(),
            Expr::Null => "null".to_owned().into(),
            Expr::Number(n) => n.clone().into(),
            Expr::Bool(b) => b.to_string().into(),
            Expr::String(s) => quote(s).into(),
            Expr::Access(base, steps) => {
                let roots = self.values(base, scope, false)?;
                let seq = self.walk(roots, steps, scope, terminal)?;
                if unwrap && self.lax {
                    let mut flat = Items::default();
                    for value in seq.values {
                        self.expand(value, &mut flat)?;
                    }
                    return Ok(flat);
                }
                return Ok(seq);
            }
            Expr::Binary(op @ ("+" | "-" | "*" | "/" | "%"), l, r) => {
                let argument = |e: &Expr, side: &str| -> Result<Decimal> {
                    let items = self.values(e, scope, true)?;
                    if let [v] = &items[..] {
                        if let Some(n) = numeric(v) {
                            return Ok(n);
                        }
                    }
                    Err(report(SqlState::SINGLETON_SQL_JSON_ITEM_REQUIRED,format!("{side} operand of jsonpath operator {op} is not a single numeric value")))
                };
                let a = argument(l, "left")?;
                let b = argument(r, "right")?;
                methods::arithmetic(op, &a, &b)?.into()
            }
            Expr::Unary(op @ ("+" | "-"), arg) => {
                let mut items = Items::default();
                for value in self.values(arg, scope, true)?.values {
                    let Some(n) = numeric(&value) else {
                        if terminal && self.mode == Mode::Exists && self.lax {
                            continue;
                        }
                        if terminal && self.keep_prefix() && !items.is_empty() {
                            break;
                        }
                        return Err(report(
                            SqlState::SQL_JSON_NUMBER_NOT_FOUND,
                            format!(
                                "operand of unary jsonpath operator {op} is not a numeric value"
                            ),
                        ));
                    };
                    self.push(
                        &mut items,
                        if *op == "-" {
                            n.negated().to_sql_text()
                        } else {
                            value.raw
                        },
                    )?;
                }
                return Ok(items);
            }
            _ => self
                .test(expr, scope)?
                .map_or_else(|| "null".to_owned(), |b| b.to_string())
                .into(),
        };
        let mut items = Items::default();
        if unwrap && self.lax {
            self.expand(result, &mut items)?;
        } else {
            self.push(&mut items, result)?;
        }
        Ok(items)
    }

    fn expand(&self, value: Item, items: &mut Items) -> Result<()> {
        if value.starts_with('[') {
            for (_, v) in value.children(self.with_ids)? {
                self.push(items, v)?;
            }
            Ok(())
        } else {
            self.push(items, value)
        }
    }

    fn index(&self, expr: &Expr, scope: Scope<'_>) -> Result<i64> {
        let seq = self.values(expr, scope, true)?;
        let Some(n) = (match &seq[..] {
            [v] => numeric(v),
            _ => None,
        }) else {
            return Err(report(
                SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                "jsonpath array subscript is not a single numeric value",
            ));
        };
        n.truncated_coefficient_i64(0)
            .filter(|i| i32::try_from(*i).is_ok())
            .ok_or_else(|| {
                report(
                    SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                    "jsonpath array subscript is out of integer range",
                )
            })
    }
}

/// Operators omit vars. A jsonb argument supplies one base object, whereas
/// SQL PASSING supplies one base per name/value pair.
enum Variables<'a> {
    Jsonb(&'a str),
    Passing(&'a [(ScalarValue, Oid)]),
}

impl Variables<'_> {
    fn base_count(&self) -> u64 {
        match self {
            Self::Jsonb(_) => 1,
            Self::Passing(pairs) => (pairs.len() / 2) as u64,
        }
    }
}

struct PathInput<'a> {
    doc: &'a ScalarValue,
    path: &'a ScalarValue,
    vars: Variables<'a>,
    silent: bool,
}

impl<'a> PathInput<'a> {
    fn jsonb(args: &'a [ScalarValue]) -> Result<Self> {
        match args {
            [doc, path] => Ok(Self {
                doc,
                path,
                vars: Variables::Passing(&[]),
                silent: true,
            }),
            [doc, path, vars, silent] => {
                let vars = input(vars)?;
                if !vars.starts_with('{') {
                    let mut d = Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        r#""vars" argument is not an object"#,
                    );
                    d.detail = Some(r#"Jsonpath parameters should be encoded as key-value pairs of "vars" object."#.into());
                    return Err(Error::Function(Box::new(d)));
                }
                Ok(Self {
                    doc,
                    path,
                    vars: Variables::Jsonb(vars),
                    silent: silent.as_i64()? == Some(1),
                })
            }
            _ => Err(Error::InvalidProgram),
        }
    }
}

fn execute(
    args: PathInput<'_>,
    tz: bool,
    control: &dyn ExecutionControl,
    services: &dyn crate::ExecutionServices,
    warn: &dyn Fn(String),
    mode: Mode,
) -> Result<Option<Items>> {
    let PathInput {
        doc,
        path,
        vars,
        silent,
    } = args;
    let path = parse(input(path)?, &mut |_, _| {}).map_err(|_| Error::InvalidText)?;
    let cx = Context {
        root: input(doc)?,
        generated: Cell::new(1 + vars.base_count()),
        vars,
        lax: path.lax,
        tz,
        control,
        services,
        warn,
        mode,
        silent,
        with_ids: path.uses_keyvalue,
        ticks: Cell::new(0),
        method_cache: scalar::MethodCache::default(),
    };
    let result = cx.evaluate(&path.expr, Scope::default(), false, true);
    control.check()?;
    match result {
        Ok(items) => Ok(Some(items)),
        Err(e) if silent && soft(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The JSON_TABLE row pattern produces one context item per match.
/// An empty path result and a row pattern suppressed by EMPTY ON ERROR
/// both produce no rows at this level.
pub fn json_table_items(
    doc: &ScalarValue,
    path: &ScalarValue,
    passing: &[(ScalarValue, Oid)],
    ctx: crate::FunctionContext<'_>,
    raise: bool,
) -> Result<Vec<ScalarValue>> {
    if doc.is_null() {
        return Ok(Vec::new());
    }
    let inputs = PathInput {
        doc,
        path,
        vars: Variables::Passing(passing),
        silent: !raise,
    };
    let items = execute(
        inputs,
        true,
        ctx.control,
        ctx.services,
        &|_| {},
        Mode::Table,
    )?
    .unwrap_or_default();
    items.values.iter().map(|item| output(item)).collect()
}

pub fn jsonb_path_rows(
    args: &[ScalarValue],
    tz: bool,
    control: &dyn ExecutionControl,
    services: &dyn crate::ExecutionServices,
    warn: &dyn Fn(String),
) -> Result<Vec<ScalarValue>> {
    if args.iter().any(ScalarValue::is_null) {
        return Ok(vec![]);
    }
    execute(
        PathInput::jsonb(args)?,
        tz,
        control,
        services,
        warn,
        Mode::Query,
    )?
    .unwrap_or_default()
    .values
    .into_iter()
    .map(|v| output(&v))
    .collect()
}

pub(crate) fn jsonb_path(call: &FunctionCall<'_>) -> Result<ScalarValue> {
    let id = call.info.description.function_oid;
    let tz = matches!(
        id,
        JSONB_PATH_MATCH_TZ
            | JSONB_PATH_EXISTS_TZ
            | JSONB_PATH_QUERY_FIRST_TZ
            | JSONB_PATH_QUERY_ARRAY_TZ
    );
    let args = PathInput::jsonb(call.arguments())?;
    let silent = args.silent;
    let seq = execute(
        args,
        tz,
        call.context().control,
        call.context().services,
        &|_| {},
        match id {
            JSONB_PATH_EXISTS | JSONB_PATH_EXISTS_TZ | JSONB_PATH_EXISTS_OPR => Mode::Exists,
            JSONB_PATH_MATCH | JSONB_PATH_MATCH_TZ | JSONB_PATH_MATCH_OPR => Mode::Match,
            _ => Mode::Query,
        },
    )?;
    match id {
        JSONB_PATH_EXISTS_OPR | JSONB_PATH_EXISTS | JSONB_PATH_EXISTS_TZ => {
            Ok(seq.map_or(ScalarValue::NULL, |v| ScalarValue::boolean(!v.is_empty())))
        }
        JSONB_PATH_QUERY_ARRAY | JSONB_PATH_QUERY_ARRAY_TZ => output(&array(seq.unwrap_or_default().values)),
        JSONB_PATH_QUERY_FIRST | JSONB_PATH_QUERY_FIRST_TZ => seq
            .as_ref()
            .and_then(|v| v.first())
            .map_or(Ok(ScalarValue::NULL), |v| output(v)),
        JSONB_PATH_MATCH_OPR | JSONB_PATH_MATCH | JSONB_PATH_MATCH_TZ => {
            if let Some([v]) = seq.as_deref() {
                match v.raw.as_str() {
                    "true" | "false" => return Ok(ScalarValue::boolean(v.raw == "true")),
                    "null" => return Ok(ScalarValue::NULL),
                    _ => {}
                }
            }
            if silent {
                Ok(ScalarValue::NULL)
            } else {
                Err(report(
                    SqlState::SINGLETON_SQL_JSON_ITEM_REQUIRED,
                    "single boolean result is expected",
                ))
            }
        }
        _ => Err(Error::InvalidProgram),
    }
}
