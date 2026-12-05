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

/// The persisted DDL operation codes strictly between the two table sentinels.
pub fn is_table_ddl_operation(code: i64) -> bool {
    (2..100).contains(&code)
}

pub struct TableChangeFilter {
    tables: Vec<u64>,
}

impl TableChangeFilter {
    pub fn new(tables: &[u64]) -> Self {
        let mut tables = tables.to_vec();
        tables.sort_unstable();
        tables.dedup();
        Self { tables }
    }

    pub fn matches(&self, code: i64, table: u64) -> bool {
        is_table_ddl_operation(code) && self.tables.binary_search(&table).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_table_operations_only_for_tracked_tables() {
        let filter = TableChangeFilter::new(&[101, 100, 101]);
        for code in [-1, 0, 1, 100, 1507] {
            assert!(!filter.matches(code, 100));
        }
        assert!(filter.matches(2, 101));
        assert!(filter.matches(99, 100));
        assert!(!filter.matches(2, 102));
        assert!(!TableChangeFilter::new(&[]).matches(2, 101));
    }
}
