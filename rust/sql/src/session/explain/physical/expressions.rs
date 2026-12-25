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

//! A slot is relative to the actual input of an operator. Never use a
//! catalog OID alone to look up a self-join column.
use super::Access;
use crate::rows::BindingId;
use physical_expr::{PhysicalExpr, PhysicalExprKind as Expr};
use physical_plan::{Projection, ProjectionItem};
use sql_types::postgres::{
    builtins::{procedure, OPERATORS},
    identifier::quote,
    routines::SessionFunction,
};
use std::sync::Arc;

pub(super) type Slots = Vec<Option<Label>>;

// Forwarded values retain their expression kind across projections. A
// folded scalar has no type in ProjectionItem, so use the consumer's
// physical input layout before interpreting its payload.
pub(super) struct Folded {
    value: values::ScalarValue,
    name: std::cell::OnceCell<String>,
    discarded: std::cell::Cell<bool>,
}

impl Folded {
    pub(super) fn bind(&self, access: &Access<'_>, ty: &sql_types::SqlType) -> Option<Label> {
        let resolved = constant(access, &self.value, ty)?;
        if self.name.get().is_none() {
            let _ = self.name.set(resolved.text()?.to_owned());
        }
        Some(resolved)
    }
}

// The transition may be projected through an aggregate or a window before
// the SQL/JSON constructor selects its RETURNING type. Keep arguments apart
// so a composite argument or a literal comma cannot alter the key boundary.
#[derive(Clone)]
pub(super) struct JsonAggregate {
    pub call: String,
    pub fields: Vec<String>,
    pub order: String,
    pub suffix: String,
}

#[derive(Clone)]
pub(super) enum Label {
    JsonAggregate(Box<JsonAggregate>),
    // EXPLAIN qualifies sort/group keys even for a single range-table entry.
    Target { output: String, key: String, expression: Option<String> },
    Plain(String),
    Coercion(String),
    BoundOnly(String),
    ProbeRow(String, usize),
    Partial {
        call: String,
        output: String,
    },
    Parameter(String),
    Value(String, sql_types::Oid),
    SourceFlag(bool),
    Presence(String),
    Call(String),
    Literal(String),
    Integer(String),
    Constant(std::rc::Rc<Folded>),
    Guarded {
        expression: String,
        argument: String,
    },
}

impl Label {
    // A correlated copy is not a user projection. Do not turn
    // a hidden attribute into a printable parameter at this boundary.
    pub fn parameter(&self) -> Self {
        match self {
            Self::BoundOnly(_) => self.clone(),
            _ => self
                .text()
                .map_or_else(|| self.clone(), |name| Self::Parameter(name.to_owned())),
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::JsonAggregate(label) => Some(&label.call),
            Self::Target { output, .. } => Some(output),
            Self::Partial { output: s, .. }
            | Self::Guarded { expression: s, .. }
            | Self::ProbeRow(s, _)
            | Self::BoundOnly(s)
            | Self::Coercion(s)
            | Self::Plain(s)
            | Self::Parameter(s)
            | Self::Value(s, _)
            | Self::Literal(s)
            | Self::Integer(s)
            | Self::Call(s) => Some(s),
            // Deferred projections can leave an untyped placeholder below
            // their consumer. NULL is independent of the erased carrier.
            Self::Constant(cell) => cell
                .name
                .get()
                .map(String::as_str)
                .or_else(|| cell.value.is_null().then_some("NULL")),
            Self::SourceFlag(_) | Self::Presence(_) => None,
        }
    }

    pub fn discarded(&self) -> bool {
        matches!(self, Self::Constant(cell) if cell.discarded.get()
            && cell.name.get().is_none() && !cell.value.is_null())
    }

    pub fn resolve_constant(&mut self, access: &Access<'_>, ty: &sql_types::SqlType) -> Option<()> {
        if let Self::Constant(cell) = self {
            *self = cell.bind(access, ty)?;
        }
        Some(())
    }

    // A child expression becomes a separate value at a join boundary.
    // Even a constant or a forwarded parameter can be NULL-extended.
    pub fn at_join(&mut self) {
        if let Self::Call(s) | Self::Literal(s) | Self::Integer(s) | Self::Parameter(s) = self {
            *self = Self::Plain(format!("({s})"));
        }
    }

    pub fn key(&self, ty: &sql_types::SqlType) -> Option<String> {
        Some(match self {
            Self::JsonAggregate(label) => label.call.clone(),
            Self::Target { key, .. } => key.clone(),
            Self::Partial { output: s, .. }
            | Self::ProbeRow(s, _)
            | Self::BoundOnly(s)
            | Self::Coercion(s)
            | Self::Plain(s)
            | Self::Parameter(s)
            | Self::Value(s, _)
            | Self::Guarded { expression: s, .. } => s.clone(),
            Self::Call(s) | Self::Literal(s) | Self::Integer(s) => format!("({s})"),
            Self::Constant(cell) if cell.value.is_null() => {
                format!("(NULL::{})", ty.oid().display_name())
            }
            Self::Constant(cell) if ty.is_signed_integer() => {
                format!("({})", cell.value.as_i64().ok()??)
            }
            Self::SourceFlag(_) | Self::Presence(_) | Self::Constant(..) => return None,
        })
    }
}

// A null-extension witness may be referenced in a guard. It never
// contributes a field to the tuple exposed by VERBOSE.
pub(super) fn visible(slots: &Slots) -> impl Iterator<Item = &Label> {
    slots
        .iter()
        .flatten()
        .filter(|v| !matches!(v, Label::Presence(_) | Label::BoundOnly(_)))
}

pub(super) fn visible_output(slots: &Slots) -> Option<Vec<String>> {
    visible(slots)
        .map(|label| Some(label.text()?.to_owned()))
        .collect()
}

pub(super) fn output(slots: &Slots) -> Option<Vec<String>> {
    slots
        .iter()
        .map(|label| Some(label.as_ref()?.text()?.to_owned()))
        .collect()
}

