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

use super::identifier::format_schema_identifier;

#[cxx::bridge(namespace = "oceanbase::sql::text")]
mod ffi {
    struct SqlTextMode {
        ansi_quotes: bool,
        no_backslash_escapes: bool,
        pipes_as_concat: bool,
        high_not_precedence: bool,
        real_as_float: bool,
    }
    struct DdlTextPrefix {
        length: usize,
        available: bool,
        stack_limit: bool,
    }
    enum OutlineStatus {
        Ok,
        Unsupported,
        Syntax,
    }
    struct OutlineText {
        status: OutlineStatus,
        text: Vec<u8>,
    }
    struct SqlTextStackBounds {
        low: usize,
        high: usize,
    }
    enum DigestStatus {
        Ok,
        Empty,
        Argument,
        StackLimit,
        Unsupported,
        InvalidOutline,
        Syntax,
    }
    struct DigestText {
        status: DigestStatus,
        text: Vec<u8>,
        error_start: usize,
        error_end: usize,
    }
    extern "Rust" {
        fn ddl_text_prefix(
            sql: &[u8],
            mode: SqlTextMode,
            bounds: SqlTextStackBounds,
        ) -> DdlTextPrefix;
        fn render_catalog_outline(sql: &[u8], hint: &[u8], mode: SqlTextMode) -> OutlineText;
        fn statement_digest_text(
            sql: &[u8],
            mode: SqlTextMode,
            preserve_case: bool,
            no_unsigned_subtraction: bool,
            bounds: SqlTextStackBounds,
        ) -> DigestText;
        fn format_schema_identifier(ident: &[u8], quote: bool, ansi_quotes: bool) -> Vec<u8>;
    }
}

fn statement_digest_text(
    sql: &[u8],
    mode: ffi::SqlTextMode,
    preserve_case: bool,
    no_unsigned_subtraction: bool,
    bounds: ffi::SqlTextStackBounds,
) -> ffi::DigestText {
    use super::digest::DigestError;
    use ffi::DigestStatus as Status;
    let mode = mode.into();
    let bounds = parser::StackBounds {
        low: bounds.low,
        high: bounds.high,
    };
    let result =
        super::digest::digest_text(sql, mode, preserve_case, no_unsigned_subtraction, bounds);
    let (status, text, error_start, error_end) = match result {
        Ok(text) => (Status::Ok, text, 0, 0),
        Err(DigestError::Syntax { source, start, end }) => (Status::Syntax, source, start, end),
        Err(DigestError::Empty) => (Status::Empty, Vec::new(), 0, 0),
        Err(DigestError::Argument) => (Status::Argument, Vec::new(), 0, 0),
        Err(DigestError::Stack) => (Status::StackLimit, Vec::new(), 0, 0),
        Err(DigestError::Unsupported) => (Status::Unsupported, Vec::new(), 0, 0),
        Err(DigestError::InvalidOutline) => (Status::InvalidOutline, Vec::new(), 0, 0),
    };
    ffi::DigestText {
        status,
        text,
        error_start,
        error_end,
    }
}

impl From<ffi::SqlTextMode> for parser::SqlMode {
    fn from(mode: ffi::SqlTextMode) -> Self {
        Self {
            ansi_quotes: mode.ansi_quotes,
            no_backslash_escapes: mode.no_backslash_escapes,
            pipes_as_concat: mode.pipes_as_concat,
            high_not_precedence: mode.high_not_precedence,
            real_as_float: mode.real_as_float,
        }
    }
}

fn render_catalog_outline(sql: &[u8], hint: &[u8], mode: ffi::SqlTextMode) -> ffi::OutlineText {
    use super::outline::OutlineError;
    let (status, text) = match super::outline::render(sql, hint, mode.into()) {
        Ok(text) => (ffi::OutlineStatus::Ok, text),
        Err(OutlineError::Syntax) => (ffi::OutlineStatus::Syntax, Vec::new()),
        Err(OutlineError::MixedParameters) => (ffi::OutlineStatus::Unsupported, Vec::new()),
    };
    ffi::OutlineText { status, text }
}

fn ddl_text_prefix(
    sql: &[u8],
    mode: ffi::SqlTextMode,
    bounds: ffi::SqlTextStackBounds,
) -> ffi::DdlTextPrefix {
    let bounds = parser::StackBounds {
        low: bounds.low,
        high: bounds.high,
    };
    let prefix = super::ddl_prefix(sql, mode.into(), bounds);
    ffi::DdlTextPrefix {
        length: prefix.length.unwrap_or(0),
        available: prefix.length.is_some(),
        stack_limit: prefix.stack_limit,
    }
}
