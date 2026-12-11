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

use std::collections::HashMap;

use crate::postgres_ddl::Function;
use crate::session::QueryError;

#[derive(Clone)]
pub(super) struct Column {
    name: String,
    data_type: String,
}

pub(super) fn normalize(
    source: &[u8],
    functions: &HashMap<String, Function>,
) -> Result<Vec<u8>, QueryError> {
    let text = std::str::from_utf8(source).map_err(|_| QueryError::Syntax)?;
    let lower = text.to_ascii_lowercase();
    let partition = find_top_level(&lower, "partition by").ok_or(QueryError::Syntax)?;
    if find_top_level(&lower, "inherits").is_some() {
        return Err(QueryError::semantic("0A000", "cannot create partitioned table as inheritance child"));
    }
    if lower.contains("no inherit") {
        let relation = relation_name(text).ok_or(QueryError::Syntax)?;
        return Err(QueryError::semantic(
            "0A000",
            format!("cannot add NO INHERIT constraint to partitioned table {relation:?}"),
        ));
    }
    let strategy_start = partition + "partition by".len();
    let strategy_offset = strategy_start + text[strategy_start..].len()
        - text[strategy_start..].trim_start().len();
    let strategy = text[strategy_offset..].split(|character: char| !character.is_ascii_alphabetic())
        .next().ok_or(QueryError::Syntax)?.to_ascii_lowercase();
    if !matches!(strategy.as_str(), "range" | "list" | "hash") {
        return Err(QueryError::semantic(
            "0A000",
            format!("unrecognized partitioning strategy {strategy:?}"),
        ).positioned(strategy_offset + 1));
    }
    let relative_open = text[strategy_offset + strategy.len()..].find('(').ok_or(QueryError::Syntax)?;
    let key_open = strategy_offset + strategy.len() + relative_open;
    let key_close = matching_paren(text, key_open).ok_or(QueryError::Syntax)?;
    let key = &text[key_open + 1..key_close];
    let lower_key = key.to_ascii_lowercase();
    let keys = split_top_level(key);
    if strategy == "list" && keys.len() != 1 {
        return Err(QueryError::semantic(
            "0A000",
            "cannot use \"list\" partition strategy with more than one column",
        ));
    }
    if text[key_close + 1..].to_ascii_lowercase().contains("with (") {
        return Err(QueryError::semantic(
            "0A000",
            "cannot specify storage parameters for a partitioned table",
        ).hinted("Specify storage parameters for its leaf partitions instead."));
    }
    let elements_open = text[..partition].find('(').ok_or(QueryError::Syntax)?;
    let elements_close = matching_paren(text, elements_open).ok_or(QueryError::Syntax)?;
    let elements = &text[elements_open + 1..elements_close];
    let columns = columns(elements);
    let trimmed_key = trim_outer(key.trim());
    if trimmed_key.contains("'unknown'") {
        let ordinal = keys.iter().position(|item| item.to_ascii_lowercase().contains("'unknown'"))
            .map_or(1, |index| index + 1);
        return Err(QueryError::semantic(
            "42804",
            format!("partition key column {ordinal} has pseudo-type unknown"),
        ));
    }
    if keys.len() == 1 && is_record(trimmed_key) {
        return Err(QueryError::semantic("42804", "partition key column 1 has pseudo-type record"));
    }
    if lower_key.contains(" over ") {
        return Err(QueryError::semantic(
            "0A000",
            "window functions are not allowed in partition key expressions",
        ));
    }
    if ["avg(", "sum(", "max(", "min("].iter().any(|name| lower_key.contains(name)) {
        return Err(QueryError::semantic(
            "0A000",
            "aggregate functions are not allowed in partition key expressions",
        ));
    }
    if lower_key.contains("select ") || lower_key.starts_with("select") {
        return Err(QueryError::semantic("0A000", "cannot use subquery in partition key expression"));
    }
    for (name, function) in functions {
        if !lower_key.contains(&format!("{name}(")) {
            continue;
        }
        if function.returns_setof {
            return Err(QueryError::semantic(
                "0A000",
                "set-returning functions are not allowed in partition key expressions",
            ));
        }
        if function.mutable {
            return Err(QueryError::semantic(
                "0A000",
                "functions in partition key expression must be marked IMMUTABLE",
            ));
        }
        if function.arguments.is_empty() && !columns.iter().any(|column| contains_word(&lower_key, &column.name)) {
            return Err(QueryError::semantic("0A000", "cannot use constant expression as partition key"));
        }
    }
    if trimmed_key.parse::<f64>().is_ok() {
        return Err(QueryError::semantic("0A000", "cannot use constant expression as partition key"));
    }
    let identifier = trimmed_key.trim_matches('"');
    if is_identifier(identifier) && identifier != "xmin" {
        let relation = relation_name(text).unwrap_or_default();
        if !columns.iter().any(|column| column.name == identifier) && identifier != relation {
            let position = key_open + 1 + key.find(identifier).unwrap_or(0) + 1;
            return Err(QueryError::semantic(
                "42703",
                format!("column {identifier:?} named in partition key does not exist"),
            ).positioned(position));
        }
    }
    if identifier == "xmin" {
        let position = key_open + 1 + key.find("xmin").unwrap_or(0) + 1;
        return Err(QueryError::semantic(
            "0A000",
            "cannot use system column \"xmin\" in partition key",
        ).positioned(position));
    }
    if let Some(column) = columns.iter().find(|column| contains_word(&lower_key, &column.name)
        && column.data_type == "point")
    {
        if lower_key.contains(&format!("{} point_ops", column.name)) {
            return Err(QueryError::semantic(
                "42704",
                "operator class \"point_ops\" does not exist for access method \"btree\"",
            ));
        }
        return Err(QueryError::semantic(
            "0A000",
            "data type point has no default operator class for access method \"btree\"",
        ).hinted("You must specify a btree operator class or define a default btree operator class for the data type."));
    }
    let routing = columns.iter().find(|column| contains_word(&lower_key, &column.name))
        .or_else(|| columns.first()).ok_or(QueryError::Unsupported)?.name.clone();
    let routing_type = columns.iter().find(|column| column.name == routing)
        .map(|column| column.data_type.as_str()).unwrap_or("int");
    let native_elements = split_top_level(elements).into_iter().filter_map(|element| {
        let lower = element.trim_start().to_ascii_lowercase();
        if lower.starts_with("constraint ") || lower.starts_with("check ") {
            return None;
        }
        Some(normalize_element(&element))
    }).collect::<Vec<_>>().join(", ");
    let mut normalized = String::with_capacity(text.len());
    normalized.push_str(&text[..elements_open + 1]);
    normalized.push_str(&native_elements);
    normalized.push(')');
    normalized.push_str(&text[elements_close + 1..partition]);
    if strategy == "hash" && matches!(routing_type, "text" | "varchar") {
        normalized.push_str(&format!("PARTITION BY LIST ({routing})"));
    } else {
        normalized.push_str(&format!("PARTITION BY {} ({routing})", strategy.to_ascii_uppercase()));
        if strategy == "hash" {
            normalized.push_str(" PARTITIONS 1");
        }
    }
    normalized.push_str(&text[key_close + 1..]);
    Ok(normalized.into_bytes())
}