pub(super) struct Relation {
    pub id: BindingId,
    pub name: String,
    pub alias: String,
    pub columns: Slots,
    pub ids: Vec<u64>,
    locator: Option<usize>,
}

impl Relation {
    pub fn capture(
        scan: &optimizer::physical_planner::ScanTable<BindingId>,
        labels: Option<&query::ColumnLabels<'_>>,
    ) -> Option<Self> {
        if scan.handle.is_virtual() && scan.handle.common_slot().is_none() {
            return None;
        }
        let by_id: std::collections::HashMap<_, _> =
            scan.columns.iter().map(|c| (c.id, c)).collect();
        let columns = scan
            .slots
            .iter()
            .map(|id| {
                let c = by_id.get(id)?;
                // The working table excludes SEARCH and CYCLE columns
                // from star expansion. The physical step still consumes
                // these named parent values to extend its traversal state.
                if c.visibility != catalog_types::ColumnVisibility::Visible
                    && (scan.handle.common_slot().is_none() || (*id as i64) < 0)
                {
                    // Only named system attributes can participate in a
                    // bound expression. Storage-only slots stay opaque.
                    if catalog::is_system_column(&c.name) {
                        return Some(Label::BoundOnly(
                            std::str::from_utf8(&c.name).ok()?.to_owned(),
                        ));
                    }
                    return None;
                }
                let name = labels
                    .and_then(|labels| {
                        labels
                            .names
                            .iter()
                            .find(|(column, _)| column == id)
                            .map(|(_, name)| *name)
                    })
                    .unwrap_or(&c.name);
                Some(Label::Plain(quote(
                    std::str::from_utf8(name).ok()?.to_owned(),
                )))
            })
            .collect();
        Some(Self {
            id: scan.handle,
            ids: scan.slots.clone(),
            locator: scan.slots.iter().position(|id| {
                by_id
                    .get(id)
                    .is_some_and(|c| c.name == crate::rows::HEAP_LOCATOR.as_bytes())
            }),
            name: std::str::from_utf8(&scan.origin.table).ok()?.to_owned(),
            alias: std::str::from_utf8(&scan.origin.alias).ok()?.to_owned(),
            columns,
        })
    }

    // A leaf index is defined over leaf column IDs. The executor returns
    // tuples in the parent layout even for a reordered attached table.
    pub fn index_slot(&self, table: &catalog::Relation, column: u64) -> Option<usize> {
        // A hidden parent locator and an inherited SQL column can both
        // map to the same clustered key. Only the latter names the index key.
        self.ids.iter().enumerate().find_map(|(slot, id)| {
            if !matches!(self.columns.get(slot)?, Some(Label::Plain(_))) {
                return None;
            }
            (table.leaf_ids(std::slice::from_ref(id)).ok()?.first() == Some(&column))
                .then_some(slot)
        })
    }

    pub fn slots(&self, alias: &str, qualified: bool) -> Slots {
        let alias = quote(alias.to_owned());
        self.columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if self.locator == Some(i) {
                    Some(Label::Presence(alias.clone()))
                } else if qualified {
                    let label = c.as_ref()?;
                    let name = format!("{alias}.{}", label.text()?);
                    Some(if matches!(label, Label::BoundOnly(_)) {
                        Label::BoundOnly(name)
                    } else {
                        Label::Plain(name)
                    })
                } else {
                    c.clone()
                }
            })
            .collect()
    }
}

// A nonnegative int4 target can be printed as a bare literal. Nested
// coercions, including fields in a composite, retain their explicit type.
fn projected_integer(expr: &PhysicalExpr) -> Option<String> {
    if expr.result_type().oid() != sql_types::Oid::INT4 {
        return None;
    }
    let (Expr::Convert { input } | Expr::BinaryCast { input }) = expr.kind() else {
        return None;
    };
    let Expr::Constant(value) = input.kind() else {
        return None;
    };
    if !matches!(
        input.result_type().oid(),
        sql_types::Oid::TEXT | sql_types::Oid::VARCHAR
    ) {
        return None;
    }
    let bytes = value.as_bytes().ok()??;
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        std::str::from_utf8(bytes)
            .ok()?
            .parse::<i32>()
            .ok()?
            .to_string(),
    )
}

pub(super) fn json_projection(projection: &Projection) -> bool {
    let Projection::Expressions { items, .. } = projection else { return false };
    items.iter().any(|item| matches!(item, ProjectionItem::Compute { expr, .. }
        if matches!(expr.kind(), Expr::SessionCall { function: SessionFunction::SqlJson(..), .. })))
}

pub(super) fn terminal_projection(
    projection: &Projection,
    mut input: Slots,
) -> Option<(Slots, bool)> {
    let mut computed = false;
    let width = match projection {
        Projection::Prefix(width) => {
            if *width > input.len() {
                return None;
            }
            *width
        }
        Projection::Expressions { items, .. } => {
            for item in items {
                match item {
                    ProjectionItem::Forward(slot) => {
                        input.get(slot.0)?;
                    }
                    ProjectionItem::Compute { .. } => computed = true,
                    ProjectionItem::Constant(_) => (),
                }
            }
            items.len()
        }
    };
    input.clear();
    input.resize_with(width, || None);
    Some((input, computed))
}

