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

use crate::{Node, NodeKind, Span};

pub(crate) fn type_func_name_keyword(word: &str) -> bool {
    matches!(
        word,
        "authorization"
            | "binary"
            | "collation"
            | "concurrently"
            | "cross"
            | "current_schema"
            | "freeze"
            | "full"
            | "ilike"
            | "inner"
            | "is"
            | "isnull"
            | "join"
            | "left"
            | "like"
            | "natural"
            | "notnull"
            | "outer"
            | "overlaps"
            | "right"
            | "similar"
            | "tablesample"
            | "verbose"
    )
}

pub fn block_query_command(
    source: &[u8],
    mode: crate::SqlMode,
    bounds: crate::StackBounds,
) -> Result<Option<(Span, &[u8])>, crate::ParseErrorKind> {
    let parts = crate::split_sql(source, mode, false, bounds);
    if parts.failed {
        return Err(parts.error_kind);
    }
    let mut command = None;
    let mut start = 0;
    for end in parts.ends {
        let mut tokens = crate::prefix::Tokens::new(&source[start..end], mode);
        let span = Span { start, end };
        start = end;
        let Some(token) = tokens.next().map_err(|_| crate::ParseErrorKind::Syntax)? else {
            continue;
        };
        if !token.is(b";") && command.replace((span, token.text)).is_some() {
            return Ok(None);
        }
    }
    Ok(command)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VariableConflict {
    Error,
    UseVariable,
    UseColumn,
}

pub(crate) enum Directive {
    Conflict(VariableConflict),
    PrintStrict(bool),
}

pub struct Block {
    pub variable_conflict: Option<VariableConflict>,
    pub offset: usize,
    pub label: Option<String>,
    pub end_label: Option<(usize, String)>,
    pub declarations: Vec<BlockDeclaration>,
    pub body: Vec<BlockStatement>,
    pub handlers: Vec<BlockHandler>,
    pub print_strict_params: Option<bool>,
}

pub struct BlockHandler {
    pub conditions: Vec<BlockCondition>,
    pub body: Vec<BlockStatement>,
}

pub struct BlockCondition {
    pub offset: usize,
    pub value: String,
    pub code: bool,
}

pub struct BlockDeclaration {
    pub offset: usize,
    pub name: String,
    pub kind: BlockDeclarationKind,
}

pub enum BlockDeclarationKind {
    Cursor(CursorDeclaration),
    Alias { offset: usize, target: Vec<String> },
    Variable(BlockVariable),
}

pub struct BlockVariable {
    pub constant: bool,
    pub not_null: Option<usize>,
    pub ty: BlockVariableType,
    pub type_span: Span,
    pub modifier: Option<BlockTypeModifier>,
    pub array_dims: usize,
    pub default: Option<BlockExpr>,
}

pub struct CursorDeclaration {
    pub parameters: Vec<CursorParameter>,
    pub query: Vec<u8>,
    pub scroll: Option<bool>,
}

pub struct CursorParameter {
    pub offset: usize,
    pub name: String,
    pub schema: Option<String>,
    pub ty: String,
}

pub struct CursorRef {
    pub span: Span,
    pub name: BlockName,
}

pub struct CursorArgument {
    pub offset: usize,
    pub name: Option<String>,
    pub value: Span,
}

pub enum CursorSource {
    Bound(Option<Vec<CursorArgument>>),
    Static(Vec<u8>),
    Dynamic(BlockExpr, Vec<BlockExpr>),
}

pub struct CursorOpen {
    pub cursor: CursorRef,
    pub scroll: Option<bool>,
    pub source: CursorSource,
}

pub enum CursorDirection<T> {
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

pub enum CursorAction {
    Open(CursorOpen),
    Fetch {
        cursor: CursorRef,
        direction: CursorDirection<BlockExpr>,
        into: Option<Vec<(Span, BlockName)>>,
    },
    Close(CursorRef),
}

pub enum BlockVariableType {
    Invalid { offset: usize },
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

pub struct BlockTypeModifier {
    pub open: usize,
    pub sign: Option<usize>,
    pub size: Span,
    pub comma: Option<usize>,
}

pub struct BlockStatement {
    pub offset: usize,
    pub end: usize,
    pub action: BlockAction,
}

pub struct BlockName {
    pub label: Option<String>,
    pub name: String,
}

pub struct BlockExpr {
    pub span: Span,
    pub reference: Option<BlockName>,
    pub row: Option<Vec<(Span, bool)>>,
}

pub struct BlockAssignmentExpr {
    pub expr: BlockExpr,
    pub unknown_literal: bool,
    pub subquery: bool,
}

impl BlockExpr {
    pub(crate) fn new(start: usize, end: usize, value: &Node) -> Self {
        let text = |node: &Node| String::from_utf8_lossy(node.as_text()).into_owned();
        let reference = match value.column_path() {
            Some([name]) => Some(BlockName {
                label: None,
                name: text(name),
            }),
            Some([label, name]) => Some(BlockName {
                label: Some(text(label)),
                name: text(name),
            }),
            _ if value.kind() == NodeKind::Parameter => Some(BlockName {
                label: None,
                name: text(value),
            }),
            _ => None,
        };
        Self {
            span: Span { start, end },
            reference,
            row: (value.kind() == NodeKind::ExprList).then(|| {
                value
                    .children
                    .iter()
                    .map(|field| {
                        let unknown = field.literal().is_some_and(|literal| {
                            matches!(
                                literal.kind,
                                crate::ast::LiteralKind::String | crate::ast::LiteralKind::Null
                            )
                        });
                        (field.span(), unknown)
                    })
                    .collect()
            }),
        }
    }
}

pub struct BlockInto {
    pub strict: bool,
    pub targets: Vec<BlockName>,
}

pub enum RaiseLevel {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Exception,
}

pub enum RaiseSource {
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

pub enum RaiseField {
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

pub struct RaiseOption {
    pub field: RaiseField,
    pub value: BlockExpr,
}

pub struct BlockLoop {
    pub offset: usize,
    pub label: Option<String>,
    pub end_label: Option<(usize, String)>,
    pub kind: BlockLoopKind,
    pub body: Vec<BlockStatement>,
}

pub enum BlockLoopKind {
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

pub enum BlockForSource {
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

pub enum BlockAction {
    Cursor(Box<CursorAction>),
    Block(Block),
    If {
        condition: BlockExpr,
        then_body: Vec<BlockStatement>,
        else_body: Vec<BlockStatement>,
    },
    Assign {
        name: BlockName,
        subscripts: Vec<BlockAssignmentExpr>,
        value: BlockAssignmentExpr,
    },
    Read {
        into: BlockInto,
        query: Vec<u8>,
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
    Utility(Vec<u8>),
    Execute {
        query: BlockExpr,
        into: Option<BlockInto>,
        using: Vec<BlockExpr>,
    },
    Write(Vec<u8>),
    Returning {
        source: Vec<u8>,
        into: BlockInto,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_loop_keeps_both_bounds_and_sql_targets() {
        let source = b"begin for i in reverse 7..1 by 2 loop
            perform fn(i);
            select into x,y i,i+1;
            select v into strict x from t order by v;
            execute 'select $1' using i into strict y;
            get diagnostics cnt := row_count;
        end loop; end";
        let block = crate::anonymous_block(
            source,
            crate::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap();
        let BlockAction::Loop(spec) = &block.body[0].action else {
            panic!()
        };
        let body = &spec.body;
        let BlockLoopKind::For {
            source:
                BlockForSource::Integer {
                    lower,
                    upper,
                    step: Some(step),
                    reverse: true,
                    ..
                },
            ..
        } = &spec.kind
        else {
            panic!()
        };
        for (expr, expected) in [(lower, b"7"), (upper, b"1"), (step, b"2")] {
            assert_eq!(
                source[expr.span.start..expr.span.end].trim_ascii(),
                expected
            );
        }
        let BlockAction::Perform(sql) = &body[0].action else {
            panic!()
        };
        assert_eq!(sql, b"SELECT fn(i)");
        let BlockAction::Read { into, .. } = &body[1].action else {
            panic!()
        };
        assert_eq!(into.targets.len(), 2);
        let BlockAction::Read { into, .. } = &body[2].action else {
            panic!()
        };
        assert!(into.strict);
        let BlockAction::Execute {
            into: Some(into),
            using,
            ..
        } = &body[3].action
        else {
            panic!()
        };
        assert!(into.strict);
        assert_eq!(using.len(), 1);
        assert!(matches!(
            body[4].action,
            BlockAction::Diagnostics { stacked: false, .. }
        ));
    }

    #[test]
    fn nested_pl_statements_keep_source_offsets_and_unreserved_names() {
        let body = b"\n<<outerblock>> DECLARE return int := 5; BEGIN
            IF $1 > 0 THEN BEGIN return := return + 1; END; ELSE NULL; END IF;
            RETURN outerblock.return; END outerblock;";
        let block = crate::anonymous_block(
            body,
            crate::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap();
        assert_eq!(block.label, block.end_label.map(|(_, name)| name));
        assert_eq!(block.declarations[0].name, "return");
        let BlockAction::If {
            condition,
            then_body,
            ..
        } = &block.body[0].action
        else {
            panic!()
        };
        assert_eq!(
            body[condition.span.start..condition.span.end].trim_ascii(),
            b"$1 > 0"
        );
        let BlockAction::Block(inner) = &then_body[0].action else {
            panic!()
        };
        assert!(matches!(inner.body[0].action, BlockAction::Assign { .. }));
        let BlockAction::Return(Some(expr)) = &block.body[1].action else {
            panic!()
        };
        assert_eq!(
            expr.reference.as_ref().unwrap().label.as_deref(),
            Some("outerblock")
        );
    }
}