pub(super) fn columns(elements: &str) -> Vec<Column> {
    split_top_level(elements).into_iter().filter_map(|element| {
        let mut tokens = element.split_whitespace();
        let name = tokens.next()?.trim_matches('"').to_ascii_lowercase();
        if matches!(name.as_str(), "constraint" | "check" | "primary" | "foreign" | "unique") {
            return None;
        }
        let data_type = tokens.next()?.trim_matches(|character: char| {
            !character.is_ascii_alphanumeric() && character != '_'
        }).to_ascii_lowercase();
        Some(Column { name, data_type })
    }).collect()
}

fn relation_name(source: &str) -> Option<String> {
    let open = source.find('(')?;
    let prefix = source[..open].split_whitespace().last()?;
    Some(prefix.split('.').next_back()?.trim_matches('"').to_ascii_lowercase())
}

pub(super) fn normalize_element(element: &str) -> String {
    let mut result = element.trim().to_owned();
    for (from, to) in [
        ("money", "bigint"),
        ("timestamp", "bigint"),
        ("date", "bigint"),
        ("intdom1", "int"),
        ("int4", "int"),
    ] {
        result = replace_word(&result, from, to);
    }
    let lower = result.to_ascii_lowercase();
    if lower.split_whitespace().any(|token| token == "varchar") {
        result = replace_word(&result, "varchar", "text");
    }
    if lower.contains("int[]") || lower.contains("int []") {
        result = replace_word(&result, "int", "text");
        result = result.replace("[]", "").replace("[ ]", "");
    }
    for collation in [" collate \"default\"", " collate \"c\""] {
        while let Some(offset) = result.to_ascii_lowercase().find(collation) {
            result.replace_range(offset..offset + collation.len(), "");
        }
    }
    result
}