pub(super) fn project(
    access: &Access<'_>,
    projection: &Projection,
    mut input: Slots,
    outer: Option<&Slots>,
) -> Option<(Slots, bool)> {
    match projection {
        Projection::Prefix(width) => {
            if *width > input.len() {
                return None;
            }
            input.truncate(*width);
            Some((input, false))
        }
        Projection::Expressions { items, .. } => {
            let mut computed = false;
            let output: Slots = items
                .iter()
                .map(|item| match item {
                    ProjectionItem::Forward(slot) => input.get(slot.0).cloned(),
                    ProjectionItem::Compute { expr, .. } => {
                        computed = true;
                        if let Some(value) = projected_integer(expr) {
                            return Some(Some(Label::Integer(value)));
                        }
                        let label = term(access, expr, &input, outer, 0)?;
                        Some(Some(match expr.kind() {
                            Expr::Case {
                                selector: None,
                                arms,
                                otherwise: None,
                                ..
                            } if arms.len() == 1 && arms[0].0.projection_slot().is_some() => {
                                Label::Guarded {
                                    expression: label,
                                    argument: term(access, &arms[0].1, &input, outer, 0)?,
                                }
                            }
                            Expr::Convert { input } | Expr::BinaryCast { input }
                                if matches!(input.kind(), Expr::Constant(_)) =>
                            {
                                Label::Literal(label)
                            }
                            Expr::Convert { input } | Expr::BinaryCast { input }
                                if !matches!(input.kind(), Expr::Input(_) | Expr::OuterInput(_)) => Label::Coercion(label),
                            Expr::FirstNonNull { .. }
                            | Expr::SqlCall { .. }
                            | Expr::SessionCall { .. } => Label::Call(label),
                            _ => Label::Plain(label),
                        }))
                    }
                    ProjectionItem::Constant(v) => {
                        Some(Some(Label::Constant(std::rc::Rc::new(Folded {
                            value: v.clone(),
                            name: Default::default(),
                            discarded: Default::default(),
                        }))))
                    }
                })
                .collect::<Option<_>>()?;
            // Track pruning only at a real projection. Repeated forwards
            // share the same cell, and a later typed use in another branch
            // always takes precedence over a local discard.
            for label in input.iter().flatten() {
                if let Label::Constant(cell) = label {
                    cell.discarded.set(true);
                }
            }
            for label in output.iter().flatten() {
                if let Label::Constant(cell) = label {
                    cell.discarded.set(false);
                }
            }
            Some((output, computed))
        }
    }
}

pub(super) fn predicates(
    access: &Access<'_>,
    tests: &[Arc<PhysicalExpr>],
    slots: &Slots,
    outer: Option<&Slots>,
) -> Option<Vec<String>> {
    tests
        .iter()
        .map(|expr| term(access, expr, slots, outer, 0))
        .collect()
}

pub(super) fn comparison(
    test: &PhysicalExpr,
) -> Option<(
    sql_types::postgres::Comparison,
    &PhysicalExpr,
    &PhysicalExpr,
)> {
    match test.kind() {
        Expr::Truth(inner) => comparison(inner),
        Expr::Call {
            function,
            arguments,
            ..
        } => {
            let [l, r] = arguments.as_ref() else {
                return None;
            };
            Some((function.comparison()?, l, r))
        }
        Expr::NativeCompare(op, None, l, r) => Some((*op, l, r)),
        _ => None,
    }
}

// Only direct equalities between different ports constrain a join key.
// Work on slots before formatting, even when aliases print identically.
pub(super) fn equality(
    test: &PhysicalExpr,
    prefix: usize,
    width: usize,
) -> Option<(physical_expr::InputSlot, physical_expr::InputSlot)> {
    let (sql_types::postgres::Comparison::Eq, l, r) = comparison(test)? else {
        return None;
    };
    let (Expr::Input(l), Expr::Input(r)) = (l.kind(), r.kind()) else {
        return None;
    };
    let (l, r) = if l.0 < r.0 { (l, r) } else { (r, l) };
    let local = physical_expr::InputSlot(l.0.checked_sub(prefix)?);
    (local.0 < width).then_some((local, physical_expr::InputSlot(r.0.checked_sub(prefix + width)?)))
}

// MergeUsing extracts the first non-null member on each side.
// Compare the complete operand trees before attributing an equality to it.
fn using_key(expr: &PhysicalExpr, keys: &[physical_expr::InputSlot], offset: usize) -> bool {
    let mut stack = vec![expr];
    let mut keys = keys.iter();
    while let Some(part) = stack.pop() {
        match part.kind() {
            Expr::Input(slot) if keys.next().is_some_and(|k| k.0 + offset == slot.0) => {}
            Expr::FirstNonNull { inputs, .. } => {
                stack.extend(inputs.iter().rev().map(AsRef::as_ref))
            }
            _ => return false,
        }
    }
    keys.next().is_none()
}

pub(super) struct JoinKeys<'a> {
    pub alternatives: bool,
    pub prefix: usize,
    pub width: usize,
    pub pairs: &'a [(physical_expr::InputSlot, physical_expr::InputSlot)],
    pub using: Option<(&'a [physical_expr::InputSlot], &'a [physical_expr::InputSlot])>,
}

impl JoinKeys<'_> {
    fn contains(&self, expr: &PhysicalExpr) -> bool {
        if self.alternatives {
            let Expr::Or(terms) = expr.kind() else {
                return false;
            };
            return terms.len() == self.pairs.len()
                && terms.iter().zip(self.pairs).all(|(term, pair)| {
                    equality(term, self.prefix, self.width).as_ref() == Some(pair)
                });
        }
        if let Some((left, right)) = self.using {
            let Some((sql_types::postgres::Comparison::Eq, a, b)) = comparison(expr) else {
                return false;
            };
            let matches = |a, b| {
                using_key(a, left, self.prefix) && using_key(b, right, self.prefix + self.width)
            };
            matches(a, b) || matches(b, a)
        } else {
            equality(expr, self.prefix, self.width).is_some_and(|pair| self.pairs.contains(&pair))
        }
    }
}

pub(super) fn residual(
    access: &Access<'_>,
    tests: &[Arc<PhysicalExpr>],
    slots: &Slots,
    outer: Option<&Slots>,
    keys: JoinKeys<'_>,
) -> Option<Vec<String>> {
    let mut stack: Vec<&PhysicalExpr> = tests.iter().rev().map(AsRef::as_ref).collect();
    let mut terms = Vec::new();
    while let Some(expr) = stack.pop() {
        match expr.kind() {
            Expr::Truth(inner) => stack.push(inner),
            Expr::And(inputs) => stack.extend(inputs.iter().rev().map(AsRef::as_ref)),
            Expr::Constant(v) if v.truth().ok() == Some(values::Truth::True) => {}
            _ if keys.contains(expr) => {}
            _ => terms.push(term(access, expr, slots, outer, 0)?),
        }
    }
    Some(terms)
}

