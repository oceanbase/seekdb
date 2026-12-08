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
    enum QuerySyntax {
        Boolean,
        Boosted,
    }

    #[derive(Clone, Copy)]
    enum QueryCode {
        Ok,
        Syntax,
        InvalidBoost,
        NoMemory,
    }

    enum QueryScanMode {
        Ordered,
        TopK,
        Accumulate,
        InvalidLookup,
        UnsupportedBoolean,
    }

    struct QueryTerm {
        offset: usize,
        length: usize,
        boost: f64,
    }

    struct QueryBatch {
        code: QueryCode,
        bytes: Vec<u8>,
        terms: Vec<QueryTerm>,
        boolean: Box<BooleanProgram>,
        repeated_boolean_terms: bool,
    }

    extern "Rust" {
        type BooleanProgram;

        fn query_scan_mode(
            terms: usize,
            boolean: bool,
            repeated_boolean_terms: bool,
            scored: bool,
            pushdown_topk: bool,
            lookup: bool,
        ) -> QueryScanMode;
        fn compile_query(input: &[u8], syntax: QuerySyntax, compact: bool) -> QueryBatch;
        fn bm25_weighted_score(
            weight: f64,
            frequency: i64,
            document_length: f64,
            average_length: f64,
        ) -> f64;
        fn bm25_document_weight(frequency: i64, normalized_length: f64) -> f64;
        fn bm25_default_average_length() -> f64;
    }
}

fn bm25_weighted_score(
    weight: f64,
    frequency: i64,
    document_length: f64,
    average_length: f64,
) -> f64 {
    crate::bm25::score_with_weight(weight, frequency as f64, document_length, average_length)
}

fn bm25_document_weight(frequency: i64, normalized_length: f64) -> f64 {
    crate::bm25::document_weight(frequency as f64, normalized_length)
}

fn bm25_default_average_length() -> f64 {
    crate::bm25::DEFAULT_AVERAGE_LENGTH
}

pub struct BooleanProgram(pub(super) Option<std::sync::Arc<crate::query::BooleanExpression>>);

// SAFETY: both bridges name the same Rust-owned opaque type.
unsafe impl cxx::ExternType for BooleanProgram {
    type Id = cxx::type_id!("oceanbase::fulltext::BooleanProgram");
    type Kind = cxx::kind::Opaque;
}

fn query_scan_mode(
    terms: usize,
    boolean: bool,
    repeated_boolean_terms: bool,
    scored: bool,
    pushdown_topk: bool,
    lookup: bool,
) -> ffi::QueryScanMode {
    use crate::query::{ScanMode, ScanModeError, select_scan_mode};
    match select_scan_mode(
        terms,
        boolean,
        repeated_boolean_terms,
        scored,
        pushdown_topk,
        lookup,
    ) {
        Ok(ScanMode::Ordered) => ffi::QueryScanMode::Ordered,
        Ok(ScanMode::TopK) => ffi::QueryScanMode::TopK,
        Ok(ScanMode::Accumulate) => ffi::QueryScanMode::Accumulate,
        Err(ScanModeError::InvalidLookup) => ffi::QueryScanMode::InvalidLookup,
        Err(ScanModeError::UnsupportedBoolean) => ffi::QueryScanMode::UnsupportedBoolean,
    }
}

fn compile_query(input: &[u8], syntax: ffi::QuerySyntax, compact: bool) -> ffi::QueryBatch {
    use crate::query::{QueryError, compile_boolean, compile_boosted};
    let query = match syntax {
        ffi::QuerySyntax::Boolean => compile_boolean(input),
        ffi::QuerySyntax::Boosted => compile_boosted(input, compact),
        _ => Err(QueryError::Syntax),
    };
    match query.and_then(convert_query) {
        Ok(output) => output,
        Err(error) => ffi::QueryBatch {
            code: match error {
                QueryError::Syntax => ffi::QueryCode::Syntax,
                QueryError::InvalidBoost => ffi::QueryCode::InvalidBoost,
                QueryError::NoMemory => ffi::QueryCode::NoMemory,
            },
            bytes: Vec::new(),
            terms: Vec::new(),
            boolean: Box::new(BooleanProgram(None)),
            repeated_boolean_terms: false,
        },
    }
}

fn convert_query(query: crate::query::Query) -> Result<ffi::QueryBatch, crate::query::QueryError> {
    use crate::query::QueryError;

    let mut terms = Vec::new();
    terms
        .try_reserve_exact(query.terms.len())
        .map_err(|_| QueryError::NoMemory)?;
    terms.extend(query.terms.into_iter().map(|term| ffi::QueryTerm {
        length: term.bytes.len(),
        offset: term.bytes.start,
        boost: term.boost,
    }));
    Ok(ffi::QueryBatch {
        code: ffi::QueryCode::Ok,
        bytes: query.bytes,
        terms,
        boolean: Box::new(BooleanProgram(query.boolean)),
        repeated_boolean_terms: query.repeated_boolean_terms,
    })
}
