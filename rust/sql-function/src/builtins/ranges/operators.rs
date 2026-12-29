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

//! Scalar pg_range operators. Represent a range by zero or one spans so that
//! predicates and set operations share one implementation with multiranges.
use super::*;
use crate::FunctionCall;
use sql_types::postgres::builtins::procedure::*;
type Span = Range<Endpoint>;
type Spans = Vec<Span>;

fn decode(call: &FunctionCall<'_>, i: usize, kind: Oid, order: &RangeOrder) -> Result<Spans> {
    let arg = call.argument_type(i)?.base_type().oid();
    let range = arg.range_family().map_or(arg, |f| f.range);
    if kind == Oid::ANYELEMENT {
        let x = endpoint(None, order, render(None, call.view(i)?, arg)?)?;
        return Ok(vec![Range::Span {
            lower: Included(x.clone()),
            upper: Included(x),
        }]);
    }
    stored(range, order, kind == Oid::ANY_MULTIRANGE, &call.text(i)?)
}

fn hull(spans: &[Span]) -> Span {
    match (spans.first(), spans.last()) {
        (Some(a), Some(b)) => a.hull(b),
        _ => Range::Empty,
    }
}
fn access(call: &FunctionCall<'_>, oid: Oid, a: &[Span]) -> Result<ScalarValue> {
    let span = hull(a);
    let bound = match &span {
        Range::Empty => None,
        Range::Span { lower, upper } => Some(
            if matches!(
                oid,
                LOWER_RANGE
                    | LOWER_MULTIRANGE
                    | RANGE_LOWER_INC
                    | MULTIRANGE_LOWER_INC
                    | RANGE_LOWER_INF
                    | MULTIRANGE_LOWER_INF
            ) {
                lower
            } else {
                upper
            },
        ),
    };
    let result = match oid {
        RANGE_MERGE_FROM_MULTIRANGE => return Ok(super::super::cast::text(span.to_string())),
        RANGE_EMPTY | MULTIRANGE_EMPTY => a.is_empty(),
        RANGE_LOWER_INC | RANGE_UPPER_INC | MULTIRANGE_LOWER_INC | MULTIRANGE_UPPER_INC => {
            matches!(bound, Some(Included(_)))
        }
        RANGE_LOWER_INF | RANGE_UPPER_INF | MULTIRANGE_LOWER_INF | MULTIRANGE_UPPER_INF => {
            matches!(bound, Some(Unbounded))
        }
        LOWER_RANGE | UPPER_RANGE | LOWER_MULTIRANGE | UPPER_MULTIRANGE => {
            return match bound {
                Some(Excluded(x) | Included(x)) => {
                    if call.return_type().is_composite() {
                        Ok(super::super::cast::text(x.text.clone()))
                    } else {
                        input_value(None, x.text.clone(), call.return_type().base_type())
                    }
                }
                _ => Ok(ScalarValue::NULL),
            }
        }
        _ => return Err(Error::InvalidProgram),
    };
    Ok(ScalarValue::boolean(result))
}

fn contains(a: &[Span], b: &[Span]) -> bool {
    let mut i = 0;
    for span in b {
        while i < a.len() && a[i].before(span) {
            i += 1
        }
        if i == a.len() || !a[i].contains(span) {
            return false;
        }
    }
    true
}
/// Unlike a btree strategy, a range strategy compares decoded bounds.
/// Normalize the constant only once while visiting the stored index keys.
pub struct RangeProbe {
    operator: Oid,
    ty: Oid,
    bound: Spans,
}

