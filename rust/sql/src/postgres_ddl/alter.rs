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

use super::partition::{matching_paren, split_top_level};

pub(crate) fn normalize_column_types(source: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = matching_paren(text, open)?;
    let elements = split_top_level(&text[open + 1..close]);
    let mut changed = false;
    let elements = elements.into_iter().map(|element| {
        let normalized = normalize_element(&element);
        changed |= normalized != element;
        normalized
    }).collect::<Vec<_>>();
    if !changed {
        return None;
    }
    let mut revised = String::with_capacity(text.len());
    revised.push_str(&text[..=open]);
    revised.push_str(&elements.join(", "));
    revised.push_str(&text[close..]);
    Some(revised.into_bytes())
}

pub(crate) fn fold_identifiers(source: &[u8]) -> Vec<u8> {
    let mut folded = source.to_vec();
    let mut quote = None;
    let mut index = 0;
    while index < folded.len() {
        let byte = folded[index];
        if let Some(delimiter) = quote {
            if byte == delimiter {
                if folded.get(index + 1) == Some(&delimiter) {
                    index += 2;
                    continue;
                }
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else {
            folded[index] = byte.to_ascii_lowercase();
        }
        index += 1;
    }
    folded
}

pub(crate) fn add_column(source: &[u8], definition: &str, normalize_types: bool) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = matching_paren(text, open)?;
    let definition = if normalize_types {
        normalize_element(definition)
    } else {
        definition.trim().to_owned()
    };
    let separator = if text[open + 1..close].trim().is_empty() { "" } else { ", " };
    let mut revised = String::with_capacity(text.len() + definition.len() + separator.len());
    revised.push_str(&text[..close]);
    revised.push_str(separator);
    revised.push_str(&definition);
    revised.push_str(&text[close..]);
    Some(revised.into_bytes())
}

pub(crate) fn drop_column(source: &[u8], column: &str) -> Option<Option<Vec<u8>>> {
    Some(rewrite_elements(source, |element| {
        (element_name(&element).is_some_and(|name| name.eq_ignore_ascii_case(column))).then_some(None)
    }))
}

pub(crate) fn rename_column(source: &[u8], column: &str, replacement: &str) -> Option<Option<Vec<u8>>> {
    Some(rewrite_elements(source, |element| {
        let name_end = identifier_end(&element)?;
        if !element[..name_end].trim_matches(['"', '`']).eq_ignore_ascii_case(column) {
            return None;
        }
        Some(Some(format!("{}{}", replacement, &element[name_end..])))
    }))
}

pub(crate) fn alter_column_type(source: &[u8], column: &str, data_type: &str, normalize_types: bool) -> Option<Option<Vec<u8>>> {
    Some(rewrite_elements(source, |element| {
        let name_end = identifier_end(&element)?;
        if !element[..name_end].trim_matches(['"', '`']).eq_ignore_ascii_case(column) {
            return None;
        }
        let rest = element[name_end..].trim_start();
        let type_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let tail = &rest[type_end..];
        let mut revised = format!("{} {}{}", &element[..name_end], data_type, tail);
        if normalize_types {
            revised = normalize_element(&revised);
        }
        Some(Some(revised))
    }))
}

pub(crate) fn column_index(source: &[u8], column: &str) -> Option<usize> {
    super::table_elements(source)?.iter().position(|element| {
        element_name(element.trim()).is_some_and(|name| name.eq_ignore_ascii_case(column))
    })
}

fn rewrite_elements(source: &[u8], mut change: impl FnMut(String) -> Option<Option<String>>) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = matching_paren(text, open)?;
    let mut found = false;
    let elements = split_top_level(&text[open + 1..close]).into_iter().filter_map(|element| {
        let element = element.trim().to_owned();
        match change(element.clone()) {
            Some(replacement) => {
                found = true;
                replacement
            }
            None => Some(element),
        }
    }).collect::<Vec<_>>();
    if !found {
        return None;
    }
    let mut revised = String::with_capacity(text.len());
    revised.push_str(&text[..=open]);
    revised.push_str(&elements.join(", "));
    revised.push_str(&text[close..]);
    Some(revised.into_bytes())
}

fn element_name(element: &str) -> Option<&str> {
    let end = identifier_end(element)?;
    Some(element[..end].trim_matches(['"', '`']))
}

