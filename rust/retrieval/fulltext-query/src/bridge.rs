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

use crate::ScoreProgram;

#[cxx::bridge(namespace = "oceanbase::sql::fulltext")]
pub(crate) mod ffi {
    struct CompiledQuery {
        terms: Vec<String>,
        program: Box<ScoreProgram>,
        duplicates: bool,
        valid: bool,
    }

    extern "Rust" {
        type ScoreProgram;
        fn compile_query(input: &[u8]) -> CompiledQuery;
        fn bind_slots(self: &mut ScoreProgram, slot_by_term: &[usize]) -> bool;
        fn evaluate(self: &ScoreProgram, relevance: &[f64], result: &mut f64) -> bool;
    }
}

fn compile_query(input: &[u8]) -> ffi::CompiledQuery {
    let query = crate::compile_query(input);
    ffi::CompiledQuery {
        terms: query.terms,
        program: Box::new(query.program),
        duplicates: query.duplicates,
        valid: query.valid,
    }
}
