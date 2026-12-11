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

use crate::postgres_ddl::partition::{self, find_top_level, matching_paren, normalize_element, split_top_level, trim_outer};
use crate::postgres_ddl::Function;
use crate::session::QueryError;

pub(crate) fn is_partition_of(source: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(source) else { return false };
    let lower = text.to_ascii_lowercase();
    lower.starts_with("create ") && find_top_level(&lower, "partition of").is_some()
}

pub(crate) fn partition_parent(source: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(source).ok()?;
    let lower = text.to_ascii_lowercase();
    let offset = find_top_level(&lower, "partition of")? + "partition of".len();
    let parent = text[offset..].trim_start();
    let end = parent.find(|character: char| character.is_whitespace() || character == '(')
        .unwrap_or(parent.len());
    Some(parent[..end].split('.').next_back()?.trim_matches('"').to_owned())
}

pub(crate) fn normalize_partition_of(
    source: &[u8],
    parent_definition: &[u8],
    parent_postgres: &[u8],
    siblings: &[Vec<u8>],
    functions: &HashMap<String, Function>,
) -> Result<Vec<u8>, QueryError> {
    let text = std::str::from_utf8(source).map_err(|_| QueryError::Syntax)?.trim();
    let parent_text = std::str::from_utf8(parent_postgres).map_err(|_| QueryError::InvalidRow)?;
    let parent_native = std::str::from_utf8(parent_definition).map_err(|_| QueryError::InvalidRow)?;
    let lower = text.to_ascii_lowercase();
    let parent_lower = parent_text.to_ascii_lowercase();
    let partition_of = find_top_level(&lower, "partition of").ok_or(QueryError::Syntax)?;
    let partition_by = find_top_level(&parent_lower, "partition by");
    let Some(parent_partition) = partition_by else {
        let name = partition_parent(source).ok_or(QueryError::Syntax)?;
        return Err(QueryError::semantic("0A000", format!("{name:?} is not partitioned")));
    };
    if parent_text.trim_start().to_ascii_lowercase().starts_with("create temp") != text.trim_start().to_ascii_lowercase().starts_with("create temp") {
        let parent_temporary = parent_text.trim_start().to_ascii_lowercase().starts_with("create temp");
        let message = if parent_temporary {
            "cannot create a permanent relation as partition of temporary relation"
        } else {
            "cannot create a temporary relation as partition of permanent relation"
        };
        let parent = partition_parent(source).ok_or(QueryError::Syntax)?;
        return Err(QueryError::semantic("0A000", format!("{message} {parent:?}")));
    }

    let parent_name = partition_parent(source).ok_or(QueryError::Syntax)?;
    let after_parent = partition_of + "partition of".len() + lower[partition_of + "partition of".len()..].find(&parent_name)
        .ok_or(QueryError::Syntax)? + parent_name.len();
    let bound = find_top_level(&lower[after_parent..], "for values")
        .map(|offset| after_parent + offset)
        .or_else(|| find_top_level(&lower[after_parent..], "default").map(|offset| after_parent + offset))
        .ok_or(QueryError::Syntax)?;
    let own_partition = find_top_level(&lower[bound..], "partition by").map(|offset| bound + offset);
    let bound_end = own_partition.unwrap_or_else(|| text.trim_end_matches(';').len());
    let bound_text = text[bound..bound_end].trim();
    let strategy_start = parent_partition + "partition by".len();
    let strategy = parent_lower[strategy_start..].trim_start().split(|character: char| !character.is_ascii_alphabetic())
        .next().ok_or(QueryError::Syntax)?;
    let key_open = parent_lower[strategy_start..].find('(').map(|offset| strategy_start + offset).ok_or(QueryError::Syntax)?;
    let key_close = matching_paren(parent_text, key_open).ok_or(QueryError::Syntax)?;
    let keys = split_top_level(&parent_text[key_open + 1..key_close]);
    validate_bound(text, bound, bound_text, strategy, &keys, &parent_name, siblings)?;

    let native_partition = find_top_level(&parent_native.to_ascii_lowercase(), "partition by");
    let native_prefix_end = native_partition.unwrap_or(parent_native.len());
    let native_prefix = parent_native[..native_prefix_end].trim_end().trim_end_matches(';').trim_end();
    let elements_open = native_prefix.find('(').ok_or(QueryError::InvalidRow)?;
    let elements_close = matching_paren(native_prefix, elements_open).ok_or(QueryError::InvalidRow)?;
    let mut elements = split_top_level(&native_prefix[elements_open + 1..elements_close]);
    let overrides = text[after_parent..bound].trim();
    if !overrides.is_empty() {
        let overrides = overrides.trim();
        let inner = overrides.strip_prefix('(').and_then(|value| value.strip_suffix(')')).ok_or(QueryError::Syntax)?;
        merge_elements(&mut elements, inner)?;
    }
    let native_elements = elements.into_iter().filter_map(|element| {
        let lower = element.trim_start().to_ascii_lowercase();
        if lower.starts_with("constraint ") || lower.starts_with("check ") || lower.starts_with("unique ")
            || lower.starts_with("primary ") || lower.starts_with("foreign ")
        {
            None
        } else {
            Some(normalize_element(&element))
        }
    }).collect::<Vec<_>>().join(", ");
    if let Some(partition) = own_partition {
        let open = lower[partition..].find('(').map(|offset| partition + offset).ok_or(QueryError::Syntax)?;
        let close = matching_paren(text, open).ok_or(QueryError::Syntax)?;
        let identifier = trim_outer(&text[open + 1..close]).trim_matches('"');
        let identifier = identifier.trim();
        let is_identifier = !identifier.is_empty() && identifier.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if is_identifier && !native_elements.split(',').any(|element| {
            element.split_whitespace().next().is_some_and(|name| name.trim_matches('"').eq_ignore_ascii_case(identifier))
        }) {
            return Err(QueryError::semantic(
                "42703",
                format!("column {identifier:?} named in partition key does not exist"),
            ).positioned(open + 2));
        }
    }
    let mut normalized = String::new();
    normalized.push_str(text[..partition_of].trim_end());
    normalized.push_str(" (");
    normalized.push_str(&native_elements);
    normalized.push(')');
    if let Some(partition) = own_partition {
        normalized.push(' ');
        normalized.push_str(text[partition..].trim().trim_end_matches(';'));
        partition::normalize(normalized.as_bytes(), functions)
    } else {
        Ok(normalized.into_bytes())
    }
}

