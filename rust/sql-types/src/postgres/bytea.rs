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

/// In escape output every nonprintable byte is octal. This differs from
/// encode(..., 'escape'), which preserves ASCII control bytes except NUL.
pub fn bytea_output(bytes: &[u8], escape: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if escape {
        for &byte in bytes {
            match byte {
                b'\\' => out.push_str(r"\\"),
                32..=126 => out.push(char::from(byte)),
                _ => write!(out, "\\{byte:03o}").unwrap(),
            }
        }
    } else {
        out.reserve(2 + 2 * bytes.len());
        out.push_str(r"\x");
        for byte in bytes {
            write!(out, "{byte:02x}").unwrap();
        }
    }
    out
}
