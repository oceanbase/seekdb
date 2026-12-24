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

//! Range I/O goes through the ordinary subtype converters. The printable value
//! preserves numeric scale; comparisons must use the underlying number instead.
mod operators;
use super::cast::{input_value, range_error, render};
use crate::call::postgres_utf8;
use crate::{FunctionContext, FunctionError as Error};
pub(crate) use operators::range_op;
pub use operators::RangeProbe;
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{
        range::{parse_multirange, parse_range, LiteralError, Range},
        Date,
    },
    Oid,
};
use std::{
    cmp::Ordering,
    fmt,
    ops::Bound::{self, Excluded, Included, Unbounded},
};
use values::ScalarValue;

type Result<T> = std::result::Result<T, Error>;
fn malformed(e: LiteralError<'_>) -> Error {
    let kind = if e.multi { "multirange" } else { "range" };
    let mut d = Diagnostic::error(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("malformed {kind} literal: \"{}\"", e.literal),
    );
    d.detail = Some(e.detail.into());
    Error::Function(Box::new(d))
}

// A range has one declared subtype. Retain typed values independently
// of their display text, including numeric scale and array dimensions.
#[derive(Clone, Debug)]
enum Key {
    Signed(i64),
    Scalar(Oid, ScalarValue),
    Record(Vec<Field>),
}

// PostgreSQL record_cmp orders null fields after non-null fields.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Value(Endpoint),
    Null,
}
#[derive(Clone, Debug)]
struct Endpoint {
    text: String,
    key: Key,
}
impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}
impl Ord for Endpoint {
    fn cmp(&self, rhs: &Self) -> Ordering {
        match (&self.key, &rhs.key) {
            (Key::Record(a), Key::Record(b)) => a.cmp(b),
            (Key::Signed(a), Key::Signed(b)) => a.cmp(b),
            (Key::Scalar(oid, a), Key::Scalar(other, b)) => {
                debug_assert_eq!(oid, other);
                let ty = oid.sql_type();
                a.view(&ty)
                    .map_err(Error::from)
                    .and_then(|left| compare_bound(left, b.view(&ty)?))
                    .expect("validated endpoints of the same subtype")
            }
            _ => unreachable!("range endpoints have the same subtype"),
        }
    }
}
impl PartialOrd for Endpoint {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}
impl Eq for Endpoint {}
impl PartialEq for Endpoint {
    fn eq(&self, rhs: &Self) -> bool {
        self.cmp(rhs).is_eq()
    }
}

fn compare_bound(
    a: values::ScalarValueView<'_>,
    b: values::ScalarValueView<'_>,
) -> Result<Ordering> {
    if let Some(order) = super::comparison::compare_postgres(a, b)? {
        return Ok(order);
    }
    Ok(a.compare(b)?)
}

fn endpoint(
    context: Option<&FunctionContext<'_>>,
    subtype: Oid,
    input: String,
) -> Result<Endpoint> {
    // Canonical integer bounds occur in every row of an integer range scan.
    // Keep the subtype input function for alternate bases and invalid values.
    if matches!(subtype, Oid::INT4 | Oid::INT8) {
        if let Ok(n) = input.parse::<i64>() {
            if subtype == Oid::INT8 || i32::try_from(n).is_ok() {
                return Ok(Endpoint {
                    text: n.to_string(),
                    key: Key::Signed(n),
                });
            }
        }
    }
    if !subtype.is_builtin() {
        let services = context.ok_or(Error::MissingInput)?.services;
        let fields = services.composite_types(subtype)?;
        let values = values::record::parse(input.as_bytes())?;
        if values.len() != fields.len() {
            return Err(Error::TypeMismatch);
        }
        let key = values
            .into_iter()
            .zip(fields)
            .map(|(raw, ty)| {
                let Some(bytes) = raw else {
                    return Ok(Field::Null);
                };
                let s = postgres_utf8(&bytes)?.to_owned();
                endpoint(context, ty.base_type().oid(), s).map(Field::Value)
            })
            .collect::<Result<_>>()?;
        return Ok(Endpoint {
            text: input,
            key: Key::Record(key),
        });
    }
    let ty = subtype.sql_type();
    let value = input_value(context, input, &ty)?;
    // Persist ISO/UTC. Apply DateStyle and TimeZone once, on output.
    let text = render(None, value.view(&ty)?, subtype)?;
    let key = match subtype {
        Oid::INT4 | Oid::INT8 | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            Key::Signed(value.as_i64()?.ok_or(Error::TypeMismatch)?)
        }
        _ => {
            // Range<T> requires total ordering. Validate the comparator here,
            // before a bound can participate in sorting or canonicalization.
            let bound = value.view(&ty)?;
            compare_bound(bound, bound)?;
            Key::Scalar(subtype, value)
        }
    };
    Ok(Endpoint { text, key })
}