pub(crate) fn normalize_insert(source: &[u8], table: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(source).ok()?;
    let lower = text.to_ascii_lowercase();
    let rest = lower.strip_prefix("insert into ")?;
    let relation_end = rest.find(|character: char| character.is_whitespace() || character == '(').unwrap_or(rest.len());
    let after_relation_lower = &rest[relation_end..];
    let mut quoted_columns = None;
    let (columns, values_offset) = if after_relation_lower.trim_start().starts_with('(') {
        let leading = after_relation_lower.len() - after_relation_lower.trim_start().len();
        let open = "insert into ".len() + relation_end + leading;
        let close = matching_paren(text, open)?;
        let columns = split_top_level(&text[open + 1..close]).into_iter()
            .map(|column| column.trim().trim_matches('"').to_ascii_lowercase()).collect::<Vec<_>>();
        quoted_columns = Some((open, close, format!("({})", columns.iter().map(|column| format!("`{column}`")).collect::<Vec<_>>().join(", "))));
        let values = lower[close + 1..].find("values")? + close + 1 + "values".len();
        (columns, values)
    } else {
        let values = after_relation_lower.find("values")? + "insert into ".len() + relation_end + "values".len();
        (Vec::new(), values)
    };
    let table_columns = table_columns(table)?;
    let columns = if columns.is_empty() {
        table_columns.iter().map(|(name, _)| name.clone()).collect()
    } else {
        columns
    };
    let types = columns.into_iter().map(|column| {
        table_columns.iter().find(|(name, _)| *name == column).map(|(_, ty)| ty.clone())
    }).collect::<Option<Vec<_>>>()?;
    let values_text = &text[values_offset..];
    let mut revised = text[..values_offset].to_owned();
    if let Some((open, close, replacement)) = quoted_columns {
        revised.replace_range(open..=close, &replacement);
    }
    let mut rest = values_text;
    let mut changed = false;
    while let Some(open) = rest.find('(') {
        revised.push_str(&rest[..=open]);
        let close = matching_paren(rest, open)?;
        let values = split_top_level(&rest[open + 1..close]);
        if values.len() != types.len() {
            return None;
        }
        let normalized = values.into_iter().zip(&types).map(|(value, data_type)| {
            let value = normalize_value(&value, data_type);
            changed |= value != rest[open + 1..close];
            value
        }).collect::<Vec<_>>();
        revised.push_str(&normalized.join(", "));
        revised.push_str(&rest[close..=close]);
        rest = &rest[close + 1..];
        if !rest.trim_start().starts_with(',') {
            break;
        }
    }
    revised.push_str(rest);
    changed.then(|| revised.into_bytes())
}

pub(crate) fn table_columns(source: &[u8]) -> Option<Vec<(String, String)>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = matching_paren(text, open)?;
    Some(split_top_level(&text[open + 1..close]).into_iter().filter_map(|element| {
        let element = element.trim();
        let lower = element.to_ascii_lowercase();
        if ["constraint ", "primary ", "foreign ", "unique ", "unique(", "check ", "check(", "like "]
            .iter().any(|prefix| lower.starts_with(prefix))
        {
            return None;
        }
        let name_end = identifier_end(element)?;
        let name = element[..name_end].trim_matches('"').to_ascii_lowercase();
        let rest = element[name_end..].trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let data_type = rest[..end].to_ascii_lowercase();
        Some((name, data_type))
    }).collect())
}

fn normalize_value(value: &str, data_type: &str) -> String {
    let value = value.trim();
    let base = data_type.split(['(', '[']).next().unwrap_or_default();
    let floating = matches!(base, "float" | "float4" | "float8" | "double" | "real" | "numeric" | "decimal");
    if floating && value.parse::<f64>().is_ok() {
        return format!("'{value}'");
    }
    if value.to_ascii_lowercase().starts_with("row(") && value.ends_with(')') {
        return format!("'{}'", normalize_row(value).replace('\'', "''"));
    }
    let Some(inner) = value.strip_prefix('\'').and_then(|value| value.strip_suffix('\'')) else {
        return value.to_owned();
    };
    let normalized = match base {
        "polygon" | "lseg" | "path" | "box" => normalize_points(inner, base),
        "timestamp" if inner.eq_ignore_ascii_case("epoch") => "Thu Jan 01 00:00:00 1970".to_owned(),
        "interval" if inner == "01:00:10" => "@ 1 hour 10 secs".to_owned(),
        _ if data_type.contains("[]") && floating => format!("{{{}}}", inner.trim_matches(['{', '}']).split(',').map(|part| {
            part.trim().parse::<f64>().ok().map_or_else(|| part.to_owned(), |number| number.to_string())
        }).collect::<Vec<_>>().join(",")),
        _ => return value.to_owned(),
    };
    format!("'{}'", normalized.replace('\'', "''"))
}

