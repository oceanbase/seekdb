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

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterMode {
    Text,
    Prepare,
    Execute,
}

#[derive(Clone, Copy)]
pub struct ParameterOptions {
    pub mode: ParameterMode,
    pub outline: bool,
    pub from_pl: bool,
    pub no_unsigned_subtraction: bool,
    pub projection_names: bool,
    pub projection_name_limit: usize,
    pub parameter_base: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterAction {
    Normal,
    Preserve,
    UnaryNegation,
    Subtraction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterError {
    None,
    Unsupported,
    InvalidOutline,
    InvalidArgument,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterOrigin {
    Literal,
    UnaryNegation,
    Subtraction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterLoweringKind {
    FoldUnaryExpression,
    NegateLiteral,
    AddNegatedOperand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterScalePolicy {
    Check,
    IgnoreNonDecimalScale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterRepresentation {
    Ordinary,
    Extended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterTypeCheck {
    Check,
    SkipType,
    SkipExtendedType,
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

pub struct ParameterToken<'a> {
    pub kind: LiteralKind,
    pub integer: u64,
    pub start: usize,
    pub end: usize,
    pub sql_offset: usize,
    pub text: &'a [u8],
    pub source: &'a [u8],
    pub concatenated: bool,
    pub first_part_length: usize,
    pub action: ParameterAction,
}

pub struct ParameterValue {
    pub kind: LiteralKind,
    pub integer: u64,
    pub text: Vec<u8>,
    pub charset: String,
    pub date_unit: String,
    pub concatenated: bool,
    pub first_part_length: usize,
}

pub struct ParameterTokenPolicy {
    pub action: ParameterAction,
    pub charset: String,
    pub positive: bool,
    pub arithmetic: bool,
    pub placeholder: i64,
    pub excluded_placeholder: bool,
}

pub struct ParameterBindingRecord<'a> {
    pub node: &'a Node,
    pub raw_index: usize,
    pub parameter_index: usize,
    pub origin: ParameterOrigin,
    pub value: ParameterValue,
    pub check_type: bool,
    pub scale_policy: ParameterScalePolicy,
    pub boolean: bool,
    pub fixed: bool,
    pub append: bool,
}

pub struct ParameterBinding {
    pub parameter_index: usize,
    pub raw_index: usize,
    pub origin: ParameterOrigin,
}

pub struct NumericValue {
    pub kind: LiteralKind,
    pub integer: u64,
    pub text: Vec<u8>,
}

pub struct ParameterLowering {
    pub operation: ParameterLoweringKind,
    pub value: NumericValue,
}

pub struct ProjectionNames<'a> {
    pub expression: &'a [u8],
    pub alias: &'a [u8],
    pub explicit_alias: &'a [u8],
    pub has_alias: bool,
}

pub struct ParameterProjection<'a> {
    pub node: &'a Node,
    pub name: Vec<u8>,
    pub questions: Vec<usize>,
    pub parameters: Vec<usize>,
    pub negative_parameters: Vec<usize>,
    pub escaped_string: bool,
    pub null_literal: bool,
}

pub struct Parameterization<'a> {
    pub tokens: Vec<ParameterTokenPolicy>,
    pub bindings: Vec<ParameterBindingRecord<'a>>,
    pub effects: ParameterEffects,
    pub projections: Vec<ParameterProjection<'a>>,
    pub user_variables: Vec<String>,
    pub unchecked_placeholders: Vec<usize>,
    pub ps_eligible: bool,
    pub error: ParameterError,
}

pub struct ParameterSql {
    pub sql: Vec<u8>,
    pub folded_in_list: bool,
    pub error: ParameterError,
}

pub struct ParameterClassification {
    pub actions: Vec<ParameterAction>,
    pub error: ParameterError,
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
    Commit,
    Rollback,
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