pub fn construct_range(
    context: Option<&FunctionContext<'_>>,
    oid: Oid,
    subtype: Oid,
    args: &[ScalarValue],
) -> Result<ScalarValue> {
    let [lower, upper, flags @ ..] = args else {
        return Err(Error::InvalidProgram);
    };
    let flags = match flags {
        [] => "[)",
        [value] if value.is_null() => {
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range constructor flags argument must not be null",
            ))));
        }
        [value] => postgres_utf8(value.as_bytes()?.ok_or(Error::InvalidText)?)?,
        _ => return Err(Error::InvalidProgram),
    };
    let [left @ (b'[' | b'('), right @ (b']' | b')')] = *flags.as_bytes() else {
        let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid range bound flags");
        error.hint = Some(r#"Valid values are "[]", "[)", "(]", and "()"."#.into());
        return Err(Error::Function(Box::new(error)));
    };
    let endpoint = |value: &ScalarValue, inclusive: bool| -> Result<_> {
        if value.is_null() {
            return Ok(Bound::Unbounded);
        }
        let text = if subtype.is_builtin() {
            super::cast::postgres_text(value, subtype)?
        } else {
            postgres_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)?.to_owned()
        };
        Ok(if inclusive {
            Bound::Included(text)
        } else {
            Bound::Excluded(text)
        })
    };
    let span = Range::Span {
        lower: endpoint(lower, left == b'[')?,
        upper: endpoint(upper, right == b']')?,
    };
    Ok(super::cast::text(
        typed(context, oid, subtype, span)?.to_string(),
    ))
}

fn canonical_bound(
    _context: Option<&FunctionContext<'_>>,
    oid: Oid,
    lower: bool,
    b: &mut Bound<Endpoint>,
) -> Result<()> {
    let v = match b {
        Excluded(x) if lower => x,
        Included(x) if !lower => x,
        _ => return Ok(()),
    };
    let Key::Signed(n) = v.key else { return Ok(()) };
    let (subtype, successor) = match oid {
        Oid::INT4_RANGE => (
            Oid::INT4,
            ScalarValue::integer(i32::try_from(n + 1).map_err(|_| range_error("integer"))?),
        ),
        Oid::INT8_RANGE => (
            Oid::INT8,
            ScalarValue::bigint(n.checked_add(1).ok_or_else(|| range_error("bigint"))?),
        ),
        Oid::DATE_RANGE => {
            let n = i32::try_from(n).map_err(|_| Error::TypeMismatch)?;
            if matches!(n, i32::MAX | i32::MIN) {
                return Ok(());
            }
            Date::from_days(n + 1).ok_or_else(|| {
                Error::Function(Box::new(Diagnostic::error(
                    SqlState::DATETIME_FIELD_OVERFLOW,
                    "date out of range",
                )))
            })?;
            (Oid::DATE, ScalarValue::bigint(i64::from(n) + 1))
        }
        _ => return Ok(()),
    };
    let text = render(None, successor.view(&subtype.sql_type())?, subtype)?;
    let next = Endpoint {
        text,
        key: Key::Signed(n + 1),
    };
    *b = if lower {
        Included(next)
    } else {
        Excluded(next)
    };
    Ok(())
}

fn typed(
    context: Option<&FunctionContext<'_>>,
    oid: Oid,
    subtype: Oid,
    span: Range<String>,
) -> Result<Range<Endpoint>> {
    let Range::Span { lower, upper } = span else {
        return Ok(Range::Empty);
    };
    let convert = |b| match b {
        Included(raw) => endpoint(context, subtype, raw).map(Included),
        Excluded(raw) => endpoint(context, subtype, raw).map(Excluded),
        Unbounded => Ok(Unbounded),
    };
    let mut lower = convert(lower)?;
    let mut upper = convert(upper)?;
    if let (Included(a) | Excluded(a), Included(b) | Excluded(b)) = (&lower, &upper) {
        if a > b {
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range lower bound must be less than or equal to range upper bound",
            ))));
        }
        if a == b && !matches!((&lower, &upper), (Included(_), Included(_))) {
            return Ok(Range::Empty);
        }
    }
    canonical_bound(context, oid, true, &mut lower)?;
    canonical_bound(context, oid, false, &mut upper)?;
    if matches!((&lower,&upper),(Included(a),Excluded(b)) if a==b) {
        return Ok(Range::Empty);
    }
    Ok(Range::Span { lower, upper })
}

