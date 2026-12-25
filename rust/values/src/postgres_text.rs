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

//! PostgreSQL scalar output shared by stored catalog values and SQL casts.
//! Session-dependent name resolution and interval formatting stay with the caller.

use crate::{Error, ScalarValueView, Temporal, TimestampTimeZone};
use charset::TextCollation;
use sql_types::{
    postgres::{integer, DateStyle, DateValue},
    Oid,
};

#[derive(Debug)]
pub enum OutputError {
    Value(Error),
    InvalidText,
    StringTooLong,
}

impl From<Error> for OutputError {
    fn from(error: Error) -> Self {
        Self::Value(error)
    }
}

pub fn append_text(
    result: &mut String,
    bytes: &[u8],
    collation: TextCollation,
    source: Oid,
) -> Result<(), OutputError> {
    if source == Oid::CHAR {
        let [byte] = bytes else {
            return Err(Error::TypeMismatch.into());
        };
        crate::write_postgres_char(result, *byte).expect("writing to a String cannot fail");
    } else {
        let text = collation.charset().decode(bytes).map_err(|err| match err {
            charset::EncodingError::Capacity => OutputError::StringTooLong,
            _ => OutputError::InvalidText,
        })?;
        result.push_str(&text);
    }
    Ok(())
}

/// In escape output every nonprintable byte is octal. This differs from
/// encode(..., 'escape'), which preserves ASCII control bytes except NUL.
pub fn bytea_output(bytes: &[u8], escape: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if escape {
        for &byte in bytes {
            match byte {
                b'\\' => out.push_str(r"\\"),
                32..=126 => out.push(char::from(byte)),
                _ => write!(out, "\\{byte:03o}").unwrap(),
            }
        }
    } else {
        out.reserve(2 + 2 * bytes.len());
        out.push_str(r"\x");
        for byte in bytes {
            write!(out, "{byte:02x}").unwrap();
        }
    }
    out
}

pub fn zone_at(zone: &dyn TimestampTimeZone, seconds: i64) -> Option<(i32, String)> {
    Some((zone.offset_at_utc(seconds).ok()?, zone.abbreviation_at_utc(seconds).unwrap_or_default()))
}

pub fn timestamp_output(
    micros: i64, zoned: bool, style: DateStyle, zone_at: impl FnOnce(i64) -> Option<(i32, String)>,
) -> Option<String> {
    if let Some(text) = Temporal::timestamp_infinity(micros) {
        return Some(text.into());
    }
    let zone = if zoned { Some(zone_at(sql_types::postgres::timestamp::unix_seconds(micros))?) } else { None };
    style.timestamp(micros, zone.as_ref().map(|(east, name)| (*east, name.as_str())))
}

pub fn format(
    value: ScalarValueView<'_>,
    source: Oid,
    style: DateStyle,
    zone: Option<&dyn TimestampTimeZone>,
    bytea_escape: bool,
) -> Result<String, OutputError> {
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::MONEY => {
            sql_types::postgres::Money(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::PG_LSN => {
            sql_types::postgres::Lsn::unpack(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if matches!(source, Oid::XID8 | Oid::OID8) => {
            integer::unpack_unsigned(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::TID => {
            sql_types::postgres::TupleId::unpack(n)
                .ok_or(OutputError::InvalidText)?
                .to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::DATE => {
            let date = i32::try_from(n)
                .ok()
                .and_then(DateValue::from_days)
                .ok_or(Error::InvalidTemporal)?;
            date.text(style)
        }
        ScalarValueView::Signed { value: n, .. }
            if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) =>
        {
            timestamp_output(n, source == Oid::TIMESTAMPTZ && zone.is_some(), style,
                |seconds| zone_at(zone?, seconds)).ok_or(Error::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGPROC => {
            sql_types::postgres::routines::procedure_label(Oid(n as u32)).into_owned()
        }
        ScalarValueView::NamedEnum { .. } => value.named_enum_label()?.to_owned(),
        ScalarValueView::Signed { value, .. } if source == Oid::REGCONFIG => {
            sql_types::postgres::SearchConfig::label(value as u32)
        }
        ScalarValueView::Signed { value: 0, .. } if source == Oid::REGTYPE => "-".into(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGTYPE => Oid(n as u32)
            .as_builtin()
            .map_or_else(|| n.to_string(), |ty| ty.display_name().into()),
        ScalarValueView::Signed { value: n, .. } if source == Oid::BOOL => (n != 0).to_string(),
        ScalarValueView::Signed { value: n, .. } => n.to_string(),
        ScalarValueView::Float32 { value: n, .. } => sql_types::postgres::FloatText(n).to_string(),
        ScalarValueView::Float64 { value: n, .. } => sql_types::postgres::FloatText(n).to_string(),
        ScalarValueView::Decimal { value: n, .. } => n.to_sql_text(),
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let mut result = String::new();
            append_text(&mut result, bytes, collation, source)?;
            result
        }
        ScalarValueView::Binary { bytes, .. } if matches!(source, Oid::BIT | Oid::VARBIT) => {
            charset::decode_utf8(bytes)
                .map_err(|_| OutputError::InvalidText)?
                .to_owned()
        }
        ScalarValueView::Binary { bytes, .. } if matches!(source, Oid::MACADDR | Oid::MACADDR8) => {
            sql_types::postgres::mac::MacAddress(bytes).to_string()
        }
        ScalarValueView::Binary { bytes, .. } if source == Oid::UUID => {
            sql_types::postgres::Uuid::from_slice(bytes)
                .map_err(|_| Error::TypeMismatch)?
                .to_string()
        }
        ScalarValueView::Binary { bytes, .. } => {
            bytea_output(bytes, source == Oid::BYTEA && bytea_escape)
        }
        _ => return Err(Error::TypeMismatch.into()),
    })
}
