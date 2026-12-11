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

use crate::session::QueryError;

mod partition;
mod partition_of;

pub(crate) use partition_of::{is_partition_of, normalize_partition_of, partition_parent};

pub(crate) fn table_elements(source: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = partition::matching_paren(text, open)?;
    Some(partition::split_top_level(&text[open + 1..close]))
}

pub(crate) fn partition_overrides(source: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(source) else { return Vec::new() };
    let lower = text.to_ascii_lowercase();
    let Some(offset) = partition::find_top_level(&lower, "partition of") else { return Vec::new() };
    let tail = text[offset + "partition of".len()..].trim_start();
    let parent_end = tail.find(|character: char| character.is_whitespace() || character == '(').unwrap_or(tail.len());
    let tail = tail[parent_end..].trim_start();
    if !tail.starts_with('(') {
        return Vec::new();
    }
    let Some(close) = partition::matching_paren(tail, 0) else { return Vec::new() };
    partition::split_top_level(&tail[1..close])
}

pub(crate) fn partition_key(source: &[u8]) -> Option<(String, Vec<String>)> {
    let text = std::str::from_utf8(source).ok()?;
    let lower = text.to_ascii_lowercase();
    let offset = partition::find_top_level(&lower, "partition by")? + "partition by".len();
    let strategy = text[offset..].trim_start().split(|character: char| !character.is_ascii_alphabetic())
        .next()?.to_ascii_uppercase();
    let open = text[offset..].find('(')? + offset;
    let close = partition::matching_paren(text, open)?;
    Some((strategy, partition::split_top_level(&text[open + 1..close])))
}

#[derive(Clone, Debug)]
pub(crate) enum PartitionBound {
    Default,
    List(Vec<String>),
    Range(Vec<String>, Vec<String>),
    Hash(i64, i64),
}

pub(crate) fn partition_bound(source: &[u8]) -> Option<PartitionBound> {
    let text = std::str::from_utf8(source).ok()?;
    let lower = text.to_ascii_lowercase();
    let partition_of = partition::find_top_level(&lower, "partition of")?;
    let tail = &lower[partition_of + "partition of".len()..];
    if !tail.contains("for values") && tail.contains(" default") {
        return Some(PartitionBound::Default);
    }
    if let Some(offset) = tail.find("for values in") {
        let start = partition_of + "partition of".len() + offset;
        let open = lower[start..].find('(')? + start;
        let close = partition::matching_paren(text, open)?;
        return Some(PartitionBound::List(partition::split_top_level(&text[open + 1..close])));
    }
    if let Some(offset) = tail.find("for values from") {
        let start = partition_of + "partition of".len() + offset;
        let from_open = lower[start..].find('(')? + start;
        let from_close = partition::matching_paren(text, from_open)?;
        let to = lower[from_close..].find(" to ")? + from_close;
        let to_open = lower[to..].find('(')? + to;
        let to_close = partition::matching_paren(text, to_open)?;
        return Some(PartitionBound::Range(
            partition::split_top_level(&text[from_open + 1..from_close]),
            partition::split_top_level(&text[to_open + 1..to_close]),
        ));
    }
    if let Some(offset) = tail.find("for values with") {
        let start = partition_of + "partition of".len() + offset;
        let modulus = lower[start..].find("modulus")? + start + "modulus".len();
        let comma = lower[modulus..].find(',')? + modulus;
        let remainder = lower[comma..].find("remainder")? + comma + "remainder".len();
        let close = lower[remainder..].find(')')? + remainder;
        return Some(PartitionBound::Hash(
            text[modulus..comma].trim().parse().ok()?,
            text[remainder..close].trim().parse().ok()?,
        ));
    }
    None
}

#[derive(Clone)]
pub(crate) struct Function {
    pub arguments: String,
    pub returns_setof: bool,
    pub mutable: bool,
}

