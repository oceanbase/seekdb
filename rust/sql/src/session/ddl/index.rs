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

use super::TxFailure;

impl ::ddl::index::Binding for super::runtime::Runtime<'_, '_> {
    fn compile(&self) -> catalog::RowExpressionCompiler {
        crate::compile_row_expression
    }

    fn duplicate_key(&self, error: &error::Error) -> bool {
        matches!(
            engine::transaction_failure(error),
            Some(TxFailure::DuplicateKey { .. })
        )
    }

    fn duplicate_index(&self, table: &catalog::Relation, name: &[u8]) -> error::Error {
        crate::diagnostic::duplicate_index(table, name)
    }

    fn diagnostic(&self, error: error::Error) -> error::Result<sql_error::Diagnostic> {
        Ok(crate::into_diagnostic(error)?)
    }
}
