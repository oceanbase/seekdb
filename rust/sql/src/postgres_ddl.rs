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
mod alter;
mod composite;

pub(crate) use alter::{add_column, alter_column_type, column_index, drop_column, fold_identifiers, normalize_column_types, normalize_insert, rename_column};
pub(crate) use composite::Normalized as CompositeQuery;
pub(crate) use composite::CompositeField;
pub(crate) use composite::normalize as normalize_composite;
pub(crate) use composite::{format as format_composite, parse as parse_composite};
pub(crate) use composite::quote_identifiers as quote_native_identifiers;
pub(crate) use alter::table_columns as table_column_types;


pub(crate) fn table_elements(source: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(source).ok()?;
    let open = text.find('(')?;
    let close = partition::matching_paren(text, open)?;
    Some(partition::split_top_level(&text[open + 1..close]))
}

#[derive(Clone)]
pub(crate) struct Function {
    pub arguments: String,
    pub trigger_target: Option<String>,
    pub composite_return: Option<Vec<Option<String>>>,
}

pub(crate) enum Utility {
    Noop(&'static str),
    Comment { relation: String, column: String, value: String },
    CreateIndex { relation: String, name: String, definition: String, columns: Vec<String> },
    CreateTrigger { relation: String, function: String },
    Table(String),
    Reindex(String),
    CreateFunction { name: String, function: Function },
    DropFunction { name: String, arguments: String },
    RenameColumn { relation: String, column: String, replacement: String, if_exists: bool },
    AlterColumnType { relation: String, column: String, data_type: String, if_exists: bool },
    AlterAttributeOptions { relation: String, column: String, options: Vec<String>, reset: bool },
    DetachPartition { parent: String, child: String },
    CreateView { name: String, query: String },
    DropView { name: String },
    CreateType { name: String, definition: Option<Vec<u8>> },
    DropType { name: String },
    Do(String),
    UpdateComposite(String),
    AlterType { name: String, actions: Vec<String>, cascade: bool },
    CreateTypedTable { name: String, data_type: String },
    RenameTable { relation: String, replacement: String, if_exists: bool },
    AlterActions { relation: String, actions: Vec<String>, if_exists: bool },
    AlterIndexStatistics { name: String, column: i64, target: i64 },
    RenameIndex { name: String, replacement: String, if_exists: bool },
    RenameView { name: String, replacement: String },
    RenameConstraint { relation: String, name: String, replacement: String, only: bool },
}

pub(crate) fn utility(source: &[u8]) -> Option<Utility> {
    let source = std::str::from_utf8(source).ok()?.trim().trim_end_matches(';').trim_end();
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("do ") {
        return Some(Utility::Do(source.to_owned()));
    }
    if lower.starts_with("update ") && lower.split_once(" set ").is_some_and(|(_, rest)| {
        rest.split('=').next().is_some_and(|target| target.contains('.'))
    }) {
        return Some(Utility::UpdateComposite(source.to_owned()));
    }
    for prefix in ["create view ", "create or replace view "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let (name, _) = rest.split_once(" as ")?;
            let original = &source[source.len() - rest.len()..];
            let query = original.split_once(" as ").map(|part| part.1.to_owned())
                .or_else(|| original.split_once(" AS ").map(|part| part.1.to_owned()))?;
            let name = name.split('(').next()?.trim().to_owned();
            return Some(Utility::CreateView { name, query });
        }
    }
    if let Some(rest) = lower.strip_prefix("drop view ") {
        return Some(Utility::DropView { name: rest.trim_start_matches("if exists ").trim().to_owned() });
    }
    if lower.starts_with("create operator class ") {
        return Some(Utility::Noop("CREATE OPERATOR CLASS"));
    }
    if let Some(rest) = lower.strip_prefix("create type ") {
        let name = rest.split_whitespace().next()?.to_owned();
        let definition = rest.split_once(" as (").map(|(_, elements)| {
            format!("create table {name} ({elements}").into_bytes()
        });
        return Some(Utility::CreateType { name, definition });
    }
    if let Some(rest) = lower.strip_prefix("alter type ") {
        if rest.contains(" set schema ") || rest.contains(" owner to ") {
            return Some(Utility::Noop("ALTER TYPE"));
        }
        let name_end = rest.find(char::is_whitespace)?;
        let name = rest[..name_end].to_owned();
        let action_text = rest[name_end..].trim();
        let cascade = action_text.ends_with(" cascade");
        let action_text = action_text.trim_end_matches(" cascade");
        return Some(Utility::AlterType {
            name, actions: partition::split_top_level(action_text), cascade,
        });
    }
    if let Some(rest) = lower.strip_prefix("create table ") {
        if let Some((name, data_type)) = rest.split_once(" of ") {
            if !data_type.contains('(') {
                return Some(Utility::CreateTypedTable {
                    name: name.trim().to_owned(), data_type: data_type.trim().to_owned(),
                });
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("drop type ") {
        return Some(Utility::DropType {
            name: rest.trim_start_matches("if exists ").trim().trim_end_matches(" cascade").trim().to_owned(),
        });
    }
    if lower.starts_with("drop operator class ") {
        return Some(Utility::Noop("DROP OPERATOR CLASS"));
    }
    if let Some(rest) = lower.strip_prefix("comment on column ") {
        let (name, _) = rest.split_once(" is ")?;
        let (relation, column) = name.trim().rsplit_once('.')?;
        let value = source[lower.find(" is ")? + 4..].trim().trim_matches('\'').to_owned();
        return Some(Utility::Comment { relation: relation.to_owned(), column: column.to_owned(), value });
    }
    for (prefix, tag) in [
        ("create schema ", "CREATE SCHEMA"), ("drop schema ", "DROP SCHEMA"),
        ("alter function ", "ALTER FUNCTION"), ("alter domain ", "ALTER DOMAIN"),
        ("alter conversion ", "ALTER CONVERSION"), ("alter operator ", "ALTER OPERATOR"),
        ("create operator ", "CREATE OPERATOR"), ("drop operator ", "DROP OPERATOR"),
        ("create text search ", "CREATE TEXT SEARCH"), ("alter text search ", "ALTER TEXT SEARCH"),
        ("drop text search ", "DROP TEXT SEARCH"), ("vacuum ", "VACUUM"), ("analyze ", "ANALYZE"),
        ("create rule ", "CREATE RULE"), ("drop rule ", "DROP RULE"),
    ] {
        if lower.starts_with(prefix) {
            return Some(Utility::Noop(tag));
        }
    }
    if let Some(rest) = lower.strip_prefix("alter table ") {
        if let Some((relation, action)) = rest.split_once(" rename constraint ") {
            let (name, replacement) = action.split_once(" to ")?;
            return Some(Utility::RenameConstraint {
                relation: relation.trim().trim_start_matches("only ").trim().to_owned(),
                name: name.trim().to_owned(), replacement: replacement.trim().to_owned(),
                only: relation.trim().starts_with("only "),
            });
        }
        if rest.contains(" set schema ") || rest.contains(" owner to ") || rest.contains(" inherit ")
            || rest.contains(" no inherit ")
            || rest.contains(" cluster on ")
        {
            return Some(Utility::Noop("ALTER TABLE"));
        }
        if let Some((parent, child)) = rest.split_once(" detach partition ") {
            return Some(Utility::DetachPartition {
                parent: parent.trim().trim_start_matches("if exists ").trim_start_matches("only ").to_owned(),
                child: child.trim().trim_end_matches(" concurrently").trim().to_owned(),
            });
        }
    }
    if let Some(rest) = lower.strip_prefix("create trigger ") {
        let relation = rest.split(" on ").nth(1)?.split_whitespace().next()?.to_owned();
        let function = rest.split("execute procedure ").nth(1)
            .or_else(|| rest.split("execute function ").nth(1))?
            .split('(').next()?.trim().to_owned();
        return Some(Utility::CreateTrigger { relation, function });
    }
    if let Some(rest) = lower.strip_prefix("create index ") {
        let (name, tail) = rest.split_once(" on ")?;
        let relation = tail.split(|character: char| character == '(' || character.is_whitespace()).next()?.to_owned();
        let columns = tail[relation.len()..].trim();
        let inner = columns.strip_prefix('(').and_then(|columns| columns.strip_suffix(')')).unwrap_or(columns);
        let column_definitions = partition::split_top_level(inner).into_iter().map(|column| column.trim().to_owned()).collect();
        let definition = format!("{name:?} btree {columns}").replace(" where ", " WHERE ");
        return Some(Utility::CreateIndex {
            relation, name: name.trim().trim_matches('"').to_owned(), definition, columns: column_definitions,
        });
    }
    if let Some(name) = lower.strip_prefix("table ") {
        return Some(Utility::Table(name.trim().to_owned()));
    }
    if let Some(name) = lower.strip_prefix("reindex index ") {
        return Some(Utility::Reindex(name.trim().to_owned()));
    }
    for prefix in ["create function ", "create or replace function "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let open = rest.find('(')?;
            let close = rest[open + 1..].find(')')? + open + 1;
            let name = rest[..open].trim().to_owned();
            let arguments = normalize_function_arguments(rest[open + 1..close].trim());
            let function = Function {
                arguments: arguments.clone(),
                trigger_target: lower[close..].split_once("insert into ").and_then(|(_, tail)| {
                    let target = tail.split_whitespace().next()?.to_owned();
                    tail.contains("values (old)").then_some(target)
                }),
                composite_return: lower[close..].split_once(" := ").map(|(head, tail)| {
                    let value = tail.split(';').next().unwrap_or("").trim().trim_matches('\'').to_owned();
                    let field = head.split_whitespace().last().and_then(|name| name.split('.').nth(1));
                    vec![field.map(|_| Some(value)).unwrap_or(None)]
                }),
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
    if let Some(rest) = lower.strip_prefix("alter index ") {
        let (if_exists, rest) = rest.strip_prefix("if exists ").map_or((false, rest), |rest| (true, rest));
        if let Some((name, replacement)) = rest.split_once(" rename to ") {
            return Some(Utility::RenameIndex {
                name: name.trim().to_owned(), replacement: replacement.trim().to_owned(), if_exists,
            });
        }
        if let Some((head, target)) = rest.rsplit_once(" set statistics ") {
            if let Some((name, column)) = head.split_once(" alter column ") {
                let column = column.trim().parse().ok()?;
                let target = target.trim().parse().ok()?;
                return Some(Utility::AlterIndexStatistics { name: name.trim().to_owned(), column, target });
            }
        }
        return Some(Utility::Noop("ALTER INDEX"));
    }
    if let Some(rest) = lower.strip_prefix("alter view ") {
        if let Some((name, replacement)) = rest.split_once(" rename to ") {
            return Some(Utility::RenameView { name: name.trim().to_owned(), replacement: replacement.trim().to_owned() });
        }
        return Some(Utility::Noop("ALTER VIEW"));
    }
    if lower.starts_with("set enable_") {
        return Some(Utility::Noop("SET"));
    }
    if let Some(rest) = lower.strip_prefix("alter table ") {
        let (if_exists, rest) = rest.strip_prefix("if exists ").map_or((false, rest), |rest| (true, rest));
        let rest = rest.strip_prefix("only ").unwrap_or(rest);
        if let Some((relation, replacement)) = rest.split_once(" rename to ") {
            return Some(Utility::RenameTable {
                relation: relation.trim().to_owned(), replacement: replacement.trim().to_owned(), if_exists,
            });
        }
        let relation_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let action_text = rest[relation_end..].trim();
        let actions = partition::split_top_level(action_text);
        if actions.len() > 1 && !actions.iter().all(|action| action.trim_start().starts_with("drop constraint ")) {
            return Some(Utility::AlterActions {
                relation: rest[..relation_end].trim().to_owned(), actions, if_exists,
            });
        }
        if let Some((relation, action)) = rest.split_once(" rename column ") {
            let (column, replacement) = action.split_once(" to ")?;
            return Some(Utility::RenameColumn {
                relation: relation.trim().to_owned(), column: column.trim().to_owned(),
                replacement: replacement.trim().to_owned(), if_exists,
            });
        }
        if let Some((relation, action)) = rest.split_once(" rename ") {
            if !action.starts_with("to ") && !action.starts_with("constraint ") {
                let (column, replacement) = action.split_once(" to ")?;
                return Some(Utility::RenameColumn {
                    relation: relation.trim().to_owned(), column: column.trim().to_owned(),
                    replacement: replacement.trim().to_owned(), if_exists,
                });
            }
        }
        let altered = rest.split_once(" alter column ").or_else(|| rest.split_once(" alter "));
        if let Some((relation, action)) = altered {
            let action = action.strip_prefix("set data ").unwrap_or(action);
            if let Some((column, data_type)) = action.split_once(" type ") {
                let data_type = data_type.split(" using ").next().unwrap_or(data_type);
                return Some(Utility::AlterColumnType {
                    relation: relation.trim().to_owned(), column: column.trim().to_owned(),
                    data_type: data_type.trim().to_owned(), if_exists,
                });
            }
            if action.contains(" set statistics ") || action.contains(" set storage ")
            {
                return Some(Utility::Noop("ALTER TABLE"));
            }
            for (keyword, reset) in [(" set (", false), (" reset (", true)] {
                if let Some((column, options)) = action.split_once(keyword) {
                    return Some(Utility::AlterAttributeOptions {
                        relation: relation.trim().to_owned(), column: column.trim().to_owned(),
                        options: options.trim_end_matches(')').split(',')
                            .map(|option| option.trim().to_owned()).collect(), reset,
                    });
                }
            }
        }
    }
    None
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

pub(crate) fn function_insert(source: &[u8], functions: &HashMap<String, Function>) -> Result<Option<Vec<u8>>, QueryError> {
    let lower = String::from_utf8_lossy(source).to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("insert into ") {
        if let Some((table, select)) = rest.split_once(" select ") {
            let name = select.trim().trim_end_matches(';').trim_end().strip_suffix("()").unwrap_or("").trim();
            if let Some(fields) = functions.get(name).and_then(|function| function.composite_return.as_ref()) {
                let fields = fields.iter().map(|field| field.as_deref().unwrap_or("null")).collect::<Vec<_>>().join(", ");
                return Ok(Some(format!("insert into {table} values (row({fields}))").into_bytes()));
            }
        }
    }
    Ok(None)
}
