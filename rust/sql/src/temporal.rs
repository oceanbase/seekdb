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

use sql_types::postgres::time::Abbreviation;
use binding::{TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue};

pub(crate) use sql_types::postgres::DateOrder;

struct LiteralConverter(DateOrder, bool);

#[derive(Clone)]
pub(crate) struct Input {
    order: DateOrder,
    clock: StatementClock,
    transaction: i64,
}

pub(super) fn converter(order: DateOrder, history: bool) -> &'static dyn TemporalConverter {
    let variants = match order {
        DateOrder::Dmy => &[LiteralConverter(DateOrder::Dmy, false), LiteralConverter(DateOrder::Dmy, true)],
        DateOrder::Mdy => &[LiteralConverter(DateOrder::Mdy, false), LiteralConverter(DateOrder::Mdy, true)],
        DateOrder::Ymd => &[LiteralConverter(DateOrder::Ymd, false), LiteralConverter(DateOrder::Ymd, true)],
    };
    &variants[usize::from(history)]
}

impl LiteralConverter {
    fn date(&self, text: &str) -> Option<chrono::NaiveDate> {
        let format = match (text.find(['-', '/', '.'])?, self.0) {
            (4, _) | (_, DateOrder::Ymd) => "%Y-%m-%d",
            (_, DateOrder::Mdy) => "%m-%d-%Y",
            (_, DateOrder::Dmy) => "%d-%m-%Y",
        };
        chrono::NaiveDate::parse_from_str(&text.replace(['/', '.'], "-"), format).ok()
    }
}

impl TemporalConverter for LiteralConverter {
    fn has_zone_history(&self) -> bool { self.1 }

    fn date_order(&self) -> DateOrder {
        self.0
    }

    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        if kind == TemporalKind::DateTime {
            if let Some(value) = values::Temporal::parse_timestamp_infinity(text) {
                return Ok(TemporalValue::Valid { value, scale: 0 });
            }
        }
        let text = std::str::from_utf8(text).map_err(|_| TemporalConversionError::Invalid)?;
        if text.trim().eq_ignore_ascii_case("epoch") {
            let value = if kind == TemporalKind::DateTime { -sql_types::postgres::timestamp::UNIX_OFFSET } else { 0 };
            return Ok(TemporalValue::Valid { value, scale: 0 });
        }
        let (date, clock) = text
            .split_once(' ')
            .map_or((text, None), |(date, time)| (date, Some(time)));
        let Some(date) = self.date(date) else {
            return Ok(TemporalValue::Invalid);
        };
        let (value, scale) = match (kind, clock) {
            (TemporalKind::Date, None) => (
                date.signed_duration_since(chrono::DateTime::UNIX_EPOCH.date_naive())
                    .num_days(),
                0,
            ),
            (TemporalKind::DateTime, clock) => {
                let clock = clock.unwrap_or("00:00:00");
                let time = chrono::NaiveTime::parse_from_str(clock, "%H:%M:%S%.f")
                    .map_err(|_| TemporalConversionError::Invalid)?;
                let digits = clock
                    .split_once('.')
                    .map_or(0, |(_, fraction)| fraction.len().min(6));
                (
                    date.and_time(time).and_utc().timestamp_micros() - sql_types::postgres::timestamp::UNIX_OFFSET,
                    digits as i16,
                )
            }
            _ => return Err(TemporalConversionError::Invalid),
        };
        Ok(TemporalValue::Valid { value, scale })
    }
}

/// A statement keeps its setting even if the session is subsequently changed.
#[derive(Clone)]
pub struct StatementClock(pub(super) variables::TimeZone);

impl StatementClock {
    pub const UTC: Self = Self(variables::TimeZone::Utc);
}

impl values::TimestampTimeZone for StatementClock {
    fn abbreviation_at_utc(&self, seconds: i64) -> Option<String> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.abbreviation_at_utc(seconds),
            _ => self.0.wall_clock_zone(seconds).map(|(_, label)| label),
        }
    }

    fn abbreviation_offset_at_utc(&self, name: &str, at: i64) -> Option<Abbreviation> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.abbreviation_offset_at_utc(name, at),
            _ if self.abbreviation_at_utc(at)?.eq_ignore_ascii_case(name) => self.offset_at_utc(at).ok().map(Abbreviation::Standard),
            _ => None,
        }
    }

    fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.offset_at_utc(seconds),
            variables::TimeZone::Fixed { east, .. } => Ok(*east),
            variables::TimeZone::Utc | variables::TimeZone::Gmt => Ok(0),
        }
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, values::Error> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.offset_at_local(seconds),
            _ => self.offset_at_utc(seconds),
        }
    }
}

impl Input {
    pub(crate) fn new(settings: &variables::SessionSettings, transaction: i64) -> Self {
        use variables::{Key, Value};
        let Some(Value::TimeZone(zone)) = settings.get(Key::TimeZone) else { unreachable!() };
        let Some(Value::Text(style)) = settings.get(Key::DateStyle) else { unreachable!() };
        Self { order: DateOrder::from_style(style), clock: StatementClock(zone.clone()), transaction }
    }

    pub(crate) fn parse(&self, text: &str, target: &sql_types::SqlType)
        -> Result<values::ScalarValue, sql_function::FunctionError>
    {
        sql_function::with_input_context(self.order, &self.clock, Some(self.transaction), |ctx|
            sql_function::conversion::input_value(Some(&ctx), text.to_owned(), target))
    }

    pub(crate) fn binding<'a>(&'a self, settings: crate::CompileSettings, schema: &'a [u8]) -> binding::BindingContext<'a> {
        let mut context = settings.binding(schema, false);
        context.temporal_converter = Some(self);
        context
    }
}

impl TemporalConverter for Input {
    fn has_zone_history(&self) -> bool { matches!(self.clock.0, variables::TimeZone::Named { .. }) }
    fn date_order(&self) -> DateOrder { self.order }
    fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError> {
        converter(self.order, self.has_zone_history()).convert(kind, text)
    }

    fn input(&self, text: &str, target: &sql_types::SqlType)
        -> error::Result<Option<Box<[u8]>>>
    {
        use sql_types::Oid;
        let oid = target.oid();
        if !oid.is_builtin() {
            // Keep the declared range OID: a custom date range need not canonicalize its bounds.
            let Some(sql_types::postgres::range::RangeOrder::Scalar(base)) = target.range_order() else {
                return Ok(None);
            };
            if !base.is_calendar_scalar() { return Ok(None); }
            let multirange_owner = target.multirange_owner();
            let value = sql_function::with_input_context(self.order, &self.clock, Some(self.transaction), |ctx|
                sql_function::range_input(Some(&ctx), multirange_owner.unwrap_or(oid), base,
                    multirange_owner.is_some(), text)).map_err(physical_expr::Error::from)?;
            return Ok(Some(value.into_bytes().into_boxed_slice()));
        }
        let element = oid.array_element().unwrap_or(oid);
        if !element.is_calendar_scalar() && !element.is_calendar_range()
            && !matches!(element, Oid::TIME | Oid::TIME_WITH_TIME_ZONE)
        {
            return Ok(None);
        }
        let value = self.parse(text, target).map_err(physical_expr::Error::from)?;
        let bytes = if !oid.is_calendar_scalar() {
            value.as_bytes().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?.into()
        } else {
            value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?.to_le_bytes().into()
        };
        Ok(Some(bytes))
    }
}