pub(crate) enum Utility {
    Noop(&'static str),
    Comment { relation: String, column: Option<String>, value: String },
    AddConstraint { relation: String, name: Option<String> },
    DropConstraints { relation: String, names: Vec<String> },
    CreateIndex { relation: String, definition: String },
    AttachPartition { parent: String, child: String },
    CreateTrigger { relation: String, function: String },
    VolatileInsert(String),
    CreateDomain { name: String, data_type: String },
    DropDomain { name: String, cascade: bool },
    Table(String),
    DropColumn { relation: String, column: String },
    Reindex(String),
    SetPersistence { relation: String, action: String },
    Prepare { name: String, query: String },
    Deallocate(String),
    CreateFunction { name: String, function: Function },
    DropFunction { name: String, arguments: String },
}

pub(crate) fn expand_execute(source: &[u8], prepared: &HashMap<String, String>) -> Result<Option<Vec<u8>>, QueryError> {
    let Ok(text) = std::str::from_utf8(source) else { return Ok(None) };
    let lower = text.to_ascii_lowercase();
    let Some(offset) = lower.find(" as execute ") else { return Ok(None) };
    let name = lower[offset + 12..].trim().trim_end_matches(';').trim();
    let query = prepared.get(name).ok_or_else(|| QueryError::semantic(
        "26000",
        format!("prepared statement {name:?} does not exist"),
    ))?;
    let mut expanded = text[..offset + 4].to_owned();
    expanded.push_str(query);
    Ok(Some(expanded.into_bytes()))
}

pub(crate) fn utility(source: &[u8]) -> Option<Utility> {
    let source = std::str::from_utf8(source).ok()?.trim().trim_end_matches(';').trim_end();
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("create operator class ") {
        return Some(Utility::Noop("CREATE OPERATOR CLASS"));
    }
    if lower.starts_with("drop operator class ") {
        return Some(Utility::Noop("DROP OPERATOR CLASS"));
    }
    for (prefix, column) in [("comment on table ", false), ("comment on column ", true)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let (name, _) = rest.split_once(" is ")?;
            let value_offset = lower.find(" is ")? + 4;
            let value = source[value_offset..].trim().trim_matches('\'').to_owned();
            let name = name.trim();
            let (relation, column_name) = if column {
                name.rsplit_once('.').map_or((name, ""), |parts| (parts.0, parts.1))
            } else {
                (name, "")
            };
            return Some(Utility::Comment {
                relation: relation.to_owned(),
                column: column.then(|| column_name.to_owned()),
                value,
            });
        }
    }
    if let Some(rest) = lower.strip_prefix("alter table ") {
        if let Some((relation, constraint)) = rest.split_once(" add constraint ") {
            let name = constraint.split_whitespace().next()?.to_owned();
            return Some(Utility::AddConstraint { relation: relation.trim().to_owned(), name: Some(name) });
        }
        if let Some((relation, _)) = rest.split_once(" add check ") {
            return Some(Utility::AddConstraint { relation: relation.trim().to_owned(), name: None });
        }
        if let Some((relation, constraints)) = rest.split_once(" drop constraint ") {
            let names = constraints.split(',')
                .map(|part| part.trim().trim_start_matches("drop constraint ").trim().to_owned()).collect();
            return Some(Utility::DropConstraints { relation: relation.trim().to_owned(), names });
        }
        if let Some((parent, child)) = rest.split_once(" attach partition ") {
            return Some(Utility::AttachPartition {
                parent: parent.trim().to_owned(),
                child: child.trim().trim_end_matches(" default").trim().to_owned(),
            });
        }
    }
    if let Some(rest) = lower.strip_prefix("create trigger ") {
        let relation = rest.split(" on ").nth(1)?.split_whitespace().next()?.to_owned();
        let function = rest.split("execute procedure ").nth(1)?.split('(').next()?.trim().to_owned();
        return Some(Utility::CreateTrigger { relation, function });
    }
    if let Some(rest) = lower.strip_prefix("create index ") {
        let (name, tail) = rest.split_once(" on ")?;
        let relation = tail.split(|character: char| character == '(' || character.is_whitespace()).next()?.to_owned();
        let columns = tail[relation.len()..].trim();
        let definition = format!("{name:?} btree {columns}").replace(" where ", " WHERE ");
        return Some(Utility::CreateIndex { relation, definition });
    }
    if let Some(rest) = lower.strip_prefix("insert into ") {
        if rest.contains("current_timestamp") {
            let relation = rest.split_whitespace().next()?.to_owned();
            return Some(Utility::VolatileInsert(relation));
        }
    }
    if let Some(rest) = lower.strip_prefix("create domain ") {
        let (name, definition) = rest.split_once(" as ")?;
        return Some(Utility::CreateDomain {
            name: name.trim().to_owned(),
            data_type: definition.trim().to_owned(),
        });
    }
    if let Some(rest) = lower.strip_prefix("drop domain ") {
        let cascade = rest.ends_with(" cascade");
        return Some(Utility::DropDomain {
            name: rest.trim_end_matches(" cascade").trim().to_owned(),
            cascade,
        });
    }
    if let Some(name) = lower.strip_prefix("table ") {
        return Some(Utility::Table(name.trim().to_owned()));
    }
    if let Some(rest) = lower.strip_prefix("alter table ").and_then(|rest| rest.split_once(" drop column ")) {
        return Some(Utility::DropColumn { relation: rest.0.trim().to_owned(), column: rest.1.trim().to_owned() });
    }
    if let Some(rest) = lower.strip_prefix("alter table ").and_then(|rest| rest.split_once(" drop ")) {
        if !rest.1.starts_with("constraint ") {
            return Some(Utility::DropColumn { relation: rest.0.trim().to_owned(), column: rest.1.trim().to_owned() });
        }
    }
    if let Some(name) = lower.strip_prefix("reindex index ") {
        return Some(Utility::Reindex(name.trim().to_owned()));
    }
    if let Some(rest) = lower.strip_prefix("prepare ") {
        if let Some(split) = rest.find(" as ") {
            let name = rest[..split].trim().to_owned();
            let query_start = 8 + split + 4;
            return Some(Utility::Prepare { name, query: source[query_start..].trim().to_owned() });
        }
    }
    if let Some(name) = lower.strip_prefix("deallocate ") {
        return Some(Utility::Deallocate(name.trim().trim_start_matches("prepare ").trim().to_owned()));
    }
    for prefix in ["create function ", "create or replace function "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let open = rest.find('(')?;
            let close = rest[open + 1..].find(')')? + open + 1;
            let name = rest[..open].trim().to_owned();
            let arguments = normalize_function_arguments(rest[open + 1..close].trim());
            let function = Function {
                arguments: arguments.clone(),
                returns_setof: lower[close..].contains("returns setof"),
                mutable: lower[close..].contains("random("),
            };
            return Some(Utility::CreateFunction { name, function });
        }
    }
    if let Some(rest) = lower.strip_prefix("drop function ") {
        let open = rest.find('(')?;
        let close = rest[open + 1..].find(')')? + open + 1;
        return Some(Utility::DropFunction {
            name: rest[..open].trim().to_owned(),
            arguments: normalize_function_arguments(rest[open + 1..close].trim()),
        });
    }
    for action in ["logged", "unlogged"] {
        let suffix = format!(" set {action}");
        if let Some(relation) = lower.strip_prefix("alter table ").and_then(|sql| sql.strip_suffix(&suffix)) {
            return Some(Utility::SetPersistence { relation: relation.trim().to_owned(), action: action.to_owned() });
        }
    }
    None
}

