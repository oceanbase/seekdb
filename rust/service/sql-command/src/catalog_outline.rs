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

use sql_parser::{insert_outline_hint, scan_sql, ScanOptions, SqlMode};

#[derive(Debug)]
pub(crate) enum OutlineError {
    Syntax,
    MixedParameters,
}

pub(crate) fn render(sql: &[u8], hint: &[u8], mode: SqlMode) -> Result<Vec<u8>, OutlineError> {
    let scanned = scan_sql(
        sql,
        ScanOptions {
            mode,
            parameterize: false,
            filter_hints: true,
            format: false,
            batch_statement: false,
            preserve_case: false,
        },
    );
    if !scanned.error.is_empty() {
        return Err(OutlineError::Syntax);
    }
    if scanned.ordinal_parameters > 0 && !scanned.parameter_names.is_empty() {
        return Err(OutlineError::MixedParameters);
    }
    let text = insert_outline_hint(&scanned.sql, hint, mode);
    if text.is_empty() {
        Err(OutlineError::Syntax)
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_outline_with_original_literals_and_replacement_hint() {
        let text = render(b"SELECT /*+ old */ 'a'", b"/*+ new */", SqlMode::default()).unwrap();
        assert_eq!(text, b"SELECT /*+ new */ 'a'");
    }
}
