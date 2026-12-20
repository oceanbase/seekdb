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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterError {
    None,
    InvalidArgument,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NumericSignMode {
    Source,
    CompactNegative,
    PositiveOperand,
}

pub struct NumericSignResult {
    pub valid: bool,
    pub integer: u64,
    pub text_offset: usize,
    pub compact_text: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatementClass {
    Other,
    Select,
    Show,
    Insert,
    Replace,
    Update,
    Delete,
    Values,
    Explain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransactionCommand {
    None,
    Begin,
    PrepareTransaction,
    Commit,
    Rollback,
    Chain { commit: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlPrefix {
    None,
    Anonymous,
    Routine,
    Function,
    Call,
}

pub struct StatementInfo {
    pub kind: StatementClass,
    pub pl: PlPrefix,
    pub explain_offset: usize,
    pub supports_values_table: bool,
    pub trace_start: usize,
    pub trace_end: usize,
}

pub struct RestoreParameter<'a> {
    pub sql_offset: usize,
    pub removed_before: usize,
    pub source: &'a [u8],
}

pub struct RestoredParameter {
    pub sql_offset: usize,
    pub source_offset: usize,
}

pub struct RestoredSql {
    pub sql: Vec<u8>,
    pub parameters: Vec<RestoredParameter>,
    pub error: ParameterError,
}

pub struct BatchCompression {
    pub eligible: bool,
    pub recognized_rows: bool,
    pub sql: Vec<u8>,
    pub rows: usize,
    pub row_parameters: usize,
    pub suffix_parameters: usize,
    pub removed_length: usize,
    pub source_end: usize,
    pub output_end: usize,
}