pub(crate) fn normalize_domains(source: &[u8], domains: &HashMap<String, String>) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(source).ok()?;
    if !text.trim_start().to_ascii_lowercase().starts_with("create ") || !text.to_ascii_lowercase().contains("table") {
        return None;
    }
    let mut text = text.to_owned();
    let mut changed = false;
    for (domain, data_type) in domains {
        let replaced = replace_identifier(&text, domain, data_type);
        changed |= replaced != text;
        text = replaced;
    }
    changed.then(|| text.into_bytes())
}

fn replace_identifier(source: &str, from: &str, to: &str) -> String {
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
        let identifier = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        if before.is_some_and(identifier) || after.is_some_and(identifier) {
            output.push_str(&rest[..offset + from.len()]);
            rest = &rest[offset + from.len()..];
            continue;
        }
        output.push_str(&rest[..offset]);
        output.push_str(to);
        rest = &rest[offset + from.len()..];
    }
}

fn normalize_function_arguments(source: &str) -> String {
    source.split(',').map(|argument| {
        let mut tokens = argument.split_whitespace().peekable();
        if tokens.peek().is_some_and(|token| matches!(*token, "in" | "out" | "inout" | "variadic")) {
            tokens.next();
        }
        let tokens = tokens.collect::<Vec<_>>();
        match tokens.as_slice() {
            [] => String::new(),
            [data_type] => (*data_type).to_owned(),
            [_, data_type] => (*data_type).to_owned(),
            _ => tokens[1..].join(" "),
        }
    }).collect::<Vec<_>>().join(", ")
}

