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

use crate::number::SqlNumber;

#[sql_function(name = "wasm_add", types(i32, i64, f32, f64 = "add"))]
fn add<T: SqlNumber>(a: T, b: T) -> T {
    a.sql_add(b)
}

#[sql_function(name = "wasm_add", types(i32, i64, f32, f64))]
fn add_three<T: SqlNumber>(a: T, b: T, c: T) -> T {
    add(add(a, b), c)
}

#[sql_function(name = "wasm_sub")]
fn sub(a: f64, b: f64) -> f64 {
    a - b
}

#[sql_function(name = "wasm_in_range", types(i32, i64, f32, f64 = "in-range"))]
fn in_range<T: PartialOrd>(x: T, min: T, max: T) -> bool {
    min <= x && x <= max
}

#[sql_function(name = "wasm_min_int")]
fn min_int(a: i32, b: i32) -> i32 {
    a.min(b)
}

#[sql_function(name = "wasm_select_bigint")]
fn select_bigint(first: bool, a: i64, b: i64) -> i64 {
    if first { a } else { b }
}

#[sql_function(name = "wasm_abs", types(i32, i64, f32 = "abs-real", f64))]
fn abs<T: SqlNumber>(x: T) -> T {
    x.sql_abs()
}

#[sql_function(name = "wasm_reverse")]
fn reverse_text(input: String) -> String {
    input.chars().rev().collect()
}

#[sql_function(name = "wasm_reverse")]
fn reverse_bytes(mut input: Vec<u8>) -> Vec<u8> {
    input.reverse();
    input
}

#[sql_function(name = "wasm_byte_length")]
fn byte_length(input: Vec<u8>) -> i64 {
    input.len() as i64
}