impl RangeProbe {
    pub fn supports(operator: Oid) -> bool {
        matches!(
            operator,
            RANGE_CONTAINS
                | RANGE_CONTAINED_BY
                | RANGE_EQ
                | RANGE_ADJACENT
                | RANGE_BEFORE
                | RANGE_AFTER
                | RANGE_OVERLEFT
                | RANGE_OVERRIGHT
                | RANGE_OVERLAPS
                | MULTIRANGE_EQ
                | MULTIRANGE_CONTAINS_MULTIRANGE
                | MULTIRANGE_CONTAINED_BY_MULTIRANGE
                | MULTIRANGE_OVERLAPS_MULTIRANGE
                | MULTIRANGE_BEFORE_MULTIRANGE
                | MULTIRANGE_AFTER_MULTIRANGE
                | MULTIRANGE_OVERLEFT_MULTIRANGE
                | MULTIRANGE_OVERRIGHT_MULTIRANGE
        )
    }

    pub fn new(operator: Oid, ty: Oid, value: &ScalarValue) -> Result<Self> {
        if !Self::supports(operator) || ty.range_family().is_none() {
            return Err(Error::InvalidProgram);
        }
        Ok(Self {
            operator,
            ty,
            bound: Self::decode(ty, value)?,
        })
    }

    fn decode(ty: Oid, value: &ScalarValue) -> Result<Spans> {
        let raw = postgres_utf8(value.as_bytes()?.ok_or(Error::InvalidText)?)?;
        let family = ty.range_family().ok_or(Error::TypeMismatch)?;
        stored(
            family.range,
            &family.subtype.into(),
            ty == family.multi,
            raw,
        )
    }

    pub fn matches(&self, field: &ScalarValue) -> Result<bool> {
        if field.is_null() {
            return Ok(false);
        }
        let spans = Self::decode(self.ty, field)?;
        Ok(predicate(self.operator, &spans, &self.bound)?.truth()? == values::Truth::True)
    }
}

fn predicate(oid: Oid, a: &[Span], b: &[Span]) -> Result<ScalarValue> {
    let result = match oid {
        RANGE_CMP | MULTIRANGE_CMP => return Ok(ScalarValue::integer(a.cmp(b) as i32)),
        RANGE_EQ | MULTIRANGE_EQ => a == b,
        RANGE_NE | MULTIRANGE_NE => a != b,
        RANGE_LT | MULTIRANGE_LT => a < b,
        RANGE_LE | MULTIRANGE_LE => a <= b,
        RANGE_GT | MULTIRANGE_GT => a > b,
        RANGE_GE | MULTIRANGE_GE => a >= b,
        RANGE_CONTAINS
        | RANGE_CONTAINS_ELEM
        | RANGE_CONTAINS_MULTIRANGE
        | MULTIRANGE_CONTAINS_ELEM
        | MULTIRANGE_CONTAINS_RANGE
        | MULTIRANGE_CONTAINS_MULTIRANGE => contains(a, b),
        RANGE_CONTAINED_BY
        | ELEM_CONTAINED_BY_RANGE
        | RANGE_CONTAINED_BY_MULTIRANGE
        | MULTIRANGE_CONTAINED_BY_RANGE
        | ELEM_CONTAINED_BY_MULTIRANGE
        | MULTIRANGE_CONTAINED_BY_MULTIRANGE => contains(b, a),
        RANGE_OVERLAPS
        | RANGE_OVERLAPS_MULTIRANGE
        | MULTIRANGE_OVERLAPS_RANGE
        | MULTIRANGE_OVERLAPS_MULTIRANGE => a.iter().any(|x| b.iter().any(|y| x.overlaps(y))),
        RANGE_BEFORE
        | RANGE_BEFORE_MULTIRANGE
        | MULTIRANGE_BEFORE_RANGE
        | MULTIRANGE_BEFORE_MULTIRANGE => hull(a).before(&hull(b)),
        RANGE_AFTER
        | RANGE_AFTER_MULTIRANGE
        | MULTIRANGE_AFTER_RANGE
        | MULTIRANGE_AFTER_MULTIRANGE => hull(b).before(&hull(a)),
        RANGE_OVERLEFT
        | RANGE_OVERLEFT_MULTIRANGE
        | MULTIRANGE_OVERLEFT_RANGE
        | MULTIRANGE_OVERLEFT_MULTIRANGE => hull(a).overleft(&hull(b)),
        RANGE_OVERRIGHT
        | RANGE_OVERRIGHT_MULTIRANGE
        | MULTIRANGE_OVERRIGHT_RANGE
        | MULTIRANGE_OVERRIGHT_MULTIRANGE => hull(a).overright(&hull(b)),
        RANGE_ADJACENT
        | RANGE_ADJACENT_MULTIRANGE
        | MULTIRANGE_ADJACENT_RANGE
        | MULTIRANGE_ADJACENT_MULTIRANGE => hull(a).adjacent(&hull(b)),
        _ => return Err(Error::InvalidProgram),
    };
    Ok(ScalarValue::boolean(result))
}

