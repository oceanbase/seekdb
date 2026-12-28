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

wit_bindgen::generate!({
    world: "math",
    inline: r#"
        package example:math;

        world math {
            export add-i32: func(a: s32, b: s32) -> s32;
            export add-i64: func(a: s64, b: s64) -> s64;
            export add-f32: func(a: f32, b: f32) -> f32;
            export add: func(a: f64, b: f64) -> f64;
            export sub: func(a: f64, b: f64) -> f64;
            export min-int: func(a: s32, b: s32) -> s32;
            export select-bigint: func(first: bool, a: s64, b: s64) -> s64;
            export abs-real: func(x: f32) -> f32;
            export reverse-text: func(input: string) -> string;
            export reverse-bytes: func(input: list<u8>) -> list<u8>;
            export byte-length: func(input: list<u8>) -> s64;
            export in-range: func(x: f64, min: f64, max: f64) -> bool;
        }
    "#,
});

struct Math;

impl Guest for Math {
    // Trap directly on overflow so release builds cannot wrap and the panic
    // handler does not need WASI imports to report a failure.
    fn add_i32(a: i32, b: i32) -> i32 {
        a.checked_add(b)
            .unwrap_or_else(|| core::arch::wasm32::unreachable())
    }

    fn add_i64(a: i64, b: i64) -> i64 {
        a.checked_add(b)
            .unwrap_or_else(|| core::arch::wasm32::unreachable())
    }

    fn add_f32(a: f32, b: f32) -> f32 {
        a + b
    }

    fn add(a: f64, b: f64) -> f64 {
        a + b
    }

    fn sub(a: f64, b: f64) -> f64 {
        a - b
    }

    fn min_int(a: i32, b: i32) -> i32 {
        a.min(b)
    }

    fn select_bigint(first: bool, a: i64, b: i64) -> i64 {
        if first { a } else { b }
    }

    fn abs_real(x: f32) -> f32 {
        x.abs()
    }

    fn reverse_text(input: String) -> String {
        input.chars().rev().collect()
    }

    fn reverse_bytes(mut input: Vec<u8>) -> Vec<u8> {
        input.reverse();
        input
    }

    fn byte_length(input: Vec<u8>) -> i64 {
        input.len() as i64
    }

    fn in_range(x: f64, min: f64, max: f64) -> bool {
        min <= x && x <= max
    }
}

export!(Math);