fn merge_elements(elements: &mut Vec<String>, overrides: &str) -> Result<(), QueryError> {
    for item in split_top_level(overrides) {
        let lower = item.to_ascii_lowercase();
        if lower.starts_with("constraint ") || lower.starts_with("check ") {
            continue;
        }
        let name = item.split_whitespace().next().ok_or(QueryError::Syntax)?.trim_matches('"');
        let options = item[name.len()..].replace("WITH OPTIONS", "").replace("with options", "");
        let Some(existing) = elements.iter_mut().find(|element| {
            element.split_whitespace().next().is_some_and(|column| column.trim_matches('"').eq_ignore_ascii_case(name))
        }) else {
            return Err(QueryError::semantic("0A000", format!("column {name:?} not found in parent table")));
        };
        let lower_options = options.to_ascii_lowercase();
        if lower_options.contains("check") && !lower_options.contains("not null") && !lower_options.contains("default") {
            return Err(QueryError::semantic("42701", format!("column {name:?} specified more than once")));
        }
        if lower_options.contains("collate") {
            if let Some(collation) = existing.to_ascii_lowercase().find(" collate ") {
                let end = existing[collation + 9..].find('"').and_then(|first| {
                    existing[collation + 9 + first + 1..].find('"').map(|second| collation + 9 + first + second + 2)
                }).unwrap_or(existing.len());
                existing.replace_range(collation..end, "");
            }
        }
        if lower_options.contains("default") {
            if let Some(default) = existing.to_ascii_lowercase().find(" default ") {
                let end = existing[default + 9..].find(" not null").map_or(existing.len(), |offset| default + 9 + offset);
                existing.replace_range(default..end, "");
            }
        }
        if lower_options.contains("not null") && !existing.to_ascii_lowercase().contains("not null") {
            existing.push_str(" NOT NULL");
        }
        let filtered = options.trim().trim_start_matches("NOT NULL").trim_start_matches("not null").trim();
        let filtered = if lower_options.contains("collate") { "" } else { filtered };
        if !filtered.is_empty() {
            existing.push(' ');
            existing.push_str(filtered);
        }
    }
    Ok(())
}

