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

    struct QueryTerm {
        offset: usize,
        length: usize,
        boost: f64,
    }

    #[derive(Clone, Copy)]
    struct QueryBooleanNode {
        term: i32,
        children: u32,
        occurrence: u8,
    }

    struct QueryBatch {
        code: QueryCode,
        bytes: Vec<u8>,
        terms: Vec<QueryTerm>,
        boolean: Vec<QueryBooleanNode>,
        repeated_boolean_terms: bool,
    }

    extern "Rust" {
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

fn compile_query(input: &[u8], syntax: ffi::QuerySyntax, compact: bool) -> ffi::QueryBatch {
    use crate::query::{compile_boolean, compile_boosted, QueryError};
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
            boolean: Vec::new(),
            repeated_boolean_terms: false,
        },
    }
}

fn convert_query(query: crate::query::Query) -> Result<ffi::QueryBatch, crate::query::QueryError> {
    use crate::query::{Node, Occurrence, QueryError};

    let mut terms = Vec::new();
    terms
        .try_reserve_exact(query.terms.len())
        .map_err(|_| QueryError::NoMemory)?;
    terms.extend(query.terms.into_iter().map(|term| ffi::QueryTerm {
        length: term.bytes.len(),
        offset: term.bytes.start,
        boost: term.boost,
    }));
    let mut boolean = Vec::new();
    boolean
        .try_reserve_exact(query.boolean.len())
        .map_err(|_| QueryError::NoMemory)?;
    for node in query.boolean {
        let (term, children, occurrence) = match node {
            Node::Term { index, occurrence } => (
                i32::try_from(index).map_err(|_| QueryError::Syntax)?,
                0,
                occurrence,
            ),
            Node::Group {
                children,
                occurrence,
            } => (
                -1,
                u32::try_from(children).map_err(|_| QueryError::Syntax)?,
                occurrence,
            ),
        };
        boolean.push(ffi::QueryBooleanNode {
            term,
            children,
            occurrence: match occurrence {
                Occurrence::Optional => 0,
                Occurrence::Required => 1,
                Occurrence::Excluded => 2,
                Occurrence::Alternative => 3,
            },
        });
    }
    Ok(ffi::QueryBatch {
        code: ffi::QueryCode::Ok,
        bytes: query.bytes,
        terms,
        boolean,
        repeated_boolean_terms: query.repeated_boolean_terms,
    })
}
