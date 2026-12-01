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

#[cxx::bridge(namespace = "oceanbase::fulltext")]
mod ffi {
    extern "Rust" {
        fn bm25_query_weight(document_frequency: i64, document_count: i64) -> f64;
        fn bm25_document_weight(frequency: i64, normalized_length: f64) -> f64;
        fn bm25_default_average_length() -> f64;
    }
}

fn bm25_query_weight(document_frequency: i64, document_count: i64) -> f64 {
    crate::bm25::query_weight(document_frequency as f64, document_count as f64)
}

fn bm25_document_weight(frequency: i64, normalized_length: f64) -> f64 {
    crate::bm25::document_weight(frequency as f64, normalized_length)
}

fn bm25_default_average_length() -> f64 {
    crate::bm25::DEFAULT_AVERAGE_LENGTH
}