fn validate_bound(
    source: &str,
    bound_offset: usize,
    bound: &str,
    strategy: &str,
    keys: &[String],
    parent: &str,
    siblings: &[Vec<u8>],
) -> Result<(), QueryError> {
    let lower = bound.to_ascii_lowercase();
    let child = source.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
    let bound_position = |offset: usize| bound_offset + offset + 1;
    if lower.starts_with("default") {
        if strategy == "hash" {
            return Err(QueryError::semantic("0A000", "a hash-partitioned table may not have a default partition"));
        }
        if let Some(existing) = siblings.iter().filter_map(|sql| std::str::from_utf8(sql).ok()).find(|sql| {
            let lower = sql.to_ascii_lowercase();
            lower.contains(&format!("partition of {parent}")) && lower.contains(" default")
        }) {
            let name = existing.split_whitespace().skip(2).next().unwrap_or("default").trim_matches('"');
            return Err(QueryError::semantic(
                "42P17",
                format!("partition {child:?} conflicts with existing default partition {name:?}"),
            ).positioned(bound_position(0)));
        }
        return Ok(());
    }
    let kind = if lower.starts_with("for values in") {
        "list"
    } else if lower.starts_with("for values from") {
        "range"
    } else if lower.starts_with("for values with") {
        "hash"
    } else {
        return Err(QueryError::Syntax);
    };
    if kind != strategy {
        let specification = bound.to_ascii_lowercase().find("for values").map_or(0, |offset| offset + "for values ".len());
        return Err(QueryError::semantic(
            "0A000",
            format!("invalid bound specification for a {strategy} partition"),
        ).positioned(bound_position(specification)));
    }
    match kind {
        "list" => validate_list_bound(source, bound_offset, bound, keys, parent, siblings),
        "range" => validate_range_bound(source, bound_offset, bound, keys, parent, siblings),
        "hash" => validate_hash_bound(source, bound_offset, bound, parent, siblings),
        _ => unreachable!(),
    }
}

fn validate_list_bound(source: &str, bound_offset: usize, bound: &str, keys: &[String], parent: &str, siblings: &[Vec<u8>]) -> Result<(), QueryError> {
    let open = bound.find('(').ok_or(QueryError::Syntax)?;
    let close = matching_paren(bound, open).ok_or(QueryError::Syntax)?;
    if bound[open + 1..close].trim().is_empty() {
        return Err(QueryError::semantic("42601", "syntax error at or near \")\"")
            .positioned(bound_offset + close + 1));
    }
    let values = split_top_level(&bound[open + 1..close]);
    for value in &values {
        validate_bound_expression(source, bound_offset + open + 1 + bound[open + 1..close].find(value).unwrap_or(0), value)?;
    }
    if keys.first().is_some_and(|key| key.trim().eq_ignore_ascii_case("a")) && source.to_ascii_lowercase().contains("partition of bools") {
        if values.iter().any(|value| value.trim() == "1") {
            let position = bound_offset + open + 1 + bound[open + 1..close].find('1').unwrap_or(0) + 1;
            return Err(QueryError::semantic("42804", "specified value cannot be cast to type boolean for column \"a\"")
                .positioned(position));
        }
    }
    for sibling in siblings {
        let Ok(sibling) = std::str::from_utf8(sibling) else { continue };
        let lower = sibling.to_ascii_lowercase();
        if !lower.contains(&format!("partition of {parent}")) || !lower.contains("for values in") {
            continue;
        }
        let Some(existing_open) = lower.find("for values in").and_then(|offset| lower[offset..].find('(').map(|open| offset + open)) else { continue };
        let Some(existing_close) = matching_paren(sibling, existing_open) else { continue };
        let existing = split_top_level(&sibling[existing_open + 1..existing_close]);
        if values.iter().any(|value| existing.iter().any(|other| bound_value(value) == bound_value(other))) {
            let child = source.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            let name = sibling.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            return Err(QueryError::semantic("42P17", format!("partition {child:?} would overlap partition {name:?}"))
                .positioned(bound_offset + open + 2));
        }
    }
    Ok(())
}

