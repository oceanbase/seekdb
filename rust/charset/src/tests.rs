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

use super::*;
use std::borrow::Cow;

#[test]
fn utf8_ranges_and_conversion_are_strict_only_where_scanned() {
    let cs = CharacterSet::Utf8mb4;
    for s in ["", "a\0b", "中😀", "e\u{301}"] {
        let bytes = s.as_bytes();
        assert_eq!(cs.decode(bytes).unwrap(), s);
        assert_eq!(cs.encode(s).unwrap(), bytes);
        assert_eq!(cs.char_count(bytes), Ok(s.chars().count()));
        assert!(
            matches!(cs.convert_to(cs, bytes), Ok(Cow::Borrowed(b)) if b.as_ptr() == bytes.as_ptr())
        );
        for limit in 0..=bytes.len() + 1 {
            let end = s.floor_char_boundary(limit.min(bytes.len()));
            assert_eq!(cs.prefix_by_bytes(bytes, limit), Ok(&bytes[..end]));
        }
    }
    for bad in [
        &b"\xff"[..],
        b"\x80",
        b"\xf0\x90",
        b"\xc0\x80",
        b"\xed\xa0\x80",
        b"\xf4\x90\x80\x80",
    ] {
        let bytes = [b"A", bad].concat();
        let error = EncodingError::InvalidInput { valid_up_to: 1 };
        assert_eq!(cs.validate(&bytes), Err(error));
        assert_eq!(cs.decode(&bytes), Err(error));
        assert_eq!(cs.char_count(&bytes), Err(error));
        assert_eq!(cs.convert_to(cs, &bytes), Err(error));
        assert_eq!(
            cs.char_widths(&bytes).collect::<Vec<_>>(),
            [Ok(1), Err(error)]
        );
        assert_eq!(cs.prefix_by_chars(&bytes, 1), Ok((1, 1)));
        assert_eq!(cs.char_range(&bytes, 1, 1), Err(error));
        assert_eq!(cs.prefix_by_bytes(&bytes, bytes.len()), Err(error));
    }
    assert_eq!(cs.char_range("é🙂Z".as_bytes(), 1, usize::MAX), Ok(2..7));
    let mut v = vec![b'a'];
    assert_eq!(
        cs.append_spaces(&mut v, usize::MAX),
        Err(EncodingError::Capacity)
    );
    cs.append_spaces(&mut v, 2).unwrap();
    assert_eq!(&v, b"a  ");
}

#[test]
fn comparison_and_hash_share_the_selected_padding() {
    use std::hash::{DefaultHasher, Hasher};
    let rule = TextCollation::C;
    for pad in [Padding::Preserve, Padding::TrimTrailingSpaces] {
        let key = |s: &[u8]| {
            let mut h = DefaultHasher::new();
            rule.hash_into(s, pad, &mut h);
            h.finish()
        };
        for suffix in ["", "  ", "\t", "\u{a0}"] {
            let b = format!("a{suffix}");
            let (a, b) = (b"a".as_slice(), b.as_bytes());
            let equal = rule.equals(a, b, pad);
            assert_eq!(
                equal,
                suffix.is_empty() || (pad == Padding::TrimTrailingSpaces && suffix == "  ")
            );
            assert_eq!(
                rule.compare_with_padding(a, b, pad),
                rule.compare_with_padding(b, a, pad).reverse()
            );
            if equal {
                assert_eq!(key(a), key(b));
            }
        }
    }
}

#[test]
fn incremental_scanning_matches_strict_decoding_at_utf8_boundaries() {
    let cs = CharacterSet::Utf8mb4;
    for lead in 0..=255 {
        for next in [0, 0x7f, 0x80, 0x8f, 0x90, 0x9f, 0xa0, 0xbf, 0xc0, 0xff] {
            for end in [0x7f, 0x80, 0xbf, 0xc0] {
                let sample = [b'a', lead, next, 0x80, end];
                for len in 1..=sample.len() {
                    let input = &sample[..len];
                    let actual = cs.char_widths(input).try_fold(0, |n, w| w.map(|_| n + 1));
                    assert_eq!(actual, cs.char_count(input), "{input:x?}");
                }
            }
        }
    }
}
