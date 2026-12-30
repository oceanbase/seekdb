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

use plugin_sdk::Error;

fn add([a, b]: [&[f64]; 2], out: &mut [f64]) -> Result<(), Error> {
    for (i, v) in out.iter_mut().enumerate() {
        *v = a[i] + b[i];
    }
    Ok(())
}
fn sub([a, b]: [&[f64]; 2], out: &mut [f64]) -> Result<(), Error> {
    for (i, v) in out.iter_mut().enumerate() {
        *v = a[i] - b[i];
    }
    Ok(())
}
fn in_range([x, min, max]: [&[f64]; 3], out: &mut [u8]) -> Result<(), Error> {
    for (i, v) in out.iter_mut().enumerate() {
        *v = u8::from(min[i] <= x[i] && x[i] <= max[i]);
    }
    Ok(())
}

plugin_sdk::export! {
    "add"(2) -> float8 = add,
    "sub"(2) -> float8 = sub,
    "in-range"(3) -> bool = in_range,
}
