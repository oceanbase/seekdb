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

pub(crate) fn format_schema_identifier(ident: &[u8], quote: bool, ansi_quotes: bool) -> Vec<u8> {
    if !quote && !sql_parser::identifier_requires_quotes(ident) {
        return ident.to_vec();
    }
    let mut text = Vec::with_capacity(ident.len() + 2);
    if ansi_quotes {
        text.push(b'"');
        let mut bytes = ident.iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            if byte == b'"' {
                text.push(byte);
            } else if byte == b'`' && bytes.peek() == Some(&byte) {
                bytes.next();
            }
            text.push(byte);
        }
        text.push(b'"');
    } else {
        text.push(b'`');
        text.extend_from_slice(ident);
        text.push(b'`');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_identifiers_follow_show_create_quoting_modes() {
        assert_eq!(format_schema_identifier(b"plain", false, false), b"plain");
        assert_eq!(
            format_schema_identifier(b"select", false, false),
            b"`select`"
        );
        assert_eq!(format_schema_identifier(b"plain", true, true), b"\"plain\"");
        assert_eq!(
            format_schema_identifier(b"a\"``b", true, true),
            b"\"a\"\"`b\""
        );
    }
}