fn timestamp_label(access: &Access<'_>, raw: &str, oid: sql_types::Oid) -> Option<String> {
    use sql_types::postgres::{DateOrder, DateStyle};
    let Some((_, settings)) = access.settings else { return Some(raw.to_owned()) };
    let variables::Value::Text(style) = settings.get(variables::Key::DateStyle)? else { return None };
    let variables::Value::TimeZone(zone) = settings.get(variables::Key::TimeZone)? else { return None };
    let utc = if oid == sql_types::Oid::TIMESTAMPTZ && !raw.ends_with("infinity") {
        format!("{raw}+00")
    } else { raw.to_owned() };
    sql_function::conversion::timestamp_literal(&utc, oid, -1, DateOrder::Ymd, DateStyle::parse(style),
        &crate::StatementClock(zone.clone()))
}

fn date_label(access: &Access<'_>, iso: String) -> String {
    match access
        .settings
        .and_then(|(_, vars)| vars.get(variables::Key::DateStyle))
    {
        Some(variables::Value::Text(style)) => {
            sql_types::postgres::DateStyle::parse(style).format(iso)
        }
        _ => iso,
    }
}

pub(super) fn constant(
    access: &Access<'_>,
    value: &values::ScalarValue,
    ty: &sql_types::SqlType,
) -> Option<Label> {
    use sql_types::Oid;
    let oid = ty.oid();
    let name = || {
        if ty.is_null() {
            return Some("unknown".to_owned());
        }
        access.resolver().ok()?.format_type(oid, None).ok()
    };
    // BOOL, timestamps and OID aliases share a signed integer carrier.
    // Only an integer SQL domain admits a bare integer literal.
    Some(if value.is_null() {
        Label::Literal(format!("NULL::{}", name()?))
    } else if matches!(oid, Oid::INT2 | Oid::INT4 | Oid::INT8) {
        Label::Integer(value.as_i64().ok()??.to_string())
    } else if oid == Oid::BOOL {
        Label::Literal((value.truth().ok()? == values::Truth::True).to_string())
    } else {
        let text = if ty.is_composite() || oid.is_true_array() {
            quoted(value)?
        } else {
            let text = physical_expr::postgres_text(value, oid).ok()?;
            let text = if matches!(oid, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
                timestamp_label(access, &text, oid)?
            } else if matches!(oid, Oid::TSTZ_RANGE | Oid::TS_RANGE) {
                let mut span = sql_types::postgres::range::parse_range(&text).ok()?;
                if let sql_types::postgres::range::Range::Span { lower, upper } = &mut span {
                    for bound in [lower, upper] {
                        if let std::ops::Bound::Included(s) | std::ops::Bound::Excluded(s) = bound {
                            *s = timestamp_label(access, s, oid.range_family()?.subtype)?;
                        }
                    }
                }
                span.to_string()
            } else if oid == Oid::DATE {
                date_label(access, text)
            } else {
                text
            };
            format!("'{}'", text.replace('\'', "''"))
        };
        Label::Literal(format!("{text}::{}", name()?))
    })
}

fn quoted(value: &values::ScalarValue) -> Option<String> {
    let bytes = value.as_bytes().ok()??;
    if bytes.len() > 1024 {
        return None;
    }
    Some(format!(
        "'{}'",
        std::str::from_utf8(bytes).ok()?.replace('\'', "''")
    ))
}

fn json_operand(expr: &PhysicalExpr) -> Option<&PhysicalExpr> {
    let Expr::SessionCall {
        function: SessionFunction::ToJson(Some(_)),
        arguments,
        ..
    } = expr.kind()
    else {
        return None;
    };
    let [value] = arguments.as_slice() else {
        return None;
    };
    Some(value)
}

