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

use sql_types::{DomainType, FloatingWidth, IntegerWidth};

use crate::{Error, Value};

pub(super) fn assign(kind: DomainType, input: &[u8]) -> Result<Value, Error> {
    let text = std::str::from_utf8(input).map_err(|_| Error::DataTruncated)?;
    let output = canonical(kind, text).ok_or(Error::DataTruncated)?;
    Ok(Value::Text(output.into_bytes().into(), kind.text_type()))
}

fn canonical(kind: DomainType, input: &str) -> Option<String> {
    use DomainType::*;
    let s = input.trim();
    Some(match kind {
        Money => sql_types::format_money(sql_types::money_cents(s)?),
        Boolean => match s.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "on" | "1" => "t".into(),
            "false" | "f" | "no" | "off" | "0" => "f".into(),
            _ => return None,
        },
        Record => s.strip_prefix('(')?.strip_suffix(')').map(|_| s.to_owned())?,
        Name => input[..input.floor_char_boundary(63)].to_owned(),
        Xid => s.parse::<u32>().ok()?.to_string(),
        Tid => {
            let (block, offset) = s.strip_prefix('(')?.strip_suffix(')')?.split_once(',')?;
            let block = block.trim().parse::<u32>().ok()?;
            let offset = offset.trim().parse::<u16>().ok()?;
            format!("({block},{offset})")
        }
        OidVector => s
            .split_ascii_whitespace()
            .map(|id| id.parse::<u32>().map(|n| n.to_string()))
            .collect::<Result<Vec<_>, _>>()
            .ok()?
            .join(" "),
        FloatArray(_) | IntegerArray(_) => {
            let body = s.strip_prefix('{')?.strip_suffix('}')?.trim();
            if body.is_empty() {
                return Some("{}".into());
            }
            let items = body
                .split(',')
                .map(|item| number(kind, item.trim()))
                .collect::<Option<Vec<_>>>()?;
            format!("{{{}}}", items.join(","))
        }
        Interval => clock_interval(s)?,
        Point | Lseg | Polygon | Path | Box => geometry(kind, s)?,
    })
}

fn number(kind: DomainType, input: &str) -> Option<String> {
    if input.eq_ignore_ascii_case("NULL") {
        return Some("NULL".into());
    }
    let input = if let Some(body) = input.strip_prefix('"') {
        body.strip_suffix('"')?.trim()
    } else {
        input
    };
    Some(match kind {
        DomainType::IntegerArray(IntegerWidth::Bits16) => input.parse::<i16>().ok()?.to_string(),
        DomainType::IntegerArray(IntegerWidth::Bits32) => input.parse::<i32>().ok()?.to_string(),
        DomainType::IntegerArray(IntegerWidth::Bits64) => input.parse::<i64>().ok()?.to_string(),
        DomainType::FloatArray(FloatingWidth::Single) => input.parse::<f32>().ok()?.to_string(),
        DomainType::FloatArray(FloatingWidth::Double) => input.parse::<f64>().ok()?.to_string(),
        _ => return None,
    })
}

fn clock_interval(input: &str) -> Option<String> {
    let mut fields = input.trim_start_matches(['-', '+']).split(':');
    let hours = fields.next()?.parse::<u32>().ok()?;
    let minutes = fields.next()?.parse::<u32>().ok()?;
    let seconds = fields.next().unwrap_or("0").parse::<u32>().ok()?;
    if fields.next().is_some() || minutes >= 60 || seconds >= 60 {
        return None;
    }
    let mut text = String::from("@");
    for (value, unit) in [(hours, "hour"), (minutes, "min"), (seconds, "sec")] {
        if value != 0 {
            text.push_str(&format!(" {value} {unit}"));
            if value > 1 {
                text.push('s');
            }
        }
    }
    if text == "@" {
        text.push_str(" 0");
    } else if input.starts_with('-') {
        text.push_str(" ago");
    }
    Some(text)
}

fn geometry(kind: DomainType, input: &str) -> Option<String> {
    use DomainType::*;
    let open = input.starts_with('[');
    let body = if open && matches!(kind, Path | Lseg) {
        input.strip_prefix('[')?.strip_suffix(']')?.trim()
    } else if input.starts_with('(')
        && input.ends_with(')')
        && !input[1..].trim_start().starts_with('(')
        && input.matches('(').count() > 1
    {
        input
    } else if input.starts_with('(') {
        input.strip_prefix('(')?.strip_suffix(')')?.trim()
    } else {
        input
    };
    let mut points = Vec::new();
    let mut parts = body.split(',').map(str::trim);
    while let Some(x) = parts.next() {
        let y = parts.next()?;
        let (x, y) = if let Some(x) = x.strip_prefix('(') {
            (x.trim(), y.strip_suffix(')')?.trim())
        } else {
            (x, y)
        };
        points.push((x.parse::<f64>().ok()?, y.parse::<f64>().ok()?));
    }
    let point = |(x, y)| format!("({x},{y})");
    match (kind, points.as_slice()) {
        (Point, [p]) => Some(point(*p)),
        (Lseg, [a, b]) => Some(format!("[{},{}]", point(*a), point(*b))),
        (Box, [(x, y), (u, v)]) => Some(format!(
            "{},{}",
            point((x.max(*u), y.max(*v))),
            point((x.min(*u), y.min(*v)))
        )),
        (Path | Polygon, [_, ..]) => {
            let list = points.into_iter().map(point).collect::<Vec<_>>().join(",");
            Some(if open {
                format!("[{list}]")
            } else {
                format!("({list})")
            })
        }
        _ => None,
    }
}