fn list(values: &[Range<Endpoint>]) -> String {
    format!(
        "{{{}}}",
        values
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
}

pub fn range_input(
    context: Option<&FunctionContext<'_>>,
    oid: Oid,
    subtype: Oid,
    multi: bool,
    input: &str,
) -> Result<String> {
    let convert = |span| typed(context, oid, subtype, span);
    if multi {
        let spans = parse_multirange(input)
            .map_err(malformed)?
            .into_iter()
            .map(convert)
            .collect::<Result<_>>()?;
        Ok(list(&Range::normalize(spans)))
    } else {
        Ok(convert(parse_range(input).map_err(malformed)?)?.to_string())
    }
}

// Resolve user-defined subtypes in the current execution snapshot. Never
// retain a catalog handle or session in a prepared aggregate.
fn base_subtype(context: Option<&FunctionContext<'_>>, subtype: Oid) -> Result<Oid> {
    if subtype.is_builtin() {
        return Ok(subtype);
    }
    context.ok_or(Error::MissingInput)?.services.range_base_type(subtype)
}

fn stored(
    context: Option<&FunctionContext<'_>>,
    oid: Oid,
    subtype: Oid,
    multi: bool,
    input: &str,
) -> Result<Vec<Range<Endpoint>>> {
    if !subtype.is_builtin() && context.is_none() {
        return Err(Error::TypeMismatch);
    }
    let spans = if multi {
        parse_multirange(input).map_err(malformed)?
    } else {
        vec![parse_range(input).map_err(malformed)?]
    };
    spans
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|r| typed(context, oid, subtype, r))
        .collect()
}

pub(super) fn range_compare(
    ty: &sql_types::SqlType,
    left: &[u8],
    right: &[u8],
) -> Result<Ordering> {
    let oid = ty.oid();
    let family = oid.range_family();
    let subtype = family
        .map(|f| f.subtype)
        .or_else(|| ty.range_subtype())
        .ok_or(Error::TypeMismatch)?;
    let spans = |raw: &[u8]| {
        stored(
            None,
            family.map_or(oid, |f| f.range),
            subtype,
            oid.is_multirange() || raw.first() == Some(&b'{'),
            postgres_utf8(raw)?,
        )
    };
    Ok(spans(left)?.cmp(&spans(right)?))
}

/// PostgreSQL range_minus_multi emits each residual span. Its multirange
/// counterpart emits at most one nonempty multirange.
pub fn range_rows(ty: &sql_types::SqlType, args: &[ScalarValue]) -> Result<crate::SetRows> {
    let rows = |items: Vec<String>| -> crate::SetRows {
        Box::new(items.into_iter().map(|s| Ok(vec![super::cast::text(s)])))
    };
    if args.iter().any(ScalarValue::is_null) {
        return Ok(rows(Vec::new()));
    }
    let raw = |i: usize| postgres_utf8(args[i].as_bytes()?.ok_or(Error::TypeMismatch)?);
    let input = raw(0)?;
    if args.len() == 1 {
        let spans = parse_multirange(input).map_err(malformed)?;
        return Ok(rows(spans.into_iter().map(|r| r.to_string()).collect()));
    }
    let multi = input.starts_with('{');
    let oid = ty.oid().range_family().map_or(ty.oid(), |f| f.range);
    let subtype = oid
        .range_family()
        .map(|f| f.subtype)
        .or_else(|| ty.range_subtype())
        .ok_or(Error::TypeMismatch)?;
    let a = stored(None, oid, subtype, multi, input)?;
    let b = stored(None, oid, subtype, multi, raw(1)?)?;
    let pieces = b.iter().fold(a, |v, cut| {
        v.iter().flat_map(|r| r.subtract(cut)).collect::<Vec<_>>()
    });
    Ok(rows(if multi && !pieces.is_empty() {
        vec![list(&pieces)]
    } else {
        pieces.iter().map(ToString::to_string).collect()
    }))
}