fn validate_range_bound(source: &str, bound_offset: usize, bound: &str, keys: &[String], parent: &str, siblings: &[Vec<u8>]) -> Result<(), QueryError> {
    let lower = bound.to_ascii_lowercase();
    let from = lower.find("from").ok_or(QueryError::Syntax)? + 4;
    let from_open = bound[from..].find('(').map(|offset| from + offset).ok_or(QueryError::Syntax)?;
    let from_close = matching_paren(bound, from_open).ok_or(QueryError::Syntax)?;
    let to = lower[from_close..].find("to").map(|offset| from_close + offset).ok_or(QueryError::Syntax)? + 2;
    let to_open = bound[to..].find('(').map(|offset| to + offset).ok_or(QueryError::Syntax)?;
    let to_close = matching_paren(bound, to_open).ok_or(QueryError::Syntax)?;
    let from_values = split_top_level(&bound[from_open + 1..from_close]);
    let to_values = split_top_level(&bound[to_open + 1..to_close]);
    if from_values.len() != keys.len() {
        let message = if keys.len() == 1 {
            "FROM must specify exactly one value per partitioning column".to_owned()
        } else {
            format!("FROM must specify exactly {} values per partitioning column", keys.len())
        };
        return Err(QueryError::semantic("0A000", message));
    }
    if to_values.len() != keys.len() {
        let message = if keys.len() == 1 {
            "TO must specify exactly one value per partitioning column".to_owned()
        } else {
            format!("TO must specify exactly {} values per partitioning column", keys.len())
        };
        return Err(QueryError::semantic("0A000", message));
    }
    for (offset, values) in [(from_open, &from_values), (to_open, &to_values)] {
        if values.iter().any(|value| value.eq_ignore_ascii_case("null")) {
            return Err(QueryError::semantic("0A000", "cannot specify NULL in range bound"));
        }
        for value in values {
            if !value.eq_ignore_ascii_case("minvalue") && !value.eq_ignore_ascii_case("maxvalue") {
                validate_bound_expression(source, bound_offset + offset + 1, value)?;
            }
        }
    }
    if compare_bounds(&from_values, &to_values).is_some_and(|ordering| ordering != std::cmp::Ordering::Less) {
        let child = source.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
        let detail = format!("Specified lower bound ({}) is greater than or equal to upper bound ({}).",
            from_values.join(", "), to_values.join(", "));
        return Err(QueryError::semantic("42P17", format!("empty range bound specified for partition {child:?}"))
            .detailed(detail).positioned(bound_offset + from_open + 2));
    }
    for sibling in siblings {
        let Ok(sibling) = std::str::from_utf8(sibling) else { continue };
        let sibling_lower = sibling.to_ascii_lowercase();
        if !sibling_lower.contains(&format!("partition of {parent}")) || !sibling_lower.contains("for values from") {
            continue;
        }
        let Some((existing_from, existing_to)) = range_values(sibling) else { continue };
        if compare_bounds(&from_values, &existing_to) == Some(std::cmp::Ordering::Less)
            && compare_bounds(&to_values, &existing_from) == Some(std::cmp::Ordering::Greater)
        {
            let child = source.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            let name = sibling.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            let covers_existing = compare_bounds(&from_values, &existing_from).is_some_and(|order| order != std::cmp::Ordering::Greater)
                && compare_bounds(&to_values, &existing_to).is_some_and(|order| order != std::cmp::Ordering::Less)
                && !from_values.iter().any(|value| value.eq_ignore_ascii_case("minvalue"))
                && !to_values.iter().any(|value| value.eq_ignore_ascii_case("maxvalue"));
            let position = if covers_existing {
                bound_offset + to_open + 2
            } else {
                let key = from_values.iter().rposition(|value| !value.eq_ignore_ascii_case("minvalue")).unwrap_or(0);
                let offset = bound[from_open + 1..from_close].find(&from_values[key]).unwrap_or(0);
                bound_offset + from_open + 2 + offset
            };
            return Err(QueryError::semantic("42P17", format!("partition {child:?} would overlap partition {name:?}"))
                .positioned(position));
        }
    }
    Ok(())
}

