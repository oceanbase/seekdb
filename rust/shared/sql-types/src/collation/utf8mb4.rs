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

use super::weights::GENERAL_PAGE_INDEX;
use tables::{ALPHANUMERIC_PAGE_INDEX, ALPHANUMERIC_PAGES, BYTE_CLASSES, LOWERCASE_PAGES};

const ALPHANUMERIC: u8 = 0o007;
const SPACE_CONTROL_OR_PUNCTUATION: u8 = 0o070;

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

pub fn byte_is_alphanumeric(byte: u8) -> bool {
    BYTE_CLASSES[usize::from(byte)] & ALPHANUMERIC != 0
}

pub fn byte_is_space_control_or_punctuation(byte: u8) -> bool {
    BYTE_CLASSES[usize::from(byte)] & SPACE_CONTROL_OR_PUNCTUATION != 0
}
