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

#[derive(Clone)]
pub(crate) struct Function {
    pub arguments: String,
    pub returns_setof: bool,
    pub mutable: bool,
}

pub(crate) enum Utility {
    Noop(&'static str),
    Comment { relation: String, column: String, value: String },
    CreateIndex { relation: String, definition: String },
    CreateTrigger { relation: String, function: String },
    Table(String),
    Reindex(String),
    CreateFunction { name: String, function: Function },
    DropFunction { name: String, arguments: String },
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
    if let Some(rest) = lower.strip_prefix("comment on column ") {
        let (name, _) = rest.split_once(" is ")?;
        let (relation, column) = name.trim().rsplit_once('.')?;
        let value = source[lower.find(" is ")? + 4..].trim().trim_matches('\'').to_owned();
        return Some(Utility::Comment { relation: relation.to_owned(), column: column.to_owned(), value });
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
