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

//! PostgreSQL object names shown by regclass and stored expressions.
//! All non-unreserved words need quotes, including type and column keywords.
//! Source: PostgreSQL 17 pg_get_keywords(), ordered by word.
//! ColId accepts unreserved and column-name keywords (category C).
#[rustfmt::skip]
const RESERVED_COLUMN_NAMES: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array",
    "as", "asc", "asymmetric", "authorization", "binary", "both",
    "case", "cast", "check", "collate", "collation", "column",
    "concurrently", "constraint", "create", "cross", "current_catalog", "current_date",
    "current_role", "current_schema", "current_time", "current_timestamp", "current_user", "default",
    "deferrable", "desc", "distinct", "do", "else", "end",
    "except", "false", "fetch", "for", "foreign", "freeze",
    "from", "full", "grant", "group", "having", "ilike",
    "in", "initially", "inner", "intersect", "into", "is",
    "isnull", "join", "lateral", "leading", "left", "like",
    "limit", "localtime", "localtimestamp", "natural", "not", "notnull",
    "null", "offset", "on", "only", "or", "order",
    "outer", "overlaps", "placing", "primary", "references", "returning",
    "right", "select", "session_user", "similar", "some", "symmetric",
    "system_user", "table", "tablesample", "then", "to", "trailing",
    "true", "union", "unique", "user", "using", "variadic",
    "verbose", "when", "where", "window", "with",
];

#[rustfmt::skip]
const COLUMN_KEYWORDS: &[&str] = &[
    "between", "bigint", "bit", "boolean", "char", "character",
    "coalesce", "dec", "decimal", "exists", "extract", "float",
    "greatest", "grouping", "inout", "int", "integer", "interval",
    "json", "json_array", "json_arrayagg", "json_exists", "json_object", "json_objectagg",
    "json_query", "json_scalar", "json_serialize", "json_table", "json_value", "least",
    "merge_action", "national", "nchar", "none", "normalize", "nullif",
    "numeric", "out", "overlay", "position", "precision", "real",
    "row", "setof", "smallint", "substring", "time", "timestamp",
    "treat", "trim", "values", "varchar", "xmlattributes", "xmlconcat",
    "xmlelement", "xmlexists", "xmlforest", "xmlnamespaces", "xmlparse", "xmlpi",
    "xmlroot", "xmlserialize", "xmltable",
];

/// PostgreSQL 17 type/function keywords (pg_get_keywords category T).
/// They can name a function even where ColId would reject the same word.
pub fn type_function_keyword(name: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "authorization", "binary", "collation", "concurrently", "cross", "current_schema",
        "freeze", "full", "ilike", "inner", "is", "isnull", "join", "left", "like", "natural",
        "notnull", "outer", "overlaps", "right", "similar", "tablesample", "verbose",
    ];
    KEYWORDS.binary_search(&name.to_ascii_lowercase().as_str()).is_ok()
}

pub fn reserved_column_name(name: &str) -> bool {
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        RESERVED_COLUMN_NAMES.binary_search(&name.to_ascii_lowercase().as_str()).is_ok()
    } else {
        RESERVED_COLUMN_NAMES.binary_search(&name).is_ok()
    }
}

pub(super) fn unquoted(name: &str) -> bool {
    name.starts_with(|c: char| c == '_' || c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c == b'_' || c.is_ascii_lowercase() || c.is_ascii_digit())
        && RESERVED_COLUMN_NAMES.binary_search(&name).is_err()
        && COLUMN_KEYWORDS.binary_search(&name).is_err()
}

pub fn clip(text: &str, suffix_bytes: usize) -> &str {
    let mut end = text.len().min(63usize.saturating_sub(suffix_bytes));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn unique(base: &str, taken: &mut std::collections::BTreeSet<String>) -> String {
    let mut name = clip(base, 0).to_owned();
    let mut suffix = 0;
    while !taken.insert(name.clone()) {
        suffix += 1;
        let tail = format!("_{suffix}");
        name = format!("{}{tail}", clip(base, tail.len()));
    }
    name
}

pub fn quote(name: String) -> String {
    if unquoted(&name) {
        name
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// PostgreSQL 19 keyword metadata, ordered by the C collation. The three
/// columns are the spelling, parser category and bare-label permission.
pub fn keywords() -> impl Iterator<Item = (&'static str, &'static str, bool)> {
    include_str!("keywords.txt").lines().map(|line| {
        let (word, flags) = line.split_once('|').expect("keyword spelling");
        let (category, bare) = flags.split_once('|').expect("keyword flags");
        (word, category, bare == "t")
    })
}