pub(super) fn intersections(a: &[Span], b: &[Span]) -> Spans {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let span = a[i].intersection(&b[j]);
        if !span.is_empty() {
            out.push(span)
        }
        if a[i].overleft(&b[j]) {
            i += 1
        } else {
            j += 1
        }
    }
    out
}

fn combine(oid: Oid, mut a: Spans, b: Spans) -> Result<ScalarValue> {
    let result = match oid {
        RANGE_MERGE => vec![hull(&a).hull(&hull(&b))],
        RANGE_UNION | MULTIRANGE_UNION => {
            a.extend(b);
            Range::normalize(a)
        }
        RANGE_MINUS | MULTIRANGE_MINUS => b
            .iter()
            .fold(a, |v, cut| v.iter().flat_map(|r| r.subtract(cut)).collect()),
        RANGE_INTERSECT | MULTIRANGE_INTERSECT => intersections(&a, &b),
        _ => return Err(Error::InvalidProgram),
    };
    if matches!(
        oid,
        MULTIRANGE_MINUS | MULTIRANGE_INTERSECT | MULTIRANGE_UNION
    ) {
        return Ok(super::super::cast::text(list(&result)));
    }
    if result.len() > 1 {
        let op = if oid == RANGE_MINUS {
            "difference"
        } else {
            "union"
        };
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::DATA_EXCEPTION,
            format!("result of range {op} would not be contiguous"),
        ))));
    }
    Ok(super::super::cast::text(hull(&result).to_string()))
}

fn construct(call: &FunctionCall<'_>) -> Result<ScalarValue> {
    let family = call
        .return_type()
        .oid()
        .range_family()
        .ok_or(Error::TypeMismatch)?;
    // FunctionInfo expands VARIADIC arrays before dispatch.
    let mut spans = Vec::with_capacity(call.arguments().len());
    for (i, member) in call.arguments().iter().enumerate() {
        if member.is_null() {
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "multirange values cannot contain null members",
            ))));
        }
        spans.extend(stored(
            family.range,
            &family.subtype.into(),
            false,
            &call.text(i)?,
        )?);
    }
    Ok(super::super::cast::text(list(&Range::normalize(spans))))
}

pub(crate) fn range_op(call: &FunctionCall<'_>) -> Result<ScalarValue> {
    let oid = call.info.oid();
    let def = signature(oid).ok_or(Error::InvalidProgram)?;
    if def.result.is_range() {
        let family = def.result.range_family().ok_or(Error::TypeMismatch)?;
        return super::construct_range(family.range, family.subtype, call.arguments());
    }
    if def.result.is_multirange() || oid == MULTIRANGE_FROM_RANGE {
        return construct(call);
    }
    let args = def.args();
    let pos = usize::from(args[0] == Oid::ANYELEMENT);
    let ty = call.argument_type(pos)?.base_type();
    let order = ty.range_order().ok_or(Error::TypeMismatch)?;
    let a = decode(call, 0, args[0], &order)?;
    if args.len() == 1 {
        return access(call, oid, &a);
    }
    let b = decode(call, 1, args[1], &order)?;
    if matches!(def.result, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE) {
        combine(oid, a, b)
    } else {
        predicate(oid, &a, &b)
    }
}
