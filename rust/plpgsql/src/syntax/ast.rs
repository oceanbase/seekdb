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

use parser::{fragment::Expression, Span};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VariableConflict {
    Error,
    UseVariable,
    UseColumn,
}

pub(crate) enum Directive {
    Conflict(VariableConflict),
    PrintStrict(bool),
}

pub(crate) struct Block {
    pub variable_conflict: Option<VariableConflict>,
    pub offset: usize,
    pub label: Option<String>,
    pub end_label: Option<(usize, String)>,
    pub declarations: Vec<BlockDeclaration>,
    pub body: Vec<BlockStatement>,
    pub handlers: Vec<BlockHandler>,
    pub print_strict_params: Option<bool>,
}

pub(crate) struct BlockHandler {
    pub conditions: Vec<BlockCondition>,
    pub body: Vec<BlockStatement>,
}

pub(crate) struct BlockCondition {
    pub offset: usize,
    pub value: String,
    pub code: bool,
}

pub(crate) struct BlockDeclaration {
    pub offset: usize,
    pub name: String,
    pub kind: BlockDeclarationKind,
}

pub(crate) enum BlockDeclarationKind {
    Cursor(CursorDeclaration),
    Alias { offset: usize, target: Vec<String> },
    Variable(BlockVariable),
}

pub(crate) struct BlockVariable {
    pub constant: bool,
    pub not_null: Option<usize>,
    pub ty: BlockVariableType,
    pub type_span: Span,
    pub modifier: Option<BlockTypeModifier>,
    pub array_dims: usize,
    pub default: Option<BlockExpr>,
}

pub(crate) struct CursorDeclaration {
    pub parameters: Vec<CursorParameter>,
    pub query: Vec<u8>,
    pub scroll: Option<bool>,
}

pub(crate) struct CursorParameter {
    pub offset: usize,
    pub name: String,
    pub schema: Option<String>,
    pub ty: String,
}

pub(crate) struct CursorRef {
    pub span: Span,
    pub name: BlockName,
}

pub(crate) struct CursorArgument {
    pub offset: usize,
    pub name: Option<String>,
    pub value: Span,
}

pub(crate) enum CursorSource {
    Bound(Option<Vec<CursorArgument>>),
    Static(Vec<u8>),
    Dynamic(BlockExpr, Vec<BlockExpr>),
}

pub(crate) struct CursorOpen {
    pub cursor: CursorRef,
    pub scroll: Option<bool>,
    pub source: CursorSource,
}

pub(crate) enum CursorDirection<T> {
    Next,
    Prior,
    First,
    Last,
    Absolute(T),
    Relative(T),
    Count(T),
    Forward(Option<T>),
    Backward(Option<T>),
}

pub(crate) enum CursorAction {
    Open(CursorOpen),
    Fetch {
        cursor: CursorRef,
        direction: CursorDirection<BlockExpr>,
        into: Option<Vec<(Span, BlockName)>>,
    },
    Close(CursorRef),
}

pub(crate) enum BlockVariableType {
    Invalid {
        offset: usize,
    },
    Reference(Vec<String>),
    Named {
        schema: Option<String>,
        name: String,
        rowtype: bool,
    },
    Character {
        varying: bool,
        keyword: bool,
    },
}

pub(crate) struct BlockTypeModifier {
    pub open: usize,
    pub sign: Option<usize>,
    pub size: Span,
    pub comma: Option<usize>,
}

pub(crate) struct BlockStatement {
    pub offset: usize,
    pub end: usize,
    pub action: BlockAction,
}

pub(crate) struct BlockName {
    pub label: Option<String>,
    pub name: String,
}

pub(crate) struct BlockExpr {
    pub span: Span,
    pub reference: Option<BlockName>,
    pub row: Option<Vec<(Span, bool)>>,
}

pub(crate) struct BlockAssignmentExpr {
    pub expr: BlockExpr,
    pub unknown_literal: bool,
    pub subquery: bool,
}

