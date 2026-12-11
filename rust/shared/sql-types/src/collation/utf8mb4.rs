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

mod tables;

use super::decode_utf8;
use super::weights::GENERAL_PAGE_INDEX;
use tables::{ALPHANUMERIC_PAGE_INDEX, ALPHANUMERIC_PAGES, LOWERCASE_PAGES};

/// Return the width indicated by the leading byte. Zero denotes an invalid lead.
/// Decoding the entire unit is a separate operation.
#[inline]
pub fn leading_byte_width(lead: u8) -> usize {
    match lead {
        0..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 0,
    }
}

pub fn lowercase(code: u32) -> u32 {
    if code < 0x80 {
        return u32::from((code as u8).to_ascii_lowercase());
    }
    let Ok(bmp) = u16::try_from(code) else {
        return code;
    };
    let page = GENERAL_PAGE_INDEX[usize::from(bmp >> 8)];
    if page == u8::MAX {
        code
    } else {
        u32::from(LOWERCASE_PAGES[usize::from(page)][usize::from(bmp & 0xff)])
    }
}

pub fn is_alphanumeric(code: u32) -> bool {
    u16::try_from(code).is_ok_and(|bmp| {
        let page = usize::from(ALPHANUMERIC_PAGE_INDEX[usize::from(bmp >> 8)]);
        let low = usize::from(bmp & 0xff);
        ALPHANUMERIC_PAGES[page][low / 64] & (1 << (low % 64)) != 0
    })
}

/// Append the database lowercase mapping, retaining at most the input's encoded length.
pub fn append_lowercase(output: &mut Vec<u8>, mut source: &[u8]) {
    if source.is_ascii() {
        output.extend(source.iter().map(u8::to_ascii_lowercase));
        return;
    }

    let end = output.len() + source.len();
    while let Some((code, width)) = decode_utf8(source) {
        let mut buffer = [0; 4];
        let bytes = if let Some(lowercase) = char::from_u32(lowercase(code)) {
            lowercase.encode_utf8(&mut buffer).as_bytes()
        } else {
            // UTF8MB4 storage permits encoded surrogates. They have no case mapping.
            &source[..width]
        };
        if bytes.len() > end - output.len() {
            break;
        }
        output.extend_from_slice(bytes);
        source = &source[width..];
    }
}
