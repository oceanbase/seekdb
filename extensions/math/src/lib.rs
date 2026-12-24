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

extern crate scalar_sdk as wit_bindgen;
wit_bindgen::generate!({
    world: "math",
    inline: r#"
        package example:math;

        world math {
            export add: func(a: f64, b: f64) -> f64;
            export sub: func(a: f64, b: f64) -> f64;
            export in-range: func(x: f64, min: f64, max: f64) -> bool;
        }
    "#,
});

struct Math;

impl Guest for Math {
    fn add(a: f64, b: f64) -> f64 {
        a + b
    }

    fn sub(a: f64, b: f64) -> f64 {
        a - b
    }

    fn in_range(x: f64, min: f64, max: f64) -> bool {
        min <= x && x <= max
    }
}

export!(Math);
