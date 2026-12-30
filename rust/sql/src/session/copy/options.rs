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

use parser::{Node, NodeKind};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{DateStyle, Encoding};
use std::collections::HashMap;

#[derive(Default)]
pub(super) enum Columns {
    #[default]
    None,
    All,
    Names(Vec<Vec<u8>>),
}

impl Columns {
    fn parse(node: Option<&&Node>) -> error::Result<Self> {
        let Some(option) = node else { return Ok(Self::None) };
        match option.copy_arguments() {
            [arg] if arg.kind() == NodeKind::Star => Ok(Self::All),
            [] => Err(invalid(format!(r#"argument to option "{}" must be a list of column names"#,
                String::from_utf8_lossy(option.as_text())))),
            list => Ok(Self::Names(list.iter().map(|n| n.as_text().to_vec()).collect())),
        }
    }

    pub(super) fn resolve(
        &self, option: &str, names: &[&[u8]], schema: &[catalog_types::Column],
    ) -> error::Result<Vec<bool>> {
        let mut chosen = vec![matches!(self, Self::All); names.len()];
        if let Self::Names(list) = self {
            for name in list {
                let text = String::from_utf8_lossy(name);
                let slot = names.iter().position(|v| *v == name).ok_or_else(|| {
                    if schema.iter().any(|c| c.visibility == catalog_types::ColumnVisibility::Visible && c.name == *name) {
                        Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                            format!(r#"{option} column "{text}" not referenced by COPY"#))
                    } else {
                        Diagnostic::error(SqlState::UNDEFINED_COLUMN, format!(r#"column "{text}" does not exist"#))
                    }
                })?;
                if std::mem::replace(&mut chosen[slot], true) {
                    return Err(Diagnostic::error(SqlState::DUPLICATE_COLUMN,
                        format!(r#"column "{text}" specified more than once"#)).into());
                }
            }
        }
        Ok(chosen)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OnError { Stop, Ignore, SetNull }

pub(super) struct Options {
    pub on_error: OnError,
    pub reject_limit: Option<u64>,
    pub verbose: bool,
    pub silent: bool,
    pub binary: bool,
    pub csv: bool,
    pub json: bool,
    pub force_array: bool,
    pub freeze: bool,
    pub header: u64,
    pub match_header: bool,
    pub delimiter: u8,
    pub quote: u8,
    pub escape: u8,
    pub null: Vec<u8>,
    pub default: Option<Vec<u8>>,
    pub force_quote: Columns,
    pub force_null: Columns,
    pub force_not_null: Columns,
    pub encoding: Encoding,
    pub bytea_escape: bool,
    pub date_style: DateStyle,
}

fn invalid(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message.into()).into()
}

fn unsupported(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message.into()).into()
}

fn flag(value: &str) -> Option<bool> {
    match value {
        "true" | "t" | "yes" | "y" | "1" | "on" => Some(true),
        "false" | "f" | "no" | "n" | "0" | "off" => Some(false),
        _ => None,
    }
}

impl Options {
    pub(super) fn parse(session: &super::Session, items: &[Node], input: bool) -> error::Result<Self> {
        let mut args = HashMap::new();
        for item in items {
            let name = std::str::from_utf8(item.as_text())?;
            if args.insert(name, item).is_some() {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, "conflicting or redundant options")
                    .at_offset(item.span().start).into());
            }
            if !matches!(name, "format" | "delimiter" | "null" | "default" | "quote" | "escape"
                | "encoding" | "header" | "freeze" | "force_quote" | "force_not_null" | "force_null"
                | "convert_selectively" | "on_error" | "log_verbosity" | "reject_limit" | "force_array") {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, format!(r#"option "{name}" not recognized"#))
                    .at_offset(item.span().start).into());
            }
        }
        let raw = |key: &str| args.get(key)?.copy_arguments().first().map(Node::as_text);
        let word = |key: &str, default: &str| {
            raw(key).map(|v| String::from_utf8_lossy(v).to_ascii_lowercase()).unwrap_or_else(|| default.to_owned())
        };
        let format = word("format", "text");
        let csv = format == "csv";
        let json = format == "json";
        let binary = format == "binary";
        if !csv && !json && !binary && format != "text" {
            return Err(invalid(format!(r#"COPY format "{format}" not recognized"#)));
        }
        let mut header = 0;
        let mut match_header = false;
        if args.contains_key("header") {
            let h = word("header", "true");
            if h == "match" {
                if !input { return Err(unsupported(r#"cannot use "match" with HEADER in COPY TO"#)); }
                match_header = true;
                header = 1;
            } else if let Some(enabled) = flag(&h) {
                header = u64::from(enabled);
            } else if let Ok(count) = h.parse::<i32>() {
                if count < 0 { return Err(invalid("a negative integer value cannot be specified for header")); }
                if count > 1 && !input { return Err(unsupported("cannot use multi-line header in COPY TO")); }
                header = count as u64;
            } else {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                    r#"header requires a Boolean value, an integer value greater than or equal to zero, or the string "match""#).into());
            }
        }
        let on_error = word("on_error", "stop");
        for (key, value, valid) in [
            ("on_error", on_error.as_str(), &["ignore", "stop", "set_null"][..]),
            ("log_verbosity", &word("log_verbosity", "default"), &["default", "verbose", "silent"][..]),
        ] {
            if let Some(item) = args.get(key) {
                let error = if !input && key == "on_error" {
                    Some("COPY ON_ERROR cannot be used with COPY TO".to_owned())
                } else if !valid.contains(&value) {
                    Some(format!(r#"COPY {} "{value}" not recognized"#, key.to_ascii_uppercase()))
                } else { None };
                if let Some(error) = error {
                    return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, error)
                        .at_offset(item.span().start).into());
                }
            }
        }
        if binary || json {
            for key in ["delimiter", "null", "default", "header"] {
                if args.contains_key(key) {
                    let state = if key == "header" { SqlState::FEATURE_NOT_SUPPORTED } else { SqlState::SYNTAX_ERROR };
                    return Err(Diagnostic::error(state, format!("cannot specify {} in {} mode",
                        key.to_ascii_uppercase(), format.to_ascii_uppercase())).into());
                }
            }
        }
        for key in ["quote", "escape", "force_quote", "force_not_null", "force_null"] {
            if args.contains_key(key) && !csv {
                return Err(unsupported(format!("COPY {} requires CSV mode", key.to_ascii_uppercase())));
            }
        }
        if input && args.contains_key("force_quote") { return Err(unsupported("COPY FORCE_QUOTE cannot be used with COPY FROM")); }
        for key in ["force_not_null", "force_null", "freeze"] {
            if !input && args.contains_key(key) {
                return Err(invalid(format!("COPY {} cannot be used with COPY TO", key.to_ascii_uppercase())));
            }
        }
        if json && input { return Err(invalid("COPY FORMAT JSON is not supported for COPY FROM")); }
        if binary && on_error != "stop" { return Err(unsupported("only ON_ERROR STOP is allowed in BINARY mode")); }
        let force_array = args.contains_key("force_array") && flag(&word("force_array", "true"))
            .ok_or_else(|| invalid("force_array requires a Boolean value"))?;
        if force_array && !json { return Err(invalid("COPY FORCE_ARRAY can only be used with JSON mode")); }
        let mut reject_limit = None;
        if args.contains_key("reject_limit") {
            let limit = word("reject_limit", "").parse::<i64>().map_err(|_| invalid("invalid reject limit"))?;
            if limit <= 0 { return Err(invalid(format!("REJECT_LIMIT ({limit}) must be greater than zero"))); }
            reject_limit = Some(limit as u64);
            if on_error != "ignore" { return Err(invalid("COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE")); }
        }
        let byte = |name: &str, default: u8| match raw(name) {
            None => Ok(default),
            Some([v]) => Ok(*v),
            _ => Err(unsupported(format!("COPY {name} must be a single one-byte character"))),
        };
        let delimiter = byte("delimiter", if csv { b',' } else { b'\t' })?;
        let quote = byte("quote", b'"')?;
        let escape = byte("escape", quote)?;
        let null = raw("null").unwrap_or(if csv { b"" } else { br"\N" });
        if matches!(delimiter, b'\r' | b'\n') { return Err(invalid("COPY delimiter cannot be newline or carriage return")); }
        if csv && delimiter == quote { return Err(invalid("COPY delimiter and quote must be different")); }
        if !csv && b"\\.abcdefghijklmnopqrstuvwxyz0123456789".contains(&delimiter) {
            return Err(invalid(format!(r#"COPY delimiter cannot be "{}""#, char::from(delimiter))));
        }
        if null.contains(&delimiter) { return Err(invalid("COPY delimiter character must not appear in the NULL specification")); }
        if csv && null.contains(&quote) { return Err(invalid("CSV quote character must not appear in the NULL specification")); }
        if null.contains(&b'\r') || null.contains(&b'\n') { return Err(invalid("COPY null representation cannot use newline or carriage return")); }
        if let Some(default) = raw("default") {
            if !input { return Err(unsupported("COPY DEFAULT cannot be used with COPY TO")); }
            if default.contains(&b'\r') || default.contains(&b'\n') { return Err(invalid("COPY default representation cannot use newline or carriage return")); }
            if default.contains(&delimiter) { return Err(unsupported("COPY delimiter character must not appear in the DEFAULT specification")); }
            if csv && default.contains(&quote) { return Err(unsupported("CSV quote character must not appear in the DEFAULT specification")); }
            if default == null { return Err(unsupported("NULL specification and DEFAULT specification cannot be the same")); }
        }
        let freeze = args.contains_key("freeze") && flag(&word("freeze", "true"))
            .ok_or_else(|| invalid("freeze requires a Boolean value"))?;
        if args.contains_key("convert_selectively") {
            return Err(sql_error::unsupported());
        }
        Ok(Self {
            on_error: match on_error.as_str() {
                "ignore" => OnError::Ignore, "set_null" => OnError::SetNull, _ => OnError::Stop,
            },
            reject_limit,
            verbose: word("log_verbosity", "default") == "verbose",
            silent: word("log_verbosity", "default") == "silent",
            binary, csv, json, header, match_header, force_array, freeze, delimiter, quote, escape, null: null.to_vec(),
            default: raw("default").map(<[u8]>::to_vec),
            force_quote: Columns::parse(args.get("force_quote"))?,
            force_null: Columns::parse(args.get("force_null"))?,
            force_not_null: Columns::parse(args.get("force_not_null"))?,
            // Binary send/receive functions use the client encoding for text fields.
            encoding: session.copy_encoding(if binary { None } else { raw("encoding") })?,
            bytea_escape: session.bytea_output() == "escape",
            date_style: DateStyle::parse(session.date_style()),
        })
    }
}