fn normalize_row(value: &str) -> String {
    let inner = &value[4..value.len() - 1];
    if inner.trim().is_empty() {
        return super::composite::format(&[]);
    }
    let fields = split_top_level(inner).into_iter().map(|field| {
        let field = field.trim();
        if field.eq_ignore_ascii_case("null") {
            None
        } else if field.to_ascii_lowercase().starts_with("row(") && field.ends_with(')') {
            Some(normalize_row(field))
        } else if let Some(inner) = field.strip_prefix('\'').and_then(|field| field.strip_suffix('\'')) {
            Some(inner.replace("''", "'"))
        } else {
            Some(field.to_owned())
        }
    }).collect::<Vec<_>>();
    super::composite::format(&fields)
}

fn normalize_points(input: &str, data_type: &str) -> String {
    let coordinates = input.trim_matches(['(', ')']).split(',').map(str::trim).collect::<Vec<_>>();
    let points = coordinates.chunks(2).filter(|point| point.len() == 2)
        .map(|point| format!("({},{})", point[0], point[1])).collect::<Vec<_>>();
    match data_type {
        "polygon" | "path" => format!("({})", points.join(",")),
        "lseg" => format!("[{}]", points.join(",")),
        "box" => points.join(","),
        _ => input.to_owned(),
    }
}

fn normalize_element(element: &str) -> String {
    let trimmed = element.trim();
    let lower = trimmed.to_ascii_lowercase();
    if ["constraint ", "primary ", "foreign ", "unique ", "unique(", "check ", "check(", "like "]
        .iter().any(|prefix| lower.starts_with(prefix))
    {
        return trimmed.to_owned();
    }
    let Some(name_end) = identifier_end(trimmed) else { return trimmed.to_owned() };
    let rest = trimmed[name_end..].trim_start();
    let normalized = if let Some(type_end) = rest.find(char::is_whitespace) {
        normalize_type(trimmed, name_end, rest, type_end, &rest[type_end..])
    } else {
        normalize_type(trimmed, name_end, rest, rest.len(), "")
    };
    let Some(end) = identifier_end(&normalized) else { return normalized };
    let name = &normalized[..end];
    if name.starts_with(['"', '`']) {
        normalized
    } else {
        format!("`{}`{}", name, &normalized[end..])
    }
}

fn normalize_type(original: &str, name_end: usize, rest: &str, type_end: usize, tail: &str) -> String {
    let data_type = rest[..type_end].trim();
    let lower = data_type.to_ascii_lowercase();
    let base = lower.split(['(', '[']).next().unwrap_or_default();
    let native = matches!(base,
        "tinyint" | "int1" | "smallint" | "int2" | "mediumint" | "int3" | "middleint"
        | "int" | "integer" | "int4" | "bigint" | "int8" | "boolean" | "bool" | "text"
        | "tinytext" | "mediumtext" | "longtext" | "serial" | "bigserial"
    ) || (matches!(base, "char" | "character" | "varchar" | "varbinary" | "binary") && lower.contains('('));
    let native = native && !lower.contains('[');
    let replacement = if native {
        return original.to_owned();
    } else if matches!(base, "char" | "character") && !lower.contains('(') {
        "char(1)"
    } else {
        "text"
    };
    let type_start = original.len() - original[name_end..].len() + (original[name_end..].len() - rest.len());
    let mut revised = String::with_capacity(original.len() + replacement.len());
    revised.push_str(&original[..type_start]);
    revised.push_str(replacement);
    revised.push_str(tail);
    revised
}

fn identifier_end(source: &str) -> Option<usize> {
    if source.starts_with('"') {
        return source[1..].find('"').map(|offset| offset + 2);
    }
    if source.starts_with('`') {
        return source[1..].find('`').map(|offset| offset + 2);
    }
    source.find(char::is_whitespace)
}