/// Union accumulates spans for one final sort. Intersection only retains the
/// running result. None distinguishes no non-null input from an empty range.
#[derive(Clone, Debug)]
pub struct Accumulator {
    oid: Oid,
    subtype: Oid,
    multi: bool,
    intersection: bool,
    spans: Option<Vec<Range<Endpoint>>>,
    bytes: usize,
}

impl Accumulator {
    pub(super) fn new(transition: Oid, ty: &sql_types::SqlType) -> Option<Self> {
        use sql_types::postgres::builtins::procedure::*;
        let (multi, intersection) = match transition {
            RANGE_AGG_TRANSFN => (false, false),
            MULTIRANGE_AGG_TRANSFN => (true, false),
            RANGE_INTERSECT_AGG_TRANSFN => (false, true),
            MULTIRANGE_INTERSECT_AGG_TRANSFN => (true, true),
            _ => return None,
        };
        let oid = ty.oid().range_family().map_or(ty.oid(), |f| f.range);
        let subtype = oid
            .range_family()
            .map(|f| f.subtype)
            .or_else(|| ty.range_subtype())?;
        Some(Self {
            oid,
            subtype,
            multi,
            intersection,
            spans: None,
            bytes: 0,
        })
    }
    pub(super) fn push(
        &mut self,
        value: &ScalarValue,
        context: Option<&FunctionContext<'_>>,
    ) -> Result<()> {
        let raw = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let subtype = base_subtype(context, self.subtype)?;
        let spans = stored(context, self.oid, subtype, self.multi, postgres_utf8(raw)?)?;
        if let Some(current) = &mut self.spans {
            if self.intersection {
                *current = operators::intersections(current, &spans);
                self.bytes = current.iter().map(|r| r.to_string().len()).sum();
                return Ok(());
            }
            current.extend(spans);
        } else {
            self.spans = Some(spans)
        }
        self.bytes += raw.len();
        Ok(())
    }
    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.bytes
            + self
                .spans
                .as_ref()
                .map_or(0, |v| v.capacity() * std::mem::size_of::<Range<Endpoint>>())
    }
    pub(super) fn finish(self) -> Result<ScalarValue> {
        let Some(spans) = self.spans else {
            return Ok(ScalarValue::NULL);
        };
        let text = if !self.intersection {
            list(&Range::normalize(spans))
        } else if self.multi {
            list(&spans)
        } else {
            spans.first().unwrap_or(&Range::Empty).to_string()
        };
        Ok(super::cast::text(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discrete_successor_respects_bounds() {
        let int = |s| range_input(None, Oid::INT4_RANGE, Oid::INT4, false, s);
        assert_eq!(int("(3,4)").unwrap(), "empty");
        assert_eq!(int("(3,5]").unwrap(), "[4,6)");
        assert!(int("[0,2147483647]").is_err());
        assert_eq!(
            range_input(
                None,
                Oid::DATE_RANGE,
                Oid::DATE,
                false,
                "[2000-02-28,2000-02-28]"
            )
            .unwrap(),
            "[2000-02-28,2000-02-29)"
        );
    }
    #[test]
    fn range_probe_honors_empty_null_and_inclusive_bounds() {
        use sql_types::postgres::builtins::procedure::{RANGE_ADJACENT, RANGE_CONTAINED_BY};
        let range = |literal: &str| {
            ScalarValue::from_bytes(&Oid::INT4_RANGE.sql_type(), literal.as_bytes()).unwrap()
        };
        let adjacent = RangeProbe::new(RANGE_ADJACENT, Oid::INT4_RANGE, &range("[7,10)")).unwrap();
        assert!(adjacent.matches(&range("[3,7)")).unwrap());
        assert!(adjacent.matches(&range("[10,)")).unwrap());
        assert!(!adjacent.matches(&range("[3,8)")).unwrap());
        assert!(!adjacent.matches(&range("empty")).unwrap());
        assert!(!adjacent.matches(&ScalarValue::NULL).unwrap());
        let within = RangeProbe::new(RANGE_CONTAINED_BY, Oid::INT4_RANGE, &range("[1,5)")).unwrap();
        assert!(within.matches(&range("empty")).unwrap());
        assert!(!within.matches(&range("[1,5]")).unwrap());
    }

    #[test]
    fn multirange_probe_does_not_fill_gaps_between_spans() {
        use sql_types::postgres::builtins::procedure::MULTIRANGE_OVERLAPS_MULTIRANGE;
        let ty = Oid::INT4_MULTIRANGE;
        let value = |s: &str| ScalarValue::from_bytes(&ty.sql_type(), s.as_bytes()).unwrap();
        let probe = RangeProbe::new(MULTIRANGE_OVERLAPS_MULTIRANGE, ty, &value("{[1,3),[8,10)}")).unwrap();
        assert!(probe.matches(&value("{[5,9)}")).unwrap());
        assert!(!probe.matches(&value("{[3,8)}")).unwrap());
        assert!(!probe.matches(&value("{}")).unwrap());
        assert!(!probe.matches(&ScalarValue::NULL).unwrap());
    }

    #[test]
    fn array_bounds_use_element_order_and_dimensions() {
        let array = |s| range_input(None, Oid(20000), Oid::INT4_ARRAY, false, s);
        assert_eq!(array("[{2},{10})").unwrap(), "[{2},{10})");
        assert!(array("[{10},{2})").is_err());
        assert_eq!(array("[{2},{2})").unwrap(), "empty");
        assert!(array(r#"["{2,3}","{2,NULL}")"#).is_ok());
        assert!(array(r#"["[0:0]={2}",{2})"#).is_ok());
        // These use the subtype comparator even without an index key encoder.
        assert!(range_input(None, Oid(20001), Oid::BOOL_ARRAY, false, "[{f},{t})").is_ok());
        assert!(range_input(None, Oid(20001), Oid::BOOL_ARRAY, false, "[{t},{f})").is_err());
    }

    #[test]
    fn subtype_order_is_preserved_through_nested_bounds() {
        for (ty, low, high) in [
            (Oid::JSONB, "2", "10"),
            (Oid::INT4_RANGE, "[2,3)", "[10,11)"),
            (Oid::INT4_RANGE_ARRAY, r#"{"[2,3)"}"#, r#"{"[10,11)"}"#),
        ] {
            let a = endpoint(None, ty, low.into()).unwrap();
            let b = endpoint(None, ty, high.into()).unwrap();
            assert!(a < b, "{ty:?}");
            assert!(b > a, "{ty:?}");
        }
    }

    #[test]
    fn composite_range_aggregates_use_the_statement_descriptor() {
        use sql_types::postgres::builtins::procedure::{RANGE_AGG_TRANSFN, RANGE_INTERSECT_AGG_TRANSFN};
        use sql_types::SqlType;

        const PAIR: Oid = Oid(20001);
        struct Catalog;
        impl crate::ExecutionServices for Catalog {
            fn composite_types(&self, oid: Oid) -> Result<Vec<SqlType>> {
                assert_eq!(oid, PAIR);
                Ok(vec![Oid::INT4.sql_type(), Oid::INT4.sql_type()])
            }
            fn creation_namespace(&self) -> Result<Option<&str>> {
                unreachable!()
            }
            fn client_is_blocked_by(&self, _: u32, _: &[u32]) -> Result<bool> {
                unreachable!()
            }
            fn procedure_label(&self, _: Oid) -> Result<std::borrow::Cow<'_, str>> {
                unreachable!()
            }
        }

        let ty = SqlType::range(Oid(20002), PAIR).unwrap();
        crate::with_standalone_context(|ctx| {
            let context = FunctionContext { services: &Catalog, ..ctx };
            for (transition, expected) in [
                (RANGE_AGG_TRANSFN, r#"{["(1,2)","(3,4)")}"#),
                (RANGE_INTERSECT_AGG_TRANSFN, r#"["(1,10)","(2,1)")"#),
            ] {
                let mut state = Accumulator::new(transition, &ty).unwrap();
                // The second attribute must compare numerically, not lexicographically.
                for raw in [r#"["(1,10)","(3,4)")"#, r#"["(1,2)","(2,1)")"#] {
                    let value = crate::builtins::cast::text(raw.to_owned());
                    state.push(&value, Some(&context)).unwrap();
                }
                let result = state.finish().unwrap();
                assert_eq!(result.as_bytes().unwrap(), Some(expected.as_bytes()));
            }
        });
    }

    #[test]
    fn numeric_order_is_independent_of_text_order() {
        assert_eq!(
            range_input(
                None,
                Oid::NUM_RANGE,
                Oid::NUMERIC,
                true,
                "{[10,12),[2.00,10.0),empty}"
            )
            .unwrap(),
            "{[2.00,12)}"
        );
    }
}