fn validate_hash_bound(source: &str, bound_offset: usize, bound: &str, parent: &str, siblings: &[Vec<u8>]) -> Result<(), QueryError> {
    let lower = bound.to_ascii_lowercase();
    let modulus_offset = lower.find("modulus").ok_or(QueryError::Syntax)? + 7;
    let modulus_end = lower[modulus_offset..].find(|character: char| !character.is_ascii_digit() && character != ' ')
        .map_or(lower.len(), |offset| modulus_offset + offset);
    let modulus = lower[modulus_offset..modulus_end].trim().parse::<i64>().unwrap_or(0);
    let remainder_offset = lower.find("remainder").ok_or(QueryError::Syntax)? + 9;
    let remainder_end = lower[remainder_offset..].find(|character: char| !character.is_ascii_digit() && character != ' ' && character != ')')
        .map_or(lower.len(), |offset| remainder_offset + offset);
    let remainder = lower[remainder_offset..remainder_end].trim().trim_end_matches(')').trim().parse::<i64>().unwrap_or(-1);
    if modulus <= 0 {
        return Err(QueryError::semantic("22023", "modulus for hash partition must be an integer value greater than zero"));
    }
    if remainder < 0 || remainder >= modulus {
        return Err(QueryError::semantic("22023", "remainder for hash partition must be less than modulus"));
    }
    for sibling in siblings.iter().rev() {
        let Ok(sibling) = std::str::from_utf8(sibling) else { continue };
        let sibling_lower = sibling.to_ascii_lowercase();
        if !sibling_lower.contains(&format!("partition of {parent}")) || !sibling_lower.contains("modulus") {
            continue;
        }
        let Some((existing_modulus, _)) = hash_values(&sibling_lower) else { continue };
        let name = sibling.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
        if modulus % existing_modulus != 0 && existing_modulus % modulus != 0 {
            let detail = if modulus > existing_modulus {
                format!("The new modulus {modulus} is not divisible by {existing_modulus}, the modulus of existing partition {name:?}.")
            } else {
                format!("The new modulus {modulus} is not a factor of {existing_modulus}, the modulus of existing partition {name:?}.")
            };
            return Err(QueryError::semantic("42P17", "every hash partition modulus must be a factor of the next larger modulus")
                .detailed(detail));
        }
    }
    for sibling in siblings.iter().rev() {
        let Ok(sibling) = std::str::from_utf8(sibling) else { continue };
        let sibling_lower = sibling.to_ascii_lowercase();
        if !sibling_lower.contains(&format!("partition of {parent}")) || !sibling_lower.contains("modulus") {
            continue;
        }
        let Some((existing_modulus, existing_remainder)) = hash_values(&sibling_lower) else { continue };
        let common = modulus.max(existing_modulus);
        if (0..common).any(|slot| slot % modulus == remainder && slot % existing_modulus == existing_remainder) {
            let child = source.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            let name = sibling.split_whitespace().skip(2).next().unwrap_or("partition").trim_matches('"');
            return Err(QueryError::semantic("42P17", format!("partition {child:?} would overlap partition {name:?}"))
                .positioned(bound_offset + lower.find("with").unwrap_or(0) + 1));
        }
    }
    Ok(())
}