impl BlockExpr {
    pub(crate) fn new(start: usize, end: usize, value: Expression) -> Self {
        let mut parts = value.reference.into_iter();
        let reference = match (parts.next(), parts.next(), parts.next()) {
            (Some(name), None, _) => Some(BlockName { label: None, name }),
            (Some(label), Some(name), None) => Some(BlockName {
                label: Some(label),
                name,
            }),
            _ => None,
        };
        Self {
            span: Span { start, end },
            reference,
            row: value.row,
        }
    }
}

pub(crate) struct BlockInto {
    pub strict: bool,
    pub targets: Vec<BlockName>,
}

pub(crate) enum RaiseLevel {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Exception,
}

pub(crate) enum RaiseSource {
    Format {
        format: Vec<u8>,
        arguments: Vec<BlockExpr>,
    },
    Condition(String),
    SqlState {
        code: Vec<u8>,
        span: Span,
    },
    Using,
}

pub(crate) enum RaiseField {
    Errcode,
    Message,
    Detail,
    Hint,
    Column,
    Constraint,
    Datatype,
    Table,
    Schema,
}

pub(crate) struct RaiseOption {
    pub field: RaiseField,
    pub value: BlockExpr,
}

pub(crate) struct BlockLoop {
    pub offset: usize,
    pub label: Option<String>,
    pub end_label: Option<(usize, String)>,
    pub kind: BlockLoopKind,
    pub body: Vec<BlockStatement>,
}

pub(crate) enum BlockLoopKind {
    Foreach {
        targets: Vec<(Span, BlockName)>,
        slice: usize,
        array: BlockExpr,
    },
    Loop,
    While(BlockExpr),
    For {
        targets: Vec<(Span, BlockName)>,
        source: BlockForSource,
    },
}

pub(crate) enum BlockForSource {
    Cursor(Box<CursorOpen>),
    Integer {
        reverse: bool,
        lower: BlockExpr,
        upper: BlockExpr,
        step: Option<BlockExpr>,
    },
    Static {
        reverse: Option<usize>,
        query: Vec<u8>,
    },
    Dynamic {
        query: BlockExpr,
        using: Vec<BlockExpr>,
    },
}

pub(crate) enum BlockAction {
    Transaction {
        commit: bool,
        chain: bool,
    },
    Cursor(Box<CursorAction>),
    Block(Block),
    If {
        branches: Vec<(BlockExpr, Vec<BlockStatement>)>,
        else_body: Vec<BlockStatement>,
    },
    Case {
        operand: Option<BlockExpr>,
        branches: Vec<(Vec<BlockExpr>, Vec<BlockStatement>)>,
        else_body: Option<Vec<BlockStatement>>,
    },
    Assign {
        name: BlockName,
        subscripts: Vec<BlockAssignmentExpr>,
        value: BlockAssignmentExpr,
    },
    Sql {
        into: Option<BlockInto>,
        source: Vec<u8>,
    },
    Perform(Vec<u8>),
    Diagnostics {
        stacked: bool,
        items: Vec<(BlockName, String, usize)>,
    },
    Loop(Box<BlockLoop>),
    Exit {
        is_exit: bool,
        label: Option<(usize, String)>,
        condition: Option<BlockExpr>,
    },
    Raise {
        level: RaiseLevel,
        source: RaiseSource,
        options: Vec<RaiseOption>,
    },
    Rethrow,
    Assert {
        condition: BlockExpr,
        message: Option<BlockExpr>,
    },
    Execute {
        query: BlockExpr,
        into: Option<BlockInto>,
        using: Vec<BlockExpr>,
    },
    ReturnNext(Option<BlockExpr>),
    ReturnQuery(Vec<u8>),
    ReturnQueryExecute {
        query: BlockExpr,
        using: Vec<BlockExpr>,
    },
    Return(Option<BlockExpr>),
    Null,
}
