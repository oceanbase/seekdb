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

use sql_parser::Node;

#[derive(Clone, Copy)]
pub struct ParallelHint {
    pub(crate) degree: u64,
    pub(crate) explicit: bool,
}

impl ParallelHint {
    pub fn bind(hints: &[Node]) -> Self {
        let mut result = Self {
            degree: 1,
            explicit: false,
        };
        for degree in hints.iter().filter_map(Node::explicit_parallel_hint_degree) {
            if degree > 0 {
                result.degree = degree as u64;
                result.explicit = true;
            } else {
                result.degree = 1;
            }
        }
        result
    }
}

pub fn effective_degree<E>(
    hint: u64,
    table: u64,
    forced: impl FnOnce() -> Result<u64, E>,
    enabled: impl FnOnce() -> Result<bool, E>,
) -> Result<u64, E> {
    if hint > 1 {
        return Ok(hint);
    }
    let forced = forced()?;
    if forced > 1 {
        return Ok(forced);
    }
    Ok(if enabled()? { table } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{ParseMode, SqlMode, StackBounds, parse};

    #[test]
    fn trailing_zero_keeps_the_explicit_hint_for_ctas_population() {
        let parsed = parse(
            b"CREATE /*+ parallel(8) parallel(0) parallel(auto) */ TABLE t AS SELECT 1 AS i",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("test SQL must parse"));
        let table = parsed.root().create_table().unwrap();
        let hint = ParallelHint::bind(table.hints);
        assert_eq!(hint.degree, 1);
        assert!(hint.explicit);
    }

    #[test]
    fn parallelism_only_reads_session_facts_needed_for_the_choice() {
        let forced = || -> Result<u64, &str> { panic!("unexpected forced-degree read") };
        let enabled = || -> Result<bool, &str> { panic!("unexpected enable-flag read") };
        assert_eq!(effective_degree(9, 4, forced, enabled), Ok(9));
        assert_eq!(effective_degree(1, 4, || Ok(6), enabled), Ok(6));
        assert_eq!(
            effective_degree(1, 4, || Err("forced"), enabled),
            Err("forced")
        );
        assert_eq!(
            effective_degree(1, 4, || Ok(1), || Err("enabled")),
            Err("enabled")
        );
        assert_eq!(
            effective_degree(1, 4, || Ok(1), || Ok::<_, &str>(true)),
            Ok(4)
        );
        assert_eq!(
            effective_degree(1, 4, || Ok(1), || Ok::<_, &str>(false)),
            Ok(1)
        );
    }
}