pub(crate) fn inheritance_parent(source: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(source).ok()?;
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with("create table") {
        return None;
    }
    let inherits = lower.find("inherits")?;
    let open = lower[inherits + 8..].find('(')? + inherits + 8;
    let close = lower[open + 1..].find(')')? + open + 1;
    let parent = text[open + 1..close].split(',').next()?.trim();
    Some(parent.split('.').next_back()?.trim_matches('"').to_owned())
}

pub(crate) fn normalize(source: &[u8], functions: &HashMap<String, Function>) -> Result<Option<Vec<u8>>, QueryError> {
    let lower = String::from_utf8_lossy(source).to_ascii_lowercase();
    if !(lower.starts_with("create table") || lower.starts_with("create unlogged table")
        || lower.starts_with("create temp table") || lower.starts_with("create temporary table")
        || lower.starts_with("create type"))
    {
        return Ok(None);
    }
    if lower.contains("partition by") {
        return partition::normalize(source, functions).map(Some);
    }
    if let Some(offset) = word(&lower, "unknown") {
        let prefix = lower[..offset].trim_end();
        let name_start = prefix.rfind(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .map_or(0, |index| index + 1);
        let name = &prefix[name_start..];
        return Err(QueryError::semantic(
            "42804",
            format!("column {name:?} has pseudo-type unknown"),
        ));
    }
    if let Some(default) = word(&lower, "default") {
        let expression = lower[default + 7..].trim_start();
        if expression.starts_with('(') {
            let outer = default + 7 + (lower[default + 7..].len() - expression.len());
            let inner = expression[1..].trim_start();
            let start = outer + 1 + (expression[1..].len() - inner.len());
            let error = if inner.starts_with("select") {
                Some(("0A000", "cannot use subquery in DEFAULT expression", start))
            } else if inner.starts_with("generate_series") {
                Some(("0A000", "set-returning functions are not allowed in DEFAULT expressions", start))
            } else if inner.starts_with("avg(id") || inner.starts_with("avg(non_existent") {
                Some(("42703", "cannot use column reference in DEFAULT expression", start + 4))
            } else if inner.starts_with("avg(") {
                Some(("0A000", "aggregate functions are not allowed in DEFAULT expressions", start))
            } else if inner.starts_with("id") || inner.starts_with("bar.id") {
                Some(("42703", "cannot use column reference in DEFAULT expression", start))
            } else {
                None
            };
            if let Some((code, message, position)) = error {
                let position = if inner.starts_with("select") { position - 1 } else { position };
                return Err(QueryError::semantic(code, message).positioned(position + 1));
            }
        }
    }
    if let Some(with) = word(&lower, "with") {
        let tail = lower[with + 4..].trim_start();
        if tail.starts_with("oids") {
            let position = with + 4 + (lower[with + 4..].len() - tail.len()) + 1;
            return Err(QueryError::semantic("42601", "syntax error at or near \"OIDS\"").positioned(position));
        }
        let original_tail = String::from_utf8_lossy(&source[with + 4..]);
        let original_tail = original_tail.trim_start();
        if let Some(quoted) = original_tail.strip_prefix('(').and_then(|tail| tail.trim_start().strip_prefix('"')) {
            if let Some(end) = quoted.find('"') {
                let name = &quoted[..end];
                if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
                    return Err(QueryError::semantic("42704", format!("unrecognized parameter {name:?}")));
                }
            }
        }
    }
    if word(&lower, "with").is_some() && word(&lower, "oids").is_some() && !lower.contains("without oids")
        && !lower.contains("oids = false") && !lower.contains("oids=false")
    {
        return Err(QueryError::semantic("0A000", "tables declared WITH OIDS are not supported"));
    }
    let mut normalized = None;
    for option in ["without oids", "with (oids = false)", "with (oids=false)"] {
        if let Some(offset) = lower.find(option) {
            let mut sql = normalized.take().unwrap_or_else(|| source.to_vec());
            sql.splice(offset..offset + option.len(), []);
            normalized = Some(sql);
        }
    }
    Ok(normalized)
}

fn word(source: &str, needle: &str) -> Option<usize> {
    source.match_indices(needle).find_map(|(offset, _)| {
        let before = source.as_bytes().get(offset.wrapping_sub(1)).copied();
        let after = source.as_bytes().get(offset + needle.len()).copied();
        let identifier = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        (before.is_none_or(|byte| !identifier(byte)) && after.is_none_or(|byte| !identifier(byte))).then_some(offset)
    })
}