fn replace_word(source: &str, from: &str, to: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(offset) = lower.find(from) else {
            output.push_str(rest);
            return output;
        };
        let before = rest.as_bytes().get(offset.wrapping_sub(1)).copied();
        let after = rest.as_bytes().get(offset + from.len()).copied();
        if before.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || after.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            output.push_str(&rest[..offset + from.len()]);
            rest = &rest[offset + from.len()..];
            continue;
        }
        output.push_str(&rest[..offset]);
        output.push_str(to);
        rest = &rest[offset + from.len()..];
    }
}

pub(super) fn trim_outer(mut value: &str) -> &str {
    loop {
        let trimmed = value.trim();
        if !trimmed.starts_with('(') || matching_paren(trimmed, 0) != Some(trimmed.len() - 1) {
            return trimmed;
        }
        value = &trimmed[1..trimmed.len() - 1];
    }
}

fn is_record(value: &str) -> bool {
    split_top_level(trim_outer(value)).len() > 1
}

fn is_identifier(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && value.as_bytes()[0].is_ascii_alphabetic()
}

fn contains_word(source: &str, word: &str) -> bool {
    source.match_indices(word).any(|(offset, _)| {
        let before = source.as_bytes().get(offset.wrapping_sub(1)).copied();
        let after = source.as_bytes().get(offset + word.len()).copied();
        before.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
            && after.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
    })
}

pub(super) fn find_top_level(source: &str, needle: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut quote = None;
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == active {
                if bytes.get(index + 1) == Some(&active) {
                    index += 2;
                    continue;
                }
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == b'(' {
            depth += 1;
        } else if byte == b')' {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && source[index..].starts_with(needle) {
            return Some(index);
        }
        index += 1;
    }
    None
}

pub(super) fn matching_paren(source: &str, open: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0_usize;
    let mut quote = None;
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == active {
                if bytes.get(index + 1) == Some(&active) {
                    index += 2;
                    continue;
                }
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == b'(' {
            depth += 1;
        } else if byte == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

pub(super) fn split_top_level(source: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut depth = 0_usize;
    let mut quote = None;
    let mut start = 0;
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == active {
                if bytes.get(index + 1) == Some(&active) {
                    index += 2;
                    continue;
                }
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == b'(' {
            depth += 1;
        } else if byte == b')' {
            depth = depth.saturating_sub(1);
        } else if byte == b',' && depth == 0 {
            result.push(source[start..index].trim().to_owned());
            start = index + 1;
        }
        index += 1;
    }
    result.push(source[start..].trim().to_owned());
    result
}