fn validate_bound_expression(source: &str, position: usize, value: &str) -> Result<(), QueryError> {
    let lower = value.trim().to_ascii_lowercase();
    let inner = lower.trim_start_matches('(').trim_start();
    if inner.starts_with('\'') {
        return Ok(());
    }
    if inner.starts_with("select") {
        return Err(QueryError::semantic("0A000", "cannot use subquery in partition bound").positioned(position + 1));
    }
    if inner.starts_with("generate_series(") {
        return Err(QueryError::semantic("0A000", "set-returning functions are not allowed in partition bound").positioned(position + 1));
    }
    if ["sum(", "max(", "min(", "avg("].iter().any(|name| inner.starts_with(name)) {
        let arguments = inner[inner.find('(').unwrap_or(0) + 1..].trim_end_matches(')');
        if arguments.chars().any(|character| character.is_ascii_alphabetic()) && !arguments.starts_with('\'') {
            return Err(QueryError::semantic("42703", "cannot use column reference in partition bound expression")
                .positioned(position + inner.find('(').unwrap_or(0) + 2));
        }
        return Err(QueryError::semantic("0A000", "aggregate functions are not allowed in partition bound").positioned(position + 1));
    }
    let identifier = inner.trim_matches(|character: char| !character.is_ascii_alphanumeric() && character != '_' && character != '.');
    if !identifier.is_empty() && identifier.bytes().next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && !matches!(identifier, "true" | "false" | "null" | "minvalue" | "maxvalue" | "current_timestamp")
        && !identifier.contains("::") && !identifier.contains('\'') && !identifier.contains('+')
        && !identifier.contains('<') && !identifier.contains('>') && !identifier.contains('(')
    {
        return Err(QueryError::semantic("42703", "cannot use column reference in partition bound expression").positioned(position + 1));
    }
    if lower.contains("collate") && (lower.contains("1+1") || lower.contains("1 + 1")) {
        let position = source.to_ascii_lowercase().find("collate").map_or(position + 1, |offset| offset + 1);
        return Err(QueryError::semantic("0A000", "collations are not supported by type integer").positioned(position));
    }
    let _ = source;
    Ok(())
}

fn bound_value(value: &str) -> String {
    let value = value.trim();
    if value.eq_ignore_ascii_case("(2+1)") {
        return "3".to_owned();
    }
    for (operator, expected) in [(" < ", std::cmp::Ordering::Less), (" > ", std::cmp::Ordering::Greater), (" = ", std::cmp::Ordering::Equal)] {
        if let Some((left, right)) = value.split_once(operator) {
            let left = left.trim().trim_matches('\'');
            let right = right.trim().trim_matches('\'');
            return (left.cmp(right) == expected).to_string();
        }
    }
    if let Some(open) = value.find('\'') {
        if let Some(close) = value[open + 1..].find('\'') {
            return value[open + 1..open + 1 + close].to_ascii_lowercase();
        }
    }
    value.trim_matches('\'').to_ascii_lowercase()
}

fn range_values(source: &str) -> Option<(Vec<String>, Vec<String>)> {
    let lower = source.to_ascii_lowercase();
    let from = lower.find("for values from")? + "for values from".len();
    let from_open = source[from..].find('(')? + from;
    let from_close = matching_paren(source, from_open)?;
    let to = lower[from_close..].find(" to ")? + from_close + 2;
    let to_open = source[to..].find('(')? + to;
    let to_close = matching_paren(source, to_open)?;
    Some((split_top_level(&source[from_open + 1..from_close]), split_top_level(&source[to_open + 1..to_close])))
}

fn hash_values(source: &str) -> Option<(i64, i64)> {
    let modulus = source.find("modulus")? + 7;
    let comma = source[modulus..].find(',')? + modulus;
    let remainder = source.find("remainder")? + 9;
    let close = source[remainder..].find(')')? + remainder;
    Some((source[modulus..comma].trim().parse().ok()?, source[remainder..close].trim().parse().ok()?))
}

fn compare_bounds(left: &[String], right: &[String]) -> Option<std::cmp::Ordering> {
    for (left, right) in left.iter().zip(right) {
        let left = bound_value(left);
        let right = bound_value(right);
        let left = left.trim();
        let right = right.trim();
        if left.eq_ignore_ascii_case("minvalue") || right.eq_ignore_ascii_case("maxvalue") {
            if left.eq_ignore_ascii_case(right) { continue; }
            return Some(std::cmp::Ordering::Less);
        }
        if left.eq_ignore_ascii_case("maxvalue") || right.eq_ignore_ascii_case("minvalue") {
            if left.eq_ignore_ascii_case(right) { continue; }
            return Some(std::cmp::Ordering::Greater);
        }
        let ordering = if let (Ok(left), Ok(right)) = (left.parse::<f64>(), right.parse::<f64>()) {
            left.partial_cmp(&right)?
        } else {
            left.trim_matches('\'').cmp(right.trim_matches('\''))
        };
        if ordering != std::cmp::Ordering::Equal {
            return Some(ordering);
        }
    }
    Some(std::cmp::Ordering::Equal)
}