pub(super) fn term(
    access: &Access<'_>,
    expr: &PhysicalExpr,
    slots: &Slots,
    outer: Option<&Slots>,
    depth: usize,
) -> Option<String> {
    if depth >= 48 {
        return None;
    }
    let child = |e: &PhysicalExpr| term(access, e, slots, outer, depth + 1);
    let subscript_base = |array: &PhysicalExpr| {
        let value = child(array)?;
        // A named composite array exposes the subscript as the
        // receiver of a field selection, e.g. points[1].x.
        Some(
            if array.result_type().base_type().record_element().is_some()
                && matches!(array.kind(), Expr::Input(_) | Expr::OuterInput(_))
            {
                value
            } else {
                format!("({value})")
            },
        )
    };
    let binary = |l: &PhysicalExpr, op: &str, r: &PhysicalExpr| {
        let (a, b) = (child(l)?, child(r)?);
        (a.len() + b.len() <= 8192).then(|| format!("({a} {op} {b})"))
    };
    match expr.kind() {
        Expr::OuterInput(slot) | Expr::Input(slot) => {
            let source = if matches!(expr.kind(), Expr::OuterInput(_)) {
                outer?
            } else {
                slots
            };
            let label = source.get(slot.0)?.as_ref()?;
            // Constant projection slots have no stored SQL type. The
            // physical consumer carries the bound domain, including NULL.
            match label {
                Label::Constant(cell) => {
                    Some(cell.bind(access, expr.result_type())?.text()?.to_owned())
                }
                _ => Some(label.text()?.to_owned()),
            }
        }
        Expr::InvalidAttribute { number, .. } => {
            // EXPLAIN may still describe a stale view. Execution diagnoses the attribute.
            Some(format!("?invalid attribute {number}?"))
        }
        Expr::NullIf(_, left, right) => Some(format!("NULLIF({}, {})", child(left)?, child(right)?)),
        Expr::Field { input, slot, .. } => {
            let source = match input.kind() {
                Expr::Input(index) => slots.get(index.0),
                Expr::OuterInput(index) => outer?.get(index.0),
                _ => None,
            };
            if let Some(Some(Label::ProbeRow(name, width))) = source {
                return (slot < width).then(|| format!("{name}.col{}", slot + 1));
            }
            let ty = input.result_type().base_type();
            let field = if let Some(fields) = ty.record_fields() {
                quote(fields.get(*slot)?.0.clone())
            } else {
                let fields = access.resolver().ok()?.composite_fields(ty.oid()).ok()?;
                quote(fields.get(*slot)?.0.clone())
            };
            let value = child(input)?;
            Some(match input.kind() {
                Expr::Field { .. } | Expr::ArrayAccess { .. } | Expr::Subscript { .. } => {
                    format!("{value}.{field}")
                }
                _ => format!("({value}).{field}"),
            })
        }
        Expr::Like {
            input,
            pattern,
            escape,
            insensitive,
            ..
        } => {
            let op = if *insensitive { "~~*" } else { "~~" };
            if matches!(escape.kind(), Expr::Constant(v) if v.as_bytes().ok().flatten().as_deref() == Some(b"\\"))
            {
                return binary(input, op, pattern);
            }
            Some(format!(
                "({} {op} like_escape({}, {}))",
                child(input)?,
                child(pattern)?,
                child(escape)?
            ))
        }
        Expr::Subscript {
            array,
            bounds,
            spec,
        } => {
            use sql_types::postgres::ArrayAxis;
            let mut text = subscript_base(array)?;
            let mut bounds = bounds.iter();
            for axis in spec.axes() {
                text.push('[');
                match *axis {
                    ArrayAxis::Index => text.push_str(&child(bounds.next()?)?),
                    ArrayAxis::Slice { lower, upper } => {
                        if lower {
                            text.push_str(&child(bounds.next()?)?);
                        }
                        text.push(':');
                        if upper {
                            text.push_str(&child(bounds.next()?)?);
                        }
                    }
                }
                text.push(']');
                if text.len() > 8192 {
                    return None;
                }
            }
            bounds.next().is_none().then_some(text)
        }
        Expr::ArrayAccess {
            array,
            key,
            membership,
            ..
        } => {
            let key = child(key)?;
            Some(if *membership {
                format!("({key} = ANY ({}))", child(array)?)
            } else {
                format!("{}[{key}]", subscript_base(array)?)
            })
        }
        Expr::SessionCall {
            function: SessionFunction::ViewPredicate(oid),
            ..
        } => {
            let super::Parameters::Write(_, filters) = access.parameters else {
                return None;
            };
            filters.reference(*oid)
        }
        Expr::Parameter { slot } => match access.parameters {
            super::Parameters::Conflict(params) => {
                params.resolve(access, *slot, expr.result_type())
            }
            super::Parameters::Values(values) | super::Parameters::Write(values, _)
                if *slot < values.len() =>
            {
                Some(
                    constant(access, &values[*slot], expr.result_type())?
                        .text()?
                        .to_owned(),
                )
            }
            super::Parameters::Fields(names) if *slot < names.len() => Some(names[*slot].clone()),
            _ => Some(format!("${}", slot + 1)),
        },
        Expr::StatementTimestamp { now_call: true, .. } => Some("now()".into()),
        Expr::StatementTimestamp { utc, precision, .. } => {
            let function = match (expr.result_type().oid(), utc) {
                (sql_types::Oid::TIMESTAMPTZ, true) => "CURRENT_TIMESTAMP",
                (sql_types::Oid::TIMESTAMP, false) => "LOCALTIMESTAMP",
                _ => return None,
            };
            Some(format!("{function}({})", precision.digits()))
        }
        Expr::Constant(value)
            if expr.result_type().oid() == sql_types::Oid::VARCHAR && !value.is_null() =>
        {
            Some(format!("{}::text", quoted(value)?))
        }
        Expr::Constant(value) => {
            let label = constant(access, value, expr.result_type())?;
            if let Label::Integer(s) = &label {
                if s.starts_with('-') {
                    return Some(format!(
                        "'{s}'::{}",
                        expr.result_type().oid().display_name()
                    ));
                }
            }
            Some(label.text()?.to_owned())
        }
        Expr::Array { inputs, .. } => {
            let elements = inputs
                .iter()
                .map(|e| child(e))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("ARRAY[{}]", elements.join(", ")))
        }
        Expr::ArrayComparison {
            input,
            array,
            function,
            all,
        } => {
            let op = OPERATORS
                .iter()
                .find(|op| op.procedure.oid == function.oid())?;
            let quantifier = if *all { "ALL" } else { "ANY" };
            let rhs = match array.kind() {
                Expr::Constant(v) => {
                    let ty = access
                        .resolver()
                        .ok()?
                        .format_type(array.result_type().oid(), None)
                        .ok()?;
                    if v.is_null() {
                        format!("NULL::{ty}")
                    } else {
                        format!("{}::{ty}", quoted(v)?)
                    }
                }
                _ => child(array)?,
            };
            Some(format!(
                "({} {} {quantifier} ({rhs}))",
                child(input)?,
                op.name.symbol()
            ))
        }
        Expr::Convert { input } | Expr::BinaryCast { input } => {
            let ty = expr.result_type();
            if ty.oid() == sql_types::Oid::TEXT
                && input.result_type().oid() == ty.oid()
                && matches!(input.kind(), Expr::Input(_))
            {
                return child(input);
            }
            let typmod = ty.typmod();
            let target = if ty.oid() == sql_types::Oid::BPCHAR && typmod < 0 {
                // Unconstrained bpchar differs from the SQL spelling CHAR(1).
                "bpchar".to_owned()
            } else {
                access
                    .resolver()
                    .ok()?
                    .format_type(ty.oid(), (typmod >= 0).then_some(typmod))
                    .ok()?
            };
            if let Expr::Constant(value) = input.kind() {
                if value.is_null() {
                    return Some(format!("NULL::{target}"));
                }
                if ty.oid() == sql_types::Oid::REGCLASS && input.result_type().is_signed_integer() {
                    let oid = sql_types::Oid(u32::try_from(value.as_i64().ok()??).ok()?);
                    let name = access.resolver().ok()?.object_name(ty.oid(), oid).ok()?;
                    return Some(format!("'{}'::{target}", name.replace('\'', "''")));
                }
                if matches!(
                    input.result_type().oid(),
                    sql_types::Oid::TEXT | sql_types::Oid::VARCHAR
                ) {
                    let normalized = match ty.oid() {
                        sql_types::Oid::DATE => values::Temporal::parse_canonical_literal(
                            value.as_bytes().ok()??,
                            sql_types::TemporalType::Date,
                            values::DateRepresentation::Epoch,
                            values::FractionalSecondsMode::Truncate,
                        )
                        .and_then(|v| v.iso_text())
                        .map(|day| date_label(access, day)),
                        sql_types::Oid::BYTEA => {
                            let raw = std::str::from_utf8(value.as_bytes().ok()??).ok()?;
                            let input = physical_expr::postgres_input(raw.to_owned(), ty.oid(), -1).ok()?;
                            physical_expr::postgres_text(&input, ty.oid()).ok()
                        }
                        sql_types::Oid::UUID => sql_types::postgres::parse_uuid(value.as_bytes().ok()??)
                            .map(|id| id.to_string()),
                        sql_types::Oid::JSONPATH => json::postgres::jsonpath::normalize(
                            std::str::from_utf8(value.as_bytes().ok()??).ok()?,
                        )
                        .ok(),
                        sql_types::Oid::JSONB => json::postgres::normalize(
                            std::str::from_utf8(value.as_bytes().ok()??).ok()?,
                        )
                        .ok(),
                        _ => None,
                    };
                    if let Some(text) = normalized {
                        return Some(format!(
                            "'{}'::{target}",
                            text.replace(char::from(39), "''")
                        ));
                    }
                    return Some(format!("{}::{target}", quoted(value)?));
                }
            }
            Some(format!("({})::{target}", child(input)?))
        }
        Expr::AssignSqlValue { input, target } if input.result_type() == target => child(input),
        Expr::AssignSqlValue { input, target } if matches!(input.kind(), Expr::Constant(v) if v.is_null()) =>
        {
            let ty = access
                .resolver()
                .ok()?
                .format_type(target.oid(), None)
                .ok()?;
            Some(format!("NULL::{ty}"))
        }
        Expr::Record { inputs, types } if inputs.len() == types.len() => {
            if inputs
                .iter()
                .any(|v| !matches!(v.kind(), Expr::Constant(_)))
            {
                let fields = inputs
                    .iter()
                    .map(|v| child(v))
                    .collect::<Option<Vec<_>>>()?;
                let row = format!("ROW({})", fields.join(", "));
                let oid = expr.result_type().oid();
                return if oid == sql_types::Oid::RECORD {
                    Some(row)
                } else {
                    let ty = access.resolver().ok()?.format_type(oid, None).ok()?;
                    Some(format!("{row}::{ty}"))
                };
            }
            // Encode only already-bound constants. In particular, never
            // invoke a function merely to obtain a printable record.
            let fields = inputs
                .iter()
                .map(|v| match v.kind() {
                    Expr::Constant(value) => Some(value.clone()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let value = physical_expr::record::construct(fields, types).ok()?;
            let ty = access
                .resolver()
                .ok()?
                .format_type(expr.result_type().oid(), None)
                .ok()?;
            Some(format!("{}::{ty}", quoted(&value)?))
        }
        Expr::Case {
            selector,
            arms,
            otherwise,
            ..
        } => {
            let mut text = "CASE".to_owned();
            if let Some(selector) = selector {
                text.push_str(&format!(" {}", child(&selector.input)?));
            }
            for (i, (when, then)) in arms.iter().enumerate() {
                // The physical comparator may accept a different literal
                // type than the expression storage (e.g. oideq over int4).
                let comparison = selector.as_ref().and_then(|s| s.comparisons.get(i));
                let term = match (comparison.map(|c| &c.comparison), when.kind()) {
                    (Some(physical_expr::PreparedComparison::Catalog(f)), Expr::Constant(v))
                        if when.result_type().is_signed_integer()
                            && procedure::signature(f.oid()).is_some_and(|sig| {
                                sig.args().get(1) == Some(&sql_types::Oid::OID)
                            }) =>
                    {
                        format!("'{}'::oid", v.as_i64().ok()??)
                    }
                    _ => child(when)?,
                };
                text.push_str(&format!(" WHEN {term} THEN {}", child(then)?));
                if text.len() > 8192 {
                    return None;
                }
            }
            if let Some(otherwise) = otherwise {
                text.push_str(&format!(" ELSE {}", child(otherwise)?));
            }
            text.push_str(" END");
            Some(text)
        }
        Expr::Between {
            operators,
            input,
            lower,
            upper,
            negated,
        } => {
            use physical_expr::PreparedComparison;
            let subject = child(input)?;
            let compare = |i: usize, bound: &PhysicalExpr| {
                let test = &operators[i];
                let lhs = if let Some(cast) = &test.cast {
                    let ty = &cast.target;
                    let name = access
                        .resolver()
                        .ok()?
                        .format_type(ty.oid(), (ty.typmod() >= 0).then_some(ty.typmod()))
                        .ok()?;
                    format!("({subject})::{name}")
                } else {
                    subject.clone()
                };
                let rhs = child(bound)?;
                let symbol = match &test.comparison {
                    PreparedComparison::Native(op, _) => op.symbol(),
                    PreparedComparison::Catalog(function) => OPERATORS
                        .iter()
                        .find(|op| op.procedure.oid == function.oid())?
                        .name
                        .symbol(),
                    PreparedComparison::UserComparison(oid) => {
                        let name = access.resolver().ok()?.function_label(*oid).ok()?;
                        return Some(format!("{name}({lhs}, {rhs})"));
                    }
                };
                Some(format!("({lhs} {symbol} {rhs})"))
            };
            let left = compare(0, lower)?;
            let right = compare(1, upper)?;
            let connective = if *negated { "OR" } else { "AND" };
            (left.len() + right.len() <= 8192).then(|| format!("({left} {connective} {right})"))
        }
        Expr::And(inputs) | Expr::Or(inputs) => {
            let separator = if matches!(expr.kind(), Expr::And(_)) {
                " AND "
            } else {
                " OR "
            };
            let terms = inputs
                .iter()
                .map(|e| child(e))
                .collect::<Option<Vec<_>>>()?;
            (!terms.is_empty() && terms.iter().map(String::len).sum::<usize>() <= 8192)
                .then(|| format!("({})", terms.join(separator)))
        }
        Expr::Not(input) => Some(format!("(NOT {})", child(input)?)),
        Expr::RecordNull { input, negated, .. } => {
            // IS NOT NULL tests all fields. It is not the complement of
            // an all-null test for a record containing mixed fields.
            let op = if *negated { "IS NOT NULL" } else { "IS NULL" };
            Some(format!("({} {op})", child(input)?))
        }
        Expr::SessionCall {
            function: SessionFunction::DomainInput(oid, _) | SessionFunction::RecordInput(oid),
            arguments,
            ..
        } => {
            let [input] = arguments.as_slice() else {
                return None;
            };
            let name = access.resolver().ok()?.format_type(*oid, None).ok()?;
            Some(format!("({})::{name}", child(input)?))
        }
        Expr::SessionCall {
            function: SessionFunction::JsonRecord,
            arguments,
            ..
        } => {
            // The lowered record carries the bound field names and their
            // individual JSON conversions, including null-valued fields.
            let (pairs, trailing) = arguments.as_chunks::<2>();
            if !trailing.is_empty() {
                return None;
            }
            if pairs.is_empty() {
                return Some("JSON_OBJECT()".into());
            }
            let mut fields = Vec::with_capacity(pairs.len());
            for [name, converted] in pairs {
                fields.push(format!(
                    "{} VALUE {}",
                    child(name)?,
                    child(json_operand(converted)?)?
                ));
            }
            if fields.iter().map(String::len).sum::<usize>() > 8192 {
                return None;
            }
            Some(format!("JSON_OBJECT({} NULL ON NULL)", fields.join(", ")))
        }
        Expr::SessionCall { function: SessionFunction::SqlJson(op, oid), arguments, .. } => {
            use sql_types::postgres::sql_json::SqlJson;
            if let (SqlJson::Aggregate { .. }, [source]) = (op, arguments.as_slice()) {
                if let Expr::Input(slot) = source.kind() {
                    if let Some(Label::JsonAggregate(label)) = slots.get(slot.0)?.as_ref() {
                        let mut text = op.render_aggregate(&label.fields, &label.order, *oid)?;
                        text.push_str(&label.suffix);
                        return Some(text);
                    }
                }
            }
            let fields = arguments.iter().map(|arg| match arg.kind() {
                Expr::SessionCall { function: SessionFunction::JsonKey(_), arguments, .. }
                    if arguments.len() == 1 => match arguments[0].kind() {
                        Expr::Constant(value) if !value.is_null() && arguments[0].result_type().text_collation().is_some() =>
                            quoted(value),
                        _ => child(&arguments[0]),
                    },
                Expr::SessionCall { function: SessionFunction::ToJson(_), arguments, .. }
                    if arguments.len() == 1 => child(&arguments[0]),
                _ => child(arg),
            }).collect::<Option<Vec<_>>>()?;
            if matches!(op, SqlJson::Format { .. }) && fields.len() == 1 {
                if let Some(literal) = fields[0].strip_suffix("::text").filter(|s| s.starts_with(char::from(39)) && s.ends_with(char::from(39))) {
                    return Some(format!("{literal}::json"));
                }
            }
            op.render(&fields, *oid, true)
        }
        Expr::SessionCall {
            function: SessionFunction::JsonArray { absent, .. },
            arguments,
            ..
        } => {
            // Lowering converts each operand separately to preserve the
            // difference between SQL NULL and a JSON null literal.
            let fields = arguments
                .iter()
                .map(|argument| child(json_operand(argument)?))
                .collect::<Option<Vec<_>>>()?;
            let nulls = if *absent { "" } else { " NULL ON NULL" };
            let ty = expr.result_type().oid().display_name();
            Some(format!(
                "JSON_ARRAY({}{nulls} RETURNING {ty})",
                fields.join(", ")
            ))
        }
        Expr::SessionCall {
            function:
                SessionFunction::UserComparison {
                    operator: Some(oid),
                    ..
                },
            arguments,
            ..
        } => {
            let [left, right] = arguments.as_slice() else {
                return None;
            };
            let symbol = access.resolver().ok()?.operator_symbol(*oid).ok()?;
            binary(left, &symbol, right)
        }
        Expr::SqlCall {
            function: oid,
            arguments,
            ..
        }
        | Expr::SessionCall {
            function:
                SessionFunction::Stored(sql_types::postgres::routines::RoutineCall { oid, .. })
                | SessionFunction::Native { oid, .. }
                | SessionFunction::Wasm(oid)
                | SessionFunction::UserComparison {
                    procedure: oid,
                    operator: None,
                },
            arguments,
            ..
        } => {
            let name = access.resolver().ok()?.function_label(*oid).ok()?;
            let args = arguments
                .iter()
                .map(|v| child(v))
                .collect::<Option<Vec<_>>>()?;
            (args.iter().map(String::len).sum::<usize>() <= 8192)
                .then(|| format!("{name}({})", args.join(", ")))
        }
        Expr::SessionCall {
            function,
            arguments,
            ..
        } if function.returns_set() => {
            use SessionFunction::*;
            let name = match function {
                GenerateSeries | NumericSeries | TimestampSeries { .. } => "generate_series",
                ExpandArray(_) => "information_schema._pg_expandarray",
                Unnest(_) => "unnest",
                GenerateSubscripts(_) => "generate_subscripts",
                JsonEach => "json_each",
                JsonEachText => "json_each_text",
                JsonbEach => "jsonb_each",
                JsonbEachText => "jsonb_each_text",
                JsonArrayElements => "json_array_elements",
                JsonArrayElementsText => "json_array_elements_text",
                JsonbArrayElements => "jsonb_array_elements",
                JsonbArrayElementsText => "jsonb_array_elements_text",
                JsonObjectKeys => "json_object_keys",
                JsonbObjectKeys => "jsonb_object_keys",
                RegexpMatches => "regexp_matches",
                RegexpSplitTable => "regexp_split_to_table",
                StringToTable => "string_to_table",
                AclExplode => "aclexplode",
                AclContains => "aclcontains",
                ShowAllSettings => "pg_show_all_settings",
                TimeZoneNames => "pg_timezone_names",
                OptionsToTable => "pg_options_to_table",
                PartitionTree => "pg_partition_tree",
                PartitionAncestors => "pg_partition_ancestors",
                Keywords => "pg_get_keywords",
                AvailableExtensions => "pg_available_extensions",
                _ => return None,
            };
            let args = arguments
                .iter()
                .map(|v| child(v))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("{name}({})", args.join(", ")))
        }
        Expr::In {
            input,
            members,
            all,
            ..
        } => {
            let op = if *all { "NOT IN" } else { "IN" };
            let members = members
                .iter()
                .map(|e| child(e))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("({} {op} ({}))", child(input)?, members.join(", ")))
        }
        Expr::MinMax {
            inputs, greatest, ..
        } => {
            let function = if *greatest { "GREATEST" } else { "LEAST" };
            let args = inputs
                .iter()
                .map(|e| child(e))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("{function}({})", args.join(", ")))
        }
        Expr::FirstNonNull { inputs, .. } => {
            let args = inputs
                .iter()
                .map(|v| child(v))
                .collect::<Option<Vec<_>>>()?;
            (args.iter().map(String::len).sum::<usize>() <= 8192)
                .then(|| format!("COALESCE({})", args.join(", ")))
        }
        Expr::Truth(input) => child(input),
        Expr::IsNull(input) => Some(format!("({} IS NULL)", child(input)?)),
        Expr::IsNotNull(input) => {
            // NullExtend uses the hidden heap locator. A matched row
            // containing only NULL fields is still a non-null composite.
            if let Expr::Input(slot) = input.kind() {
                if let Some(Label::Presence(alias)) = slots.get(slot.0)? {
                    return Some(format!("({alias}.* IS DISTINCT FROM NULL)"));
                }
            }
            Some(format!("({} IS NOT NULL)", child(input)?))
        }
        Expr::NativeCompare(op, _, l, r) => {
            use sql_types::postgres::Comparison;
            // The evaluator compares anonymous rows field by field.
            // Named composites instead use their catalog comparison.
            if let (Expr::Record { inputs: a, .. }, Expr::Record { inputs: b, .. }) =
                (l.kind(), r.kind())
            {
                if l.result_type().record_fields().is_none()
                    || r.result_type().record_fields().is_none()
                    || a.len() != b.len()
                    || a.is_empty()
                {
                    return binary(l, op.symbol(), r);
                }
                let left = a.iter().map(|e| child(e)).collect::<Option<Vec<_>>>()?;
                let right = b.iter().map(|e| child(e)).collect::<Option<Vec<_>>>()?;
                if left.iter().chain(&right).map(String::len).sum::<usize>() > 8192 {
                    return None;
                }
                let op_text = op.symbol();
                if matches!(op, Comparison::Eq | Comparison::Ne) {
                    let join = if *op == Comparison::Eq {
                        " AND "
                    } else {
                        " OR "
                    };
                    let terms = left
                        .iter()
                        .zip(&right)
                        .map(|(x, y)| format!("({x} {op_text} {y})"))
                        .collect::<Vec<_>>();
                    return Some(format!("({})", terms.join(join)));
                }
                return Some(format!(
                    "(ROW({}) {op_text} ROW({}))",
                    left.join(", "),
                    right.join(", ")
                ));
            }
            binary(l, op.symbol(), r)
        }
        Expr::Call {
            function,
            arguments,
            ..
        } => {
            if let Some(op) = OPERATORS
                .iter()
                .find(|op| op.procedure.oid == function.oid())
            {
                let symbol = op.name.symbol();
                return match arguments.as_ref() {
                    [l, r] => binary(l, symbol, r),
                    [v] => Some(format!("({symbol} {})", child(v)?)),
                    _ => None,
                };
            }
            if let [value] = arguments.as_ref() {
                let target = expr.result_type().oid();
                if value.result_type().is_signed_integer()
                    && sql_types::postgres::routines::builtin_cast_function(
                        value.result_type().oid(),
                        target,
                    ) == Some(function.oid())
                {
                    if let Expr::Constant(v) = value.kind() {
                        return Some(format!(
                            "'{}'::{}",
                            v.as_i64().ok()??,
                            target.display_name()
                        ));
                    }
                    return Some(format!("({})::{}", child(value)?, target.display_name()));
                }
            }
            let signature = procedure::signature(function.oid())?;
            if matches!(
                function.oid(),
                procedure::CURRENT_USER | procedure::SESSION_USER | procedure::CURRENT_SCHEMA | procedure::CURRENT_DATE
            ) {
                return Some(signature.name().to_ascii_uppercase());
            }
            let args = arguments
                .iter()
                .map(|v| child(v))
                .collect::<Option<Vec<_>>>()?;
            (args.iter().map(String::len).sum::<usize>() <= 8192)
                .then(|| format!("{}({})", signature.name(), args.join(", ")))
        }
        _ => None,
    }
}
