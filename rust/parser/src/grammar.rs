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

use crate::{ddl, lex::decode_string as decode, node::*, SqlMode};
use std::borrow::Cow;
use crate::budget::Budget;
use sql_types::postgres::sql_json::{Behavior as JsonBehavior, JsonKind, PathFunction, PathSpec, SqlJson, TableOp, Wrapper as JsonWrap};
use sql_types::postgres::interval::Range as IntervalRange;
use crate::diagnostic::Diagnostics;
use crate::query::explain::Setting as ExplainSetting;

pub enum RoutineCommand {
    Sql(Vec<u8>),
    HoldCursor,
}

/// Parse the complete quoted body. Delimiters in literals and nested
/// statements are consumed by the same grammar as top-level SQL.
pub fn routine_commands(source: &[u8], bounds: crate::StackBounds) -> Option<Vec<RoutineCommand>> {
    let mode = SqlMode { no_backslash_escapes: true, ..SqlMode::default() };
    sql::routine_commands(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RaiseLevel { Notice, Exception, Info, Warning }

pub struct BlockTarget {
    pub name: String,
    pub field: Option<String>,
}

/// Parse the supported PL/pgSQL statement block using the SQL lexer. Preserve
/// byte offsets so runtime errors point at the executing PL statement.
/// SQL fragments have already passed the corresponding grammar rule.
/// They are bound only when the block reaches them, after prior DDL.
pub enum BlockStatement {
    Declare { offset: usize, name: String, schema: Option<String>, ty: String, modifiers: Vec<u64>, array: bool, row_type: bool, type_of: bool, initial: Option<Vec<u8>> },
    OpenCursor { name: String, query: Vec<u8> },
    FetchCursor { name: String, targets: Vec<BlockTarget> },
    CloseCursor(String),
    RowCount(String),
    Exception { body: Vec<BlockStatement>, condition: Option<String>, handler: Vec<BlockStatement> },
    StackedConstraint(String),
    Rethrow,
    Perform { offset: usize, query: Vec<u8> },
    Read { span: crate::Span, name: String, query: Vec<u8> },
    Field { name: String, source: String, field: String },
    AssignElement { span: crate::Span, name: String, index: Vec<u8>, query: Vec<u8> },
    AssignField { span: crate::Span, name: String, field: String, query: Vec<u8> },
    SelectInto { offset: usize, names: Vec<BlockTarget>, query: Vec<u8> },
    If { condition: Vec<u8>, yes: Vec<BlockStatement>, no: Vec<BlockStatement> },
    Continue,
    Noop,
    IntegerLoop { name: String, first: Vec<u8>, last: Vec<u8>, body: Vec<BlockStatement> },
    ForQuery { names: Vec<BlockTarget>, dynamic: bool, query: Vec<u8>, body: Vec<BlockStatement> },
    While { condition: Vec<u8>, body: Vec<BlockStatement> },
    Raise { offset: usize, level: RaiseLevel, sqlstate: Option<String>, format: Vec<u8>, arguments: Vec<Vec<u8>>, options: Vec<(String, Vec<u8>)> },
    Utility { offset: usize, query: Vec<u8> },
    Execute { offset: usize, query: Vec<u8> },
    ExecuteInto { offset: usize, query: Vec<u8>, into: Vec<BlockTarget> },
    Write { offset: usize, query: Vec<u8>, into: Vec<BlockTarget> },
    ReturnRow { old: bool },
    ReturnQuery(Vec<u8>),
    ReturnNext(String),
    ReturnVoid,
    Return { offset: usize, query: Vec<u8> },
}

/// A loop that forwards each record unchanged has the same row stream
/// as RETURN QUERY. Do not fold loops with assignments or other effects.
pub fn block_row_query(program: &[BlockStatement]) -> Option<&[u8]> {
    use BlockStatement::*;
    match program {
        [ReturnQuery(sql)] => Some(sql),
        [Declare { name, schema: None, ty, array: false, row_type: false, type_of: false, initial: None, .. },
         ForQuery { names, dynamic: false, query, body }]
            if ty == "record" && matches!(names.as_slice(), [BlockTarget { name: var, field: None }] if var == name)
                && matches!(body.as_slice(), [ReturnNext(row)] if row == name) => Some(query),
        _ => None,
    }
}

pub fn anonymous_block(source: &[u8], bounds: crate::StackBounds) -> Option<Vec<BlockStatement>> {
    let mode = SqlMode { plpgsql: true, no_backslash_escapes: true, ..SqlMode::default() };
    sql::anonymous_block(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

/// A single local composite, initialized by independent field assignments.
pub struct RecordBody {
    pub schema: Option<String>,
    pub ty: String,
    pub fields: Vec<(String, Node)>,
}

pub struct ScalarBody {
    pub notices: Vec<(Vec<u8>, Vec<sql_types::postgres::NoticeArgument<Vec<u8>>>)>,
    pub result: Vec<u8>,
}

pub fn scalar_body(source: &[u8], bounds: crate::StackBounds) -> Option<ScalarBody> {
    let mode = SqlMode { no_backslash_escapes: true, ..SqlMode::default() };
    sql::scalar_body(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

pub fn record_body(source: &[u8], bounds: crate::StackBounds) -> Option<RecordBody> {
    let mode = SqlMode { no_backslash_escapes: true, ..SqlMode::default() };
    sql::record_body(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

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

pub fn postgres_object_name(text: &str) -> Option<(Option<String>, String)> {
    let mode = SqlMode::default();
    sql::object_name(text.as_bytes(), mode, false, &Budget::lexical_scan(), &Diagnostics::default()).ok()
}

/// A standalone type name uses the CAST grammar without constructing a
/// statement. Binding resolves names and checks modifiers on its snapshot.
pub struct PostgresTypeName {
    pub schema: Option<String>,
    pub name: String,
    pub modifiers: Vec<i32>,
    pub array: bool,
}

pub fn postgres_type_name(text: &str) -> Result<PostgresTypeName, crate::Span> {
    let mode = SqlMode::default();
    let diagnostics = Diagnostics::default();
    sql::type_declaration(text.as_bytes(), mode, false, &Budget::lexical_scan(), &diagnostics)
        .map_err(|e| crate::ParseFailure::syntax(text.as_bytes(), mode, e, &diagnostics).diagnostic.span)
}

fn keyword_function(word: &str) -> bool {
    ["current_timestamp", "localtime", "localtimestamp", "current_date", "current_time",
        "current_user"]
        .iter().any(|name| word.eq_ignore_ascii_case(name))
}

fn range_functions(items: Vec<(Node, Vec<Node>)>) -> Result<Node, &'static str> {
    let mut functions = Vec::new();
    for (mut call, fields) in items {
        if fields.is_empty()
            && matches!(call.unqualified_function(), Some(("unnest", args)) if args.len() > 1)
        {
            let list = call
                .children
                .iter_mut()
                .find(|child| child.kind == Kind::CallArguments)
                .ok_or("unnest arguments")?;
            for value in std::mem::take(&mut list.children) {
                let name = ["pg_catalog", "unnest"]
                    .into_iter()
                    .map(|text| Name {
                        text: text.to_owned(),
                        quoted: false,
                        start: call.start,
                        end: call.start + 6,
                    })
                    .collect();
                let member =
                    Node::named_function(name, None, vec![value], None, call.start, call.end)?;
                functions.push(Node::new(Kind::TableCollection, vec![member]).value(1));
            }
        } else {
            let mut children = vec![call];
            if !fields.is_empty() {
                children.push(Node::new(Kind::DerivedColumns, fields));
            }
            functions.push(Node::new(Kind::TableCollection, children).value(1));
        }
    }
    Ok(Node::new(Kind::RowsFrom, functions))
}

fn boolean_chain(op: &str, first: Node, mut rest: Vec<Node>) -> Result<Node, &'static str> {
    if rest.is_empty() {
        return Ok(first);
    }
    fn build(op: &str, operands: &mut std::vec::IntoIter<Node>, count: usize) -> Result<Node, &'static str> {
        if count == 1 {
            Ok(operands.next().unwrap())
        } else {
            let left = build(op, operands, count / 2)?;
            let right = build(op, operands, count - count / 2)?;
            Node::binary(op.into(), left, right)
        }
    }
    rest.insert(0, first);
    let count = rest.len();
    build(op, &mut rest.into_iter(), count)
}

enum Tail {
    Compare(String, Node, usize),
    OperatorQuery(String, Node),
    Like(bool, bool, Node, Option<Node>),
    Similar(bool, Node, Option<Node>, usize),
    Between(bool, bool, Node, Node),
    In(bool, Node, usize, usize),
    ArrayMember(Node, usize),
    ArrayComparison(String, bool, Node, usize, usize),
    Is(bool, Node),
    Normalized(bool, Option<Node>, usize),
    Overlaps(Node),
    Document(bool, usize),
    Json(SqlJson, usize),
    Distinct(bool, Node),
}

impl Tail {
    fn apply(self, value: Node) -> Result<Node, &'static str> {
        let start=value.start;
        match self {
            Tail::OperatorQuery(op, right) => {
                let end = right.end;
                Node::new(Kind::QualifiedOperator, vec![Node::missing(), value, right])
                    .text(op).expression(start, end)
            }
            Tail::Compare(op, right, pos) => Node::binary(op, value, right).map(|node| node.value(pos as u64)),
            Tail::Json(op, end) => Node::callable(Kind::SqlJson(op), vec![value]).expression(start, end),
            Tail::Document(negated, end) => {
                let test = Node::named_call(Kind::Function, Node::new(Kind::Ident, vec![]).text("xml_is_document".into()), vec![value])
                    .expression(start, end)?;
                if negated { Node::unary("not", test, start) } else { Ok(test) }
            }
            Tail::Normalized(negated, form, end) => {
                let mut args = vec![value];
                args.extend(form);
                let test = Node::named_call(Kind::Function, Node::new(Kind::Ident, vec![]).text("is_normalized".into()), args)
                    .expression(start, end)?;
                if negated { Node::unary("not", test, start) } else { Ok(test) }
            }
            Tail::Overlaps(mut other) => {
                let mut value = value;
                let end = other.end;
                if value.row_expression().is_none_or(|r| r.len() != 2)
                    || other.row_expression().is_none_or(|r| r.len() != 2) {
                    return Err("two expressions per time period");
                }
                let mut args = std::mem::take(&mut value.children);
                args.append(&mut other.children);
                Node::named_call(Kind::Function, Node::new(Kind::Ident, vec![]).text("overlaps".into()), args)
                    .expression(start, end)
            }
            Tail::Distinct(negated, right) => {
                let equal = Node::binary("<=>".into(), value, right)?;
                if negated { Ok(equal) } else { Node::unary("not", equal, start) }
            }
            Tail::Similar(negated, pattern, escape, pos) => {
                let end = escape.as_ref().map_or(pattern.end, |e| e.end);
                let mut args = vec![pattern];
                args.extend(escape);
                let name = ["pg_catalog", "similar_to_escape"].into_iter().map(|part| Name {
                    text: part.into(), quoted: false, start: pos, end: pos,
                }).collect();
                let right = Node::named_function(name, None, args, None, pos, end)?;
                Node::new(Kind::QualifiedOperator, vec![Node::missing(), value, right])
                    .text(if negated { "!~" } else { "~" }.into()).expression(start, end)
            }
            Tail::Like(negated,insensitive,right,escape) => {
                let end=escape.as_ref().map_or(right.end,|value| value.end);
                let mut children=vec![value,right];
                if let Some(escape)=escape {
                    children.push(escape);
                }
                let op = match (negated, insensitive) {
                    (true, true) => "not ilike",
                    (false, true) => "ilike",
                    (true, false) => "not like",
                    (false, false) => "like",
                };
                Node::binary_operands(op.into(),children).expression(start,end)
            },
            Tail::Between(negated, symmetric, low, high) => {
                let end = high.end;
                Node::new(Kind::Between, vec![value, low, high])
                    .value(u64::from(negated) | (u64::from(symmetric) << 1)).expression(start, end)
            },
            Tail::In(negated, right, pos, end) => {
                let mut node = Node::new(Kind::In, vec![value, right]).value(u64::from(negated));
                node.operator = Some(Operator::Membership(pos));
                node.expression(start, end)
            }
            Tail::ArrayComparison(symbol, all, right, end, pos) =>
                Node::callable(Kind::ArrayComparison, vec![value, right])
                    .text(symbol.into()).value(((pos as u64) << 1) | u64::from(all)).expression(start, end),
            Tail::ArrayMember(right,end) => Node::callable(Kind::ArrayMembership,vec![value,right]).expression(start,end),
            Tail::Is(negated, test) => { let end=test.end; Node::new(Kind::Is, vec![value, test]).value(u64::from(negated)).expression(start, end) },
        }
    }
}

fn cast_expression(
    value: Node,
    target: Node,
    name: std::ops::Range<usize>,
    span: std::ops::Range<usize>,
) -> Result<Node, &'static str> {
    let name = Node::new(Kind::Ident, vec![]).text("cast".into()).at(name.start, name.end);
    Node::named_call(Kind::Cast, name, vec![value, target]).expression(span.start, span.end)
}

#[inline(never)]
fn decode_syntax_text(bytes: &[u8]) -> Result<&str, &'static str> {
    std::str::from_utf8(bytes).map_err(|_| "UTF-8 syntax text")
}

peg::parser! {
    pub grammar sql(mode: SqlMode, pl: bool, budget: &Budget, diagnostics: &Diagnostics) for [u8] {
        rule opaque_comment_token()
            = "'" ("''" / enabled(!mode.no_backslash_escapes) "\\" [_] / !"'" [_])* "'"
            / "\"" ("\"\"" / !"\"" [_])* "\""
            / "/*" !"!" (!"*/" [_])* "*/"
            / "--" (!"\n" [_])*
        rule captured(start: usize) -> &'input [u8] = #{|input: &[u8], pos| {
            peg::RuleResult::Matched(pos, &input[start..pos])
        }}
        rule syntax_text(value: rule<&'input [u8]>) -> &'input str
            = bytes:value() {? decode_syntax_text(bytes) }
        rule word_text() -> &'input str = bytes:$(word()) {? decode_syntax_text(bytes) }
        rule digit_text() -> &'input str = bytes:$([b'0'..=b'9']+) {? decode_syntax_text(bytes) }
        rule space() = [b' ' | b'\t' | b'\r' | b'\n' | b'\x0b' | b'\x0c']
        rule block_comment() = "/*" (
            #{|input: &[u8], pos| {
                // PostgreSQL block comments nest. Avoid using the parser stack
                // for depth controlled entirely by the input.
                let mut depth = 1;
                let mut i = pos;
                while let Some(pair) = input.get(i..i+2) {
                    match pair {
                        b"/*" => depth += 1,
                        b"*/" => {
                            depth -= 1;
                            if depth == 0 {
                                return peg::RuleResult::Matched(i+2, ());
                            }
                        }
                        _ => { i += 1; continue; }
                    }
                    i += 2;
                }
                peg::RuleResult::Failed
            }}
        )
        rule _() = quiet!{(space() / block_comment()
            / "--" (!("\n" / "\r") [_])*
        )*}
        rule hint_gap() = quiet!{(space() / !"/*+" block_comment())*}
        rule cont() = [b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'\x80'..=b'\xff']
        rule pg_literal_start() = ("$" / [b'e'|b'E'] "'")
        rule word() = !pg_literal_start() [b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | b'\x80'..=b'\xff'] cont()*
        rule keyword(word: &'static str) -> ()
            = quiet!{#{|input: &[u8], pos| {
                if input.get(pos..pos+word.len()).is_some_and(|text| text.eq_ignore_ascii_case(word.as_bytes())) {
                    peg::RuleResult::Matched(pos+word.len(), ())
                } else { peg::RuleResult::Failed }
            }} !cont() !("." cont())} / expected!(word)
        rule kw(word: &'static str) -> () = keyword(word) _
        rule distinct_keyword() = kw("distinct")
        rule hint_slot() -> Option<Vec<Node>> = hint_gap() value:hints()? !"/*+" _ { value }
        rule unterminated_token() -> &'static str
            = "/*" (!"*/" [_])* ![_] { "unterminated block comment" }
            / "'" ("''" / enabled(!mode.no_backslash_escapes) "\\" [_] / !"'" [_])* ![_] { "unterminated string literal" }
            / "\"" ("\"\"" / !"\"" [_])* ![_] {
                "unterminated quoted identifier"
            }
        rule quoted_hex_token() = [b'x'|b'X'] "'" (!"'" [_])* "'"
        rule quoted_bit_diagnostic() -> &'static str
            = [b'b'|b'B'] "'" text:$((!"'" [_])*) "'" {
                if text.iter().all(|byte| matches!(byte,b'0'|b'1')) { "" }
                else { "invalid binary literal" }
            }
        pub rule object_name() -> (Option<String>, String)
            = _ schema:(schema:object_component() "." _ { schema.text })? name:object_component()
                { (schema, name.text) }
        // Keep PostgreSQL numeric error tokens intact, including the sign of
        // an incomplete exponent. Dollar parameters have decimal digits only.
        rule pg_numeric_error() -> &'static str
            = "$" [b'0'..=b'9']+ word() { "trailing junk after parameter" }
            / "$" digits:digit_text() {?
                if digits.parse::<i32>().is_err() { Ok("parameter number too large") }
                else { Err("oversized parameter") }
            }
            / "0" [b'b'|b'B'] "_"? !cont() { "invalid binary integer" }
            / "0" [b'o'|b'O'] "_"? !cont() { "invalid octal integer" }
            / "0" [b'x'|b'X'] "_"? !cont() { "invalid hexadecimal integer" }
            / pg_coefficient() ([b'e'|b'E'] [b'+'|b'-'] ![b'0'..=b'9'] / pg_exponent()? word()) {
                "trailing junk after numeric literal"
            }
        pub rule diagnostic_token(offset: usize) -> (crate::Span, &'static str)
            = first:({ std::cell::Cell::new(None) }) (space()* token:(
            start:position!() [b'e'|b'E']
            text:$("'" ("''" / "\\" [_] / !"'" [_])* "'") end:position!() {
                match crate::lex::decode_pg_escape(text, start + 1) {
                    Ok(_) => (crate::Span { start, end }, ""),
                    Err(error) => error,
                }
            }
            / unicode:(unicode_token(<"'">) / unicode_token(<"\"">)) {
                match unicode {
                    Ok(name) => (crate::Span { start:name.start,end:name.end },""),
                    Err(error) => error,
                }
            }
            / start:position!() "'" ("''" / !"'" [_])* "'" end:position!() {
                (crate::Span { start,end },"")
            }
            / value:(number()) { (crate::Span { start:value.start,end:value.end },"") }
            / start:position!() detail:pg_numeric_error() end:position!() {
                (crate::Span { start,end },detail)
            }
            / start:position!() detail:(quoted_hex_token() { "" } / quoted_bit_diagnostic() / unterminated_token()) end:position!() {
                (crate::Span { start,end },detail)
            }
            / start:position!() (opaque_comment_token() / cont()+ ("." !([b'0'..=b'9']) (cont()+ / opaque_comment_token()))*
                / ".."
                / "<=>" / "<=" / ">=" / "<>" / "!=" / ":=" / "<<" / ">>" / "||" / "&&" / [_]) end:position!() {
                    (crate::Span { start,end },"")
                }) {
                    let (span, detail) = token;
                    if first.get().is_none() && (offset < span.end || !detail.is_empty() && span.start <= offset) {
                        first.set(Some(token));
                    }
                })* space()* end:position!() {
                first.get().unwrap_or((crate::Span { start:end,end },""))
            }
        rule depth(level: usize)
            = offset:position!() {?
                budget.checkpoint(offset)?;
                if level < MAX_DEPTH { Ok(()) } else { Err("SQL nesting below 1024 levels") }
            }
        rule enabled(value: bool) = quiet!{ {? if value { Ok(()) } else { Err("SQL mode") } } }
        rule reserved_word() = text:word_text() {?
            let forbidden = sql_types::postgres::identifier::reserved_column_name(text);
            if forbidden { Ok(()) } else { Err("reserved keyword") }
        }
        rule unicode_prefix() = [b'u'|b'U'] "&"
        rule unicode_token(quote: rule<()>) -> crate::unicode::Token
            = start:position!() unicode_prefix()
              text:syntax_text(<$(quote() (quote() quote() / !quote() [_])* quote())>)
              rest:(enabled(text.starts_with('\'')) pg_continuation() part:syntax_text(<$("'" ("''" / !"'" [_])* "'")>) { part })* end:position!() _
              custom:(kw("uescape") pos:position!() "'" body:$(("''" / !"'" [_])*) "'" last:position!() _ {
                  (crate::Span { start:pos,end:last },body)
              })?
              invalid:(enabled(custom.is_none()) kw("uescape") pos:position!() (word() / [_])? last:position!() {
                  crate::Span { start:pos, end:last }
              })? {
                if let Some(span) = invalid {
                    Err((span, "UESCAPE must be followed by a simple string literal"))
                } else {
                    crate::unicode::decode(start,custom.map_or(end,|(span,_)| span.end),text,&rest,custom)
                }
            }
        rule unicode_value(quote: rule<()>) -> Name
            = token:unicode_token(&quote) {? token.map_err(|(_,message)| message) }
        rule ident() -> Name
            = quiet!{ unicode_value(<"\"">)
            / start:position!() text:syntax_text(<$("\"" ("\"\"" / !"\"" [_])* "\"")>) end:position!() _
                { Name { text: text[1..text.len()-1].replace("\"\"", "\""), quoted: true, start, end } }
            / !(unicode_prefix() ("'" / "\"")) !(([b'e'|b'E'] "'" / "$" [b'0'..=b'9'])) !reserved_word() start:position!() text:word_text() end:position!() _
                { Name { text: text.to_ascii_lowercase(), quoted: false, start, end } }
            } / expected!("identifier")
        rule name_keyword() -> Name
            = &reserved_word() !(kw("all") / kw("distinct") / kw("from") / kw("select")
                / kw("unique") / kw("when") / kw("both") / kw("leading") / kw("trailing"))
                start:position!() text:word_text() end:position!() _
                { Name { text: text.to_ascii_lowercase(), quoted: false, start, end } }
        rule dotted_ident() -> Name = ident() / name_keyword()
        rule qualified_ident() -> Name
            = !([b'0'..=b'9']) name:object_component() { name }
        // Catalog name input is already text, so digits can name an object.
        rule object_component() -> Name = ident()
            / !(unicode_prefix() ("'" / "\"")) start:position!() text:syntax_text(<$(cont()+)>) end:position!() _
            { Name { text: text.to_ascii_lowercase(), quoted: false, start, end } }
        rule qualified_name() -> Vec<Name>
            = &quiet!{(cont()+ / ident()) _ "."} !([b'0'..=b'9']+ _ ".")
                first:qualified_ident() dot:position!() "." _ rest:(qualified_ident() ++ ("." _)) end:position!() {?
            if pl && !first.quoted && type_func_name_keyword(&first.text) {
                return Err(diagnostics.record("column identifier",crate::Span {start:dot,end:dot+1},end));
            }
            let mut parts=vec![first];parts.extend(rest);Ok(parts)
        }
        rule name() -> Vec<Name>
            = qualified_name() / first:ident() !(enabled(pl) "." _ qualified_ident()) { vec![first] }
        rule column_name() -> Vec<Name>
            = "." _ first:qualified_ident() "." _ last:qualified_ident() { vec![first,last] }
            / name()
        rule relation_name() -> Vec<Name>
            = "." ![b'0'..=b'9'] _ !(kw("true") / kw("false") / kw("null")) name:dotted_ident() { vec![name] }
            / name()
        rule expression_name() -> Vec<Name>
            = column_name()
            / name:name_keyword() &"("
                enabled(sql_types::postgres::identifier::type_function_keyword(&name.text)) { vec![name] }
            / quiet!{ name:name_keyword() enabled(keyword_function(&name.text)) { vec![name] } }
            / &(kw("current_schema") / kw("session_user") / kw("current_role") / kw("current_catalog") / kw("user") / kw("system_user"))
                name:name_keyword() { vec![name] }
            / start:position!() name:word_text() end:position!() _ &"("
                enabled(["int2","int4","int8","float4","float8","numeric","varchar"].iter().any(|s|name.eq_ignore_ascii_case(s)))
                { vec![Name { text: name.into(), quoted:false, start, end }] }
            / start:position!() name:(kw("database") { "database" } / kw("schema") { "schema" }
                / kw("replace") { "replace" } / kw("insert") { "insert" }
                / kw("left") { "left" } / kw("right") { "right" } / kw("mod") { "mod" } / kw("if") { "if" } / kw("repeat") { "repeat" }) &"("
                { vec![Name { text: name.into(), quoted: false, start, end: start + name.len() }] }
        rule implicit_alias_keyword() = (kw("returning") / kw("fetch")) / enabled(mode.plpgsql) kw("loop") / kw("except") / kw("intersect") / kw("window") / kw("offset")
        rule alias() -> Name = (kw("as") / !implicit_alias_keyword()) value:ident() { value }
        rule table_alias() -> Name = !(kw("tablesample") / kw("set") / kw("full") kw("outer")? kw("join")) value:alias() { value }
        rule pg_digits() = [b'0'..=b'9'] ("_"? [b'0'..=b'9'])*
        rule pg_coefficient() = pg_digits() ("." !"." pg_digits()?)? / "." pg_digits()
        rule pg_exponent() = [b'e'|b'E'] [b'+'|b'-']? pg_digits()
        rule number() -> Node
            = start:position!() "0" value:(
                [b'x'|b'X'] digits:$(("_"? hex_digit())+) { (16, digits) }
                / [b'b'|b'B'] digits:$(("_"? [b'0'|b'1'])+) { (2, digits) }
                / [b'o'|b'O'] digits:$(("_"? [b'0'..=b'7'])+) { (8, digits) }
            ) !cont() end:position!() _ {?
                Node::radix_integer(value.0, value.1, start, end)
            }
            / start:position!() text:syntax_text(<$(pg_coefficient() pg_exponent()?)>)
                !cont() end:position!() _ {?
                    if text.contains('_') {
                        Node::number(&text.replace('_', ""), start, end)
                    } else {
                        Node::number(text, start, end)
                    }
                }
        rule string_segment(quote: rule<()>) -> &'input [u8]
            = text:$(quote() (quote() quote() / enabled(!mode.no_backslash_escapes) "\\" [_]
                / !(quote() / enabled(!mode.no_backslash_escapes) "\\") [_])* quote()) { text }
        rule pg_continuation() = ([b' '|b'\t'|b'\x0c'] / "--" (!("\r" / "\n") [_])*)* ("\r" / "\n")
            (space() / "--" (!("\r" / "\n") [_])*)*
        rule string_gap() = pg_continuation()
        rule string_token(quote: rule<()>) -> Node
            = start:position!() parts:(string_segment(&quote) ++ string_gap()) end:position!() _ {?
                let mut text=decode(parts[0],mode.no_backslash_escapes);
                let children=if parts.len()>1 { vec![Node::new(Kind::StringColumnName,vec![]).bytes(text.clone())] } else { vec![] };
                for part in &parts[1..] { text.extend_from_slice(&decode(part,mode.no_backslash_escapes)); }
                Node::new(Kind::String,children).bytes(text).expression(start,end)
            }
        rule pg_string() -> Cow<'input, [u8]> = #{|input: &'input [u8], pos| {
            match crate::lex::postgres::string(&input[pos..]) {
                Ok(Some(token)) => peg::RuleResult::Matched(pos + token.len, token.text),
                _ => peg::RuleResult::Failed,
            }
        }}
        rule unicode_string() -> Node = value:unicode_value(<"'">) {?
            Node::new(Kind::String,vec![]).bytes(value.text.into_bytes()).expression(value.start,value.end)
        }
        rule string() -> Node = quiet!{
            unicode_string()
            / start:position!() text:pg_string() end:position!() _ {?
                Node::new(Kind::String, vec![]).bytes(text.into_owned()).expression(start, end)
            }
            / string_token(<"'">)
            } / expected!("string literal")
        rule string_expression() -> Node
            = &("n'" / "N'") start:position!() [b'n'|b'N'] value:string_token(<"'">) {
                let end=value.end;value.with_kind(Kind::NationalString).at(start,end)
            }
            / value:string() { value }
        rule null_literal() -> Node
            = start:position!() kw("null") {? Node::new(Kind::Null, vec![]).expression(start, start+4) }
        rule boolean_literal() -> Node
            = start:position!() kw("true") {? Node::new(Kind::Bool, vec![]).value(1).expression(start, start+4) }
            / start:position!() kw("false") {? Node::new(Kind::Bool, vec![]).value(0).expression(start, start+5) }
        rule bool_null() -> Node = null_literal() / boolean_literal()
        rule signed_literal() -> Node
            = start:position!() op:syntax_text(<$([b'+' | b'-'])>) _ value:number() {? Node::unary(op,value,start) }
            / binary_literal() / number() / string_expression() / bool_null()
        rule parameter() -> Node
            = start:position!() "$" digits:digit_text() (!cont() / &"$") end:position!() _ {?
                let slot = digits.parse::<u16>().ok().filter(|slot| *slot > 0).ok_or("valid parameter number")?;
                Node::new(Kind::Parameter, vec![]).text(format!("${slot}").into()).value(u64::from(slot - 1)).expression(start, end)
            }
        rule hex_digit() = [b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F']
        rule binary_literal() -> Node
            = start:position!() prefix:$([b'b'|b'B'|b'x'|b'X']) "'" text:syntax_text(<$((!"'" [_])*)>) "'" end:position!() _ {?
                let kind = if prefix.eq_ignore_ascii_case(b"x") { Kind::HexString } else { Kind::BitString };
                Node::new(kind,vec![]).value(1).text(text.into()).expression(start,end)
            }
        rule pg_json_unique() -> bool
            = unique:(kw("with") { true } / kw("without") { false }) kw("unique") kw("keys")? { unique }
        rule pg_json_absent() -> bool
            = absent:(kw("absent") { true } / kw("null") { false }) kw("on") kw("null") { absent }
        rule pg_json_format() -> Node
            = pos:position!() kw("format") kw("json") enc:(kw("encoding") name:ident() { Node::name(name) })?
                end:position!() { Node::new(Kind::JsonFormat,enc.into_iter().collect()).at(pos,end) }
        rule pg_json_value(level: usize) -> Node
            = pos:position!() v:expr(level) fmt:pg_json_format()? end:position!() {?
                let Some(fmt) = fmt else { return Ok(v) };
                let mut result = Node::callable(Kind::SqlJson(SqlJson::Format { utf8: !fmt.children.is_empty() }), vec![v]);
                result.children.push(fmt);
                result.expression(pos,end)
            }
        rule pg_json_behavior(level: usize) -> (JsonBehavior, Option<Node>, usize)
            = at:position!() choice:(
                kw("default") value:expr(level) { (JsonBehavior::Default,Some(value)) }
                / kw("empty") kw("object") { (JsonBehavior::Object,None) }
                / kw("empty") kw("array")? { (JsonBehavior::Array,None) }
                / kw("true") { (JsonBehavior::True,None) }
                / kw("false") { (JsonBehavior::False,None) }
                / kw("unknown") { (JsonBehavior::Unknown,None) }
                / kw("null") { (JsonBehavior::Null,None) }
                / kw("error") { (JsonBehavior::Error,None) }
            ) { (choice.0,choice.1,at) }
        rule pg_table_name() -> Node = name:ident() {?
            Node::new(Kind::String,vec![]).bytes(name.text.into_bytes()).expression(name.start,name.end)
        }
        rule pg_table_alias() -> Node
            = kw("as") name:pg_table_name() { name }
            / at:position!() {? Node::new(Kind::String,vec![]).expression(at,at) }
        rule pg_table_columns(level:usize) -> Vec<Node>
            = depth(level) kw("columns") "(" _ cols:(pg_table_column(level+1) ++ ("," _)) ")" _ {cols}
        rule pg_table_column(level:usize) -> Node
            = start:position!() kw("nested") kw("path")? path:string() name:pg_table_alias()
              columns:pg_table_columns(level) end:position!() {?
                let mut args=vec![name,path];
                args.extend(columns);
                Node::callable(Kind::SqlJson(SqlJson::Table(TableOp::Nested)),args).expression(start,end)
            }
            / start:position!() name:pg_table_name() kw("for") kw("ordinality") end:position!() {?
                Node::callable(Kind::SqlJson(SqlJson::Table(TableOp::Ordinality)),vec![name]).expression(start,end)
            }
            / start:position!() name:pg_table_name() ty:pg_cast_type() fmt:pg_json_format()? exists:kw("exists")?
              path:(kw("path") p:string() {p})?
              wrapper:(kw("without") kw("array")? kw("wrapper") {JsonWrap::None}
                / kw("with") kw("conditional") kw("array")? kw("wrapper") {JsonWrap::Conditional}
                / kw("with") kw("unconditional")? kw("array")? kw("wrapper") {JsonWrap::Always})?
              quotes:(q:(kw("omit") {true} / kw("keep") {false}) kw("quotes") (kw("on") kw("scalar") kw("string"))? {q})?
              empty:(enabled(exists.is_none()) e:pg_json_behavior(level) kw("on") kw("empty") {e})?
              error:(e:pg_json_behavior(level) kw("on") kw("error") {e})? end:position!() {?
                let function=if exists.is_some() {PathFunction::Exists}
                    else if fmt.is_some() || wrapper.is_some() || quotes.is_some() {PathFunction::Query}
                    else {PathFunction::Value};
                let spec=PathSpec{function,mutable:true,passing:0,wrapper:wrapper.unwrap_or(JsonWrap::None),omit_quotes:quotes.unwrap_or(false),
                    empty:empty.as_ref().map_or(JsonBehavior::Null,|e|e.0),
                    error:error.as_ref().map_or(if exists.is_some(){JsonBehavior::False}else{JsonBehavior::Null},|e|e.0)};
                let path=match path {
                    Some(path)=>path,
                    None=>{
                        let label=std::str::from_utf8(name.as_text()).map_err(|_|"column name")?;
                        let label=label.replace('\\',"\\\\").replace('"',"\\\"");
                        Node::new(Kind::String,vec![]).bytes(format!("$.\"{label}\"").into_bytes()).expression(start,start)?
                    }
                };
                let mut args=vec![name,path];
                let mut options=vec![ty];
                options.extend(fmt);
                for (is_empty,choice) in [(true,empty),(false,error)] {
                    if let Some((_,value,at))=choice {
                        args.extend(value);
                        options.push(Node::new(Kind::JsonBehavior(is_empty),vec![]).at(at,at));
                    }
                }
                let mut node=Node::callable(Kind::SqlJson(SqlJson::Table(TableOp::Column(spec))),args);
                node.children.extend(options);
                node.expression(start,end)
            }
        rule pg_json_table(level:usize) -> Node
            = start:position!() kw("json_table") "(" _ doc:pg_json_value(level) "," _ path:expr(level) name:pg_table_alias()
              pairs:(kw("passing") pairs:((v:pg_json_value(level) kw("as") key:pg_table_name() { (key,v) }) ++ ("," _)) {pairs})?
              columns:pg_table_columns(level) error:(e:pg_json_behavior(level) kw("on") kw("error") {e})?
              ")" end:position!() _ {?
                let pairs=pairs.unwrap_or_default();
                let passing=u16::try_from(pairs.len()).map_err(|_|"too many PASSING arguments")?;
                let mut args=vec![name,path,doc];
                for (key,value) in pairs {args.push(key);args.push(value);}
                args.extend(columns);
                let op=TableOp::Root{passing,error:error.as_ref().map_or(JsonBehavior::Array,|e|e.0)};
                let mut node=Node::callable(Kind::SqlJson(SqlJson::Table(op)),args);
                if let Some((_,_,at))=error {node.children.push(Node::new(Kind::JsonBehavior(false),vec![]).at(at,at));}
                node.expression(start,end)
            }
        rule pg_json_path_function(level: usize) -> Node
            = start:position!() function:(kw("json_exists") { PathFunction::Exists }
                / kw("json_value") { PathFunction::Value } / kw("json_query") { PathFunction::Query })
              "(" _ context:pg_json_value(level) "," _ path:expr(level)
              vars:(kw("passing") pairs:((v:pg_json_value(level) kw("as") name:ident() { (name,v) }) ++ ("," _)) { pairs })?
              output:(enabled(function != PathFunction::Exists) kw("returning") ty:pg_cast_type()
                fmt:pg_json_format()? { (ty,fmt) })?
              wrapper:(enabled(function == PathFunction::Query) w:(
                kw("without") kw("array")? kw("wrapper") { JsonWrap::None }
                / kw("with") kw("conditional") kw("array")? kw("wrapper") { JsonWrap::Conditional }
                / kw("with") kw("unconditional")? kw("array")? kw("wrapper") { JsonWrap::Always }) { w })?
              quotes:(enabled(function == PathFunction::Query) q:(kw("omit") { true } / kw("keep") { false })
                kw("quotes") (kw("on") kw("scalar") kw("string"))? { q })?
              empty:(enabled(function != PathFunction::Exists) e:pg_json_behavior(level) kw("on") kw("empty") { e })?
              error:(e:pg_json_behavior(level) kw("on") kw("error") { e })?
              ")" end:position!() _ {?
                let mut args = vec![context,path];
                let vars = vars.unwrap_or_default();
                let spec = PathSpec { function, mutable:true, wrapper:wrapper.unwrap_or(JsonWrap::None), omit_quotes:quotes.unwrap_or(false),
                    passing:u16::try_from(vars.len()).map_err(|_| "too many PASSING arguments")?,
                    empty:empty.as_ref().map_or(JsonBehavior::Null, |e|e.0),
                    error:error.as_ref().map_or(if function==PathFunction::Exists {
                        JsonBehavior::False } else { JsonBehavior::Null }, |e|e.0) };
                for (name,value) in vars {
                    args.push(Node::new(Kind::String,vec![]).bytes(name.text.into_bytes()).expression(name.start,name.end)?);
                    args.push(value);
                }
                let mut options = Vec::new();
                if let Some((ty,format)) = output { options.push(ty); options.extend(format); }
                for (is_empty,choice) in [(true,empty),(false,error)] {
                    if let Some((_,value,at)) = choice {
                        args.extend(value);
                        options.push(Node::new(Kind::JsonBehavior(is_empty),vec![]).at(at,at));
                    }
                }
                let mut node = Node::callable(Kind::SqlJson(SqlJson::Path(spec)),args);
                node.children.extend(options);
                node.expression(start,end)
            }
        rule pg_json_pair(level: usize) -> [Node;2]
            = !kw("returning") key:expr(level) (":" _ / kw("value")) value:pg_json_value(level) { [key,value] }
        // Route SQL/JSON aggregates through the same transition and final
        // functions as the corresponding json[b]_[object_]agg routines.
        rule pg_json_aggregate(level: usize) -> Node
            = start:position!() call:(
                kw("json_arrayagg") "(" _ v:pg_json_value(level)
                  order:(kw("order") kw("by") keys:(aggregate_order_item(level) ++ ("," _)) { keys })?
                    { (false,vec![v],order) }
                / kw("json_objectagg") "(" _ pair:pg_json_pair(level)
                    { (true,Vec::from(pair),None) }
              ) absent:pg_json_absent()? unique:(enabled(call.0) v:pg_json_unique() { v })?
              output:(kw("returning") ty:pg_cast_type() fmt:pg_json_format()? { (ty,fmt) })?
              ")" close:position!() _
              filter:(kw("filter") "(" _ kw("where") value:expr(level) ")" end:position!() _ { (value,end) })?
              window:(kw("over") value:window(level) { value })? {?
                let (object, mut args, order) = call;
                // A polymorphic array aggregate needs a concrete input type.
                if !object && matches!(args[0].kind,Kind::Null|Kind::String) {
                    let arg = args.pop().ok_or("array aggregate argument")?;
                    let (a,b) = (arg.start,arg.end);
                    let target = Node::new(Kind::CastType,vec![]).text("text".into()).at(a,b);
                    let name = Node::new(Kind::Ident,vec![]).text("cast".into()).at(a,a);
                    args.push(Node::named_call(Kind::Cast,name,vec![arg,target]).expression(a,b)?);
                }
                let absent = absent.unwrap_or(!object);
                let unique = unique.unwrap_or(false);
                let binary = output.as_ref().is_some_and(|(ty,_)| ty.text.as_str()=="jsonb");
                let mut name = if binary { String::from("jsonb") } else { String::from("json") };
                if object { name.push_str("_object"); }
                name.push_str("_agg");
                if unique { name.push_str("_unique"); }
                if absent { name.push_str("_strict"); }
                let end = window.as_ref().map_or_else(|| filter.as_ref().map_or(close,|f| f.1),|w|w.end);
                let routine = vec![Name {text:"pg_catalog".into(),quoted:false,start,end:start},
                    Name {text:name,quoted:false,start,end:close}];
                let aggregate = Node::named_function(routine,None,args,window,start,end)?
                    .with_aggregate_clauses(order,None,None,filter.map(|f| f.0))?;
                let mut result = Node::callable(Kind::SqlJson(SqlJson::Aggregate { object,absent,unique }),vec![aggregate]);
                if let Some((ty,fmt)) = output {
                    result.children.push(ty);
                    result.children.extend(fmt);
                }
                result.expression(start,end)
            }
        rule pg_json_constructor(level: usize) -> Node
            = start:position!() call:(
                kw("json") "(" _ arg:pg_json_value(level) unique:pg_json_unique()?
                    { (SqlJson::Parse { unique: unique.unwrap_or(false) },vec![arg]) }
                / kw("json_scalar") "(" _ arg:expr(level) { (SqlJson::Scalar,vec![arg]) }
                / kw("json_serialize") "(" _ arg:pg_json_value(level) { (SqlJson::Serialize,vec![arg]) }
                / kw("json_object") "(" _ pairs:(pg_json_pair(level) ** ("," _))
                    absent:pg_json_absent()? unique:pg_json_unique()? {
                    (SqlJson::Object { absent: absent.unwrap_or(false), unique: unique.unwrap_or(false) },
                        pairs.into_iter().flatten().collect())
                }
                / kw("json_array") "(" _ args:((!kw("returning") v:pg_json_value(level) { v }) ** ("," _))
                    absent:pg_json_absent()? { (SqlJson::Array { absent: absent.unwrap_or(true) }, args) }
            ) output:(enabled(!matches!(call.0,SqlJson::Parse { .. } | SqlJson::Scalar))
                kw("returning") ty:pg_cast_type() format:pg_json_format()? { (ty, format) })?
                ")" end:position!() _ {?
                let mut result = Node::callable(Kind::SqlJson(call.0),call.1);
                if let Some((ty,format)) = output {
                    result.children.push(ty);
                    result.children.extend(format);
                }
                result.expression(start,end)
            }
        rule atom(level: usize) -> Node
            = binary_literal() / number() / string_expression() / bool_null() / parameter()
            / start:position!() kw("interval")
                precision:("(" _ n:type_size() ")" _ { n })? value:string()
                range:(enabled(precision.is_none()) r:interval_range() { r })? end:position!() {?
                let target=Node::new(Kind::CastType,precision.or(range).into_iter().collect())
                    .text("interval".into()).at(start,end);
                cast_expression(value, target, start..start, start..end)
            }
            / start:position!() &(kw("time") / kw("timetz") / kw("timestamp") / kw("timestamptz")
                / kw("char") / kw("character") / kw("varchar") / kw("numeric") / kw("decimal")
                / kw("bit") / kw("varbit") / ident() [b'\'']) target:pg_cast_type() value:string() {?
                let end=value.end;
                cast_expression(value, target, start..start, start..end)
            }
            / depth(level) start:position!() kw("collation") kw("for")
              "(" _ value:expr(level+1) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("pg_collation_for".into()),vec![value]).expression(start,end)
            }
            / start:position!() name:(kw("current_date") { "current_date" }
                / kw("localtime") { "localtime" } / kw("current_time") { "current_time" })
                arg:(enabled(name != "current_date") "(" _ value:number() ")" _ { value })? end:position!() {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text(name.into()).at(start,start+name.len()),
                    arg.into_iter().collect()).expression(start,end)
            }
            / depth(level) value:date_function(level+1) { value }
            / depth(level) value:string_function(level+1) { value }
            / depth(level) start:position!() kw("cast") "(" _ value:expr(level+1) kw("as") target:pg_cast_type() ")" end:position!() _ failure:position!() {?
                let result = cast_expression(value, target, start..start+4, start..end);
                result.map_err(|message| diagnostics.record(message,crate::Span { start,end },failure))
            }
            / depth(level) start:position!() kw("case") operand:expr(level+1)?
                branches:(kw("when") condition:expr(level+1) kw("then") value:expr(level+1)
                    { Node::new(Kind::When, vec![condition,value]) })+
                default:(kw("else") value:expr(level+1) { value })? end:position!() kw("end") {?
                    Node::new(Kind::Case, vec![Node::optional(operand),Node::new(Kind::WhenList,branches),
                        default.unwrap_or_else(|| Node::new(Kind::DefaultNull,vec![]))]).expression(start,end+3)
                }
            / depth(level) value:pg_json_aggregate(level+1) { value }
            / depth(level) start:position!() kw("json_array") "(" _
                query:select(level+1) fmt:pg_json_format()?
                output:(kw("returning") ty:pg_cast_type() format:pg_json_format()? { (ty,format) })?
                ")" end:position!() _ {? crate::sql_json::array_query(query,fmt,output,start,end) }
            / depth(level) value:pg_json_path_function(level+1) { value }
            / depth(level) value:pg_json_constructor(level+1) { value }
            / depth(level) start:position!() kw("array") value:array_brackets(level+1) end:position!()
                {? value.expression(start, end) }
            / depth(level) start:position!() kw("array") "(" _ query:select(level+1) ")" end:position!() _
                {? Node::callable(Kind::ArrayLiteral,vec![query]).expression(start,end) }
            / depth(level) start:position!() "(" _ query:select(level+1) ")" end:position!() _
                {? query.expression(start, end) }
            / depth(level) start:position!() "(" _ first:expr(level+1) rest:("," _ values:expr_list(level+1) { values })? ")" end:position!() _ {?
                match rest {
                    None => Node::new(Kind::Parenthesized,vec![first]).expression(start,end),
                    Some(rest) => { let mut values=vec![first]; values.extend(rest); Node::new(Kind::ExprList,values).expression(start,end) }
                }
            }
            / depth(level) start:position!() kw("row") "(" _ values:(expr(level+1) ** ("," _)) ")" end:position!() _ {?
                Node::new(Kind::ExprList,values).expression(start,end)
            }
            / depth(level) start:position!() kw("exists") "(" _ query:select(level+1) ")" end:position!() _
                {? Node::new(Kind::Exists, vec![query]).expression(start, end) }
            / depth(level) start:position!() !([b'x'|b'X'] "'") parts:expression_name() tail:("." _ "*" end:position!() _ { (None, end) }
                / enabled(parts.len()!=1 || parts[0].quoted || !(matches!(parts[0].text.as_str(),
                    "substring" | "numeric" | "decimal" | "dec" | "varchar" | "bit" | "float" |
                    "int" | "integer" | "smallint" | "bigint" | "boolean" | "real" | "time" | "timestamp" | "interval"))
                    && !matches!(parts[0].text.as_str(), "row" | "json_query" | "json_value" | "trim" | "position" | "char" | "character" | "array" | "cast" | "extract"))
                    !(enabled(parts.len()==1 && !parts[0].quoted &&
                        matches!(parts[0].text.as_str(), "json" | "json_scalar" | "json_serialize")) "(" _ ")")
                    &"(" valid_function(parts.as_slice(),start)
                    "(" _ modifier:(distinct_keyword() { Kind::Distinct } / kw("all") { Kind::All })?
                    args:(enabled(modifier.is_none()) value:star() { vec![value] }
                        / values:(function_argument(level+1) ++ ("," _))? { values.unwrap_or_default() })
                    order:(kw("order") kw("by") keys:(aggregate_order_item(level+1) ++ ("," _)) { keys })? ")" close:position!() _
                    within:(pos:position!() kw("within") kw("group") "(" _ kw("order") kw("by")
                        keys:(aggregate_order_item(level+1) ++ ("," _)) ")" end:position!() _ {
                            Node::new(Kind::Order, keys).at(pos,end)
                        })?
                    nulls:(value:null_treatment() end:position!() { (value,end) })?
                    filter:(kw("filter") "(" _ kw("where") value:expr(level+1) ")" end:position!() _ { (value, end) })?
                    window:(kw("over") value:window(level+1) { value })? followed_by_over:(&kw("over") { true } / { false })
                    { let close = within.as_ref().map_or(close, |node| node.end);
                      let end=window.as_ref().map_or_else(|| filter.as_ref().or(nulls.as_ref()).map_or(close, |(_, end)| *end), |value| value.end);
                      (Some((modifier, args, order, within, nulls, filter, window, followed_by_over)), end) })? failure:position!()
                {? let name_end=parts.last().unwrap().end; match tail {
                    None => {
                        let end=parts.last().unwrap().end;
                        let keyword_function=parts.len()==1 && !parts[0].quoted && keyword_function(&parts[0].text);
                        if keyword_function { Node::special_function(parts,None,vec![],None,false,start,end) }
                        else { Node::column(parts,false,start,end) }
                    },
                    Some((None, end)) => Node::column(parts, true, start, end),
                    Some((Some((modifier, arguments, order, within, nulls, filter, window, followed_by_over)), end)) =>
                        (if !(parts.len() == 1 && !parts[0].quoted &&
                            matches!(parts[0].text.as_str(), "now" | "current_timestamp" | "localtimestamp")) {
                            if window.is_none() && followed_by_over { Err("OVER clause") }
                            else { Node::named_function(parts, modifier, arguments, window, start, end) }
                        } else {
                            Node::special_function(parts, modifier, arguments, window, followed_by_over, start, end)
                        }).and_then(|call| call.with_aggregate_clauses(order, within, nulls.map(|(node, _)| node), filter.map(|(expr, _)| expr)))
                            .map_err(|message| diagnostics.record(message,crate::Span { start,end:name_end },failure)),
                } }
        rule valid_function(parts: &[Name], start: usize) = failure:position!() {?
            if parts.len()==1 && !parts[0].quoted && parts[0].text.eq_ignore_ascii_case("json_table"){
                return Err(diagnostics.record("invalid function name",crate::Span { start:failure,end:failure+1 },failure));
            }
            if parts.len()!=1 || parts[0].quoted || valid_function_name(&parts[0].text) { Ok(()) }
            else { Err(diagnostics.record("invalid function name",crate::Span { start,end:parts[0].end },failure)) }
        }
        rule star() -> Node = start:position!() "*" end:position!() _ {? Node::new(Kind::Star, vec![]).expression(start, end) }
        rule function_argument(level: usize) -> Node
            = begin:position!() kw("variadic") value:expr(level) !"," {
                let end = value.end;
                Node::new(Kind::VariadicArgument, vec![value]).at(begin, end)
            }
            / begin:position!() name:ident() ("=>" / ":=") _ value:expr(level) end:position!() {
                Node::new(Kind::NamedArgument, vec![Node::name(name), value]).at(begin, end)
            }
            / value:expr(level)
            alias:(enabled(!value.is_wildcard()) kw("as")? label:(name:ident() { Node::name(name) } / string()) { label })? {
                match alias {
                    Some(alias) => { let (start,end)=(value.start,alias.end); Node::new(Kind::AliasedArgument,vec![value,alias]).at(start,end) },
                    None => value,
                }
            }
        rule normalization_form() -> Node = start:position!() form:syntax_text(<$(
            keyword("nfc") / keyword("nfkc") / keyword("nfd") / keyword("nfkd"))>) end:position!() _ {
            Node::new(Kind::String,vec![]).text(form.to_ascii_uppercase()).at(start,end)
        }
        rule trim_arguments(level: usize) -> Vec<Node>
            = direction:(kw("both") { 0 } / kw("leading") { 1 } / kw("trailing") { 2 })
                remove:expr(level)? kw("from") value:expr(level) {
                    let mut args=vec![Node::new(Kind::DefaultInt,vec![]).value(direction)];
                    args.extend(remove);args.push(value);args
                }
            / direction:(kw("both") { 0 } / kw("leading") { 1 } / kw("trailing") { 2 })
                value:expr(level) { vec![Node::new(Kind::DefaultInt,vec![]).value(direction),value] }
            / first:expr(level) rest:(kw("from") value:expr(level) { value })? {
                match rest { Some(value) => vec![Node::new(Kind::DefaultInt,vec![]),first,value],None => vec![first] }
            }
        rule postgres_substring(level: usize) -> Node
            = start:position!() keyword("substring") name_end:position!() _ "(" _
                values:expr_list(level)? bounds:substring_bounds(level)? ")" end:position!() _ {?
                let mut arguments = values.unwrap_or_default();
                let mut name = Vec::new();
                if let Some((position, length)) = bounds {
                    if arguments.len() != 1 { return Err("one expression before FROM or FOR"); }
                    arguments.push(position);
                    arguments.extend(length);
                    name.push(Name { text: "pg_catalog".into(), quoted: false, start, end: start });
                }
                name.push(Name { text: "substring".into(), quoted: false, start, end: name_end });
                Node::named_function(name, None, arguments, None, start, end)
            }
        rule substring_bounds(level: usize) -> (Node, Option<Node>)
            = kw("similar") pattern:expr(level) kw("escape") escape:expr(level) { (pattern, Some(escape)) }
            / kw("from") position:expr(level) length:(kw("for") value:expr(level) { value })? {
                (position, length)
            }
            / kw("for") length:expr(level) position:(kw("from") value:expr(level) { value })? {?
                if let Some(position) = position {
                    return Ok((position, Some(length)));
                }
                // FOR alone means substring(value, 1, length::int4).
                let (start, end) = (length.start, length.end);
                let int4 = Node::new(Kind::CastType, vec![]).text("int4".into()).at(end, end);
                let length = cast_expression(length, int4, start..start, start..end)?;
                Ok((Node::number("1", start, start)?, Some(length)))
            }
        rule string_function(level: usize) -> Node = postgres_substring(level) / start:position!() function:(
                kw("position") "(" _ needle:bit_or(level) kw("in") haystack:expr(level) {
                    ("position",vec![haystack,needle])
                }
                / kw("normalize") "(" _ value:expr(level) form:("," _ form:normalization_form() { form })? {
                    let mut args = vec![value]; args.extend(form); ("normalize",args)
                }
                / kw("overlay") "(" _ value:expr(level) kw("placing") sub:expr(level)
                    kw("from") at:expr(level) len:(kw("for") n:expr(level) { n })? {
                    let mut args = vec![value,sub,at]; args.extend(len); ("overlay",args)
                }
                / kw("trim") "(" _ args:trim_arguments(level) {
                    if args.len() == 1 {
                        ("btrim", args)
                    } else {
                        let name = match args[0].value { 1 => "ltrim", 2 => "rtrim", _ => "btrim" };
                        (name, args.into_iter().skip(1).rev().collect())
                    }
                }
            ) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text(function.0.into()),function.1).expression(start,end)
            }
        rule date_unit() -> Node = start:position!() name:syntax_text(<$(
            keyword("microsecond") / keyword("second") / keyword("minute") / keyword("hour") / keyword("day")
            / keyword("week") / keyword("month") / keyword("quarter") / keyword("year")
            / keyword("second_microsecond") / keyword("minute_microsecond") / keyword("minute_second")
            / keyword("hour_microsecond") / keyword("hour_second") / keyword("hour_minute")
            / keyword("day_microsecond") / keyword("day_second") / keyword("day_minute") / keyword("day_hour")
            / keyword("year_month")
        )>) end:position!() _ {
            Node::new(Kind::DateUnit,vec![]).text(name.to_ascii_lowercase()).at(start,end)
        }
        rule date_function(level: usize) -> Node
            = start:position!() kw("extract") "(" _
                unit:(string() / field:word_text() _ {
                    Node::new(Kind::String,vec![]).text(field.to_ascii_lowercase())
                }) kw("from") value:expr(level) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("extract".into()),vec![unit,value]).expression(start,end)
            }
            / start:position!() kw("extract") "(" _ unit:date_unit() kw("from") value:expr(level) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("extract".into()),vec![unit,value]).expression(start,end)
            }
        rule field_operand(level: usize) -> Node = value:atom(level)
            fields:("." _ name:(name:ident() { Node::name(name) } / s:star() { s }) { name })* {?
            fields.into_iter().try_fold(value, |value, name| {
                let start = value.start;
                let end = name.end;
                Node::new(Kind::FieldSelect,vec![value,name]).expression(start,end)
            })
        }
        rule array_index(level: usize) -> Node
            = start:position!() lower:(!":" value:expr(level) { value })? ":" _ upper:expr(level)? end:position!() {
                let flags = u64::from(lower.is_some()) | (u64::from(upper.is_some()) << 1);
                Node::new(Kind::ArraySlice, lower.into_iter().chain(upper).collect()).value(flags).at(start,end)
            }
            / expr(level)
        rule subscripted(level: usize) -> Node = value:field_operand(level)
            parts:(
                keys:("[" _ key:array_index(level+1) "]" _ { key })+ end:position!()
                field:("." _ name:ident() { Node::name(name) })? { (keys,end,field) })* {?
                parts.into_iter().try_fold(value, |value, (keys,end,field)| {
                    let start = value.start;
                    let mut children = vec![value];
                    children.extend(keys);
                    let array = Node::new(Kind::ArraySubscript,children).expression(start,end)?;
                    if let Some(name) = field {
                        let end = name.end;
                        Node::new(Kind::FieldSelect,vec![array,name]).expression(start,end)
                    } else {
                        Ok(array)
                    }
                })
            }
        rule typed_atom(level: usize) -> Node = value:subscripted(level) casts:(pos:position!() "::" _ target:pg_cast_type() { (pos,target) })* {?
            casts.into_iter().try_fold(value, |value, (pos,target)| {
                let (start,end) = (value.start,target.end);
                cast_expression(value, target, pos..pos+2, start..end)
            })
        }
        rule expression_collation() -> Node
            = ns:ident() "." _ name:qualified_ident() {
                Node::new(Kind::Collation,vec![]).text(format!("{}.{}",ns.text,name.text)).at(ns.start,name.end)
            }
            / name:qualified_ident() { Node::name(name) }
        rule collated(level: usize) -> Node = value:typed_atom(level) collations:(at:position!() kw("collate") value:expression_collation() { let end=value.end;value.with_kind(Kind::Collation).at(at,end) })* {?
            collations.into_iter().try_fold(value,|value,collation| {
                let (start,end)=(value.start,collation.end);
                Node::named_call(Kind::SetCollation,Node::new(Kind::Ident,vec![]).text("set_collation".into()),vec![value,collation]).expression(start,end)
            })
        }
        rule unary_parts(level: usize) -> (Vec<(usize, &'input str)>, Node)
            = ops:(start:position!() op:syntax_text(<$([b'+' | b'-' | b'~'])>) _ { (start, op) })* value:collated(level) { (ops,value) }
        rule unary(level: usize) -> Node = parts:unary_parts(level) {?
            parts.0.into_iter().rev().try_fold(parts.1, |value, (start, op)| Node::unary(op,value,start))
        }
        rule record_operator() = "*<>" / "*<=" / "*>=" / "*=" / "*<" / "*>"
        rule pattern_operator() = "~<=~" / "~>=~" / "~<~" / "~>~" / "~~"
        rule angle_operator() = [b'<'|b'>'] [b'<'|b'>'] [b'<'|b'>']+
        rule infix_operator()
            = angle_operator() / "#-" / [b'@'|b'#'] [b'@'|b'#'|b'>'|b'<'|b'='|b'!'|b'~'|b'?'|b'^'|b'&'|b'|']*
            / "<<" / ">>" / "|" !"|" / "->>" / "->" / "<->" / record_operator() / pattern_operator()
            / question_operator() / "-|-" / "&<" / "&>" / "&&" / "&" / "@>" / "<@" / "!~*" / "!~" / "~*" / "~"
        rule bit_or(level: usize) -> Node = value:precedence!{
            left:(@) pos:position!() symbol:syntax_text(<$(infix_operator())>) _ !(kw("any") / kw("some") / kw("all")) right:@ {
                let (left, right): (Node, Node) = (left?, right?);
                let (start, end) = (left.start, right.end);
                Node::new(Kind::QualifiedOperator, vec![Node::missing(),left,right])
                    .text(symbol.into()).value(pos as u64).expression(start,end)
            }
            left:(@) pos:position!() "||" _ right:@ {
                Node::binary("concat".into(),left?,right?).map(|node| node.value(pos as u64))
            }
            left:(@) kw("operator") "(" _ schema:qualified_ident() "." _
                symbol:syntax_text(<$(infix_operator() / "<=" / ">=" / "<>" / "!=" / "||" / "=" / "<" / ">" / "+" / "-" / "*" / "/" / "%")>) _
                ")" _ right:@ {
                let (left, right): (Node, Node) = (left?, right?);
                let (start, end) = (left.start, right.end);
                let symbol = if symbol == "!=" { "<>" } else { symbol };
                Node::new(Kind::QualifiedOperator, vec![Node::name(schema),left,right])
                    .text(symbol.into()).expression(start,end)
            }
            --
            start:position!() op:syntax_text(<$("~" / "@" !"@" / "|/" / "||/")>) _ value:@ {
                Node::unary(op, value?, start)
            }
            --
            left:(@) pos:position!() op:syntax_text(<$("+" / "-")>) _ !((kw("any") / kw("some") / kw("all"))) right:@ {
                Node::binary(op.into(),left?,right?).map(|node| node.value(pos as u64))
            }
            --
            left:(@) at:position!() op:(s:syntax_text(<$("*" / "/" / "%")>) _ { s }
                ) !((kw("any") / kw("some") / kw("all"))) right:@ { Node::binary(op.into(),left?,right?) }
            --
            left:(@) "^" _ right:@ { Node::caret(left?, right?) }
            --
            left:(@) kw("at") keyword("local") end:position!() _ {
                let value = left?;
                let start = value.start;
                Node::named_call(Kind::Function, Node::new(Kind::Ident,vec![]).text("timezone".into()),
                    vec![value]).value(1).expression(start, end)
            }
            left:(@) kw("at") kw("time") kw("zone") right:@ {
                let (value, zone): (Node, Node) = (left?, right?);
                let (start, end) = (value.start, zone.end);
                Node::named_call(Kind::Function, Node::new(Kind::Ident,vec![]).text("timezone".into()),
                    vec![zone, value]).expression(start, end)
            }
            --
            value:simple_expr(level) { Ok(value) }
        } {? value }
        rule simple_expr(level: usize) -> Node = unary(level)
        rule question_operator()
            = "?" [b'<'|b'>'|b'='|b'!'|b'~'|b'@'|b'#'|b'%'|b'^'|b'&'|b'|'|b'?'|b'*']*
        rule comparison_tail(level: usize) -> Tail
            = operator_start:position!() op:syntax_text(<$("<=" / ">=" / "<>" / "!=" / "=" / "<" / ">")>) _
                tail:(start:position!() kind:(kw("all") { Kind::All } / (kw("any") / kw("some")) { Kind::Any })
                    "(" _ query:select(level+1) ")" end:position!() _ {?
                        Node::new(kind,vec![query]).value(operator_start as u64).expression(start,end).map(|right| Tail::Compare(op.into(),right,operator_start))
                    }
                    / kw("all") "(" _ value:expr(level+1) ")" end:position!() _ {
                        Tail::ArrayComparison(if op == "!=" { "<>" } else { op }.into(), true, value, end, operator_start)
                    }
                    / enabled(op != "=") (kw("any") / kw("some"))
                        "(" _ value:expr(level+1) ")" end:position!() _ {
                        Tail::ArrayComparison(if op == "!=" { "<>" } else { op }.into(), false, value, end, operator_start)
                    }
                    / enabled(op=="=") start:position!() kw("all") "(" _ value:expr(level+1) ")" end:position!() _ {?
                        Node::new(Kind::All,vec![value]).expression(start,end).map(|right| Tail::Compare(op.into(),right,operator_start))
                    }
                    / enabled(op=="=") (kw("any") / kw("some")) "(" _ value:expr(level+1) ")" end:position!() _ { Tail::ArrayMember(value,end) }
                    / right:predicate(level) { Tail::Compare(op.into(),right,operator_start) }) { tail }
            / pos:position!() op:syntax_text(<$(question_operator() / [b'@'|b'#'] [b'@'|b'#'|b'>'|b'<'|b'='|b'!'|b'~'|b'?'|b'^'|b'&'|b'|']*)>) _
                start:position!() kind:(kw("all") { Kind::All } / (kw("any") / kw("some")) { Kind::Any })
                "(" _ query:select(level+1) ")" end:position!() _ {?
                    Node::new(kind,vec![query]).value(pos as u64).expression(start,end)
                        .map(|right| Tail::OperatorQuery(op.into(), right))
                }
            / pos:position!() op:syntax_text(<$("!~*" / "!~" / "~*" / "~" / "*<>" / "*=" / "*" / "/" / "%" / "+" / "-")>) _
                all:(kw("all") { true } / (kw("some") / kw("any")) { false })
                "(" _ value:expr(level+1) ")" end:position!() _ { Tail::ArrayComparison(op.into(), all, value, end, pos) }
            / kw("is") negated:kw("not")? kw("distinct") kw("from") right:predicate(level) {
                Tail::Distinct(negated.is_some(), right)
            }
            / kw("is") negated:kw("not")? kw("json")
                kind:(kw("object") { JsonKind::Object } / kw("scalar") { JsonKind::Scalar }
                    / kw("array") { JsonKind::Array } / kw("value") { JsonKind::Value })?
                unique:pg_json_unique()? end:position!() {
                Tail::Json(SqlJson::Is { kind: kind.unwrap_or(JsonKind::Value),
                    unique: unique.unwrap_or(false), negated: negated.is_some() }, end)
            }
            / kw("is") negated:kw("not")? keyword("document") end:position!() _ {
                Tail::Document(negated.is_some(),end)
            }
            / kw("is") negated:kw("not")? form:normalization_form()? keyword("normalized") end:position!() _ {
                Tail::Normalized(negated.is_some(),form,end)
            }
            / kw("overlaps") right:predicate(level) { Tail::Overlaps(right) }
            / start:position!() negated:(keyword("notnull") {true} / keyword("isnull") {false})
                end:position!() _ {?
                    Ok(Tail::Is(negated, Node::new(Kind::Null, vec![]).expression(start, end)?))
                }
            / kw("is") negated:kw("not")? test:null_literal() { Tail::Is(negated.is_some(), test) }
            / start:position!() negated:(kw("isnull") { false } / kw("notnull") { true }) {?
                Node::new(Kind::Null, vec![]).expression(start, start + if negated { 7 } else { 6 })
                    .map(|test| Tail::Is(negated, test))
            }
        rule predicate_tail(level: usize) -> Tail
            = pos:position!() negated:kw("not")?
                insensitive:(kw("like") {false} / kw("ilike") {true})
                all:(kw("all") {true} / (kw("any") / kw("some")) {false})
                "(" _ value:expr(level+1) ")" end:position!() _ {
                    let symbol = match (negated.is_some(), insensitive) {
                        (false, false) => "~~", (true, false) => "!~~",
                        (false, true) => "~~*", (true, true) => "!~~*",
                    };
                    Tail::ArrayComparison(symbol.into(), all, value, end, pos)
                }
            / start:position!() negated:kw("not")? tail:(kw("between")
                  symmetric:(flag:(kw("symmetric") { true } / kw("asymmetric") { false }) { flag })?
                  low:bit_or(level) kw("and") high:predicate(level+1) { Tail::Between(false, symmetric.unwrap_or(false), low, high) }
                / pos:position!() kw("similar") kw("to") pattern:bit_or(level)
                  escape:(kw("escape") value:bit_or(level) { value })? { Tail::Similar(false, pattern, escape, pos) }
                / insensitive:(kw("like") { false } / kw("ilike") { true })
                  right:simple_expr(level) escape:(kw("escape") value:simple_expr(level) { value })? {
                    Tail::Like(false,insensitive,right,escape)
                }
                / pos:position!() kw("in") "(" _ values:(query:select(level+1) &")" { query } / values:expr_list(level+1) { Node::new(Kind::ExprList, values) }) ")" end:position!() _ { Tail::In(false, values, pos, end) })
                { match tail {
                    Tail::Between(_, symmetric, low, high) => Tail::Between(negated.is_some(), symmetric, low, high),
                    Tail::In(_, values, _, end) => Tail::In(negated.is_some(), values, start, end),
                    Tail::Similar(_, pattern, escape, pos) => Tail::Similar(negated.is_some(), pattern, escape, pos),
                    Tail::Like(_, insensitive, right, escape) => Tail::Like(negated.is_some(), insensitive, right, escape),
                    Tail::Compare(op, right, pos) => Tail::Compare(if negated.is_some() { "not regexp".into() } else { op },right,pos),
                    _ => unreachable!(),
                } }
        rule predicate(level: usize) -> Node = depth(level) left:bit_or(level) tail:predicate_tail(level)? {?
            match tail { Some(tail) => tail.apply(left), None => Ok(left) }
        }
        rule bool_primary(level: usize) -> Node = left:predicate(level) tails:comparison_tail(level)*
            truth:(kw("is") negated:kw("not")? test:(boolean_literal()
                / start:position!() kw("unknown") { Node::new(Kind::DefaultNull,vec![]).at(start,start+7) }) { Tail::Is(negated.is_some(),test) })? {?
            tails.into_iter().chain(truth).try_fold(left, |value, tail| tail.apply(value))
        }
        rule not_expr(level: usize) -> Node = ops:(start:position!() kw("not") !"." { start })* value:bool_primary(level) {?
            ops.into_iter().rev().try_fold(value, |value, start| { Node::unary("not", value, start) })
        }
        rule and_expr(level: usize) -> Node = left:not_expr(level) rest:(kw("and") right:not_expr(level) { right })* {? boolean_chain("and", left, rest) }
        rule expr(level: usize) -> Node = left:and_expr(level) rest:(kw("or") right:and_expr(level) { right })* {? boolean_chain("or", left, rest) }
        rule array_brackets(level: usize) -> Node
            = depth(level) start:position!() "[" _ args:((array_brackets(level+1) ++ ("," _)) / expr_list(level))? "]" end:position!() _
                {? Node::callable(Kind::ArrayConstructor, args.unwrap_or_default()).expression(start, end) }

        rule expr_list(level: usize) -> Vec<Node> = values:(expr(level) ++ ("," _)) { values }
        rule projection_label() -> Node
             = start:position!() text:$("\"" ("\"\"" / !"\"" [_])* "\"") end:position!() _ {
                Node::new(Kind::Ident,vec![]).bytes(decode(text,true)).value(1).at(start,end)
            }
            / name:ident() { Node::name(name) }
        rule item(level: usize) -> Node = expression:(star() / expr(level)) alias:(enabled(!expression.is_wildcard()) value:(
                kw("as") name:qualified_ident() { Node::name(name) }
                / !(kw("format") kw("json")) (kw("as") / !implicit_alias_keyword()) label:projection_label() { label }
            ) { value })? { Node::projection(expression, alias) }
        rule range_columns() -> Vec<Node>
            = fields:((name:ident() ty:pg_cast_type() {
                let mut column=Node::name(name);
                column.children.push(ty);
                column
            }) ++ ("," _)) { fields }
        rule range_item(level: usize) -> (Node, Vec<Node>)
            = call:atom(level) fields:(kw("as") "(" _ columns:range_columns() ")" _ { columns })? {
                (call, fields.unwrap_or_default())
            }
        rule function_table(level: usize) -> Node = source:(
            kw("lateral")? t:pg_json_table(level+1) { t }
            / kw("lateral")? kw("rows") kw("from") "(" _
              items:(range_item(level+1) ++ ("," _)) ")" _ {?
                range_functions(items)
            }
            / kw("lateral")? &(
                qualified_ident() ("." _ qualified_ident())? "(" / kw("collation") kw("for")
                / kw("current_date") / kw("current_timestamp") / kw("localtimestamp")
                / kw("current_time") / kw("localtime") / kw("current_catalog") / kw("current_role")
                / kw("current_schema") / kw("current_user") / kw("user") / kw("session_user") / kw("system_user")
            ) value:atom(level) failure:position!() sql:captured(0) {?
                if value.kind == Kind::WindowFunction {
                    let window = &value.children[1];
                    let clause = window.children.first().unwrap_or(window);
                    let start = clause.start;
                    let end = start + sql[start..].iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_').count();
                    Err(diagnostics.record("function in FROM",crate::Span { start, end }, failure))
                } else if matches!(value.unqualified_function(), Some(("unnest", args)) if args.len() > 1) {
                    range_functions(vec![(value,vec![])])
                } else {
                    Ok(value)
                }
            }
        ) ordinality:(kw("with") kw("ordinality"))? alias:table_alias()?
            columns:((enabled(alias.is_none()) kw("as") / enabled(alias.is_some())) "(" _
                cols:(fields:range_columns() { fields }
                / enabled(alias.is_some()) names:(ident() ++ ("," _)) { names.into_iter().map(Node::name).collect() })
                ")" _ { cols })? {
            let mut children=vec![source];
            if let Some(columns)=columns {
                children.push(Node::new(Kind::DerivedColumns,columns));
            }
            if let Some(alias)=alias { children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)])); }
            Node::new(Kind::TableCollection,children).value(if ordinality.is_some() { 2 } else { 1 })
        }
        rule relation(level: usize) -> Node = function_table(level) / only:(kw("only"))? lateral:(kw("lateral") &"(")? source:("(" _ query:select(level+1) ")" _ { query }
            / name:relation_name() (enabled(only.is_none()) "*" _)? {? Node::relation(name) })
            alias:table_alias()?
            columns:(enabled(source.kind==Kind::Select || (alias.is_some())) "(" _ names:(ident() ++ ("," _)) ")" _ { names })?
            sample:pg_sample(level)? {?
                if lateral.is_some() && source.kind!=Kind::Select { return Err("derived table"); }
                if sample.is_some() && source.kind==Kind::Select { return Err("base table"); }
                let mut table=Node::table(source,alias)?.value(only.is_some().into());
                table.children.extend(sample);
                if let Some(columns)=columns {
                    table.children.push(Node::new(Kind::DerivedColumns,columns.into_iter().map(Node::name).collect()));
                }
                if lateral.is_some() { table.children.push(Node::new(Kind::Lateral,vec![])); }
                Ok(table)
            }
            / depth(level) "(" _ first:table(level+1) rest:("," _ value:table(level+1) { value })* ")" _
                alias:(name:table_alias() { name })?
                columns:(enabled(alias.is_some()) "(" _ names:(ident() ++ ("," _)) ")" _ { names })? {?
                let mut value=rest.into_iter().try_fold(first, |left,right| {
                    crate::query::joined_table(Kind::InnerJoin,left,right,Node::missing())
                })?;
                value.children.push(Node::new(Kind::ParenthesizedTable,vec![]));
                if let Some(alias) = alias {
                    // Bind the joined row in its own scope. A join alias
                    // hides both inputs but introduces no new SELECT in SQL.
                    let mut query = Box::<Select>::default();
                    query.projection.push(Node::projection(Node::new(Kind::Star, vec![]), None));
                    let lateral = value.has_lateral_source();
                    query.from.push(value);
                    value = Node::table(Node::select(query)?, Some(alias))?.value(1);
                    if lateral {
                        // A synthetic SELECT must carry the enclosing JOIN's
                        // visible left inputs to nested LATERAL items.
                        value.children.push(Node::new(Kind::Lateral, vec![]));
                    }
                    if let Some(columns) = columns {
                        value.children.push(Node::new(Kind::DerivedColumns, columns.into_iter().map(Node::name).collect()));
                    }
                }
                Ok(value)
            }
        rule pg_sample(level:usize) -> Node = kw("tablesample")
            method:(kw("system") {2} / kw("bernoulli") {1}) "(" _ percent:expr(level+1) ")" _
            seed:(kw("repeatable") "(" _ value:expr(level+1) ")" _ {value})? {
                Node::new(Kind::Sample,vec![Node::new(Kind::DefaultInt,vec![]).value(method),percent,
                    Node::optional(seed),Node::new(Kind::All,vec![])]).value(1)
            }
        rule join(level: usize) -> (Kind, Node, Node)
            = kw("natural") kind:((kw("left") kw("outer")?) { Kind::LeftJoin }
                / (kw("right") kw("outer")?) { Kind::RightJoin } / (kw("full") kw("outer")?) { Kind::FullJoin }
                / kw("inner") { Kind::InnerJoin })? kw("join") relation:relation(level) {
                (kind.unwrap_or(Kind::InnerJoin),relation,Node::new(Kind::NaturalJoin,vec![]))
            }
            / kw("cross") kw("join") relation:relation(level+1) {
                (Kind::InnerJoin, relation, Node::missing())
            }
            / kind:(kind:((kw("left") kw("outer")?) { Kind::LeftJoin }
                    / (kw("right") kw("outer")?) { Kind::RightJoin } / (kw("full") kw("outer")?) { Kind::FullJoin }
                    / kw("inner") { Kind::InnerJoin } / kw("cross") { Kind::InnerJoin })?
                    kw("join") { kind.unwrap_or(Kind::InnerJoin) })
            relation:table(level+1)
            condition:(kw("on") value:expr(level) { Node::new(Kind::JoinOn,vec![value]) }
                / kw("using") "(" _ names:(ident() ++ ("," _)) ")" _
                    alias:(kw("as") name:ident() { name })? {
                        let mut list = Node::new(Kind::ColumnList, names.into_iter().map(Node::name).collect());
                        if let Some(alias) = alias {
                            list.children.push(Node::new(Kind::TableAlias, vec![Node::name(alias)]));
                        }
                        list
                    })? {?
                if matches!(kind, Kind::LeftJoin | Kind::RightJoin | Kind::FullJoin) && condition.is_none() { Err("join condition") }
                else { Ok((kind, relation, condition.unwrap_or_else(Node::missing))) }
            }
        rule table(level: usize) -> Node
            = depth(level) head:relation(level) joins:join(level)* {?
                joins.into_iter().try_fold(head, |left, (kind, right, condition)| {
                    crate::query::associate_join(kind,left,right,condition)
                })
            }
        rule aggregate_order_item(level: usize) -> Node
            = expression:expr(level) kw("using")
              op:("~<~" _ { (Kind::Asc, "pattern") } / "~>~" _ { (Kind::Desc, "pattern") }
                 / "*<" _ { (Kind::Asc, "image") } / "*>" _ { (Kind::Desc, "image") })
              nulls:(kw("nulls") value:(kw("first") { 1 } / kw("last") { 2 }) { value })? {
                Node::new(Kind::SortKey, vec![expression, Node::new(op.0, vec![])])
                    .text(op.1.into()).value(nulls.unwrap_or(0))
            }
            / order_item(level)
        rule order_item(level: usize) -> Node = expression:expr(level)
            direction:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc }
                / kw("using") op:("<" _ { Kind::Asc } / ">" _ { Kind::Desc }) { op })?
            nulls:(kw("nulls") value:(kw("first") { 1 } / kw("last") { 2 }) { value })? {
                Node::new(Kind::SortKey, vec![expression, Node::new(direction.unwrap_or(Kind::Asc), vec![])])
                    .value(nulls.unwrap_or(0))
            }
        rule null_treatment() -> Node = kind:(kw("respect") { Kind::Respect } / kw("ignore") { Kind::Ignore }) kw("nulls") { Node::new(kind,vec![]) }
        rule window_bound(level: usize) -> Node
            = kw("current") kw("row") { Node::new(Kind::WindowBound,vec![]).value(1) }
            / value:(start:position!() kw("unbounded") &(kw("preceding") / kw("following")) {
                    Node::new(Kind::WindowInterval,vec![Node::new(Kind::Ident,vec![]).text("unbounded".into())]).text("unbounded".into()).value(1).at(start,start+9)
                }
                / start:position!() value:(v:expr(level+1) { v } / number() / parameter()) end:position!() {
                    Node::new(Kind::WindowInterval,vec![value]).value(1).at(start,end)
                }
                / start:position!() kw("interval") value:expr(level+1) unit:date_unit() {
                    let end=unit.end;
                    Node::new(Kind::WindowInterval,vec![value,unit]).at(start,end)
                }) direction:(kw("preceding") { 1 } / kw("following") { 2 }) {
                    Node::new(Kind::WindowBound,vec![value,Node::new(Kind::HiddenInt,vec![]).value(direction)]).value(2)
                }
        rule window_frame(level: usize) -> Node = kind:(kw("rows") { 1 } / kw("range") { 2 }
                / kw("groups") { 3 })
            bounds:(kw("between") first:window_bound(level) kw("and") last:window_bound(level) { (1,vec![first,last]) }
                / first:window_bound(level) { (2,vec![first]) })
            exclude:(kw("exclude") code:(kw("current") kw("row") { 1 }
                / kw("group") { 2 } / kw("ties") { 3 } / kw("no") kw("others") { 0 }) { code })? {
                let mode = exclude.map(|n| Node::new(Kind::HiddenInt,vec![]).value(n));
                let mut children=vec![Node::new(Kind::HiddenInt,mode.into_iter().collect()).value(kind)];
                children.extend(bounds.1);
                Node::new(Kind::WindowFrame,children).value(bounds.0)
            }
        rule window_name() -> Name = !(kw("rows") / kw("commit") / kw("end") / kw("except")
            / kw("intersect") / kw("lateral") / kw("over") / kw("rollback") / kw("window")) name:ident() { name }
        rule window_spec(level: usize) -> Node = start:position!() "(" _ first:position!()
            name:(!(kw("partition") kw("by")) !((kw("range") / kw("groups"))) value:window_name() { value })?
            partition:(kw("partition") kw("by") values:((!(kw("order")) e:expr(level) { e } / expected!("partition expression")) ++ ("," _)) { values })?
            order:(kw("order") kw("by") values:(order_item(level) ++ ("," _)) { values })?
            frame:window_frame(level)? ")" end:position!() _ {
                let mut spec=vec![];
                if let Some(partition)=partition { spec.push(Node::new(Kind::ExprList,partition)); }
                if let Some(order)=order { spec.push(Node::new(Kind::Order,order)); }
                spec.extend(frame);
                let mut children=vec![Node::new(Kind::WindowSpec,spec).at(first,end-1)];children.extend(name.map(Node::name));
                Node::new(Kind::Window,children).at(start,end)
            }
        rule window(level: usize) -> Node = window_spec(level) / name:window_name() {
            let (start,end)=(name.start,name.end);
            Node::new(Kind::Window,vec![Node::name(name)]).at(start,end)
        }
        rule named_window(level: usize) -> Node = name:window_name() kw("as") start:position!() window:window_spec(level) {
            let end=window.end;
            Node::new(Kind::NamedWindow,vec![Node::name(name),window]).at(start,end)
        }
        rule pg_row_count(level: usize) -> Node
            = start:position!() kw("all") { Node::new(Kind::Null, vec![]).at(start, start+3) }
            / value:expr(level+1) { value }
        rule fetch_clause(level: usize) -> Node
            = kw("fetch") (kw("first") / kw("next")) pos:position!()
              count:(!(kw("row") / kw("rows")) n:expr(level+1) { n })?
              (kw("row") / kw("rows"))
              ties:(kw("only") { None } / at:position!() kw("with") kw("ties") { Some(at) }) {?
                let count = match count { Some(value) => value, None => Node::number("1", pos, pos)? };
                Ok(Node::new(Kind::Limit, vec![count]).value(ties.map_or(0, |at| at as u64 + 1)))
            }
        rule select_limit(level: usize) -> Node
            = kw("limit") count:pg_row_count(level)
                offset:(kw("offset") value:expr(level+1) (kw("row") / kw("rows"))? { value })? {
                    let mut fields = vec![count];
                    fields.extend(offset);
                    Node::new(Kind::Limit, fields)
                }
            / mut_limit:fetch_clause(level)
              offset:(kw("offset") value:expr(level+1) (kw("row") / kw("rows"))? { value })? {
                let mut limit = mut_limit;
                limit.children.extend(offset);
                limit
            }
            / kw("offset") offset:expr(level+1) (kw("row") / kw("rows"))?
                count:(kw("limit") value:pg_row_count(level) { Node::new(Kind::Limit, vec![value]) }
                    / value:fetch_clause(level) { value })? {
                    let mut limit = count.unwrap_or_else(|| Node::new(Kind::Limit, vec![Node::missing()]));
                    limit.children.push(offset);
                    limit
                }
        rule lock_wait() -> Node
            = kw("skip") kw("locked") { Node::new(Kind::SkipLocked,vec![]) }
            / start:position!() kw("nowait") { Node::new(Kind::LockWait,vec![]).at(start,start) }
        rule lock_targets() -> Node
            = kw("of") names:(ident() ++ ("," _)) { Node::new(Kind::Names, names.into_iter().map(Node::name).collect()) }
        rule lock() -> Node
            = kw("for") kw("update") targets:lock_targets()? wait:lock_wait()? {
                let mut lock = wait.unwrap_or_else(|| Node::new(Kind::LockWait,vec![]).value(u64::MAX));
                lock.children.extend(targets);
                lock
            }
            / kw("for") strength:(kw("key") kw("share") { Kind::KeyShare }
                / kw("share") { Kind::RowShare }
                / kw("no") kw("key") kw("update") { Kind::NoKeyUpdate }) targets:lock_targets()? wait:(kw("nowait") { Node::new(Kind::LockWait,vec![]) }
                / kw("skip") kw("locked") { Node::new(Kind::SkipLocked,vec![]) })? {
                Node::new(strength, wait.into_iter().chain(targets).collect())
            }
        rule hint_option() -> Node
            = kw("query_timeout") "(" _ value:type_size() ")" _ { Node::new(Kind::QueryTimeout,vec![value]) }
            / kw("parallel") "(" _ value:type_size() ")" _ { Node::new(Kind::Parallel,vec![value]) }
        rule hints() -> Vec<Node> = "/*+" _ options:((value:hint_option() { value }
                / (&[b'\''|b'"'] opaque_comment_token() / cont()+
                    / ![b'\''|b'"'] !"*/" [_]) _ { Node::missing() })*) "*/" _ {
            options.into_iter().filter(|value| value.kind!=Kind::Missing).collect()
        }
        rule select(level: usize) -> Node = value:query_expression(level) {? Node::select(value) }
        rule with_clause(level: usize) -> Node = kw("with") recursive:kw("recursive")?
            tables:(common_table(level,recursive.is_some()) ++ ("," _)) {
                Node::new(Kind::WithClause,tables).value(u64::from(recursive.is_some()))
            }
        rule common_table(level: usize,recursive: bool) -> Node = name:ident()
            columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })? kw("as")
            materialized:(
                flag:(kw("not") kw("materialized") { false } / kw("materialized") { true }) { flag })? "(" _
            body:(query:query_expression(level+1) { Ok(query) }
                / enabled(level > 0) depth(level) with_clause(level+1)?
                  (kw("insert") / kw("update") / kw("delete") / kw("merge")) failure:position!() {?
                    Err(diagnostics.record("WITH clause containing a data-modifying statement must be at the top level",
                        crate::Span { start:name.start, end:name.end }, failure))
                  }
                / enabled(level == 0)
                  prefix:with_clause(level+1)? &(kw("insert") / kw("update") / kw("delete") / kw("merge"))
                  write:write_statement() {
                    let mut statement = write;
                    statement.children.extend(prefix);
                    Err(statement)
                  }) ")" _
            search:search_clause()? cycle:cycle_clause(level)? {?
                let columns = columns.unwrap_or_default();
                let mut cte = match body {
                    Ok(query) => query.into_cte(name,columns,recursive).map(|cte| cte.value(match materialized { None => 0, Some(true) => 1, Some(false) => 2 })),
                    Err(write) => Ok(Node::new(Kind::CommonTable,vec![
                        Node::name(name),
                        Node::list(Kind::ColumnList,columns.into_iter().map(Node::name).collect()),
                        write,
                    ])),
                }?;
                cte.children.extend(search);
                cte.children.extend(cycle);
                Ok(cte)
            }
        rule search_clause() -> Node = pos:position!() kw("search")
            breadth:(kw("depth") { false } / kw("breadth") { true }) kw("first") kw("by")
            keys:(ident() ++ ("," _)) kw("set") seq:ident() end:position!() {
                Node::new(Kind::SearchClause, vec![
                    Node::list(Kind::ColumnList, keys.into_iter().map(Node::name).collect()),
                    Node::name(seq),
                ]).value(u64::from(breadth)).at(pos, end)
            }
        rule cycle_clause(level: usize) -> Node = pos:position!() kw("cycle")
            keys:(ident() ++ ("," _)) kw("set") mark:ident()
            values:(kw("to") yes:expr(level+1) kw("default") no:expr(level+1) {
                Node::new(Kind::Select, vec![Node::new(Kind::ProjectList, vec![
                    Node::projection(yes, None), Node::projection(no, None),
                ])])
            })? kw("using") path:ident() end:position!() {
                let mut fields = vec![
                    Node::list(Kind::ColumnList, keys.into_iter().map(Node::name).collect()),
                    Node::name(mark), Node::name(path),
                ];
                fields.extend(values);
                Node::new(Kind::CycleClause, fields).at(pos, end)
            }
        rule set_operator() -> Kind
            = kw("union") modifier:(kw("all") { Kind::UnionAll } / distinct_keyword() { Kind::Union })? { modifier.unwrap_or(Kind::Union) }
            / kw("except") all:set_all() { if all { Kind::ExceptAll } else { Kind::Except } }
        rule set_all() -> bool
            = kw("all") { true }
            / (distinct_keyword())? { false }
        rule intersection(level: usize) -> Box<Select> = first:query_term(level)
            rest:((kw("intersect") all:set_all() right:query_term(level) { (all,right) })*) {?
                rest.into_iter().try_fold(first, |left,(all,right)| {
                    left.combine(if all { Kind::IntersectAll } else { Kind::Intersect }, right)
                })
            }
        rule query_expression(level: usize) -> Box<Select> = depth(level) with:with_clause(level)? first:intersection(level)
            rest:((kind:set_operator() right:intersection(level) { (kind,right) })*)
            order:(kw("order") kw("by") values:(order_item(level) ++ ("," _)) { values })?
            limit:select_limit(level)? lock:lock()?
            trailing:(enabled(limit.is_none() && lock.is_some()) bound:select_limit(level) { bound })?
            {?
                let value=rest.into_iter().try_fold(first,|left,(kind,right)| left.combine(kind,right))?;
                let mut value=value.finish(order.unwrap_or_default(),limit.or(trailing),lock)?;
                value.with=with.or(value.with);Ok(value)
            }
        rule query_term(level: usize) -> Box<Select>
            = "(" _ value:query_expression(level+1) ")" _ { let mut value=value;value.parenthesized=true;value }
            / select_query(level) / values_query(level)
            / depth(level) kw("table") name:relation_name() {?
                let mut query = Box::<Select>::default();
                query.projection = vec![Node::projection(Node::new(Kind::Star,vec![]), None)];
                query.from = vec![Node::table(Node::relation(name)?, None)?];
                Ok(query)
            }
        rule select_option(level: usize) -> Node
            = kw("distinct") kw("on") "(" _ keys:expr_list(level+1) ")" _ {
                Node::new(Kind::Distinct, keys)
            }
            / kind:(kw("distinct") { Kind::Distinct } / kw("all") { Kind::All }) { Node::new(kind,vec![]) }
        rule grouping_set(level: usize) -> Node
            = values:("(" _ items:(expr(level) ** ("," _)) ")" _ { items }
                / item:expr(level) { vec![item] }) {
                Node::new(Kind::SortList, values.into_iter().map(|value|
                    Node::new(Kind::SortKey, vec![value])).collect())
            }
        // Nested GROUPING SETS concatenate alternatives. Commas between
        // top-level factors instead multiply them after name resolution.
        rule grouping_alternatives(level: usize) -> Vec<Node>
            = depth(level) kw("grouping") kw("sets") "(" _
              parts:(grouping_alternatives(level+1) ++ ("," _)) ")" _ {
                parts.into_iter().flatten().collect()
            }
            / item:grouping_set(level) { vec![item] }
        rule grouping_factor(level: usize) -> Node
            = kw("rollup") "(" _ items:(grouping_set(level) ++ ("," _)) ")" _ {
                Node::new(Kind::GroupingSets, items).value(1)
            }
            / kw("cube") "(" _ items:(grouping_set(level) ++ ("," _)) ")" _ {
                Node::new(Kind::GroupingSets, items).value(2)
            }
            / sets:grouping_alternatives(level) { Node::new(Kind::GroupingSets, sets) }
        rule group_by(level: usize) -> Node
            = kw("group") kw("by")
              modifier:(kw("distinct") { true } / kw("all") { false })?
              &(kw("grouping") kw("sets") / (kw("rollup") / kw("cube")) "(" / "(" _ ")")
              factors:(grouping_factor(level) ++ ("," _)) {
                Node::new(Kind::GroupBy, factors).value(modifier.unwrap_or(false).into())
            }
            / kw("group") kw("by") keys:((value:expr(level)
                direction:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc })? {
                    let mut children=vec![value];children.extend(direction.map(|kind| Node::new(kind,vec![])));
                    Node::new(Kind::SortKey,children)
                }) ++ ("," _)) rollup:(kw("with") kw("rollup") { Node::new(Kind::Rollup,vec![]) })? {
                    let mut children=vec![Node::new(Kind::SortList,keys)];children.extend(rollup);Node::new(Kind::GroupBy,children)
                }
        rule pg_into_table() -> Node
            = kw("into") temp:temporary()? unlogged:kw("unlogged")?
              kw("table")? start:position!() name:relation_name() end:position!() {?
                let mut children = vec![Node::relation(name)?];
                children.extend(temp);
                Ok(Node::new(Kind::PgIntoTable,children).value(unlogged.is_some().into()).at(start,end))
            }

        rule select_statement() -> Node = query:query_expression(0) {?
            let mut query = query;
            if let Some(into) = query.into.take() {
                let unlogged = into.value;
                let mut children = into.into_children();
                children.push(Node::select(query)?);
                Ok(Node::new(Kind::CreateTable, children).value(unlogged))
            } else {
                Node::select(query)
            }
        }

        rule select_query(level: usize) -> Box<Select> = depth(level) keyword("select") hints:hint_slot() options:select_option(level)*
            projection:(!(kw("from")) items:(item(level) ++ ("," _)) { items }
                / enabled(!options.iter().any(|node| node.kind == Kind::Distinct)) { vec![] })
            into:pg_into_table()?
            from:(kw("from") tables:(tables:(table(level) ++ ("," _)) { tables }) { tables })?
            filter:(kw("where") value:expr(level) { value })?
            group_by:group_by(level)?
            having:(kw("having") value:expr(level) { value })?
            windows:(kw("window") values:(named_window(level) ++ ("," _)) { values })? {
                let mut query=Box::<Select>::default();
                query.options=options.into_iter().filter(|value| value.kind!=Kind::Missing).collect();
                query.projection=projection;query.into=into;query.from=from.unwrap_or_default();
                query.filter=filter;query.group_by=group_by;query.having=having;
                query.hints=hints.unwrap_or_default();query.windows=windows.unwrap_or_default();query
            }
        rule values_query(level: usize) -> Box<Select>
            = depth(level) kw("values") rows:(row() ++ ("," _)) {?
                // A VALUES list has UNION ALL semantics and names its output column1, ...
                let mut queries = rows.into_iter().map(|mut row| {
                    let mut query = Box::<Select>::default();
                    query.projection = std::mem::take(&mut row.children).into_iter().enumerate().map(|(i, value)| {
                        let alias = Node::new(Kind::Ident,vec![]).text(format!("column{}", i+1));
                        Node::projection(value, Some(alias))
                    }).collect();
                    query
                });
                let first = queries.next().ok_or("VALUES row")?;
                let mut result = queries.try_fold(first, |left, right| left.combine(Kind::UnionAll, right))?;
                result.values_list = true;
                Ok(result)
            }
        rule column() -> Node = start:position!() names:column_name() {? let end = names.last().unwrap().end; Node::column(names, false, start, end) }
        rule insert_column() -> Node = start:position!() names:column_name() wildcard:("." _ "*" end:position!() _ { end })? {?
            let end = wildcard.unwrap_or_else(|| names.last().unwrap().end); Node::column(names, wildcard.is_some(), start, end)
        }
        rule expr_or_default() -> Node
            = start:position!() keyword("default") end:position!() _ !"(" {
                Node::new(Kind::Default, vec![]).at(start, end)
            } / expr(0)
        rule array_target() -> Node = start:position!()
            column:column() "[" _ key:array_index(0) "]" _
            tail:("." _ field:ident() { Node::name(field) } / "[" _ index:array_index(0) "]" _ { index })*
            end:position!() {
                let mut parts = vec![column, key];
                parts.extend(tail);
                Node::new(Kind::ArrayTarget, parts).at(start, end)
            }
        rule assignment() -> Node = target:(array_target() / column()) "=" _ value:expr_or_default() {
            Node::new(Kind::Assignment, vec![target, value])
        }
        rule assignment_source() -> Node
            = start:position!() "(" _ query:select(0) ")" end:position!() _ {?
                query.expression(start, end)
            }
            / start:position!() explicit:kw("row")? "(" _
              fields:((star() / expr_or_default()) ++ ("," _)) ")" end:position!() _ {?
                if fields.len() == 1 && explicit.is_none() {
                    return Ok(fields.into_iter().next().unwrap());
                }
                Node::new(Kind::ExprList, fields).expression(start, end)
            }
            / expr(0)
        rule assignment_group() -> Vec<Node>
            = "(" _ targets:((array_target() / column()) ++ ("," _)) ")" _ "=" _
              source:assignment_source() {
                if source.kind == Kind::ExprList && source.children.len() == targets.len()
                    && !source.children.iter().any(|v| v.wildcard_path().is_some())
                {
                    targets.into_iter().zip(source.into_children()).map(|(column, value)|
                        Node::new(Kind::Assignment, vec![column, value])).collect()
                } else {
                    vec![Node::new(Kind::Assignment, vec![Node::new(Kind::ExprList, targets), source])]
                }
            }
            / item:assignment() { vec![item] }
        rule assignments() -> Vec<Node> = groups:(assignment_group() ++ ("," _)) {
            groups.into_iter().flatten().collect()
        }
        rule row() -> Node = "(" _ first:expr_or_default()? rest:("," _ value:expr_or_default() { value })* ")" _ {
            let mut values:Vec<Node>=first.into_iter().collect();
            if values.is_empty() && !rest.is_empty() { values.push(Node::missing()); }
            values.extend(rest);
            Node::new(Kind::ValueVector,values)
        }
        rule identity_override() -> u64 = kw("overriding")
            kind:(kw("system") { 1u64 } / kw("user") { 2u64 }) kw("value") { kind }
        rule image_alias() -> Node
            = start:position!() image:(kw("old") { 0 } / kw("new") { 1 }) kw("as") alias:ident() end:position!() {
                Node::new(Kind::ReturningAlias, vec![Node::name(alias)]).value(image).at(start,end)
            }
        rule returning_items() -> Vec<Node>
            = kw("returning") aliases:(kw("with") "(" _ list:(image_alias() ++ ("," _)) ")" _ { list })?
              items:(item(0) ++ ("," _)) {
                let mut items = items;
                items.extend(aliases.unwrap_or_default());
                items
            }
        rule merge_statement() -> Node = with:with_clause(0)? kw("merge") kw("into")
            only:kw("only")? name:relation_name() alias:(!kw("using") value:table_alias() { value })?
            kw("using") source:table(0) kw("on") predicate:expr(0)
            branches:merge_branch()+
            output:returning_items()? {?
                let target = Node::relation(name)?;
                let table = Node::table(target.copy_subtree(), alias)?.value(only.is_some().into());
                let mut merge = Node::merge(target, table, source, predicate, branches, output)?;
                if let Some(with) = with { merge.children.insert(0, with); }
                Ok(merge)
            }
        rule merge_branch() -> MergeBranch = kw("when")
            category:(kw("matched") { MergeMatch::Matched }
                / kw("not") kw("matched") kw("by") kw("source") { MergeMatch::BySource }
                / kw("not") kw("matched") (kw("by") kw("target"))? { MergeMatch::ByTarget })
            guard:(kw("and") condition:expr(0) { condition })? kw("then")
            action:(kw("do") kw("nothing") { MergeAction::Nothing }
                / enabled(category != MergeMatch::ByTarget) kw("update") kw("set") values:assignments() { MergeAction::Update(values) }
                / enabled(category != MergeMatch::ByTarget) kw("delete") { MergeAction::Delete }
                / enabled(category == MergeMatch::ByTarget) kw("insert") columns:("(" _ columns:(insert_column() ++ ("," _)) ")" _ { columns })?
                    overriding:identity_override()?
                    values:(kw("values") "(" _ entries:(expr_or_default() ++ ("," _)) ")" _ { entries }
                        / enabled(columns.is_none()) kw("default") kw("values") { Vec::new() }) {
                        MergeAction::Insert(columns.unwrap_or_default(), values, overriding.unwrap_or_default())
                    }) {
                MergeBranch { category, guard, action }
            }
        rule write_statement() -> Node
            = merge_statement()
            / write:(insert() / update() / delete())
              output:(items:returning_items() { items })? {
                let mut write = write;
                if let Some(items) = output { write.children.push(Node::new(Kind::Returning, items)); }
                write
            }
        // A SELECT without a range table contributes one tuple per NEW
        // image, just like the corresponding VALUES action.
        rule insert_rule_select() -> Node
            = kw("insert") kw("into") table:relation_name()
              columns:("(" _ names:((array_target() / insert_column()) ++ ("," _)) ")" _ { names })?
              kw("select") fields:expr_list(0) &(";" / ![_]) {?
                let source = Node::new(Kind::Table, vec![Node::relation(table)?]);
                let values = Node::new(Kind::ValueList, vec![Node::new(Kind::ValueVector, fields)]);
                Node::insert(source, None, columns.unwrap_or_default(), values)
            }
        rule insert() -> Node = with:with_clause(0)? kw("insert") kw("into") table:relation_name()
            target_alias:(kw("as") alias:ident() { alias })?
            columns:("(" _ columns:((array_target() / insert_column()) ** ("," _)) ")" _ { columns })?
            overriding:(kind:identity_override() { kind })?
            values:(kw("values") rows:(row() ++ ("," _)) { Node::new(Kind::ValueList, rows) }
                / enabled(columns.is_none()) kw("default") kw("values") {
                    Node::new(Kind::ValueList, vec![Node::new(Kind::ValueVector, vec![])])
                }
                / select(0))
            conflict:(start:position!() kw("on") kw("conflict")
                keys:(location:position!() "(" _ keys:(conflict_key() ++ ("," _)) ")" _ pred:(kw("where") value:expr(0) { value })? {
                    (Node::new(Kind::InsertColumns,keys).at(location, location + 1),pred)
                } / kw("on") kw("constraint") name:ident() { (Node::name(name),None) })? kw("do")
                action:(kw("nothing") { (0u64, None) }
                    / enabled(keys.is_some()) kw("select") lock:(kw("for") strength:(
                        kw("update") { 2u64 } / kw("no") kw("key") kw("update") { 3 }
                        / kw("share") { 4 } / kw("key") kw("share") { 5 }) { strength })?
                    guard:(kw("where") value:expr(0) { value })? { (lock.unwrap_or(1), Some((vec![],guard))) }
                    / kw("update") kw("set") list:assignments()
                    guard:(kw("where") value:expr(0) { value })? { (0u64, Some((list,guard))) }) {
                    let keys = keys.or_else(|| action.1.is_some().then(|| (Node::new(Kind::InsertColumns, vec![]), None)));
                    (keys,action,start)
                })?
            {?
                let mut values = values;
                // A materialized CTE belongs to the command. Its
                // rows feed the source once for the entire INSERT.
                let mut command_with = None;
                let mut inline_command_with = false;
                if let Some(cte) = with {
                    if cte.requires_cte_materialization() || values.kind == Kind::ValueList {
                        command_with = Some(cte);
                    } else if values.kind == Kind::Select && !values.children.iter().any(|n| n.kind == Kind::WithClause) {
                        inline_command_with = true;
                        values.children.push(cte);
                    } else {
                        return Err("WITH requires a single INSERT query source");
                    }
                }
                let table=Node::new(Kind::Table,vec![Node::relation(table)?]);
                Node::insert(table, target_alias, columns.unwrap_or_default(), values)
                    .map(|mut node| {
                        node.children.extend(command_with);
                        if inline_command_with {
                            if let Some(source) = node.children.iter_mut().find(|n| n.kind == Kind::InsertQuery) {
                                source.value = 1;
                            }
                        }
                        match conflict {
                            Some((Some((keys, predicate)), (select, action), start)) => {
                                let mut parts = vec![keys];
                                if let Some(predicate) = predicate {
                                    parts.push(Node::new(Kind::ConflictPredicate, vec![predicate]));
                                }
                                if let Some((assignments, guard)) = action {
                                    parts.push(Node::new(Kind::AssignList, assignments));
                                    if let Some(guard) = guard { parts.push(Node::new(Kind::Where, vec![guard])); }
                                }
                                node.children.push(Node::new(Kind::ConflictTarget, parts).value(select).at(start, start + 2));
                            }
                            Some((None, _, _)) => node.children.push(Node::new(Kind::OnConflictDoNothing, vec![])),
                            None => {}
                        }
                        node.value(overriding.unwrap_or_default())
                    })
            }
        rule write_filter() -> Node
            = kw("current") kw("of") cursor:ident() {
                Node::new(Kind::PgCurrentOf, vec![]).text(cursor.text)
            }
            / expr(0)
        rule update() -> Node = with:with_clause(0)? kw("update")
            target:relation(0) kw("set") values:assignments()
            source:(kw("from") items:(table(0) ++ ("," _)) { items })?
            filter:(kw("where") value:write_filter() { value })?
            {
                let mut children=vec![Node::new(Kind::FromList,vec![target]),Node::new(Kind::AssignList,values)];
                if let Some(items) = source { children.push(Node::new(Kind::WriteSources, items)); }
                children.extend(with);
                if let Some(filter)=filter { children.push(Node::new(Kind::Where,vec![filter])); }
                Node::new(Kind::Update,children)
            }
        rule delete_tables() -> Node
            = kw("from") target:relation(0) kw("using") tables:(table(0) ++ ("," _)) {
                Node::new(Kind::DeleteTables,vec![
                    Node::new(Kind::FromList,vec![target]),Node::new(Kind::WriteSources,tables),
                ])
            }
            / kw("from") start:position!() table:relation(0) end:position!() {?
                if table.kind!=Kind::Table || table.children[0].kind!=Kind::Relation
                    || table.children.iter().any(|child| child.kind==Kind::ParenthesizedTable) {
                    return Err(diagnostics.record("DELETE target must be a base table",crate::Span { start,end },end));
                }
                Ok(Node::new(Kind::DeleteTables,vec![Node::new(Kind::FromList,vec![table])]))
            }
        rule delete() -> Node = with:with_clause(0)? kw("delete")
            tables:delete_tables() filter:(kw("where") value:write_filter() { value })?
            {
                let mut children=tables.into_children();
                children.extend(with);
                if let Some(filter)=filter { children.push(Node::new(Kind::Where,vec![filter])); }
                Node::new(Kind::Delete,children)
            }
        rule read_access() -> Node
            = start:position!() kw("read") kind:(kw("only") { Kind::ReadOnly } / kw("write") { Kind::ReadWrite }) end:position!() {
                Node::new(kind,vec![]).at(start,end)
            }
        rule chain_option() -> u64
            = kw("and") no:kw("no")? kw("chain") { u64::from(no.is_none()) }
            / { 0 }
        rule transaction() -> Node
            = kw("prepare") kw("transaction") gid:string() {
                Node::new(Kind::PrepareTransaction,vec![gid])
            }
            / kw("savepoint") name:ident() { Node::new(Kind::Savepoint,vec![]).text(name.text).at(name.start,name.end) }
            / kw("release") kw("savepoint")? name:ident() { Node::new(Kind::ReleaseSavepoint,vec![]).text(name.text).at(name.start,name.end) }
            / kw("rollback") kw("work")? kw("to") kw("savepoint")? name:ident() {
                Node::new(Kind::RollbackSavepoint,vec![]).text(name.text).at(name.start,name.end)
            }
            / start:(kw("begin") (kw("work") / kw("transaction"))? { 0 }
                / kw("start") kw("transaction") { 1 }) settings:transaction_characteristics()? {
                Node::new(Kind::Begin, settings.into_iter().collect()).value(start)
            }
            / (kw("commit") / kw("end"))
                (kw("work") / kw("transaction"))? chain:chain_option()
                { Node::new(Kind::Commit,vec![]).value(chain) }
            / (kw("rollback") / kw("abort"))
                (kw("work") / kw("transaction"))? chain:chain_option()
                { Node::new(Kind::Rollback,vec![]).value(chain) }
        rule if_not_exists() -> Node = kw("if") kw("not") kw("exists") { Node::new(Kind::IfNotExists, vec![]) }
        rule drop_behavior() -> u64 = kw("cascade") { 2 } / kw("restrict") { 0 } / { 0 }
        rule if_exists() -> Node = kw("if") kw("exists") { Node::new(Kind::IfExists, vec![]) }
        rule temporary() -> Node = (kw("temporary") / kw("temp")) { Node::new(Kind::Temporary,vec![]) }
        rule pg_type_name() -> &'static str
            = kw("bool") { "bool" } / kw("int2") { "smallint" } / kw("int4") { "int" } / kw("int8") { "bigint" }
            / kw("varchar") { "varchar" } / kw("bpchar") { "char" } / kw("text") { "text" }
        // A speculative qualifier must not advance syntax errors past
        // an unknown unqualified type.
        rule pg_type_schema() = quiet!{schema:$(word()) _ "." _ enabled(schema.eq_ignore_ascii_case(b"pg_catalog"))}
        rule type_name() -> &'static str
            = pg_type_schema()? name:pg_type_name() { name }
            / kw("smallint") { "smallint" }
            / (kw("int") / kw("integer")) { "int" } / kw("bigint") { "bigint" }
            / kw("float") { "double" }
            / kw("float4") { "float" } / (kw("double") kw("precision") / kw("float8")) { "double" }
            / kw("real") { "float" }
            / (kw("decimal") / kw("dec") / kw("numeric")) { "decimal" }
            / kw("boolean") { "boolean" }
            / (kw("char") / kw("character")) kw("varying") { "varchar" }
            / (kw("char") / kw("character")) { "char" }
            / kw("timestamp") { "timestamp" }
            / kw("time") { "time" } / kw("date") { "date" } / kw("json") { "json" }
            / kw("bit") kw("varying") { "varbit" }
            / kw("bit") { "bit" }
        rule type_size() -> Node = start:position!() text:digit_text() !cont() end:position!() _ {? Node::number(text, start, end) }
        rule fractional_type_size() -> Node
            = start:position!() text:syntax_text(<$([b'0'..=b'9']+ "." [b'0'..=b'9']* / "." [b'0'..=b'9']+)>) !cont() end:position!() _ {?
                Node::number(text,start,end)
            }
        rule string_length() -> Node = fractional_type_size() / type_size()
        rule pg_time_zone() -> bool
            = zone:(kw("with") { true } / kw("without") { false })
              kw("time") kw("zone") { zone }
        rule pg_type_target() -> (Option<Name>, String)
            = schema:qualified_ident() "." _ name:qualified_ident() { (Some(schema), name.text) }
            / name:pg_type_alias() { (None, name) }
        rule numeric_modifier() -> Node
            = start:position!() n:type_modifier() end:position!() {
                Node::new(Kind::Int, vec![]).value(n as u64).text(n.to_string()).at(start,end)
            }
        rule type_modifier() -> i32
            = sign:("-" _ { -1 } / "+" _ { 1 })? value:$( [b'0'..=b'9']+ ) _ {?
                std::str::from_utf8(value).ok().and_then(|s| s.parse::<i32>().ok())
                    .map(|n| n * sign.unwrap_or(1)).ok_or("type modifier")
            }
        pub rule type_declaration() -> PostgresTypeName
            = _ target:pg_type_target()
              parameters:("(" _ values:(type_modifier() ++ ("," _)) ")" _ { values })?
              zone:(enabled(target.0.is_none() && matches!(target.1.as_str(), "time" | "timestamp"))
                    z:pg_time_zone() { z })?
              array:(kw("array") ("[" _ type_size() "]" _)? { true } / dims:("[" _ type_size()? "]" _)* { !dims.is_empty() }) {
                let (schema, mut name) = target;
                if zone == Some(true) { name.push_str("tz"); }
                PostgresTypeName { schema: schema.map(|s| s.text), name,
                    modifiers: parameters.unwrap_or_default(), array }
            }
        rule interval_range() -> Node
            = start:position!() range:(
                kw("year") kw("to") kw("month") { IntervalRange::YearMonth }
                / kw("day") kw("to") kw("hour") { IntervalRange::DayHour }
                / kw("day") kw("to") kw("minute") { IntervalRange::DayMinute }
                / kw("day") kw("to") kw("second") { IntervalRange::DaySecond }
                / kw("hour") kw("to") kw("minute") { IntervalRange::HourMinute }
                / kw("hour") kw("to") kw("second") { IntervalRange::HourSecond }
                / kw("minute") kw("to") kw("second") { IntervalRange::MinuteSecond }
                / kw("year") { IntervalRange::Year }
                / kw("month") { IntervalRange::Month }
                / kw("day") { IntervalRange::Day }
                / kw("hour") { IntervalRange::Hour }
                / kw("minute") { IntervalRange::Minute }
                / kw("second") { IntervalRange::Second }
            ) precision:("(" _ n:type_size() ")" _ { n })? end:position!() {?
                let n = precision.as_ref().map(|n| n.text.as_str().parse::<i32>().unwrap_or(-1));
                let m = range.typmod(n).ok_or("interval precision")?;
                Node::number(&m.to_string(),start,end)
            }
        rule pg_cast_type() -> Node
            = start:position!() target:pg_type_target()
              parameters:("(" _ values:(enabled(target.1=="numeric")
                v:(numeric_modifier() ++ ("," _)) { v } / v:(type_size() ++ ("," _)) { v }) ")" _ { values })?
              interval:(enabled(target.1=="interval" && parameters.is_none()) r:interval_range() { r })?
              zone:(enabled(target.0.is_none() && matches!(target.1.as_str(),"time"|"timestamp")) z:pg_time_zone() { z })?
              rank:(kw("array") ("[" _ type_size() "]" _)? { 1 }
                   / dims:("[" _ type_size()? "]" _)* { dims.len() }) end:position!() {
                let (schema, name) = target;
                let name = if zone==Some(true) { format!("{name}tz") } else { name };
                let name = if rank == 0 { name } else {
                    match name.as_str() {
                        "char" => "_bpchar".into(),
                        "\"char\"" => "_char".into(),
                        _ => format!("_{name}"),
                    }
                };
                let mut children = parameters.unwrap_or_default();
                children.extend(interval);
                if let Some(schema) = schema { children.insert(0, Node::name(schema)); }
                Node::new(Kind::CastType,children).text(name).value(rank as u64).at(start,end)
            }
        rule pg_type_keyword() -> String
            = (kw("smallint") { "int2".into() } / (kw("int") / kw("integer")) { "int4".into() }
                / kw("bigint") { "int8".into() } / kw("boolean") { "bool".into() }
                / kw("real") { "float4".into() } / kw("double") kw("precision") { "float8".into() }
                / kw("float") !"(" { "float8".into() }
                / kw("decimal") { "numeric".into() }
                / kw("bit") kw("varying") { "varbit".into() }
                / (kw("character") / kw("char")) kw("varying") { "varchar".into() }
                / "\"char\"" _ { "\"char\"".into() }
                / (kw("char") / kw("character")) { "char".into() })
        rule pg_type_alias() -> String
            = (pg_type_keyword()
                / value:word_text() _ { value.to_ascii_lowercase() }
                / value:ident() { value.text })
        rule serial_type() -> Node
            = start:position!() name:(
                (kw("smallserial") / kw("serial2")) { "smallint" }
                / (kw("serial") / kw("serial4")) { "int" }
                / (kw("bigserial") / kw("serial8")) { "bigint" }) end:position!() {?
                Node::data_type(name, vec![], None, false, start, end)
            }
        rule data_type() -> Node = start:position!() value:scalar_type()
            dimensions:(kw("array") ("[" _ type_size() "]" _)? end:position!() { vec![end] }
                / dims:("[" _ (type_size())? "]" end:position!() _ { end })* { dims }) {?
                dimensions.into_iter().try_fold(value,|value,end| Node::new(Kind::CollectionType,vec![value]).expression(start,end))
            }
        // Preserve the identifier separately from the storage declaration.
        // Catalog lookup (including missing schema errors) needs a snapshot.
        rule declared_type() -> (&'static str, Option<Node>)
            = target:(
                schema:qualified_ident() "." _ name:qualified_ident() { (Some(Node::name(schema)), name) }
                / &(pg_type_name() / kw("interval") / kw("json")) name:qualified_ident() { (None, name) }
                / !type_name() name:ident() { (None, name) }
            ) {
                let (schema, name) = target;
                let physical = match name.text.as_str() {
                    "float4" => "float", "float8" => "double", "date" => "date", "timestamp" | "timestamptz" => "timestamp",
                    "int2" => "smallint", "int4" => "int", "int8" => "bigint",
                    "bool" => "bool", "varchar" => "varchar", "bpchar" => "char", "text" => "text",
                    "bit" => "bit", "varbit" => "varbit", "time" | "timetz" => "time",
                    _ => "named",
                };
                let reference = Node::new(Kind::TypeReference, schema.into_iter().collect()).text(name.text);
                (physical, Some(reference))
            }
            / name:type_name() { (name, None) }
        rule scalar_type() -> Node
            = start:position!() declaration:declared_type() name:({ declaration.0 })
            parameters:("(" _ values:(enabled(name=="decimal") v:(numeric_modifier() ++ ("," _)) { v }
                / enabled(matches!(name,"char"|"varchar"))
                value:string_length() { vec![value] } / enabled(name=="float") value:fractional_type_size() { vec![value] }
                / values:(type_size() ++ ("," _)) { values }) ")" _ { values })?
            interval:(enabled(parameters.is_none() && declaration.1.as_ref().is_some_and(|t|t.text.as_str()=="interval"))
                r:interval_range() { vec![r] })?
            zone:(enabled(matches!(name,"time"|"timestamp") && declaration.1.is_none()) z:pg_time_zone() { z })?
            end:position!() {?
                let span=crate::Span { start,end };
                let mut value=Node::data_type(name, parameters.or(interval).unwrap_or_default(), None, false, start, end)
                    .map_err(|message| diagnostics.record(message,span,end))?;
                if zone==Some(true) {
                    value.children.push(Node::new(Kind::TypeReference,vec![]).text(format!("{name}tz")));
                } else {
                    value.children.extend(declaration.1);
                }
                Ok(value)
            }
        rule pg_not_null() -> Node
            = name:(kw("constraint") name:ident() { name })?
              kw("not") kw("null") column:ident() local:(kw("no") kw("inherit"))? {
                let node = Node::new(Kind::NotNull, vec![Node::name(column)]).value(local.is_some().into());
                if let Some(name) = name { node.text(name.text) } else { node }
            }
        rule nulls_not_distinct() -> bool
            = kw("nulls") neg:kw("not")? kw("distinct") { neg.is_some() }
        rule generated_column_attribute() -> Node
            = kw("not") kw("null") local:(kw("no") kw("inherit"))? {
                Node::new(Kind::NotNull, vec![]).value(local.is_some().into())
            }
            / start:position!() kw("null") end:position!() { Node::new(Kind::Nullable, vec![]).at(start,end) }
            / kw("constraint") name:ident() kw("unique") nnd:nulls_not_distinct() props:constraint_property()* {
                Node::new(Kind::UniqueKey,props).text(name.text).value(nnd.into())
            }
            / kw("constraint") name:ident() kind:(kw("primary") kw("key") { Kind::ColumnPrimaryKey }
                / kw("unique") { Kind::UniqueKey } / kw("not") kw("null") { Kind::NotNull })
                local:(enabled(kind == Kind::NotNull) kw("no") kw("inherit"))?
                props:(enabled(kind != Kind::NotNull) p:constraint_property() {p})* {
                Node::new(kind, props).text(name.text).value(local.is_some().into())
            }
            / kw("primary") kw("key") props:constraint_property()* { Node::new(Kind::ColumnPrimaryKey, props) }
            / kw("unique") nnd:nulls_not_distinct()? props:constraint_property()* { Node::new(Kind::UniqueKey, props).value(nnd.unwrap_or(false).into()) }
            / value:check_constraint() (kw("not") kw("valid"))? { value }
        rule sequence_number() -> u64
            = neg:("-" _ { true } / "+" _ { false })? text:$([b'0'..=b'9']+) !cont() _ {?
                let raw = std::str::from_utf8(text).map_err(|_| "integer")?.parse::<i128>().map_err(|_| "integer")?;
                i64::try_from(if neg.unwrap_or(false) { -raw } else { raw }).map(|v| v as u64).map_err(|_| "integer")
            }
        rule sequence_owner() -> Node
            = kw("owned") kw("by") owner:(kw("none") { None } / parts:qualified_name() { Some(parts) } / single:ident() { Some(vec![single]) }) {?
                let mut args = Vec::new();
                if let Some(mut parts) = owner {
                    let column = parts.pop().ok_or("missing column")?;
                    if !parts.is_empty() {
                        args.push(Node::relation(parts)?);
                    }
                    args.push(Node::name(column));
                }
                Ok(Node::new(Kind::SequenceOwnedBy, args))
            }
        rule range_option() -> Node
            = start:position!() kw("subtype") "=" _ ty:data_type() end:position!() {
                Node::new(Kind::RangeSubtype, vec![ty]).at(start, end)
            }
            / start:position!() kw("multirange_type_name") "=" _ at:position!() !"\"" ty:pg_type_keyword() !"." end:position!() {?
                let schema = Name { text: "pg_catalog".to_owned(), quoted: false, start: at, end };
                let name = Name { text: ty, quoted: false, start: at, end };
                Ok(Node::new(Kind::MultirangeName, vec![Node::relation(vec![schema, name])?]).at(start, end))
            }
            / start:position!() kind:(kw("subtype_opclass") { Kind::RangeOperatorClass }
                / kw("subtype_diff") { Kind::RangeSubtypeDiff }
                / kw("collation") { Kind::RangeCollation }
                / kw("multirange_type_name") { Kind::MultirangeName })
                "=" _ name:relation_name() end:position!() {?
                Ok(Node::new(kind, vec![Node::relation(name)?]).at(start, end))
            }

        rule sequence_option() -> Node
            = kind:(kw("start") kw("with")? { Kind::SequenceStart }
                / kw("increment") kw("by")? { Kind::SequenceIncrement }
                / kw("minvalue") { Kind::SequenceMinimum } / kw("maxvalue") { Kind::SequenceMaximum })
                value:sequence_number() { Node::new(kind, vec![]).value(value) }
            / no:kw("no")? kw("cycle") { Node::new(Kind::SequenceCycle,vec![]).value(no.is_none() as u64) }
            / kw("no") kw("minvalue") { Node::new(Kind::SequenceNoMinimum,vec![]) }
            / kw("no") kw("maxvalue") { Node::new(Kind::SequenceNoMaximum,vec![]) }
            / kw("cache") size:sequence_number() { Node::new(Kind::SequenceCache,vec![]).value(size) }
        rule sequence_restart() -> Node
            = kw("restart") value:(kw("with")? n:sequence_number() {n})? {
                match value {
                    Some(n) => Node::new(Kind::SequenceRestartWith,vec![]).value(n),
                    None => Node::new(Kind::SequenceRestart,vec![]),
                }
            }
        rule sequence_type() -> Node
            = kw("as") ty:data_type() { Node::new(Kind::SequenceType, vec![ty]) }
        rule identity_mode() -> bool
            = kw("always") { true } / kw("by") kw("default") { false }
        rule identity_definition() -> Node
            = begin:position!() kw("generated") always:identity_mode() kw("as") kw("identity")
                options:("(" _ entries:sequence_option()+ ")" _ { entries })? end:position!() {
                Node::new(Kind::IdentityColumn,options.unwrap_or_default()).value(always as u64).at(begin,end)
            }
        rule pg_storage() -> Node
            = begin:position!() kind:(kw("storage") { Kind::PgStorage } / kw("compression") { Kind::PgCompression })
                value:(kw("default") { String::from("default") } / name:ident() { name.text }) end:position!() {
                Node::new(kind,vec![]).text(value).at(begin,end)
            }
        // PostgreSQL uses a restricted expression for an unparenthesized
        // column default. Parentheses still accept the full expression grammar.
        rule column_default_expr() -> Node
            = left:bit_or(0) tails:(!(kw("is") kw("not")? kw("null")) tail:comparison_tail(0) { tail })* {?
                tails.into_iter().try_fold(left, |value, tail| tail.apply(value))
            }
        rule column_attribute() -> Node
            = identity:identity_definition() { identity }
            / constraint:constraint_name()? key:reference_clause() {
                ddl::ForeignKey { constraint, ..key }.into_node()
            }
            / generated_column_attribute()
            / storage:pg_storage() { storage }
            / begin:position!() kw("default") value:column_default_expr() end:position!() { Node::new(Kind::ColumnDefault, vec![value]).at(begin,end) }
            / kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) }
        rule primary_key_header() -> String
            = kw("constraint") name:ident() kw("primary") kw("key") { name.text }
            / kw("primary") kw("key") { String::new() }
        rule like_option() -> u64
            = kw("defaults") { 1 } / kw("constraints") { 2 } / kw("indexes") { 4 }
            / kw("generated") { 8 } / kw("identity") { 16 } / kw("comments") { 32 }
            / kw("statistics") { 64 } / kw("storage") { 128 } / kw("compression") { 256 }
            / kw("all") { 511 }
        rule like_clause() -> Node
            = kw("like") name:relation_name()
                options:(include:(kw("including") { true } / kw("excluding") { false })
                    flag:like_option() { (include,flag) })* {?
                let mask = options.into_iter().fold(0, |bits,(include,flag)| if include {bits|flag} else {bits & !flag});
                Ok(Node::new(Kind::TableLikeSource,vec![Node::relation(name)?]).value(mask))
            }
        rule pg_exclusion() -> Node
            = name:(kw("constraint") n:ident() { Node::name(n) })?
                kw("exclude") gist:(kw("using") method:(kw("btree") { false } / kw("gist") { true }) { method })? "(" _
                keys:((key:index_column(false) kw("with") op:syntax_text(<$("=" / "&&" / "-|-")>) _ { key.text(op.into()) }) ++ ("," _)) ")" _
                include:index_include()?
                predicate:(kw("where") "(" _ condition:expr(0) ")" _ { condition })? props:constraint_property()* {
                let mut args = vec![
                    Node::optional(name), Node::optional(predicate), Node::new(Kind::IndexColumns, keys),
                    Node::new(Kind::IndexInclude, include.unwrap_or_default()),
                ];
                args.extend(props);
                Node::new(Kind::PgExclusion, args).value(u64::from(gist.unwrap_or(false)))
            }
        rule table_element() -> Node
            = like_clause()
            / pg_exclusion()
            / pg_not_null()
            / value:check_constraint() (kw("not") kw("valid"))? { value }
            / foreign_key()
            / constraint:primary_key_header() method:index_method()? "(" _ names:(ident() ++ ("," _)) ")" _
                include:index_include()? method_end:index_method()? comment:(kw("comment") value:string() { value })? props:constraint_property()* {
                let mut args = vec![Node::new(Kind::ColumnList, names.into_iter().map(Node::name).collect()), Node::optional(method_end.or(method)), Node::optional(comment)];
                if let Some(names) = include { args.push(Node::new(Kind::IndexInclude,names)); }
                args.extend(props);
                Node::new(Kind::PrimaryKey, args).text(constraint)
            }
            / index_definition()
            / column_definition()
        rule constraint_name() -> Node = kw("constraint") name:ident() {
            Node::new(Kind::CheckConstraint,vec![Node::name(name)])
        }
        rule reference_option() -> Node = start:position!() kw("on") delete:(kw("update") { false } / kw("delete") { true })
            action:(kw("restrict") { Kind::Restrict } / kw("cascade") { Kind::Cascade }
                / kw("set") kw("null") { Kind::SetNull } / kw("no") kw("action") { Kind::NoAction }
                / kw("set") kw("default") { Kind::SetDefault })
            columns:(enabled(matches!(action, Kind::SetNull | Kind::SetDefault))
                "(" _ cols:(ident() ++ ("," _)) ")" _ { cols })? end:position!() {
                let columns = columns.unwrap_or_default().into_iter().map(Node::name).collect();
                Node::new(Kind::ReferenceOption,vec![Node::new(action,columns)]).value(u64::from(delete)).at(start,end)
            }
        rule constraint_property() -> Node
            = start:position!() property:(
                no:kw("not")? kw("deferrable") {
                    Node::new(Kind::ConstraintTiming, vec![]).value(no.is_none().into())
                }
                / kw("initially") deferred:(kw("deferred") { true } / kw("immediate") { false }) {
                    Node::new(Kind::ConstraintInitially, vec![]).value(deferred.into())
                }
                / state:check_state() { Node::new(state, vec![]) }
            ) end:position!() { property.at(start, end) }
        rule reference_clause() -> ddl::ForeignKey
            = kw("references") table:relation_name() parent:("(" _ cols:(ident() ++ ("," _)) ")" _ {cols})?
                full:(kw("match") value:(kw("simple") { false } / kw("full") { true }) { value })?
                options:reference_option()* properties:constraint_property()* {?
                Ok(ddl::ForeignKey {
                    columns:Vec::new(), parent:Node::relation(table)?,
                    parent_columns:parent.unwrap_or_default().into_iter().map(Node::name).collect(),
                    properties, actions:options, constraint:None, match_full:full.unwrap_or(false),
                })
            }
        rule foreign_key() -> Node = constraint:constraint_name()? kw("foreign") kw("key")
            "(" _ columns:(ident() ++ ("," _)) ")" _ key:reference_clause() {
                ddl::ForeignKey {
                    columns:columns.into_iter().map(Node::name).collect(),
                    constraint, ..key
                }.into_node()
            }
        rule check_state() -> Kind
            = kw("not") kw("enforced") { Kind::NotEnforced } / kw("enforced") { Kind::Enforced }
        // Domain properties have their own locations: unlike a column CHECK,
        // explicit enforceability and timing clauses are rejected separately.
        rule domain_check() -> Node
            = begin:position!() name:constraint_name()? kw("check") "(" _ start:position!()
              value:expr(0) end:position!() ")" _ local:(kw("no") kw("inherit"))? finish:position!() {
                let state = Node::new(Kind::Enforced,vec![]).value(local.is_some().into());
                Node::new(Kind::CheckConstraint,vec![Node::optional(name),value.at(start,end),state])
                    .value(1).at(begin,finish)
            }
        rule domain_attribute() -> Node
            = domain_check()
            / constraint_property()
            / begin:position!() name:(kw("constraint") n:ident() { n.text })? attr:(
                kw("default") start:position!() value:column_default_expr() end:position!() {
                    Node::new(Kind::ColumnDefault,vec![value.at(start,end)])
                }
                / kw("not") kw("null") local:(kw("no") kw("inherit"))? {
                    Node::new(Kind::NotNull,vec![]).value(local.is_some().into())
                }
                / kw("null") { Node::new(Kind::Nullable,vec![]) }
                / kw("unique") { Node::new(Kind::UniqueKey,vec![]) }
                / kw("primary") kw("key") { Node::new(Kind::ColumnPrimaryKey,vec![]) }
                / reference_clause() { Node::new(Kind::ForeignKey,vec![]) }
                / identity_definition()
            ) end:position!() { attr.text(name.unwrap_or_default()).at(begin,end) }
        rule domain_add_check() -> Node
            = kw("add") value:domain_check() prop:constraint_property()? invalid:(kw("not") kw("valid"))? {
                prop.unwrap_or_else(|| value.value(if invalid.is_some() { 2 } else { 1 }))
            }
        rule add_check() -> Node = kw("add") value:check_constraint()
            invalid:(kw("not") kw("valid") (kw("enforced"))?)? {
                value.value(if invalid.is_some() { 2 } else { 1 })
            }
        rule validate_constraint() -> Node = kw("validate") kw("constraint") name:ident() { Node::new(Kind::ValidateConstraint,vec![Node::name(name)]) }
        rule drop_constraint() -> Node = kw("drop") kw("constraint") present:if_exists()? name:ident() behavior:drop_behavior() { Node::new(Kind::DropConstraint,vec![Node::name(name)]).value(behavior | present.is_some() as u64) }
        rule check_constraint() -> Node = name:constraint_name()?
            kw("check") "(" _ start:position!() value:expr(0) end:position!() ")" _
            local:(kw("no") kw("inherit"))?
            state:(check_state() / &(kw("not") kw("valid")) { Kind::Enforced } / !kw("not") { Kind::Enforced })
            duplicate:(offset:position!() state:check_state() end:position!() { Node::new(state,vec![]).at(offset,end) })? {
                let enforcement = Node::new(state,duplicate.into_iter().collect()).value(local.is_some().into());
                Node::new(Kind::CheckConstraint,vec![Node::optional(name),value.at(start,end),enforcement]).value(1)
            }
        rule pg_column_attribute() -> Node
            = begin:position!() kw("generated") mode_start:position!() always:identity_mode() kw("as") "(" _ start:position!() value:expr(0) end:position!() ")" _
              storage:(kw("virtual") { Kind::VirtualColumn } / kw("stored") { Kind::StoredColumn })? finish:position!() {
                let mut nodes = vec![value.at(start,end)];
                nodes.extend(storage.map(|kind| Node::new(kind,vec![])));
                Node::new(Kind::GeneratedColumn, nodes).value(always.into())
                    .at(if always { begin } else { mode_start },finish)
            }
            / column_attribute()
        rule column_definition() -> Node
            = name:column() data_type:serial_type() attributes:pg_column_attribute()* {
                let mut attributes=attributes;
                attributes.push(Node::new(Kind::SerialColumn, vec![]));
                ddl::Column { name, data_type, tail:ddl::ColumnTail { attributes, ..Default::default() } }.into_node()
            }
            / name:column() data_type:data_type()
                collation:(kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })?
                attributes:pg_column_attribute()* {
                let tail = ddl::ColumnTail::postgres(attributes, None, collation);
                ddl::Column { name, data_type, tail }.into_node()
            }
        rule pg_relation_option() -> Node
            = name:ident() suffix:("." _ part:ident() { part })? arg:("=" _ v:(sign:("+" _ { "" } / "-" _ { "-" })? n:number() {
                    if let Some(sign) = sign {
                        Node::new(Kind::Number, vec![]).text(format!("{sign}{}", String::from_utf8_lossy(n.as_text())))
                    } else { n }
                } / string()
                / kw("true") { Node::new(Kind::Bool,vec![]).text("true".into()) }
                / kw("false") { Node::new(Kind::Bool,vec![]).text("false".into()) }
                / n:ident() { Node::name(n) }) { v })? {
                let key = match suffix {
                    None => name.text,
                    Some(part) => format!("{}.{}", name.text, part.text),
                };
                Node::new(Kind::PgRelationOption,arg.into_iter().collect()).text(key).at(name.start,name.end)
            }
        rule pg_inherits() -> Node
            = kw("inherits") "(" _
                parents:((name:relation_name() {? Node::relation(name) }) ++ ("," _)) ")" _ {
                Node::new(Kind::Inherits, parents)
            }
        rule pg_relation_options() -> Node
            = kw("with") "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgRelationOptions, items)
            }
        rule pg_database_option() -> Node
            = kind:(kw("encoding") { Kind::PgEncoding } / kw("lc_collate") { Kind::PgLcCollate }
                / kw("lc_ctype") { Kind::PgLcCtype } / kw("template") { Kind::PgTemplate })
                ("=" _)? value:(string() / name:ident() { Node::name(name) }) { value.with_kind(kind) }
        rule index_method() -> Node = kw("using") value:(kw("btree") { Node::missing() } / kw("hash") { Node::new(Kind::UsingHash,vec![]) }) { value }
        rule conflict_key() -> Node
            = start:position!() expression:(
                &(ident() "(" _) value:atom(0) { value }
                / "(" _ value:expr(0) ")" _ { value }
                / name:ident() { Node::name(name) })
              collation:(kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })?
              class:(!(kw("asc") / kw("desc") / kw("nulls")) name:relation_name() {? Node::relation(name) })?
              options:(enabled(class.is_some()) "(" _ (pg_relation_option() ++ ("," _)) ")" _)?
              direction:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc })?
              nulls:(kw("nulls") (kw("first") / kw("last")))?
              end:position!() {
                let mut parts = vec![expression, Node::optional(direction.map(|kind| Node::new(kind, vec![])))];
                parts.extend(class);
                parts.extend(collation);
                if options.is_some() { parts.push(Node::new(Kind::PgRelationOptions, vec![])); }
                Node::new(Kind::IndexColumn, parts).at(start,end).value(nulls.is_some().into())
            }
        rule index_column(allow_opclass: bool) -> Node = value:(
                enabled(allow_opclass) &(expression_name() "(" _) start:position!() value:atom(0) end:position!() &kw("collate") { value.at(start,end) }
                / &(expression_name() "(" _) start:position!() value:expr(0) end:position!() { value.at(start,end) }
                / name:ident() { Node::name(name) }
                / "(" _ start:position!() value:expr(0) end:position!() ")" _ { value.at(start,end) })
            collation:(enabled(allow_opclass) kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })?
            class:(enabled(allow_opclass) !(kw("asc") / kw("desc") / kw("nulls")) name:relation_name() {? Node::relation(name) })?
            direction:(start:position!() kind:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc }) end:position!() { Node::new(kind,vec![]).at(start,end) })?
            nulls:(enabled(allow_opclass) kw("nulls") value:(kw("first") { 1 } / kw("last") { 2 }) { value })? {
                let direction=Node::optional(direction);
                let mut parts = vec![value, direction];
                parts.extend(class);
                parts.extend(collation);
                Node::new(Kind::IndexColumn, parts).value(nulls.unwrap_or(0))
            }
        rule index_include() -> Vec<Node>
            = kw("include") "(" _ names:(ident() ++ ("," _)) ")" _ {
                names.into_iter().map(Node::name).collect()
            }
        rule index_kind() -> u64 = kw("unique") { 1 }
        rule index_definition() -> Node
            = constraint:(kw("constraint") name:ident() { name })? kw("unique")
            nnd:nulls_not_distinct()? "(" _ columns:(index_column(false) ++ ("," _)) ")" _
            include:index_include()? props:constraint_property()* {
                let mut index = ddl::Index {
                    kind:1 | (u64::from(nnd.unwrap_or(false)) << 3), name:constraint.map(Node::name), table:None, columns,
                    method:None, predicate:None, include:include.unwrap_or_default(),
                    if_not_exists:false,
                }.into_node();
                index.children.extend(props);
                index
            }
        rule pg_partition_element() -> Node = check_constraint() / foreign_key()
            / name:ident() (kw("with") kw("options"))? options:pg_column_attribute()* {
                Node::new(Kind::PgPartitionColumn,options).text(name.text).at(name.start,name.end)
            }
        rule pg_partition_column() -> Node
            = expression:collated(0) class:relation_name()? {?
                let mut args = vec![expression];
                if let Some(class) = class { args.push(Node::relation(class)?); }
                Ok(Node::new(Kind::PgPartitionElement,args))
            }
        rule pg_partition_key() -> Node = kw("partition") kw("by")
            start:position!() strategy:(kw("range") { "range".to_owned() } / kw("list") { "list".to_owned() }
                / kw("hash") { "hash".to_owned() } / n:ident() {n.text})
            "(" _ keys:(pg_partition_column() ++ ("," _)) ")" _ end:position!() {
                let key=Node::new(Kind::PgPartitionKey,keys).text(strategy).at(start,end);
                Node::new(Kind::PartitionOption,vec![key])
            }
        rule pg_partition_datum() -> Node
            = start:position!() kw("minvalue") end:position!() {Node::new(Kind::PgPartitionDatum,vec![]).at(start,end).value(1)}
            / start:position!() kw("maxvalue") end:position!() {Node::new(Kind::PgPartitionDatum,vec![]).at(start,end).value(2)}
            / expr(0)
        rule pg_bound_values() -> Node = "(" _ items:(pg_partition_datum() ++ ("," _)) ")" _ { Node::new(Kind::ExprList,items) }
        rule pg_partition_bound() -> Node
            = start:position!() kw("default") end:position!() {Node::new(Kind::PgPartitionBound,vec![]).at(start,end)}
            / kw("for") kw("values") start:position!() bound:(
                kw("from") lo:pg_bound_values() kw("to") hi:pg_bound_values() {Node::new(Kind::PgPartitionBound,vec![lo,hi]).value(1)}
                / kw("in") list:pg_bound_values() {Node::new(Kind::PgPartitionBound,vec![list]).value(2)}
                / kw("with") "(" _ kw("modulus") m:type_size() "," _ kw("remainder") r:type_size() ")" _ {
                    Node::new(Kind::PgPartitionBound,vec![m,r]).value(3)
                }
            ) end:position!() {bound.at(start,end)}

        rule alter_column() -> Node
            = kw("add") kw("column")? absent:if_not_exists()? value:column_definition() {
                Node::new(Kind::ColumnAdd,vec![value]).value(absent.is_some() as u64)
            }
            / kw("drop") kw("column")? present:if_exists()? name:column() behavior:drop_behavior() { Node::new(Kind::ColumnDrop,vec![name]).value(behavior | present.is_some() as u64) }
            / kw("rename") kw("column")? from:ident() kw("to") to:ident() {?
                let (start,end)=(from.start,from.end);
                Ok(Node::new(Kind::ColumnRename,vec![Node::column(vec![from],false,start,end)?,Node::name(to)]))
            }
            / kw("alter") kw("column")? name:column() action:(kw("set") { 1 } / kw("drop") { 0 }) kw("not") kw("null") {
                Node::new(Kind::ColumnAlter,vec![name]).value(action)
            }
            / kw("alter") kw("column")? name:column() (kw("set") kw("data"))? kw("type") ty:data_type()
                collation:(at:position!() kw("collate") value:expression_collation() {
                    let end = value.end;
                    value.with_kind(Kind::Collation).at(at, end)
                })?
                using:(kw("using") value:expr(0) { value })? {
                let mut parts = vec![name,ty];
                parts.extend(collation);
                parts.extend(using);
                Node::new(Kind::ColumnAlter,parts).value(1)
            }
            / kw("alter") kw("column")? name:column() expr:(
                kw("add") identity:identity_definition() { identity }
                / options:(kw("set") option:(kw("generated") always:identity_mode() {
                        Node::new(Kind::IdentityMode, vec![]).value(always.into())
                    } / sequence_option()) { option } / sequence_restart())+ {
                    Node::new(Kind::IdentitySettings, options)
                }
                / kw("drop") kw("identity") present:if_exists()? { Node::new(Kind::IdentityDrop,vec![]).value(present.is_some() as u64) }
                / kw("set") kw("expression") kw("as") "(" _ value:expr(0) ")" _ { Node::new(Kind::GeneratedColumn, vec![value]) }
                / kw("drop") kw("expression") present:if_exists()? { Node::new(Kind::GeneratedColumn, vec![]).value(present.is_some() as u64) }
            ) { Node::new(Kind::ColumnAlter, vec![name,expr]) }
            / kw("alter") kw("column")? name:column() value:(kw("set") kw("default") value:expr(0) { Node::new(Kind::ColumnDefault,vec![value]) }
                / kw("drop") kw("default") { Node::new(Kind::Nullable,vec![]) }) { Node::new(Kind::ColumnAlter,vec![name,value]) }
        rule alter_key_definition() -> Node
            = value:index_definition() { value.with_kind(Kind::IndexAdd) }
            / constraint:(kw("constraint") name:ident() { Node::name(name) })? kw("primary") kw("key") "(" _ names:(ident() ++ ("," _)) ")" _ include:index_include()? props:constraint_property()* {
                let mut args = vec![Node::new(Kind::ColumnList,names.into_iter().map(Node::name).collect()),Node::missing(),Node::optional(constraint)];
                if let Some(names) = include { args.push(Node::new(Kind::IndexInclude,names)); }
                args.extend(props);
                Node::new(Kind::PrimaryKey,args)
            }
        rule alter_index() -> Node
            = kw("add") value:alter_key_definition() { value }
        rule pg_statistics(index: bool) -> Node
            = kw("alter") kw("column")? column:(
                start:position!() number:sequence_number() end:position!() {
                    Node::new(Kind::HiddenInt,vec![]).value(number).at(start,end)
                }
                / name:ident() { Node::name(name) }
            ) kw("set") kw("statistics") target:(kw("default") { u64::MAX } / sequence_number()) {
                Node::new(Kind::PgStatistics,vec![column,Node::new(Kind::HiddenInt,vec![]).value(target)]).value(index.into())
            }
        rule pg_alter_options() -> Node = reset:(kw("set") { false } / kw("reset") { true })
                "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                    Node::new(Kind::PgRelationOptions, items).value(reset.into())
                }
        rule alter_action() -> Node
            = firing:(
                kw("disable") { sql_types::postgres::TriggerMode::Disabled }
                / kw("enable") kw("always") { sql_types::postgres::TriggerMode::Always }
                / kw("enable") kw("replica") { sql_types::postgres::TriggerMode::Replica }
                / kw("enable") { sql_types::postgres::TriggerMode::Origin }
            ) kw("trigger") which:(
                kw("all") { (false, vec![]) }
                / kw("user") { (true, vec![]) }
                / name:ident() { (false, vec![Node::name(name)]) }
            ) {
                Node::new(Kind::AlterTriggerMode, which.1).text(firing.code().to_owned()).value(which.0.into())
            }
            / kw("set") unlogged:(kw("logged") { false } / kw("unlogged") { true }) {
                Node::new(Kind::AlterPersistence, vec![]).value(unlogged.into())
            }
            / kw("set") kw("schema") dest:ident() { Node::new(Kind::SetSchema, vec![]).text(dest.text) }
            / kw("not") kw("of") { Node::new(Kind::TableOf, vec![]) }
            / kw("of") ty:relation_name() {?
                Ok(Node::new(Kind::TableOf, vec![Node::relation(ty)?]))
            }
            / pg_alter_options()
            / add_check()
            / kw("add")
                constraint:(kw("constraint") name:ident() { Node::name(name) })?
                start:position!() primary:(kw("primary") kw("key") { true } / kw("unique") { false })
                kw("using") kw("index") index:ident() end:position!() {
                Node::new(Kind::PgUsingIndex, constraint.into_iter().collect()).text(index.text).value(primary.into()).at(start,end)
            }
            / kw("add") value:pg_exclusion() { value }
            / kw("replica") kw("identity")
              action:(kw("default") { Node::new(Kind::PgReplicaIdentity, vec![]).text("d".into()) }
                / kw("nothing") { Node::new(Kind::PgReplicaIdentity, vec![]).text("n".into()) }
                / kw("full") { Node::new(Kind::PgReplicaIdentity, vec![]).text("f".into()) }
                / kw("using") kw("index") idx:ident() {
                    Node::new(Kind::PgReplicaIdentity, vec![Node::name(idx)]).text("i".into())
                }) { action }
            / kw("cluster") kw("on") index:ident() {
                Node::name(index).with_kind(Kind::PgCluster)
            }
            / kw("set") kw("without") kw("cluster") {
                Node::new(Kind::PgCluster, vec![])
            }
            / kw("alter") kw("column")? name:ident() kw("set") storage:pg_storage() {
                Node::new(storage.kind(),vec![storage]).text(name.text)
            }
            / action:pg_statistics(false) { action }
            / kw("alter") kw("column")? name:ident()
              reset:(kw("set") { false } / kw("reset") { true })
              "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgAttributeOptions,items).text(name.text).value(reset.into())
            }
            / detach:kw("no")? kw("inherit") parent:relation_name() {?
                Ok(Node::new(Kind::PgInheritance, vec![Node::relation(parent)?]).value(detach.is_some().into()))
            }
            / kw("owner") kw("to") name:ident() { Node::name(name).with_kind(Kind::PgOwner) }
            / kw("rename") kw("constraint") src:ident() kw("to") dest:ident() {
                Node::new(Kind::RenameConstraint, vec![Node::name(src), Node::name(dest)])
            }
            / kw("alter") kw("constraint") name:ident() local:kw("no")? kw("inherit") {
                Node::new(Kind::ConstraintInheritance, vec![Node::name(name)]).value(local.is_some().into())
            }
            / kw("alter") kw("constraint") name:ident() pos:position!() kw("not") kw("valid") end:position!() {
                Node::new(Kind::AlterConstraintProperties, vec![]).text(name.text).at(pos,end)
            }
            / kw("alter") kw("constraint") name:ident() properties:constraint_property()+ {
                Node::new(Kind::AlterConstraintProperties,properties).text(name.text)
            }
            / kw("add") value:pg_not_null()
              invalid:(kw("not") kw("valid")
                local:(enabled(value.value == 0) kw("no") kw("inherit"))? { local.is_some() })? {
                let flags = value.value | (u64::from(invalid.is_some()) << 1)
                    | u64::from(invalid == Some(true));
                value.value(flags)
            }
            / validate_constraint()
            / kw("add") key:foreign_key()
              invalid:(kw("not") kw("valid") rest:constraint_property()* { rest })? {
                let mut key = key;
                if let Some(properties) = invalid {
                    key.children.extend(properties);
                    key = key.value(1);
                }
                key
            }
            / drop_constraint()
            / alter_index()
            / alter_column()
            / kw("rename") kw("to") name:relation_name() {? Ok(Node::new(Kind::TableRename,vec![Node::relation(name)?])) }
        rule view_definition() -> Node = replace:(kw("or") kw("replace"))?
            temp:(temporary())?
            recursive:(kw("recursive"))? kw("view") name:relation_name()
            columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })?
            options:(kw("with") "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgRelationOptions, items)
            })? kw("as")
            start:position!() query:query_expression(0) end:position!()
            check:(kw("with") local:(kw("local") { true } / kw("cascaded") { false })? kw("check") kw("option") { if local==Some(true) { 1 } else { 2 } })? {?
                let columns = columns.unwrap_or_default();
                let query = if recursive.is_some() {
                    query.recursive_view(name.last().ok_or("view name")?, &columns)?
                } else { query };
                let query = Node::select(query)?;
                Ok(ddl::View {
                    recursive:recursive.is_some(),
                    relation:Node::relation(name)?, columns:columns.into_iter().map(Node::name).collect(),
                    temporary:temp.is_some(), options, query:query.at(start,end), definer:None, replace:replace.is_some(), alter:false, check:check.unwrap_or(0),
                }.into_node())
            }
        rule operator_name() -> Node
            = schema:(s:qualified_ident() "." _ {s})? start:position!()
                symbol:syntax_text(<$([b'?'|b'<'|b'>'|b'='|b'!'|b'~'|b'@'|b'#'|b'%'|b'^'|b'&'|b'|'|b'+'|b'-'|b'*'|b'/']+)>) end:position!() _ {?
                let text = if symbol == "!=" { "<>".into() } else { symbol.into() };
                Node::relation(schema.into_iter().chain([Name {text, quoted: true, start, end}]).collect())
            }

        rule operator_property() -> (usize,Node)
            = (kw("procedure") / kw("function")) "=" _ name:relation_name() {? Ok((0,Node::relation(name)?)) }
            / kw("leftarg") "=" _ ty:data_type() { (1,ty) }
            / kw("rightarg") "=" _ ty:data_type() { (2,ty) }
            / kw("commutator") "=" _ name:operator_name() { (3,name) }
            / kw("restrict") "=" _ name:relation_name() {? Ok((4,Node::relation(name)?)) }
            / kw("join") "=" _ kw("eqjoinsel") { (5,Node::missing()) }
            / kw("negator") "=" _ name:operator_name() { (6,name) }
            / kw("merges") { (7,Node::missing()) }

        rule operator_member() -> Node
            = kw("operator") number:sequence_number() name:operator_name()
                types:("(" _ left:data_type() "," _ right:data_type() ")" _ { vec![left, right] })? {
                let mut args = vec![name];
                args.extend(types.unwrap_or_default());
                Node::new(Kind::OperatorMember, args).value(number)
            }
            / kw("function") number:sequence_number()
                pair:("(" _ left:data_type() "," _ right:data_type() ")" _ { vec![left, right] })? name:relation_name()
                "(" _ left:data_type() right:("," _ ty:data_type() { ty })? ")" _ {?
                let mut args = vec![left, Node::optional(right), Node::relation(name)?];
                args.extend(pair.unwrap_or_default());
                Ok(Node::new(Kind::SupportMember, args).value(number))
            }

        rule pg_function_reference(kind: Kind) -> Node
            = name:expression_name()
              args:("(" _ args:(signature_parameter() ** ("," _)) ")" _ { Node::new(Kind::ExprList,args) })? {?
                Ok(Node::new(kind, vec![Node::relation(name)?, Node::optional(args)]))
}

        rule function_type(allow_column: bool) -> Node
            = enabled(allow_column) start:position!() parts:qualified_name() marker:position!() "%" _ keyword("type") end:position!() _ {?
                if parts.len() > 3 { return Err("table.column or schema.table.column"); }
                Ok(Node::new(Kind::ColumnTypeReference, parts.into_iter().map(Node::name).collect())
                    .value(marker as u64).at(start,end))
            }
            / data_type()

        rule signature_parameter() -> Node
            = kw("out") arg:sql_argument(false) { arg.value(1) }
            / (kw("inout") / kw("in") / kw("variadic")) arg:sql_argument(false) { arg.value(2) }
            / sql_argument(false)

        rule sql_argument(allow_column: bool) -> Node
            = name:ident() ty:function_type(allow_column) &("," / ")" / "=" / kw("default")) { Node::new(Kind::FunctionArgument, vec![ty,Node::name(name)]) }
            / ty:function_type(allow_column) { Node::new(Kind::FunctionArgument, vec![ty]) }

        rule composite_action() -> Node
            = action:(
                kw("add") kw("attribute") field:column_definition() { Node::new(Kind::ColumnAdd, vec![field]) }
                / kw("drop") kw("attribute") present:if_exists()? field:column() {
                    Node::new(Kind::ColumnDrop, vec![field]).value(present.is_some() as u64)
                }
                / kw("alter") kw("attribute") field:column() (kw("set") kw("data"))? kw("type") ty:data_type()
                    collation:(kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })? {
                    let mut parts = vec![field, ty];
                    parts.extend(collation);
                    Node::new(Kind::ColumnAlter, parts).value(1)
                }
                / kw("rename") kw("attribute") field:column() kw("to") dest:ident() {
                    Node::new(Kind::ColumnRename, vec![field, Node::name(dest)])
                }
            ) behavior:drop_behavior() {
                Node::new(Kind::CompositeAction, vec![action]).value(behavior)
            }

        rule sql_parameter() -> Node
            = arg_mode:(kw("out") {1} / kw("inout") {3}) arg:sql_argument(true) {
                let mut arg = arg;
                if arg.children.len() == 1 { arg.children.push(Node::missing()); }
                arg.value(arg_mode)
            }
            / name:ident() arg_mode:(kw("out") {1} / kw("inout") {3} / kw("variadic") {2} / kw("in") {0}) ty:function_type(true) {
                Node::new(Kind::FunctionArgument, vec![ty,Node::name(name)]).value(arg_mode)
            }
            / kw("in") arg:input_parameter() { arg }
            / input_parameter()

        rule input_parameter() -> Node
            = variadic:kw("variadic")? arg:sql_argument(true) default:((kw("default") / "=" _) value:expr(0) { value })? {
                let mut arg = arg;
                if variadic.is_some() { arg.value = 2; }
                if let Some(value) = default {
                    if arg.children.len() == 1 { arg.children.push(Node::missing()); }
                    arg.children.push(value);
                }
                arg
            }

        // Parse the statement separately so $n belongs to the routine.
        rule sql_return() -> Node
            = kw("return") start:position!() value:$(expr(0)) end:position!() {
                Node::new(Kind::String, vec![]).bytes([b"SELECT ".as_slice(),value].concat()).value(1).at(start.saturating_sub(7),end)
            }

        rule atomic_statement() -> Node
            = start:position!() source:$(write_statement() / select(0)) end:position!() {
                Node::new(Kind::String, vec![]).bytes(source.to_vec()).value(2).at(start,end)
            }
            / value:sql_return() { value.value(3) }

        rule standard_sql_body() -> Node
            = kw("begin") kw("atomic") (";" _)* first:atomic_statement() (";" _)+
              more:(statement:atomic_statement() (";" _)+ { statement })* kw("end") {
                let mut last = first;
                let mut previous = Vec::new();
                for statement in more {
                    previous.push(std::mem::replace(&mut last, statement));
                }
                last.children = previous;
                last
            }
            / sql_return()

        // Start at the caller's absolute offset. Parsing a subslice would
        // lose the original spans of all nested expressions.
        rule at(offset: usize) = #{|input: &[u8], _| {
            if offset <= input.len() { peg::RuleResult::Matched(offset, ()) }
            else { peg::RuleResult::Failed }
        }}
        #[no_eof]
        pub rule fragment_space(offset: usize) -> ((),usize)
            = at(offset) _ end:position!() { ((),end) }
        #[no_eof]
        pub rule fragment_ident(offset: usize) -> (crate::fragment::Identifier,usize)
            = at(offset) value:ident() end:position!() { (crate::fragment::Identifier {text:value.text,start:value.start},end) }
        #[no_eof]
        pub rule fragment_qualified_ident(offset: usize) -> (crate::fragment::Identifier,usize)
            = at(offset) value:qualified_ident() end:position!() { (crate::fragment::Identifier {text:value.text,start:value.start},end) }
        #[no_eof]
        pub rule fragment_type_alias(offset: usize) -> (String,usize)
            = at(offset) value:pg_type_alias() end:position!() { (value,end) }
        #[no_eof]
        pub rule fragment_type_size(offset: usize) -> (crate::Span,usize)
            = at(offset) value:type_size() end:position!() { (value.span(),end) }
        #[no_eof]
        pub rule fragment_parameter(offset: usize) -> (String,usize)
            = at(offset) value:parameter() end:position!() { (String::from_utf8_lossy(value.as_text()).into_owned(),end) }
        #[no_eof]
        pub rule fragment_string(offset: usize) -> (crate::fragment::StringLiteral,usize)
            = at(offset) value:string() end:position!() {
                (crate::fragment::StringLiteral { bytes:value.as_text().to_vec(), span:value.span() },end)
            }
        #[no_eof]
        pub rule fragment_expression(offset: usize, context: crate::fragment::ExpressionMode) -> (crate::fragment::Expression,usize)
            = at(offset) value:expr(0)
              tail:(enabled(context == crate::fragment::ExpressionMode::WithSource)
                  kw("from") (table(0) ++ ("," _)) (kw("where") expr(0))?
                  group_by(0)? (kw("having") expr(0))?
                  (kw("order") kw("by") (order_item(0) ++ ("," _)))? select_limit(0)? lock()?)?
              end:position!() { (crate::fragment::Expression::describe(&value,tail.is_some()),end) }
        #[no_eof]
        pub rule fragment_query(offset: usize) -> ((),usize)
            = at(offset) (explain() { () } / query_expression(0) { () }) end:position!() { ((),end) }

        pub rule fragment_statement() -> crate::fragment::Statement
            = _ (select_statement() / explain()) { crate::fragment::Statement::Query }
            / _ value:write_statement() {
                if value.has_returning() { crate::fragment::Statement::Returning }
                else { crate::fragment::Statement::Command }
            }
            / _ (ddl() / pg_relation_privileges() / pg_set_constraints() / pg_maintenance() / pg_setting()) { crate::fragment::Statement::Command }

        rule sql_body() -> Node = string()

        rule trigger_event() -> (u64, Vec<Node>, crate::Span)
            = start:position!() event:(
                kw("insert") { (4, 6, vec![]) } / kw("delete") { (8, 6, vec![]) }
                / kw("update") cols:(kw("of") fields:(ident() ++ ("," _)) { fields })? {
                    (16, 6, cols.unwrap_or_default().into_iter().map(Node::name).collect())
                }
                / kw("truncate") { (32, 8, vec![]) }
            ) end:position!() {
                let (flag, len, columns) = event;
                // UPDATE OF reads the following token to finish its list.
                let span = if columns.is_empty() { crate::Span { start, end:start + len } }
                    else { crate::Span { start:end, end:end+2 } };
                (flag, columns, span)
            }
        rule trigger_property() -> Node
            = constraint_property()
            / start:position!() kind:(kw("not") kw("valid") { Kind::ConstraintNotValid }
                / kw("no") kw("inherit") { Kind::ConstraintNoInherit }) end:position!() {
                Node::new(kind, vec![]).at(start, end)
            }

        rule trigger_security() -> bool
            = kw("security") value:(kw("definer") { true } / kw("invoker") { false }) { value }

        rule function_strictness() -> bool
            = (kw("strict") / kw("returns") kw("null") kw("on") kw("null") kw("input")) { true }
            / kw("called") kw("on") kw("null") kw("input") { false }
        rule language_clause() -> Node
            = kw("language") name:qualified_ident() { Node::name(name) }
        rule language_name(word: &'static str) -> ()
            = kw(word)
            / name:string() {?
                if name.as_text() == word.as_bytes() { Ok(()) } else { Err("language name") }
            }
        rule on_commit() -> u64
            = kw("on") kw("commit") action:(
                kw("drop") { 1 } / kw("delete") kw("rows") { 2 } / kw("preserve") kw("rows") { 3 }
            ) { action }

        rule procedure_language() -> bool
            = kw("language") plpgsql:(language_name("plpgsql") { true } / language_name("sql") { false }) { plpgsql }
        rule sql_function_option() -> (u8, Option<Node>)
            = kw("window") { (16,None) }
            / kw("language") language_name("sql") { (0,None) }
            / kw("language") language_name("internal") { (9,None) }
            / kw("language") language_name("c") { (10,None) }
            / kw("language") language_name("wasm") { (20,None) }
            / name:language_clause() { (5,Some(name)) }
            / kw("language") name:string() { (5,Some(name)) }
            / kw("as") body:sql_body() symbol:("," _ s:sql_body() { s })? {
                let mut body = body;
                body.children.extend(symbol);
                (1,Some(body))
            }
            / kw("immutable") { (2,None) }
            / kw("cost") cost:number() { (11, Some(cost)) }
            / definer:trigger_security() { (if definer { 18 } else { 19 }, None) }
            / kw("set") setting:parameter_assignment() { (15, Some(setting)) }
            / kw("leakproof") { (12, None) }
            / kw("not") kw("leakproof") { (17, None) }
            / kw("parallel") mode:(kw("safe") { 13 } / kw("restricted") { 14 } / kw("unsafe") { 8 }) { (mode,None) }
            / kw("stable") { (3,None) }
            / kw("volatile") { (4,None) }
            / strict:function_strictness() { (if strict {6} else {7},None) }

        rule block_declaration() -> BlockStatement
            = offset:position!() !kw("begin") name:ident()
              target:(s:ident() "." _ ty:qualified_ident() { (Some(s.text), ty.text) }
                    / ty:pg_type_alias() { (None, ty) })
              modifiers:("(" _ values:(sequence_number() ++ ("," _)) ")" _ { values })?
              array:("[" _ type_size()? "]" _)* reference:("%" _ kind:(kw("rowtype") { true } / kw("type") { false }) { kind })?
              initial:((":=" _ / "=" _ / kw("default")) value:$(expr(0)) { [b"SELECT ".as_slice(),value].concat() })? ";" _ {
                BlockStatement::Declare { offset, name:name.text, schema:target.0, ty:target.1, modifiers:modifiers.unwrap_or_default(), array:!array.is_empty(), row_type:reference==Some(true), type_of:reference==Some(false), initial }
            }
        rule block_from() = kw("from") (table(0) ++ ("," _)) (kw("where") expr(0))? / kw("where") expr(0)
        rule block_body(level: usize) -> Vec<BlockStatement>
            = body:(value:block_statement(level) ";" _ { value })* { body }
        rule block_sqlstate() -> String
            = kw("sqlstate") value:string() {?
                let bytes = value.as_text();
                if bytes.len() == 5 && bytes.iter().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                    Ok(String::from_utf8_lossy(bytes).into_owned())
                } else {
                    Err("SQLSTATE")
                }
            }
        rule handler(level: usize) -> (Option<String>, Vec<BlockStatement>)
            = kw("exception") kw("when") condition:(kw("others") { None }
                / code:block_sqlstate() { Some(code) } / name:ident() { Some(name.text) })
              kw("then") body:block_body(level+1) { (condition, body) }
        rule block_target() -> BlockTarget
            = name:ident() field:("." _ field:ident() { field.text })? {
                BlockTarget { name: name.text, field }
            }
        rule block_into() -> (usize, usize, Vec<BlockTarget>)
            = start:position!() kw("into") names:(block_target() ++ ("," _)) end:position!() {
                (start, end, names)
            }
        rule block_statement(level: usize) -> BlockStatement
            = depth(level) kw("begin") body:block_body(level+1) handler:handler(level+1) kw("end") {
                BlockStatement::Exception { body, condition:handler.0, handler:handler.1 }
            }
            / kw("raise") &";" { BlockStatement::Rethrow }
            / depth(level) kw("if") condition:$(expr(level+1)) kw("then")
              yes:block_body(level+1)
              more:(kw("elsif") test:$(expr(level+1)) kw("then") body:block_body(level+1) { (test,body) })*
              no:(kw("else") body:block_body(level+1) { body })?
              kw("end") kw("if") {
                let mut no = no.unwrap_or_default();
                for (test, body) in more.into_iter().rev() {
                    no = vec![BlockStatement::If {
                        condition:[b"SELECT (".as_slice(),test,b")::boolean"].concat(), yes:body, no,
                    }];
                }
                BlockStatement::If {
                    condition:[b"SELECT (".as_slice(),condition,b")::boolean"].concat(), yes, no,
                }
            }
            / kw("null") &";" { BlockStatement::Noop }
            / kw("continue") &";" { BlockStatement::Continue }
            / depth(level) kw("open") name:ident() kw("for") query:$(select(level+1)) {
                BlockStatement::OpenCursor { name:name.text, query:query.to_vec() }
            }
            / kw("fetch") kw("next")? (kw("from") / kw("in"))? name:ident() kw("into")
              targets:(block_target() ++ ("," _)) {
                BlockStatement::FetchCursor { name:name.text, targets }
            }
            / kw("close") name:ident() { BlockStatement::CloseCursor(name.text) }
            / depth(level) kw("for") name:ident() kw("in") first:$(expr(level+1)) ".." _ last:$(expr(level+1)) kw("loop")
              body:block_body(level+1) kw("end") kw("loop") {
                BlockStatement::IntegerLoop {
                    name: name.text, body,
                    first: [b"SELECT (".as_slice(), first, b")::int4"].concat(),
                    last: [b"SELECT (".as_slice(), last, b")::int4"].concat(),
                }
            }
            / depth(level) kw("for") names:(block_target() ++ ("," _)) kw("in")
              input:(kw("execute") value:$(expr(level+1)) { (true, [b"SELECT ".as_slice(), value].concat()) }
                    / query:$(select(level+1) / explain()) { (false, query.to_vec()) })
              kw("loop") body:block_body(level+1) kw("end") kw("loop") {
                BlockStatement::ForQuery { names, dynamic: input.0, query: input.1, body }
            }
            / depth(level) kw("while") condition:$(expr(level+1)) kw("loop")
              body:block_body(level+1) kw("end") kw("loop") {
                BlockStatement::While { condition:[b"SELECT (".as_slice(),condition,b")::boolean"].concat(), body }
            }
            / offset:position!() kw("execute") value:$(expr(0)) into:(
                &";" { None }
                / kw("into") targets:(block_target() ++ ("," _)) { Some(targets) }
            ) {
                let query = [b"SELECT ".as_slice(), value].concat();
                match into {
                    Some(into) => BlockStatement::ExecuteInto { offset, query, into },
                    None => BlockStatement::Execute { offset, query },
                }
            }
            / kw("get") kw("stacked") kw("diagnostics") name:ident() (":=" / "=") _ kw("constraint_name") {
                BlockStatement::StackedConstraint(name.text)
            }
            / kw("get") kw("current")? kw("diagnostics") name:ident() (":=" / "=") _ kw("row_count") {
                BlockStatement::RowCount(name.text)
            }
            / offset:position!() kw("perform") value:$((item(0) ++ ("," _)) block_from()? lock()?) {
                BlockStatement::Perform { offset, query:[b"SELECT ".as_slice(),value].concat() }
            }
            / offset:position!() value:$(write_statement()) into:(kw("into") names:(block_target() ++ ("," _)) { names })? {
                BlockStatement::Write { offset, query:value.to_vec(), into:into.unwrap_or_default() }
            }
            / offset:position!() kw("return") result:(
                &";" { BlockStatement::ReturnVoid }
                / old:(kw("old") { true } / kw("new") { false }) &";" { BlockStatement::ReturnRow { old } }
                / kw("next") name:ident() { BlockStatement::ReturnNext(name.text) }
                / kw("query") value:$(select(0)) { BlockStatement::ReturnQuery(value.to_vec()) }
                / value:$(expr(0) block_from()?) {
                    BlockStatement::Return { offset, query: [b"SELECT ".as_slice(),value].concat() }
                }
            ) { result }
            / offset:position!() kw("raise") severity:(kw("notice") { RaiseLevel::Notice }
                / kw("exception") { RaiseLevel::Exception } / kw("info") { RaiseLevel::Info }
                / kw("warning") { RaiseLevel::Warning })?
              message:(code:block_sqlstate() { (code.as_bytes().to_vec(), Some(code)) }
                / value:string() { (value.as_text().to_vec(), None) }
                / !kw("using") condition:ident() { (condition.text.as_bytes().to_vec(), Some(condition.text)) })
              arguments:("," _ value:$(expr(level+1)) { value.trim_ascii().to_vec() })*
              options:(kw("using") pairs:((name:(kw("errcode") { "errcode" } / kw("constraint") { "constraint" }
                  / kw("message") { "message" })
                  ("=" / ":=") _ value:$(expr(level+1)) { (name.to_owned(), [b"SELECT ".as_slice(),value].concat()) }) ++ ("," _)) { pairs })? {
                BlockStatement::Raise { offset, level:severity.unwrap_or(RaiseLevel::Exception), sqlstate:message.1,
                    format:message.0, arguments, options:options.unwrap_or_default() }
            }
            / offset:position!() with_clause(0)? kw("select")
              dest:(into:block_into() (item(0) ++ ("," _)) { into }
                  / (item(0) ++ ("," _)) into:block_into() { into })
              block_from()? (kw("order") kw("by") (order_item(0) ++ ("," _)))? select_limit(0)? lock()?
              sql:captured(offset) {
                // PL accepts INTO on either side of the select list. Keep
                // SQL token positions relative to the original statement.
                let (start, end, names) = dest;
                let mut query = sql.to_vec();
                query[start - offset..end - offset].fill(b' ');
                BlockStatement::SelectInto { offset, names, query }
            }
            / start:position!() name:ident() "[" _ index:$(expr(0)) "]" _ (":=" / "=") _
              value:$(expr(0) block_from()?) end:position!() {
                BlockStatement::AssignElement {
                    span:crate::Span { start, end }, name:name.text,
                    index:[b"SELECT ".as_slice(),index].concat(),
                    query:[b"SELECT ".as_slice(),value].concat(),
                }
            }
            / start:position!() name:ident() "." _ field:ident() (":=" / "=") _ value:$(expr(0) block_from()?) end:position!() {
                BlockStatement::AssignField {
                    span:crate::Span { start, end }, name: name.text, field: field.text, query: [b"SELECT ".as_slice(), value].concat(),
                }
            }
            / name:ident() (":=" / "=") _ source:ident() "." _ field:ident() &";" {
                BlockStatement::Field { name:name.text, source:source.text, field:field.text }
            }
            / start:position!() name:ident() (":=" / "=") _ value:$(expr(0) block_from()?) end:position!() {
                BlockStatement::Read { span:crate::Span { start, end }, name:name.text, query:[b"SELECT ".as_slice(),value].concat() }
            }
            / offset:position!() value:$(pg_relation_privileges() / pg_set_constraints() / pg_maintenance() / ddl()) { BlockStatement::Utility { offset, query:value.to_vec() } }
        pub rule anonymous_block() -> Vec<BlockStatement>
            = _ declarations:(kw("declare") items:block_declaration()* { items })? kw("begin")
              body:block_body(0) handler:handler(0)? kw("end") (";" _)? {
                let mut result = declarations.unwrap_or_default();
                if let Some((condition, handler)) = handler {
                    result.push(BlockStatement::Exception { body, condition, handler });
                } else {
                    result.extend(body);
                }
                result
            }
        pub rule scalar_body() -> ScalarBody
            = _ kw("begin") notices:(kw("raise") kw("notice") message:string()
                arguments:("," _ arg:(
                    kw("current_setting") "(" _ key:string() ")" _ {?
                        let name = std::str::from_utf8(key.as_text()).map_err(|_| "setting name")?;
                        Ok(sql_types::postgres::NoticeArgument::Setting(name.to_owned()))
                    }
                    / kw("row_to_json") "(" _ input:(p:parameter() { p.as_text().to_vec() }
                        / name:ident() { name.text.into_bytes() }) ")" _ {
                        sql_types::postgres::NoticeArgument::RowJson { input, fields: Vec::new() }
                    }
                    / p:parameter() { sql_types::postgres::NoticeArgument::Input(p.as_text().to_vec()) }
                    / name:ident() { sql_types::postgres::NoticeArgument::Input(name.text.into_bytes()) }
                ) { arg })* ";" _ {
                    (message.as_text().to_vec(), arguments)
                })* kw("return") result:$(expr(0)) ";" _ kw("end") (";" _)? {
                ScalarBody { notices, result:[b"SELECT ".as_slice(),result].concat() }
            }
        pub rule record_body() -> RecordBody
            = _ kw("declare") var:ident() schema:(s:ident() "." _ { s.text })? ty:qualified_ident() ";" _
              kw("begin") assignments:(name:ident() "." _ field:ident() (":=" / "=") _ value:expr(0) ";" _ {
                  (name.text,field.text,value)
              })+ kw("return") result:ident() ";" _ kw("end") (";" _)? {?
                if var.text != result.text || assignments.iter().any(|(n,_,_)| n != &var.text) {
                    return Err("record variable");
                }
                let fields = assignments.into_iter().map(|(_,f,v)| (f,v)).collect();
                Ok(RecordBody {schema,ty:ty.text,fields})
            }

        rule text_search_kind() -> String
            = kw("text") kw("search") name:(kw("parser") { "parser" }
              / kw("configuration") { "configuration" } / kw("template") { "template" }
              / kw("dictionary") { "dictionary" }) { name.into() }
        rule support_kind() -> String
            = text_search_kind() / kw("conversion") { "conversion".into() }
        rule aggregate_signature() -> Vec<Node>
            = "(" _ "*" _ ")" _ {
                vec![Node::new(Kind::PgRelationOption, vec![Node::new(Kind::Star, vec![])]).text("star".into())]
            }
            / "(" _ direct:(aggregate_parameter(false) ** ("," _))
                sorted:(kw("order") kw("by") args:(aggregate_parameter(true) ++ ("," _)) { args })? ")" _ {?
                    if direct.is_empty() && sorted.is_none() { return Err("aggregate argument"); }
                    let mut args = direct;
                    args.extend(sorted.into_iter().flatten());
                    Ok(args)
                }
        rule aggregate_parameter(ordered: bool) -> Node
            = variadic:kw("variadic")? arg:(
                ty:data_type() &("," / ")" / kw("order")) { vec![ty] }
                / name:ident() ty:data_type() { vec![ty,Node::name(name)] }
            ) {
                let key = match (ordered, variadic.is_some()) {
                    (false, false) => "argument",
                    (false, true) => "variadic",
                    (true, false) => "ordered",
                    (true, true) => "ordered_variadic",
                };
                Node::new(Kind::PgRelationOption, arg).text(key.into())
            }
        rule aggregate_option() -> Node
            = kw("basetype") "=" _ value:string() {?
                if !value.as_text().eq_ignore_ascii_case(b"any") { return Err("ANY"); }
                Ok(Node::new(Kind::PgRelationOption, vec![value]).text("star".into()))
            }
            / key:(kw("basetype") { "basetype" } / (kw("stype") / kw("stype1")) { "stype" } / kw("mstype") { "mstype" }) "=" _ value:data_type() {
                Node::new(Kind::PgRelationOption, vec![value]).text(key.into())
            }
            / key:(kw("sspace") { "sspace" } / kw("msspace") { "msspace" }) "=" _ n:number() {
                Node::new(Kind::PgRelationOption, vec![n]).text(key.into())
            }
            / key:(kw("finalfunc_modify") { "finalfunc_modify" } / kw("finalfunc_extra") { "finalfunc_extra" }
                / kw("hypothetical") { "hypothetical" }) value:("=" _ v:(
                    kw("true") { Node::new(Kind::Bool, vec![]).text("true".into()) }
                    / kw("false") { Node::new(Kind::Bool, vec![]).text("false".into()) }
                    / name:ident() { Node::name(name) }) { v })? {
                let value = value.unwrap_or_else(|| Node::new(Kind::Bool, vec![]).text("true".into()));
                Node::new(Kind::PgRelationOption, vec![value]).text(key.into())
            }
            / kw("parallel") "=" _ mode:ident() {
                Node::new(Kind::PgRelationOption, vec![Node::name(mode)]).text("parallel".into())
            }
            / key:(kw("support") { "support" } / (kw("sfunc") / kw("sfunc1")) { "sfunc" } / kw("finalfunc") { "finalfunc" }
                 / kw("combinefunc") { "combinefunc" }
                 / kw("msfunc") { "msfunc" } / kw("minvfunc") { "minvfunc" } / kw("mfinalfunc") { "mfinalfunc" }) "=" _ name:expression_name()
                 ("(" _ (data_type() ** ("," _)) ")" _)? {?
                Ok(Node::new(Kind::PgRelationOption, vec![Node::relation(name)?]).text(key.into()))
            }
            / key:((kw("initcond") / kw("initcond1")) { "initcond" } / kw("minitcond") { "minitcond" }) "=" _ seed:string() {
                Node::new(Kind::PgRelationOption, vec![seed]).text(key.into())
            }
        rule support_option() -> Node
            = name:qualified_ident() "=" _ target:relation_name() {?
                Ok(Node::new(Kind::PgRelationOption, vec![Node::relation(target)?]).text(name.text))
            }
        rule schema_authorization() -> Node
            = kw("authorization") owner:(
                (kw("current_role") / kw("current_user")) { Node::missing() }
                / name:ident() { Node::name(name) }
            ) { owner }
        rule schema_element() -> Node
            = start:position!() &(kw("create") !kw("schema")) element:ddl() end:position!() {?
                match element.kind() {
                    Kind::CreateSequence | Kind::CreateTable | Kind::CreatePartition | Kind::CreateIndex |
                    Kind::CreateView | Kind::CreateStatementTrigger => Ok(element.at(start,end)),
                    _ => Err("schema element"),
                }
            }
        rule statement_rule_action() -> Node
            = kw("delete") kw("from") name:relation_name() {?
                Ok(Node::new(Kind::Delete, vec![Node::relation(name)?]))
            }
            / kw("insert") kw("into") name:relation_name() kw("default") kw("values") {?
                Ok(Node::new(Kind::Insert, vec![Node::relation(name)?]))
            }
            / kw("select") field:ident() kw("from") name:relation_name() {?
                Ok(Node::new(Kind::Select, vec![Node::relation(name)?]).text(field.text))
            }
            / kw("notify") channel:ident() { Node::name(channel) }
        rule rule_new_row()
            = kw("select") kw("new") "." _ "*" _
            / kw("values") "(" _ kw("new") "." _ "*" _ ")" _
        // The first keyword selects the statement family. Within a family
        // keep ordered choices, especially the more specific forms of CREATE.
        rule ddl() -> Node
            = kw("create") stmt:create_ddl() { stmt }
            / kw("alter") stmt:alter_ddl() { stmt }
            / kw("drop") stmt:drop_ddl() { stmt }
            / kw("do") spec:(
                lang:language_clause() body:sql_body() { (body, Some(lang)) }
                / body:sql_body() lang:language_clause()? { (body, lang) }
            ) {
                let (mut body, language) = spec;
                body.children.extend(language);
                body.with_kind(Kind::PgDo)
            }
            / kw("comment") kw("on") stmt:comment_ddl() { stmt }
            / kw("call") name:relation_name() "(" _ args:(function_argument(0) ** ("," _)) ")" _ {?
                Ok(Node::new(Kind::PgCall, vec![Node::relation(name)?, Node::new(Kind::ExprList,args)]))
            }
            / kw("fork") kw("table") source:relation_name() kw("to") destination:relation_name() {?
                Ok(Node::new(Kind::ForkTable,vec![Node::relation(destination)?,Node::relation(source)?]))
            }
            / kw("fork") kw("database") source:ident() kw("to") destination:ident() {
                Node::new(Kind::ForkDatabase,vec![Node::name(destination),Node::name(source)])
            }
            / kw("diff") kw("table") incoming:relation_name() kw("against") current:relation_name() {?
                Ok(Node::new(Kind::DiffTable,vec![Node::relation(incoming)?,Node::relation(current)?]))
            }
            / kw("merge") kw("table") incoming:relation_name() kw("into") current:relation_name()
                strategy:(kw("strategy") value:(kw("fail") { 0 } / kw("theirs") { 1 } / kw("ours") { 2 }) { value })? {?
                Ok(Node::new(Kind::MergeTable,vec![Node::relation(incoming)?,Node::relation(current)?]).value(strategy.unwrap_or(0)))
            }
            / kw("refresh") kw("materialized") kw("view") concurrent:kw("concurrently")? name:relation_name()
              data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? {?
                Ok(Node::new(Kind::RefreshMaterializedView, vec![Node::relation(name)?])
                    .value(u64::from(data.unwrap_or(true)) | (u64::from(concurrent.is_some()) << 1)))
            }
            / kw("cluster") name:relation_name()
              index:(kw("using") idx:ident() { Node::name(idx) })? {?
                let mut children = vec![Node::relation(name)?];
                children.extend(index);
                Ok(Node::new(Kind::ClusterTable, children))
            }
            / kw("reindex") reindex:(
                kind:(kw("index") { Kind::ReindexIndex } / kw("table") { Kind::ReindexTable })
                concurrent:kw("concurrently")? name:relation_name() {?
                    Ok(Node::new(kind, vec![Node::relation(name)?]).value(concurrent.is_some() as u64))
                }
                / kw("schema") name:ident() { Node::name(name).with_kind(Kind::ReindexSchema) }
            ) { reindex }
            / kw("truncate") kw("table")?
              targets:(inheritance_target() ++ ("," _))
              restart:(kw("restart") kw("identity") {1} / kw("continue") kw("identity") {0} / {0})
              behavior:drop_behavior() { Node::new(Kind::TruncateTable,targets).value(behavior | restart) }

        rule create_ddl() -> Node
            = kw("aggregate") name:expression_name()
              input:aggregate_signature()?
              "(" _ options:(aggregate_option() ++ ("," _)) ")" _ {?
                let mut args = vec![Node::relation(name)?];
                args.extend(input.into_iter().flatten());
                args.extend(options);
                Ok(Node::new(Kind::PgSupportCreate, args).text("aggregate".into()))
            }
            / kind:text_search_kind() name:relation_name()
              "(" _ opts:(support_option() ++ ("," _)) ")" _ {?
                let mut args = vec![Node::relation(name)?];
                args.extend(opts);
                Ok(Node::new(Kind::PgSupportCreate, args).text(kind))
            }
            / kw("conversion") name:relation_name()
              kw("for") from:string() kw("to") to:string() kw("from") proc:relation_name() {?
                Ok(Node::new(Kind::PgSupportCreate, vec![Node::relation(name)?, from, to,
                    Node::relation(proc)?]).text("conversion".into()))
            }
            / kw("rule") name:ident() kw("as")
              kw("on") kw("update") kw("to") view:relation_name() kw("where") condition:expr(0)
              kw("do") kw("instead") kw("nothing") {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?, condition]).text(name.text).value(13))
            }
            / replace:(kw("or") kw("replace"))? kw("rule") name:ident() kw("as")
              kw("on") event:(kw("insert") {Kind::Insert} / kw("update") {Kind::Update} / kw("delete") {Kind::Delete})
              kw("to") table:relation_name() condition:(kw("where") filter:expr(0) {filter})?
              kw("do") instead:(kw("instead") {true} / kw("also")? {false})
              actions:(kw("nothing") {vec![]} / "(" _ actions:(statement_rule_action() ++ (";" _)) (";" _)? ")" _ {actions}
                / action:statement_rule_action() !kw("where") !kw("returning") {vec![action]}) {?
                let target = Node::new(event, vec![Node::relation(table)?]);
                let mut fields = vec![target, Node::optional(condition)];
                fields.extend(actions);
                Ok(Node::new(Kind::PgRule, fields).text(name.text).value(32 | u64::from(instead) | (u64::from(replace.is_some()) << 1)))
            }
            / replace:(kw("or") kw("replace"))? kw("rule") name:ident() kw("as")
              kw("on") event:(kw("insert") { Kind::Insert } / kw("update") { Kind::Update } / kw("delete") { Kind::Delete })
              kw("to") view:relation_name() condition:(kw("where") expr:expr(0) {expr})?
              kw("do") instead:(kw("instead") {true} / kw("also")? {false})
              item:(action:insert_rule_select() { (action, true) }
                / action:(update() / insert() / delete()) { (action, false) })
              output:(kw("returning") values:((star() / expr(0)) ++ ("," _)) {Node::new(Kind::ValueList, values)})? {?
                let (action, select) = item;
                let returning_insert = instead && event == Kind::Delete && condition.is_none()
                    && action.kind == Kind::Insert && !select && output.is_some();
                let rewrite = returning_insert || instead && action.kind == Kind::Update
                    && ((event == Kind::Delete && condition.is_none())
                        || (event == Kind::Insert && output.is_none()
                            && condition.as_ref().is_some_and(|c| c.exists_query().is_some())));
                if (action.kind != event && !rewrite) || (!instead && (event != Kind::Insert || action.simple_insert_target()
                    .is_none_or(|(_, columns)| columns.is_empty()))) {
                    return Err("rule action");
                }
                if event == Kind::Insert && output.is_none() && condition.is_none() {
                    // Complete NEW row and recursive rules have their own grammar.
                    if action.insert_value_rows().is_none_or(|mut rows| rows.any(|row|
                        row.len() == 1 && row[0].wildcard_path().is_some()))
                        || action.simple_insert_target().is_some_and(|(table, _)| table.name.as_text() == view.last().unwrap().text.as_bytes()) {
                        return Err("row rule");
                    }
                }
                Ok(Node::new(Kind::PgViewRule, vec![Node::relation(view)?, action,
                    Node::optional(condition), Node::optional(output)]).text(name.text).value(u64::from(instead) | (u64::from(rewrite) << 1) | (u64::from(select) << 2)
                        | (u64::from(replace.is_some()) << 3)))
            }
            / kw("rule") name:ident() kw("as")
              kw("on") kw("delete") kw("to") view:relation_name() kw("do") kw("also")?
              kw("delete") kw("from") target:relation_name() kw("where") column:name() "=" _ rhs:expr(0) {?
                if column.len() > 2 || (column.len() == 2 && column[0].text != target.last().unwrap().text) {
                    return Err("delete rule target column");
                }
                let Some([image, _]) = rhs.column_path() else { return Err("OLD column") };
                if image.as_text() != b"old" { return Err("OLD column"); }
                let field = Node::name(column.into_iter().last().unwrap());
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?, Node::relation(target)?, field, rhs]).text(name.text).value(20))
            }
            / kw("rule") name:ident() kw("as")
              kw("on") kw("insert") kw("to") view:relation_name() kw("do") kw("instead")
              kw("insert") kw("into") target:relation_name()
              row:(rule_new_row() { vec![] } / kw("values") "(" _ items:expr_list(0) ")" _ { items }) {?
                let mut parts = vec![Node::relation(view)?, Node::relation(target)?];
                parts.extend(row);
                Ok(Node::new(Kind::PgRule, parts).text(name.text))
            }
            / kw("rule") name:ident() kw("as")
              kw("on") kw("update") kw("to") view:relation_name() kw("do") kw("also")?
              kw("insert") kw("into") target:relation_name() rule_new_row() {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?, Node::relation(target)?]).text(name.text).value(1))
            }
            / kw("rule") name:ident() kw("as")
              kw("on") update:(kw("update") {true} / kw("insert") {false}) kw("to") view:relation_name()
              kw("do") kw("also")? kw("insert") kw("into") target:relation_name()
              kw("values") "(" _ items:expr_list(0) ")" _ {?
                let mut parts = vec![Node::relation(view)?, Node::relation(target)?];
                parts.extend(items);
                Ok(Node::new(Kind::PgRule, parts).text(name.text).value(4 | u64::from(update)))
            }
            / view_definition()
            / replace:(kw("or") kw("replace"))? kw("function")
                name:relation_name() "(" _ ")" _ kw("returns") kw("trigger")
                options:(
                    kw("language") language:(name:qualified_ident() { Node::name(name) } / string()) { (Some(language), None, None) }
                    / kw("as") source:sql_body() symbol:("," _ s:sql_body() { s })? { (None, Some((source, symbol)), None) }
                    / value:trigger_security() { (None, None, Some(value)) }
                )+ {?
                let (mut language, mut body, mut security) = (None, None, None);
                for (native, source, rights) in options {
                    if (native.is_some() && language.is_some()) || (source.is_some() && body.is_some())
                        || (rights.is_some() && security.is_some()) {
                        return Err("conflicting or redundant options");
                    }
                    language = language.or(native);
                    body = body.or(source);
                    security = security.or(rights);
                }
                let language = language.ok_or("trigger language")?;
                let native = language.as_text() == b"c";
                let (source, symbol) = body.ok_or("function body")?;
                if !native && symbol.is_some() { return Err("one PL/pgSQL function body"); }
                let flags = u64::from(replace.is_some()) | (u64::from(security.unwrap_or(false)) << 1)
                    | (u64::from(native) << 2);
                let mut fields = vec![Node::relation(name)?, source];
                if native { fields.extend(symbol); } else { fields.push(language); }
                Ok(Node::new(Kind::CreateTriggerFunction, fields).value(flags))
            }
            / replace:(kw("or") kw("replace"))? constraint:kw("constraint")? kw("trigger") name:ident()
                timing:(kw("before") {2} / kw("after") {0} / kw("instead") kw("of") {64})
                events:(trigger_event() ++ kw("or"))
                kw("on") table:relation_name()
                linked:(enabled(constraint.is_some()) kw("from") name:relation_name() { name })?
                properties:(enabled(constraint.is_some()) value:trigger_property() { value })*
                refs:(kw("referencing") items:(
                    image:(kw("old") {0} / kw("new") {1})
                    level:(kw("table") {0} / kw("row")? {2}) kw("as")? alias:ident()
                    { Node::name(alias).value(image | level) }
                )+ { items })?
                row:(kw("for") kw("each")?
                    level:(kw("statement") {0} / kw("row") {1}) {level})?
                condition:(kw("when") "(" _ start:position!() expression:expr(0) value:syntax_text(<captured(start)>) ")" _ {
                    Node::new(Kind::Where, vec![expression]).text(value.trim().to_owned())
                })?
                kw("execute") (kw("procedure") / kw("function")) function:relation_name() "(" _
                args:((string() / number() / name:ident() { Node::name(name) }) ** ("," _)) ")" _ failure:position!() {?
                let mut kind = timing | row.unwrap_or(0);
                let mut columns = Vec::new();
                for (event, fields, span) in events {
                    if kind & event != 0 {
                        return Err(diagnostics.record("duplicate trigger events specified", span, failure));
                    }
                    kind |= event;
                    columns.extend(fields);
                }
                let mut children = vec![Node::name(name), Node::relation(table)?, Node::relation(function)?];
                children.push(Node::new(Kind::ColumnList, refs.unwrap_or_default()));
                children.push(Node::new(Kind::ColumnList, columns));
                children.push(Node::optional(condition));
                children.push(Node::optional(linked.map(Node::relation).transpose()?));
                if constraint.is_some() && kind & 3 != 1 { return Err("AFTER ROW constraint trigger"); }
                children.push(Node::optional(constraint.map(|_| Node::new(Kind::ConstraintTiming, properties))));
                children.push(Node::new(Kind::ExprList, args));
                if replace.is_some() { kind |= crate::ddl::TRIGGER_REPLACE; }
                Ok(Node::new(Kind::CreateStatementTrigger, children).value(kind))
            }
            / kw("table") table:relation_name() kw("of") ty:relation_name()
                options:("(" _ elements:(pg_partition_element() ** ("," _)) ")" _ { elements })? {?
                let mut nodes = vec![Node::relation(table)?, Node::relation(ty)?];
                nodes.extend(options.unwrap_or_default());
                Ok(Node::new(Kind::CreateTypedTable, nodes))
            }
            / temporary:temporary()? unlogged:kw("unlogged")? kw("table") child:relation_name() kw("partition") kw("of")
                parent:relation_name() options:("(" _ elements:(pg_partition_element() ** ("," _)) ")" _ {elements})?
                bound:pg_partition_bound() key:pg_partition_key()? storage:pg_relation_options()? action:on_commit()? {?
                let mut nodes=vec![Node::relation(child)?,Node::relation(parent)?,bound,Node::optional(key)];
                nodes.push(Node::optional(temporary));
                nodes.push(Node::optional(storage));
                nodes.extend(options.unwrap_or_default());
                Ok(Node::new(Kind::CreatePartition,nodes).value(u64::from(unlogged.is_some()) | (action.unwrap_or(0) << 1)))
            }
            / kw("cast")
                "(" _ source:data_type() kw("as") target:data_type() ")" _
                binary:(kw("with") kw("inout") { false } / kw("without") kw("function") { true })
                context:(kw("as") kw("assignment") {1} / kw("as") kw("implicit") {2} / {0}) {
                Node::new(Kind::CreateCast, vec![source,target]).value(context | (u64::from(binary) << 2))
            }
            / kw("cast")
                "(" _ source:data_type() kw("as") target:data_type() ")" _
                kw("with") kw("function") name:expression_name()
                signature:("(" _ args:(data_type() ** ("," _)) ")" _ { Node::new(Kind::ExprList, args) })?
                context:(kw("as") kw("assignment") {1} / kw("as") kw("implicit") {2} / {0}) {?
                let mut args = vec![source, target, Node::relation(name)?];
                args.extend(signature);
                Ok(Node::new(Kind::CreateCast, args).value(context))
            }
            / kw("policy") name:ident() kw("on") table:relation_name()
                policy_mode:(kw("as") kind:(kw("permissive") { 0 } / kw("restrictive") { 1 }) { kind })?
                command:(kw("for") cmd:(kw("all") { 0 } / kw("select") { 1 } / kw("update") { 2 }
                    / kw("insert") { 3 } / kw("delete") { 4 }) { cmd })?
                roles:(kw("to") roles:pg_role_names() { roles })?
                using:(kw("using") "(" _ e:expr(0) ")" _ { e })?
                check:(kw("with") kw("check") "(" _ e:expr(0) ")" _ { e })? {?
                Ok(Node::new(Kind::CreatePolicy, vec![Node::relation(table)?, Node::name(name),
                    Node::new(Kind::Users, roles.unwrap_or_default()), Node::optional(using), Node::optional(check)]).value(command.unwrap_or(0) | (policy_mode.unwrap_or(0) << 3)))
            }
            / kw("operator") kw("family") name:relation_name() kw("using") method:ident() {?
                Ok(Node::new(Kind::CreateOperatorFamily, vec![Node::relation(name)?, Node::name(method)]))
            }
            / kw("operator") kw("class") name:relation_name() default:kw("default")?
                kw("for") kw("type") input:data_type() kw("using") method:ident()
                family:(kw("family") family:relation_name() { family })?
                kw("as") members:(operator_member() ++ ("," _)) {?
                let family = family.map(Node::relation).transpose()?.unwrap_or_else(Node::missing);
                let mut args = vec![Node::relation(name)?, Node::name(method), input, family];
                args.extend(members);
                Ok(Node::new(Kind::CreateOperatorClass,args).value(default.is_some().into()))
            }
            / kw("operator") name:operator_name()
                "(" _ properties:(operator_property() ++ ("," _)) ")" _ {?
                let mut args = [None, None, None, None, None, None, None, None];
                for (index, node) in properties {
                    if args[index].replace(node).is_some() { return Err("duplicate operator property"); }
                }
                let [Some(proc), left, Some(right), commutator, restrict, _, negator, merges] = args else {return Err("binary operator properties")};
                if commutator.as_ref().is_some_and(|op| op.as_text() != name.as_text()) {
                    return Err("self-commutating operator");
                }
                let flags = u64::from(commutator.is_some()) | (u64::from(merges.is_some()) << 1);
                Ok(Node::new(Kind::CreateOperator, vec![name, Node::optional(left), right, proc, Node::optional(negator), Node::optional(restrict)]).value(flags))
            }
            / replace:(kw("or") kw("replace"))? kw("procedure") name:relation_name()
              "(" _ args:(sql_parameter() ** ("," _)) ")" _
              definition:(kw("as") body:sql_body() plpgsql:procedure_language() { (body, plpgsql, None) }
                  / plpgsql:procedure_language() invalid:(start:position!() (kw("window") / function_strictness() { () } / kw("immutable") / kw("stable") / kw("volatile")) {start})? kw("as") body:sql_body() { (body, plpgsql, invalid) }
                  / (kw("language") kw("sql"))? kw("begin") kw("atomic") start:position!() source:$((ddl() / write_statement() / select(0))?) end:position!() (";" _)? kw("end") {
                    (Node::new(Kind::String, vec![]).bytes(source.to_vec()).value(2).at(start,end), false, None)
                  }) {?
                let (body, plpgsql, invalid) = definition;
                let flags = (u64::from(plpgsql) << 4) | (u64::from(replace.is_some()) << 6);
                let node = Node::new(Kind::CreateSqlFunction, vec![Node::relation(name)?, Node::new(Kind::ExprList,args),
                    Node::missing(), body]).value(flags).text("procedure".into());
                Ok(if let Some(pos) = invalid { node.value(flags | (1 << 15)).at(pos, pos) } else { node })
            }
            / replace:(kw("or") kw("replace"))? kw("function") name:relation_name()
                "(" _ args:(sql_parameter() ** ("," _)) ")" _
                result:(kw("returns") kw("table") "(" _ fields:((name:ident() ty:data_type() {
                            Node::new(Kind::FunctionArgument, vec![ty, Node::name(name)]).value(1)
                        }) ++ ("," _)) ")" _ { (true, None, fields) }
                    / kw("returns") set:kw("setof")? ty:function_type(true) { (set.is_some(), Some(ty), Vec::new()) }
                    / enabled(args.iter().any(|arg| matches!(arg.value, 1 | 3))) { (false, None, Vec::new()) })
                options:sql_function_option()* standard:standard_sql_body()? {?
                let mut args = args;
                let (set, declared, fields) = result;
                if !fields.is_empty() && args.iter().any(|arg| matches!(arg.value, 1 | 3)) {
                    return Err("OUT arguments are not allowed in TABLE functions");
                }
                args.extend(fields);
                let result = if let Some(ty) = declared { ty } else {
                    let mut outputs = args.iter().filter(|arg| matches!(arg.value, 1 | 3));
                    let first = outputs.next().ok_or("missing result type")?;
                    if outputs.next().is_some() {
                        let mut ty = Node::data_type("record", Vec::new(), None, false, first.start, first.end)?;
                        let schema = Node::new(Kind::Ident, vec![]).text("pg_catalog".into());
                        ty.children.push(Node::new(Kind::TypeReference, vec![schema]).text("record".into()));
                        ty
                    } else {
                        first.children[0].copy_subtree()
                    }
                };
                let mut parallel = None;
                let mut cost = None;
                let mut leakproof = None;
                let mut window = false;
                let mut security_definer = None;
                let mut settings = Vec::new();
                let (mut language, mut body, mut volatility, mut strict) = (None, None, None, None);
                let mut handler = None;
                for (key, value) in options {
                    match key {
                        0 | 5 | 9 | 10 | 20 if language.is_none() => {
                            language = Some(key);
                            handler = value;
                        }
                        1 if body.is_none() => body = value,
                        2..=4 if volatility.is_none() => volatility = Some(key),
                        6 | 7 if strict.is_none() => strict = Some(key == 6),
                        8 | 13 | 14 if parallel.is_none() => parallel = Some(key),
                        11 if cost.is_none() => cost = value,
                        12 | 17 if leakproof.is_none() => leakproof = Some(key == 12),
                        15 => settings.extend(value),
                        16 if !window => window = true,
                        18 | 19 if security_definer.is_none() => security_definer = Some(key == 18),
                        _ => return Err("conflicting or redundant options"),
                    }
                }
                let plpgsql = language == Some(5);
                let parallel = match parallel { Some(13) => 1u64, Some(14) => 2, _ => 0 };
                let duplicate = body.is_some() && standard.is_some();
                let extra_item = language == Some(0) && body.as_ref().is_some_and(|source| !source.children.is_empty());
                let body = match (body, standard) {
                    (Some(source), None) if language == Some(20) && source.children.len() == 1 => source.value(0),
                    (Some(source), _) if language.is_some() && language != Some(20) && (source.children.is_empty() || matches!(language, Some(0 | 10))) => source.value(0),
                    (None, Some(source)) if matches!(language, None | Some(0)) => source,
                    _ => return Err("function body"),
                };
                let mut body = body;
                body.children.extend(handler);
                let mode = u64::from(language == Some(10)) * 256 + u64::from(language == Some(9)) * 128 + u64::from(replace.is_some()) * 64 + u64::from(strict.unwrap_or(false)) * 32 + u64::from(plpgsql) * 16 + u64::from(volatility.unwrap_or(4)) * 2 + u64::from(set);
                let mut children = vec![Node::relation(name)?, Node::new(Kind::ExprList,args),result,body];
                children.extend(cost);
                children.extend(settings);
                let flags = mode | u64::from(language == Some(20)) << 15 | u64::from(leakproof.unwrap_or(false)) << 9 | parallel << 10
                    | u64::from(window) << 12 | u64::from(security_definer.unwrap_or(false)) << 13
                    | u64::from(duplicate) << 16 | u64::from(extra_item) << 17;
                Ok(Node::new(Kind::CreateSqlFunction, children).value(flags))
            }
            / kw("domain") name:relation_name() kw("as")?
                start:position!() base:data_type() end:position!()
                collation:(kw("collate") start:position!() value:expression_collation() end:position!() {
                    value.with_kind(Kind::Collation).at(start,end)
                })? attrs:domain_attribute()* {?
                let mut children = vec![Node::relation(name)?, base.at(start,end)];
                children.extend(collation);
                children.extend(attrs);
                Ok(Node::new(Kind::CreateDomain, children))
            }
            / kw("type") name:relation_name() kw("as")
                kw("range") "(" _ options:(range_option() ++ ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(options);
                Ok(Node::new(Kind::CreateRange, children))
            }
            / kw("type") name:relation_name() kw("as")
                kw("enum") "(" _ labels:(string() ** ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(labels);
                Ok(Node::new(Kind::CreateEnum, children))
            }
            / kw("type") name:relation_name() kw("as")
                "(" _ fields:(table_element() ** ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(fields);
                Ok(Node::new(Kind::CreateComposite, children))
            }
            / kw("type") name:relation_name()
                options:("(" _ kw("input") "=" _ input:relation_name() "," _
                    kw("output") "=" _ output:relation_name() "," _ kw("like") "=" _ base:data_type()
                    properties:("," _ prop:(kw("collatable") "=" _ kw("true") { Node::missing() }
                        / kw("category") "=" _ value:string() { value }) { prop })* ")" _ {?
                    let mut items = vec![Node::relation(input)?, Node::relation(output)?, base];
                    items.extend(properties);
                    Ok(items)
                } / "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ { items })? {?
                let mut args = vec![Node::relation(name)?];
                args.extend(options.unwrap_or_default());
                Ok(Node::new(Kind::CreateBaseType, args))
            }
            / kw("materialized") kw("view")
              absent:if_not_exists()? name:relation_name()
              columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })?
              kw("as") start:position!() query:select(0) end:position!()
              data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? {?
                let mut children = vec![Node::relation(name)?, query.at(start,end)];
                children.extend(columns.unwrap_or_default().into_iter().map(Node::name));
                Ok(Node::new(Kind::CreateMaterializedView, children)
                    .value(u64::from(data.unwrap_or(true)) | (u64::from(absent.is_some()) << 1)))
            }
            / persistence:(kw("unlogged") { 2 } / temporary() { 4 })? kw("sequence")
                absent:if_not_exists()? name:relation_name() options:(sequence_type() / sequence_owner() / sequence_option())* {?
                let mut children=vec![Node::relation(name)?];
                children.extend(options);
                Ok(Node::new(Kind::CreateSequence,children).value(absent.is_some() as u64 | persistence.unwrap_or(0)))
            }
            / kw("foreign") kw("table") absent:if_not_exists()?
                name:relation_name() "(" _ elements:(table_element() ** ("," _)) ")" _ kw("server") server:ident() {?
                let mut table = ddl::CreateTable {
                    relation:Node::relation(name)?, elements, storage:None, inherits:None,
                    partition:None, query:None, temporary:false, if_not_exists:absent.is_some(),
                }.into_node();
                table.children.push(Node::new(Kind::ForeignServerName, vec![]).text(server.text));
                Ok(table)
            }
            / kw("foreign") kw("data") kw("wrapper") name:ident() {
                Node::new(Kind::CreateForeignDataWrapper, vec![]).text(name.text)
            }
            / kw("server") name:ident()
                kw("foreign") kw("data") kw("wrapper") wrapper:ident() {
                Node::new(Kind::CreateServer, vec![Node::name(wrapper)]).text(name.text)
            }
            / kw("extension") absent:if_not_exists()? name:ident()
              ns:(kw("with")? kw("schema") ns:ident() { Node::name(ns) })? {
                Node::new(Kind::CreateExtension, vec![Node::optional(ns)]).text(name.text).value(absent.is_some() as u64)
            }
            / kw("schema") absent:if_not_exists()? spec:(
                owner:schema_authorization() { (Node::missing(),owner) }
                / name:ident() owner:(value:schema_authorization() { value })? {
                    (Node::name(name),Node::optional(owner))
                }
            ) elements:(element:schema_element() { element })* {
                let mut nodes = vec![spec.0,spec.1];
                nodes.extend(elements);
                Node::new(Kind::CreateSchema, nodes).value(absent.is_some() as u64)
            }
            / kw("tablespace") name:ident() kw("location") location:string() {
                Node::new(Kind::CreateTablespace, vec![location]).text(name.text)
            }
            / kw("database") name:ident()
                options:(kw("with")? opts:pg_database_option()+ { opts })? {
                Node::new(Kind::CreateDatabase, options.unwrap_or_default()).text(name.text)
            }
            / temporary:temporary()? unlogged:(kw("unlogged"))? kw("table") absent:if_not_exists()? name:relation_name()
                aliases:("(" _ names:(ident() ++ ("," _)) ")" _ &(on_commit()? kw("as")) { names })?
                elements:("(" _ elements:(table_element() ** ("," _)) ")" _ { elements })?
                inherits:pg_inherits()?
                partition:pg_partition_key()?
                storage:pg_relation_options()?
                action:on_commit()?
                query:(kw("as") query:(execute_named() / select(0))
                    data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? { (query,data.unwrap_or(true)) })? {?
                if aliases.is_some() && query.is_none() { return Err("AS SELECT"); }
                if elements.is_none() && query.is_none() { return Err("table columns or SELECT"); }
                Ok(ddl::CreateTable {
                    relation:Node::relation(name)?, elements:elements.unwrap_or_default(), storage, inherits,
                    partition,
                    query:query.map(|(query,data)| ddl::TableQuery { query, data, aliases:aliases.unwrap_or_default().into_iter().map(Node::name).collect() }),
                    temporary:temporary.is_some(), if_not_exists:absent.is_some(),
                }.into_node().value(u64::from(unlogged.is_some()) | (action.unwrap_or(0) << 1)))
            }
            / kind:index_kind()? kw("index") concurrent:(kw("concurrently"))? absent:if_not_exists()?
                name:(enabled(absent.is_none()) &kw("on") { None } / value:name() { Some(value) })
                kw("on") only:(kw("only"))? table:relation_name()
                pg_method:(value:(index_method()
                    / kw("using") name:(kw("brin") { "brin" } / kw("gin") { "gin" } / kw("gist") { "gist" }
                        / kw("spgist") { "spgist" } / kw("rtree") { "rtree" }) {
                        Node::new(Kind::PgIndexMethod, vec![]).text(name.into())
                    }) { value })?
                "(" _ columns:(index_column(true) ++ ("," _)) ")" _ include:index_include()? nnd:(enabled(kind==Some(1)) x:nulls_not_distinct() { x })?
                predicate:(kw("where") e:expr(0) { e })? {?
                Ok(ddl::Index {
                    kind:kind.unwrap_or(0) | (u64::from(nnd.unwrap_or(false)) << 3) | (u64::from(concurrent.is_some()) << 4) | (u64::from(only.is_some()) << 5), name:name.map(Node::relation).transpose()?, table:Some(Node::relation(table)?),
                    columns, include:include.unwrap_or_default(), method:pg_method, predicate, if_not_exists:absent.is_some(),
                }.into_node())
            }

        rule alter_ddl() -> Node
            = kw("aggregate") name:expression_name()
              input:aggregate_signature() kw("rename") kw("to") dest:ident() {?
                let mut args = vec![Node::relation(name)?, Node::name(dest)];
                args.extend(input);
                Ok(Node::new(Kind::PgSupportMove, args).text("aggregate".into()))
            }
            / kind:support_kind() name:relation_name()
              kw("set") kw("schema") ns:ident() {?
                Ok(Node::new(Kind::PgSupportMove, vec![Node::relation(name)?, Node::name(ns)]).text(kind))
            }
            / kw("trigger") name:ident() kw("on") table:relation_name()
                kw("rename") kw("to") dest:ident() {?
                Ok(Node::new(Kind::RenameTrigger, vec![Node::name(name), Node::relation(table)?, Node::name(dest)]))
            }
            / kw("sequence") exists:if_exists()? name:relation_name()
                options:(sequence_type() / sequence_owner() / sequence_option() / sequence_restart())+ {?
                    let mut args = vec![Node::relation(name)?];
                    args.extend(options);
                    Ok(Node::new(Kind::AlterSequence,args).value(exists.is_some().into()))
                }
            / kw("sequence")
                name:relation_name() kw("set") unlogged:(kw("logged") { false } / kw("unlogged") { true }) {?
                Ok(Node::new(Kind::AlterPersistence,vec![Node::relation(name)?]).value(unlogged.into()))
            }
            / kw("table") kw("only")? parent:relation_name()
                command:(kw("attach") kw("partition") child:relation_name() bound:pg_partition_bound() { (child,Some(bound),0) }
                    / kw("detach") kw("partition") child:relation_name()
                        mode:(kw("concurrently") { 1 } / kw("finalize") { 2 })? { (child,None,mode.unwrap_or(0)) }) {?
                let (child,bound,mode)=command;
                let mut nodes=vec![Node::relation(parent)?,Node::relation(child)?];
                nodes.extend(bound);
                Ok(Node::new(Kind::AlterPartitionMembership,nodes).value(mode))
            }
            / kw("table") name:relation_name()
                action:(kw("enable") { 1 } / kw("disable") { 0 } / kw("force") { 3 } / kw("no") kw("force") { 2 })
                kw("row") kw("level") kw("security") {?
                Ok(Node::new(Kind::RowSecurity, vec![Node::relation(name)?]).value(action))
            }
            / kw("operator") kw("family") name:relation_name() kw("using") method:ident()
                kw("add") members:(operator_member() ++ ("," _)) {?
                let mut args = vec![Node::relation(name)?, Node::name(method)];
                if members.iter().any(|m| m.children.len() < 3) { return Err("operator argument types"); }
                args.extend(members);
                Ok(Node::new(Kind::AddOperatorFamily, args))
            }
            / kw("operator") kw("family") name:relation_name() kw("using") method:ident()
                kw("drop") kw("operator") number:sequence_number() "(" _ left:data_type() "," _ right:data_type() ")" _ {?
                Ok(Node::new(Kind::DropFamilyOperator, vec![Node::relation(name)?, Node::name(method), left, right]).value(number))
            }
            / kw("operator")
                kind:(kw("class") {Kind::TransferOperatorClass} / kw("family") {Kind::TransferOperatorFamily})
                name:relation_name() kw("using") method:ident() kw("set") kw("schema") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?,Node::name(method),Node::name(dest)]))
            }
            / kw("operator") name:operator_name()
                "(" _ left:data_type() "," _ right:data_type() ")" _ kw("set") kw("schema") dest:ident() {
                Node::new(Kind::TransferOperator, vec![name,left,right,Node::name(dest)])
            }
            / kind:(kw("function") { "function" } / kw("procedure") { "procedure" } / kw("routine") { "routine" })
                target:pg_function_reference(Kind::AlterSqlFunction) pos:position!() action:(strict:function_strictness() { (u64::from(strict), None) }
                    / kw("set") kw("schema") dest:ident() { (2, Some(Node::name(dest))) }
                    / kw("owner") kw("to") dest:ident() { (3, Some(Node::name(dest))) }
                    / definer:trigger_security() { (4 + u64::from(definer), None) }
                    / kw("immutable") { (6, None) }
                    / kw("stable") { (7, None) }
                    / kw("volatile") { (8, None) }
                    / action:parameter_action() { (13, Some(action)) }
                    / kw("rename") kw("to") dest:ident() { (9, Some(Node::name(dest))) }
                    / kw("cost") value:number() { (10, Some(value)) }
                    / kw("leakproof") { (11, None) }
                    / kw("not") kw("leakproof") { (12, None) }) {?
                let mut target = target;
                target.children.extend(action.1);
                Ok(target.value(action.0).text(kind.into()).at(pos,pos))
            }
            / kw("type") name:relation_name()
                kw("add") kw("value") absent:if_not_exists()? label:string()
                place:(after:(kw("before") { false } / kw("after") { true }) neighbor:string() { (after, neighbor) })? {?
                let mut children = vec![Node::relation(name)?, label];
                let mut flags = u64::from(absent.is_some());
                if let Some((after, neighbor)) = place {
                    flags |= u64::from(after) << 1;
                    children.push(neighbor);
                }
                Ok(Node::new(Kind::AddEnumValue, children).value(flags))
            }
            / kw("type") name:relation_name()
                kw("rename") kw("value") old:string() kw("to") new:string() {?
                Ok(Node::new(Kind::RenameEnumValue, vec![Node::relation(name)?, old, new]))
            }
            / kind:(kw("type") { Kind::RenameType } / kw("domain") { Kind::RenameDomain })
                name:relation_name() kw("rename") kw("to") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?, Node::name(dest)]))
            }
            / kw("type") name:relation_name() kw("owner") kw("to") dest:ident() {?
                Ok(Node::new(Kind::TypeOwner, vec![Node::relation(name)?, Node::name(dest)]))
            }
            / kind:(kw("type") { Kind::MoveComposite } / kw("domain") { Kind::MoveDomain })
                name:relation_name() kw("set") kw("schema") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?, Node::name(dest)]))
            }
            / kw("domain") name:relation_name()
                change:(domain_add_check() / validate_constraint() / drop_constraint()
                    / kw("rename") kw("constraint") src:ident() kw("to") dest:ident() {
                        Node::new(Kind::RenameConstraint, vec![Node::name(src), Node::name(dest)])
                    }
                    / kw("set") kw("default") start:position!() expr:expr(0) end:position!() {
                        Node::new(Kind::ColumnDefault,vec![expr.at(start,end)])
                    }
                    / kw("drop") kw("default") { Node::new(Kind::ColumnDefault,vec![]) }
                    / kw("set") kw("not") kw("null") { Node::new(Kind::NotNull,vec![]) }
                    / kw("drop") kw("not") kw("null") { Node::new(Kind::Nullable,vec![]) }
                    / kw("add") name:(kw("constraint") n:ident() { n.text })? kw("not") kw("null") {
                        Node::new(Kind::NotNull,vec![]).text(name.unwrap_or_default())
                    }) {?
                Ok(Node::new(Kind::AlterDomain, vec![Node::relation(name)?, change]))
            }
            / kw("type") name:relation_name()
                actions:(composite_action() ++ ("," _)) {?
                let mut parts = vec![Node::relation(name)?];
                parts.extend(actions);
                Ok(Node::new(Kind::AlterComposite, parts))
            }
            / kw("view") name:relation_name() action:(
                kw("alter") kw("column")? col:ident()
                    value:(kw("set") kw("default") expr:expr(0) { expr } / kw("drop") kw("default") { Node::missing() }) {
                        (4, vec![Node::name(col),value])
                    }
                / kw("owner") kw("to") dest:ident() { (5,vec![Node::name(dest)]) }
                / options:pg_alter_options() { (3,vec![options]) }
                / kw("rename") kw("to") dest:ident() { (0,vec![Node::name(dest)]) }
                / kw("rename") kw("column")? src:ident() kw("to") dest:ident() { (1,vec![Node::name(src),Node::name(dest)]) }
                / kw("set") kw("schema") dest:ident() { (2,vec![Node::name(dest)]) }
            ) {?
                let mut children=vec![Node::relation(name)?];
                children.extend(action.1);
                Ok(Node::new(Kind::AlterView,children).value(action.0))
            }
            / kw("schema") name:ident() kw("owner") kw("to") dest:ident() {
                Node::new(Kind::PgSchemaOwner, vec![Node::name(name),Node::name(dest)])
            }
            / kw("schema") name:ident() kw("rename") kw("to") dest:ident() {
                Node::new(Kind::RenameSchema, vec![Node::name(name),Node::name(dest)])
            }
            / kw("database") name:ident() kw("rename") kw("to") dest:ident() {
                Node::new(Kind::PgDatabaseRename, vec![Node::name(name), Node::name(dest)])
            }
            / kw("database") name:ident() kw("with")?
                (kw("connection_limit") / kw("connection") kw("limit")) ("=" _)? sign:("-" _)? size:type_size() {?
                let n = size.text.as_str().parse::<i32>().map_err(|_| "connection limit")?;
                let limit = if sign.is_some() { -n } else { n };
                Ok(Node::new(Kind::PgDatabaseLimit, vec![Node::name(name)]).value(limit as u64))
            }
            / kw("database") name:ident() kw("owner") kw("to") role:pg_role_spec() {
                Node::new(Kind::PgDatabaseOwner, vec![Node::name(name), role])
            }
            / kw("index") present:if_exists()? parent:relation_name()
                kw("attach") kw("partition") child:relation_name() {?
                Ok(Node::new(Kind::AttachIndex, vec![Node::relation(parent)?, Node::relation(child)?])
                    .value(present.is_some().into()))
            }
            / kw("index") present:if_exists()? name:relation_name()
                actions:(kw("rename") kw("to") dest:ident() {?
                    Ok(vec![Node::new(Kind::TableRename, vec![Node::relation(vec![dest])?]).value(1)])
                } / fields:(pg_statistics(true) ++ ("," _)) { fields }) {?
                Ok(Node::new(Kind::AlterTable, vec![Node::relation(name)?, Node::list(Kind::AlterTableActions, actions),
                    Node::optional(present), Node::list(Kind::Hints, vec![])]))
            }
            / kw("table") present:if_exists()? only:(kw("only"))? name:relation_name()
              (enabled(only.is_none()) "*" _)? actions:(alter_action() ++ ("," _)) {?
                Ok(Node::new(Kind::AlterTable,vec![Node::relation(name)?,Node::list(Kind::AlterTableActions,actions.into_iter().filter(|value| value.kind!=Kind::Missing).collect()),Node::optional(present),Node::missing()]).value(only.is_some().into()))
            }

        rule drop_ddl() -> Node
            = kind:(support_kind()
                / kw("language") { "language".into() } / kw("collation") { "collation".into() }
                / kw("access") kw("method") { "access method".into() })
              optional:if_exists()? name:relation_name() behavior:drop_behavior() {?
                Ok(Node::new(Kind::PgSupportDrop, vec![Node::relation(name)?]).text(kind)
                    .value(behavior | (u64::from(optional.is_some()) << 2)))
            }
            / kw("rule") optional:if_exists()? name:ident() kw("on") view:relation_name() behavior:drop_behavior() {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?]).text(name.text)
                    .value((u64::from(optional.is_some()) << 1) | (behavior << 5)))
            }
            / kw("trigger") exists:if_exists()? name:ident()
                kw("on") table:relation_name() behavior:drop_behavior() {?
                let mut args = vec![Node::name(name),Node::relation(table)?];
                args.extend(exists);
                Ok(Node::new(Kind::DropStatementTrigger,args).value(behavior))
            }
            / kw("cast") exists:if_exists()?
                "(" _ source:data_type() kw("as") target:data_type() ")" _ behavior:drop_behavior() {
                let mut args = vec![source, target];
                args.extend(exists);
                Node::new(Kind::DropCast, args).value(behavior)
            }
            / kw("policy") name:ident() kw("on") table:relation_name() {?
                Ok(Node::new(Kind::DropPolicy, vec![Node::relation(table)?, Node::name(name)]))
            }
            / kw("operator") optional:if_exists()? name:operator_name()
                "(" _ left:(kw("none") { Node::missing() } / data_type())
                right:("," _ right:data_type() { right } / pos:position!() &")" { Node::missing().at(pos,pos) })
                ")" _ behavior:drop_behavior() {
                Node::new(Kind::DropOperator, vec![name,left,right]).value(behavior | (u64::from(optional.is_some()) << 2))
            }
            / kw("operator")
                kind:(kw("class") {Kind::DropOperatorClass} / kw("family") {Kind::DropOperatorFamily})
                exists:if_exists()? name:relation_name() kw("using") method:ident() behavior:drop_behavior() {?
                let mut args = vec![Node::relation(name)?, Node::name(method)];
                args.extend(exists);
                Ok(Node::new(kind,args).value(behavior))
            }
            / kind:(kw("function") { "function" }
                / kw("procedure") { "procedure" } / kw("routine") { "routine" }
                / kw("aggregate") { "aggregate" }) exists:if_exists()?
              targets:((enabled(kind == "aggregate") name:expression_name() input:aggregate_signature() {?
                    let mut args = Vec::new();
                    let mut variadic = false;
                    for arg in input {
                        if arg.as_text() == b"star" { continue; }
                        if variadic && arg.as_text() == b"ordered_variadic" { continue; }
                        variadic = arg.as_text() == b"variadic";
                        args.push(Node::new(Kind::FunctionArgument, vec![arg.children[0].copy_subtree()]));
                    }
                    Ok(Node::new(Kind::DropSqlFunction, vec![Node::relation(name)?, Node::new(Kind::ExprList,args)]))
                } / enabled(kind == "aggregate") name:expression_name() "(" _ args:(sql_argument(true) ++ ("," _)) ")" _ {?
                    Ok(Node::new(Kind::DropSqlFunction, vec![Node::relation(name)?, Node::new(Kind::ExprList,args)]))
                } / enabled(kind != "aggregate") routine:pg_function_reference(Kind::DropSqlFunction) {routine}) ++ ("," _)) behavior:drop_behavior() {
                let targets = targets.into_iter().map(|node| {
                    node.value(u64::from(exists.is_some())).text(kind.into())
                }).collect();
                Node::new(Kind::DropSqlFunction, targets).value(behavior)
            }
            / kind:(kw("type") { Kind::DropType } / kw("domain") { Kind::DropDomain })
                exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let targets = names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(kind, targets).value(behavior | u64::from(exists.is_some())))
            }
            / materialized:(kw("materialized"))? kw("view") exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let views=names.into_iter().map(Node::relation).collect::<Result<Vec<_>,_>>()?;
                Ok(Node::new(if materialized.is_some() { Kind::DropMaterializedView } else { Kind::DropView },vec![Node::missing(),Node::optional(exists),Node::new(Kind::ViewList,views)]).value(behavior))
            }
            / kind:(kw("foreign") kw("data") kw("wrapper") { Kind::DropForeignDataWrapper }
                / kw("server") { Kind::DropServer }) present:if_exists()? name:ident() behavior:drop_behavior() {
                Node::new(kind, vec![]).text(name.text).value(behavior | present.is_some() as u64)
            }
            / kw("extension") present:if_exists()? name:ident() behavior:drop_behavior() {
                Node::new(Kind::DropExtension, vec![]).text(name.text).value(behavior | present.is_some() as u64)
            }
            / kw("tablespace") present:if_exists()? name:ident() {
                Node::new(Kind::DropTablespace, vec![]).text(name.text).value(present.is_some() as u64)
            }
            / kind:(kw("index") { Kind::DropNamedIndex } / kw("sequence") { Kind::DropSequence })
                concurrent:(enabled(kind == Kind::DropNamedIndex) kw("concurrently"))?
                exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let targets=names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(kind, targets).value(exists.is_some() as u64 | behavior | (u64::from(concurrent.is_some()) << 2)))
            }
            / kw("schema") exists:if_exists()? names:(ident() ++ ("," _)) behavior:drop_behavior() {
                Node::new(Kind::DropSchema,names.into_iter().map(Node::name).collect()).value(exists.is_some() as u64 | behavior)
            }
            / kw("database") exists:if_exists()? name:ident()
              force:(kw("with")? "(" _ kw("force") ")" _)? {
                Node::new(Kind::DropDatabase, vec![Node::optional(exists), Node::name(name)]).value(force.is_some().into())
            }
            / foreign:kw("foreign")? kw("table") exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let tables=names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(Kind::DropTable, vec![Node::optional(exists), Node::new(Kind::TableList, tables)]).value(behavior | (u64::from(foreign.is_some()) << 2)))
            }

        rule comment_ddl() -> Node
            = kw("function")
                target:pg_function_reference(Kind::FunctionPrivilegeObject) kw("is")
                comment:(value:string() {Some(value)} / kw("null") {None}) {
                Node::new(Kind::CommentFunction, vec![target, Node::optional(comment)])
            }
            / kw("aggregate")
                name:expression_name() input:aggregate_signature() kw("is")
                comment:(value:string() {value} / kw("null") {Node::missing()}) {?
                    let mut args = vec![Node::relation(name)?, comment];
                    args.extend(input);
                    Ok(Node::new(Kind::PgAggregateComment, args).text("aggregate".into()))
                }
            / target:(kw("constraint") constraint:ident() kw("on") domain:(kw("domain") &relation_name() !kw("is"))? {
                        (if domain.is_some() { 5 } else { 3 }, Some(Node::name(constraint)))
                    }
                    / kw("sequence") { (4,None) }
                    / kw("domain") { (8,None) }
                    / kw("role") { (9,None) }
                    / kw("view") { (6,None) }
                    / kw("trigger") trigger:ident() kw("on") { (7, Some(Node::name(trigger))) }
                    / kw("index") { (2,None) } / kw("column") { (1,None) } / kw("table") { (0,None) })
                name:relation_name() kw("is") comment:(value:string() {Some(value)} / kw("null") {None}) {?
                let mut name = name;
                let attr = if target.0 == 1 { Some(Node::name(name.pop().ok_or("column name")?)) } else { target.1 };
                if name.is_empty() {return Err("relation name");}
                let mut nodes = vec![Node::relation(name)?];
                nodes.extend(attr);
                nodes.extend(comment);
                Ok(Node::new(Kind::CommentRelation,nodes).value(target.0))
            }

        rule isolation_level() -> Node = kw("isolation") kw("level") value:(kw("read") kw("uncommitted") { 0 }
                / kw("read") kw("committed") { 1 } / kw("repeatable") kw("read") { 2 } / kw("serializable") { 3 }) {
            Node::new(Kind::HiddenInt,vec![]).value(value)
        }
        rule transaction_option_separator()
            = ("," _)?
        rule pg_transaction_mode() -> (usize, Node)
            = access:read_access() {
                (0, Node::new(Kind::HiddenInt,vec![]).value(if access.kind==Kind::ReadOnly { 2 } else { 4 }))
            }
            / isolation:isolation_level() { (1, isolation) }
            / no:kw("not")? kw("deferrable") { (2, Node::new(Kind::HiddenInt,vec![]).value(u64::from(no.is_none()))) }
        rule transaction_characteristics() -> Node
            = options:(pg_transaction_mode() ++ transaction_option_separator()) {
                let mut modes = vec![Node::missing(), Node::missing(), Node::missing()];
                for (slot, value) in options { modes[slot] = value; }
                Node::new(Kind::TransactionCharacteristics, modes)
            }
        rule parameter_name() -> String
            = kw("time") kw("zone") { "timezone".into() }
            / kw("transaction") kw("isolation") kw("level") { "transaction_isolation".into() }
            / names:((name:qualified_ident() { name.text }) ++ ("." _)) { names.join(".") }
        rule parameter_values() -> Vec<Node>
            = kw("default") { vec![] }
            / kw("null") { vec![Node::new(Kind::Null, vec![])] }
            / values:((string() / n:syntax_text(<$([b'+'|b'-']? [b'0'..=b'9']+ ("." [b'0'..=b'9']+)?)>) _ {
                Node::new(Kind::String,vec![]).text(n.into())
            } / !kw("null") name:qualified_ident() { Node::name(name) }) ++ ("," _)) { values }
        rule parameter_assignment() -> Node
            = kw("time") kw("zone") values:parameter_values() { Node::new(Kind::SetParameter,values).text("timezone".into()) }
            / name:parameter_name() kw("from") kw("current") {
                Node::new(Kind::SetParameter,vec![Node::new(Kind::ParameterFromCurrent,vec![])]).text(name)
            }
            / name:parameter_name() ("=" _ / kw("to")) values:parameter_values() {
                Node::new(Kind::SetParameter,values).text(name)
            }
        rule parameter_action() -> Node
            = kw("reset") name:parameter_name() { Node::new(Kind::ResetParameter, vec![]).text(name) }
            / kw("set") value:parameter_assignment() { value }
        rule pg_cursor_count() -> i64
            = raw:sequence_number() {?
                i32::try_from(raw as i64).map(i64::from).map_err(|_| "integer")
            }
        rule pg_cursor_distance() -> i64
            = kw("all") { i64::MAX } / count:pg_cursor_count() { count }
        rule pg_cursor_direction() -> Node
            = kw("first") { Node::new(Kind::CursorAbsolute, vec![]).value(1) }
            / kw("last") { Node::new(Kind::CursorAbsolute, vec![]).value((-1i64) as u64) }
            / kw("absolute") count:pg_cursor_count() { Node::new(Kind::CursorAbsolute, vec![]).value(count as u64) }
            / kw("relative") count:pg_cursor_count() { Node::new(Kind::CursorRelative, vec![]).value(count as u64) }
            / count:(kw("next") { 1 } / kw("prior") { -1 }
                / kw("forward") n:pg_cursor_distance()? { n.unwrap_or(1) }
                / kw("backward") n:pg_cursor_distance()? { -n.unwrap_or(1) }
                / n:pg_cursor_distance() { n }
              ) { Node::new(Kind::CursorTraverse, vec![]).value(count as u64) }
        rule pg_cursor_command() -> Node
            = kind:(kw("fetch") { Kind::PgFetchCursor } / kw("move") { Kind::PgMoveCursor })
              dir:pg_cursor_direction()? (kw("from") / kw("in"))? name:ident() {
                match dir {
                    Some(direction) if direction.kind == Kind::CursorTraverse => {
                        let count = direction.value as i64;
                        let kind = match (kind, count < 0) {
                            (Kind::PgFetchCursor, true) => Kind::PgFetchBackward,
                            (Kind::PgMoveCursor, true) => Kind::PgMoveBackward,
                            _ => kind,
                        };
                        Node::new(kind, vec![]).text(name.text).value(count.unsigned_abs())
                    }
                    Some(direction) => Node::new(kind, vec![direction]).text(name.text).value(1),
                    None => Node::new(kind, vec![]).text(name.text).value(1),
                }
            }
            / kw("close") name:(kw("all") { String::new() } / n:ident() { n.text }) {
                Node::new(Kind::PgCloseCursor,vec![]).text(name)
            }
        rule pg_set_constraints() -> Node
            = kw("set") kw("constraints") targets:(
                kw("all") { vec![] }
                / names:((name:relation_name() {? Node::relation(name) }) ++ ("," _)) { names }
            ) deferred:(kw("deferred") { 1 } / kw("immediate") { 0 }) {
                Node::new(Kind::SetConstraints, targets).value(deferred)
            }
        rule pg_setting() -> Node
            = pg_set_constraints()
            / kw("set") kw("transaction") kw("snapshot") id:string() { id.with_kind(Kind::SetTransactionSnapshot) }
            / kw("discard") kind:(kw("plans") { Kind::DiscardPlans }
                / kw("sequences") { Kind::DiscardSequences }
                / (kw("temporary") / kw("temp")) { Kind::DiscardTemp }
                / kw("all") { Kind::DiscardAll }) { Node::new(kind, vec![]) }
            / kw("alter") target:(
                kw("database") db:ident() { (Node::name(db), Node::missing()) }
                / (kw("role") / kw("user")) role:qualified_ident() db:(kw("in") kw("database") db:ident() { Node::name(db) })? {
                    (Node::optional(db), Node::name(role))
                }
            ) action:parameter_action() {
                Node::new(Kind::AlterDefaults, vec![target.0,target.1,action])
            }
            / kw("set") kw("session") kw("characteristics") kw("as") kw("transaction") options:transaction_characteristics() {
                Node::new(Kind::SetTransaction,vec![Node::new(Kind::HiddenInt,vec![]).value(2),options])
            }
            / kw("show") name:parameter_name() { Node::new(Kind::ShowParameter, vec![]).text(name) }
            / kw("reset") name:parameter_name() { Node::new(Kind::ResetParameter, vec![]).text(name) }
            / kw("set") local:(kw("local") { true } / kw("session") { false })? action:parameter_assignment()
                // NULL and DEFAULT are complete parameter values. Do not
                // reinterpret a trailing comma as another assignment.
                &(enabled(action.children.is_empty() || matches!(action.children.as_slice(), [n] if n.kind == Kind::Null)) / ";" / ![_]) {
                if local == Some(true) { action.with_kind(Kind::SetLocalParameter) } else { action }
            }
        rule setting() -> Node
            = kw("set") kw("transaction") options:transaction_characteristics() {
                Node::new(Kind::SetTransaction,vec![Node::new(Kind::HiddenInt,vec![]),options])
            }
            / kw("set") kw("names") values:parameter_values() {
                Node::new(Kind::SetParameter, values).text("client_encoding".into())
            }
        rule config_value() -> Node = kw("default") { Node::new(Kind::Default,vec![]) }
            / string() / bool_null() / number()
            / start:position!() "-" _ value:number() {? Node::unary("-",value,start) }
        rule config_assignment() -> Node = name:ident() ("=" _ / kw("to"))
            value:(config_value() / ident:qualified_ident() { Node::new(Kind::String,vec![]).text(ident.text) })
            { Node::new(Kind::ConfigAction,vec![Node::name(name),value])
            }
        rule alter_system() -> Node = kw("alter") kw("system") value:(
            kw("reset") kw("all") { Node::new(Kind::ResetConfig,vec![Node::new(Kind::ConfigList,vec![])]) }
            / kw("reset") actions:((name:ident() { Node::new(Kind::ConfigAction,vec![Node::name(name)]) }) ++ ("," _)) {
                Node::new(Kind::ResetConfig,vec![Node::new(Kind::ConfigList,actions)])
            }
            / kw("set") actions:(config_assignment() ++ ("," _)) { Node::new(Kind::SetConfig,vec![Node::new(Kind::ConfigList,actions)]) }
        ) { value }
        rule privilege_name() -> &'static str
            = kw("create") { "create" }
            / kw("delete") { "delete" }
            / kw("insert") { "insert" }
            / kw("update") { "update" }
            / kw("select") { "select" }
            / kw("execute") { "execute" }
            / kw("references") { "references" }
            / kw("trigger") { "trigger" }
            / kw("usage") { "usage" }
        rule relation_lock_mode() -> crate::RelationLockMode
            = kw("access") kw("share") { crate::RelationLockMode::AccessShare }
            / kw("row") kw("share") { crate::RelationLockMode::RowShare }
            / kw("row") kw("exclusive") { crate::RelationLockMode::RowExclusive }
            / kw("share") kw("update") kw("exclusive") { crate::RelationLockMode::ShareUpdateExclusive }
            / kw("share") kw("row") kw("exclusive") { crate::RelationLockMode::ShareRowExclusive }
            / kw("share") { crate::RelationLockMode::Share }
            / kw("exclusive") { crate::RelationLockMode::Exclusive }
            / kw("access") kw("exclusive") { crate::RelationLockMode::AccessExclusive }
        rule inheritance_target() -> Node
            = only:kw("only")? name:relation_name() star:("*" _)? {?
                if only.is_some() && star.is_some() { return Err("conflicting inheritance options"); }
                Ok(Node::relation(name)?.value(u64::from(only.is_some())))
            }
        rule lock_tables() -> Node
            = kw("lock") kw("table")? targets:(inheritance_target() ++ ("," _))
                requested:(kw("in") lock:relation_lock_mode() kw("mode") { lock })?
                nowait:kw("nowait")? {
                let mode = requested.unwrap_or(crate::RelationLockMode::AccessExclusive);
                Node::new(Kind::LockRelation, targets).value((mode as u64) << 1 | u64::from(nowait.is_some()))
            }
        rule execute_named() -> Node
            = kw("execute") name:ident() args:("(" _ args:expr_list(0) ")" _ { args })? {
                Node::new(Kind::Execute,args.unwrap_or_default()).text(name.text).value(1).at(name.start,name.end)
            }
        rule prepared_statement() -> Node
            = kw("prepare") name:ident()
              types:("(" _ types:(data_type() ++ ("," _)) ")" _ { types })? kw("as")
              start:position!() query:(select_statement() / write_statement()) end:position!() {
                let mut children = types.unwrap_or_default();
                children.push(query);
                Node::new(Kind::Prepare, children).text(name.text).at(start,end)
            }
            / execute_named()
            / kw("deallocate") kw("prepare")? kw("all") { Node::new(Kind::Deallocate,vec![]) }
            / kw("deallocate") kw("prepare")? name:ident() { Node::new(Kind::Deallocate,vec![]).text(name.text) }
        rule vacuum_flag() -> (bool, bool)
            = full:(kw("full") { true } / (kw("analyze") / kw("analyse")) { false })
              value:((kw("true") / kw("on") / kw("yes") / "1" _) { true }
                / (kw("false") / kw("off") / kw("no") / "0" _) { false })?
              { (full, value.unwrap_or(true)) }
        rule pg_maintenance() -> Node
            = options:(
                (kw("analyze") / kw("analyse")) { (false, true, false) }
                / kw("vacuum") "(" _ flags:(vacuum_flag() ++ ("," _)) ")" _ {
                    let mut options = (true, false, false);
                    for (full, value) in flags {
                        if full { options.2 = value; } else { options.1 = value; }
                    }
                    options
                }
                / kw("vacuum") full:kw("full")? analyze:(kw("analyze") / kw("analyse"))? {
                    (true, analyze.is_some(), full.is_some())
                }
            ) table:relation_name()? columns:("(" _ fields:(ident() ++ ("," _)) ")" _ { fields })? {?
                if columns.is_some() && (!options.1 || table.is_none()) { return Err("ANALYZE table"); }
                let mut children = vec![Node::optional(table.map(Node::relation).transpose()?)];
                children.extend(columns.unwrap_or_default().into_iter().map(Node::name));
                Ok(Node::new(Kind::PgMaintenance, children).value(u64::from(options.0) | (u64::from(options.1) << 1) | (u64::from(options.2) << 2)))
            }
        pub rule expression() -> Node = _ value:expr(0) { value }
        rule explain_boolean() -> bool
            = (kw("off") / kw("false") / "0" _) { false }
            / (kw("on") / kw("true") / "1" _)? { true }
        rule explain_option() -> (ExplainSetting, bool)
            = name:(kw("analyze") { ExplainSetting::Analyze }
                / kw("verbose") { ExplainSetting::Verbose }
                / kw("timing") { ExplainSetting::Timing }
                / kw("summary") { ExplainSetting::Summary }
                / kw("costs") { ExplainSetting::Costs }
                / kw("buffers") { ExplainSetting::Buffers })
                on:explain_boolean() { (name,on) }
            / kw("format") json:(kw("json") { true } / kw("text") { false })
                { (ExplainSetting::Json,json) }
        rule explain_creation() -> Node
            = kw("explain") options:(
                kw("analyze") { vec![(ExplainSetting::Analyze, true)] }
                / "(" _ options:(explain_option() ++ ("," _)) ")" _ { options }
            )? creation:(select_statement() / ddl()) {?
                if creation.kind != Kind::CreateTable {
                    return Err("CREATE TABLE AS or SELECT INTO");
                }
                let format = ExplainSetting::format(options.unwrap_or_default());
                Ok(Node::new(Kind::ExplainCreateAs, vec![format, creation]))
            }
        rule explain() -> Node
            = kw("explain") execution:execute_named() {
                Node::new(Kind::Explain, vec![ExplainSetting::format(vec![]), execution])
            }
            / kw("explain") format:("(" _ options:(explain_option() ++ ("," _)) ")" _
                    { ExplainSetting::format(options) })?
            value:(select(0) / write_statement()
                / enabled(format.as_ref().and_then(Node::pg_explain_format).is_some()) command:(execute_named() / pg_declare_cursor()) { command }) {
                let mut children=vec![];
                children.extend(format);
                children.push(value);
                Node::new(Kind::Explain,children)
        }
        rule copy_word() -> Node
            = start:position!() name:word_text() end:position!() _ {
                Node::new(Kind::String, vec![]).text(name.to_ascii_lowercase()).at(start, end)
            }
        rule copy_list() -> Vec<Node>
            = "*" _ { vec![Node::new(Kind::Star, vec![])] }
            / names:((name:ident() { Node::name(name) }) ++ ("," _)) { names }
        rule copy_option() -> Node
            = name:copy_word() values:(
                "(" _ list:copy_list() ")" _ { list }
                / "*" _ { vec![Node::new(Kind::Star, vec![])] }
                / "-" _ n:number() { vec![Node::new(Kind::Number, vec![]).text(format!("-{}", String::from_utf8_lossy(n.as_text())))] }
                / v:(string() / number() / copy_word()) { vec![v] }
            )? {
                Node::new(Kind::PgCopyOption, values.unwrap_or_default()).bytes(name.as_text().to_vec()).at(name.start, name.end)
            }
        rule copy_binary_option() -> Node
            = start:position!() kw("binary") end:position!() {
                Node::new(Kind::PgCopyOption, vec![Node::new(Kind::String, vec![]).text("binary".into())])
                    .text("format".into()).at(start,end)
            }
        rule copy_legacy_option() -> Node
            = copy_binary_option()
            / start:position!() fmt:(kw("csv") { "csv" } / kw("json") { "json" }) end:position!() {
                Node::new(Kind::PgCopyOption, vec![Node::new(Kind::String, vec![]).text(fmt.into())]).text("format".into()).at(start,end)
            }
            / start:position!() key:(kw("header") { "header" } / kw("freeze") { "freeze" }) end:position!() {
                Node::new(Kind::PgCopyOption, vec![]).text(key.into()).at(start,end)
            }
            / start:position!() key:(kw("delimiter") { "delimiter" } / kw("null") { "null" }
                / kw("quote") { "quote" } / kw("escape") { "escape" } / kw("encoding") { "encoding" })
              kw("as")? value:string() end:position!() {
                Node::new(Kind::PgCopyOption, vec![value]).text(key.into()).at(start,end)
            }
            / start:position!() kw("force") key:(kw("quote") { "force_quote" } / kw("not") kw("null") { "force_not_null" })
              list:copy_list() end:position!() {
                Node::new(Kind::PgCopyOption, list).text(key.into()).at(start,end)
            }
        rule pg_copy_options() -> Node
            = kw("with")? options:("(" _ list:(copy_option() ++ ("," _)) ")" _ { list } / copy_legacy_option()*) {
                Node::new(Kind::PgCopyOptions, options)
            }

        // FROM or TO determines the protocol direction for either spelling.
        rule pg_copy_stream() = kw("stdin") / kw("stdout")
        rule pg_copy_output() -> Option<Node>
            = kw("to") target:(pg_copy_stream() { None } / path:string() { Some(path) }) { target }

        rule pg_copy() -> Node
            = kw("copy") "(" _ query:(select_statement() / write_statement()) ")" _
              file:pg_copy_output() options:pg_copy_options() {
                Node::new(Kind::PgCopyQuery, vec![query, Node::optional(file), options])
            }
            / kw("copy") binary:copy_binary_option()? table:relation_name()
            columns:("(" _ names:((name:ident() { Node::name(name) }) ++ ("," _)) ")" _ { names })?
            source:(kw("from") file:(pg_copy_stream() { None } / path:string() { Some(path) }) { (Kind::PgCopyFrom, file) }
                / file:pg_copy_output() { (Kind::PgCopyTo, file) })
            options:pg_copy_options()
            filter:(start:position!() kw("where") condition:expr(0) end:position!() {
                Node::new(Kind::Where, vec![condition]).at(start, end)
            })? {?
                let mut options = options;
                if let Some(binary) = binary { options.children.insert(0, binary); }
                let mut children = vec![Node::relation(table)?, Node::optional(source.1), Node::optional(filter), options];
                children.extend(columns.unwrap_or_default());
                Ok(Node::new(source.0, children))
            }

        rule publication_member() -> Node
            = kw("tables") kw("in") kw("schema") name:ident() {
                Node::name(name).with_kind(Kind::PgPublicationSchema)
            }
            / kw("table") name:relation_name() columns:("(" _ cols:(ident() ++ ("," _)) ")" _ {cols})? {?
                let mut args = vec![Node::relation(name)?];
                args.extend(columns.unwrap_or_default().into_iter().map(Node::name));
                Ok(Node::new(Kind::PgPublicationTable, args))
            }

        rule statistics_object() -> Node
            = name:relation_name() {? Node::relation(name) }

        rule pg_extended_statistics() -> Node = command:(
            kw("create") kw("statistics") absent:if_not_exists()?
                name:(!kw("on") obj:statistics_object() { obj })?
                kinds:("(" _ list:(ident() ++ ("," _)) ")" _ { list })?
                kw("on") items:(expr(0) ++ ("," _)) kw("from") table:statistics_object() {
                let kinds = kinds.unwrap_or_default().into_iter().map(Node::name).collect();
                let mut args = vec![table, Node::optional(name), Node::new(Kind::PgStatisticsKinds, kinds)];
                args.extend(items);
                Node::new(Kind::PgCreateStatistics, args).value(absent.is_some().into())
            }
            / kw("drop") kw("statistics") present:if_exists()? names:(statistics_object() ++ ("," _)) mode:drop_behavior() {
                Node::new(Kind::PgDropStatistics, names).value(mode | u64::from(present.is_some()))
            }
            / kw("comment") kw("on") kw("statistics") name:statistics_object()
                kw("is") comment:(value:string() {Some(value)} / kw("null") {None}) {
                Node::new(Kind::PgCommentStatistics, vec![name, Node::optional(comment)])
            }
            / kw("alter") kw("statistics") name:statistics_object()
                kw("set") kw("statistics") target:(kw("default") { u64::MAX } / sequence_number()) {
                Node::new(Kind::PgAlterStatistics, vec![name]).value(target)
            }
        ) { command }

        rule pg_publication() -> Node = command:(
            kw("create") kw("publication") name:ident()
                spec:(kw("for") members:(kw("all") flag:(kw("tables") { 1 } / kw("sequences") { 2 }) { (flag, vec![]) }
                    / members:(publication_member() ++ ("," _)) { (0, members) }) { members })?
                options:(kw("with") "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ { items })? {
                    let (flags, mut members) = spec.unwrap_or_default();
                    members.extend(options.unwrap_or_default());
                    Node::new(Kind::PgCreatePublication, members).text(name.text).value(flags)
                }
            / kw("drop") kw("publication") present:if_exists()? names:(ident() ++ ("," _)) {
                Node::new(Kind::PgDropPublication, names.into_iter().map(Node::name).collect()).value(present.is_some().into())
            }
        ) { command }

        rule pg_privilege_action() -> (Kind, bool)
            = kw("grant") { (Kind::PgGrant, false) }
            / kw("revoke") opt:(kw("grant") kw("option") kw("for"))? { (Kind::PgRevoke, opt.is_some()) }

        rule pg_grant_columns() -> Vec<Node>
            = "(" _ names:pg_role_names() ")" _ { names }

        rule pg_privilege_modes() -> Node
            = rights:(kw("all") kw("privileges")? cols:pg_grant_columns()? { vec![Node::new(Kind::Privilege, cols.unwrap_or_default()).text("all".into())] }
                / modes:((right:(kw("truncate") { "truncate" } / kw("maintain") { "maintain" }
                    / kw("temporary") { "temporary" } / kw("temp") { "temporary" }
                    / kw("connect") { "connect" } / privilege_name()) cols:pg_grant_columns()?
                    { Node::new(Kind::Privilege, cols.unwrap_or_default()).text(right.into()) }) ++ ("," _)) { modes })
              { Node::new(Kind::Privileges, rights) }

        rule pg_grantees(op: (Kind, bool), allow_grantor: bool) -> (Node, Node)
            = (enabled(op.0 == Kind::PgGrant) kw("to") / enabled(op.0 == Kind::PgRevoke) kw("from"))
            roles:((kw("group") name:ident() { Node::name(name) } / pg_role_spec()) ++ ("," _))
            option:(enabled(op.0 == Kind::PgGrant) kw("with") kw("grant") kw("option"))?
            by:(enabled(allow_grantor) role:pg_grantor() { role })?
            behavior:(enabled(op.0 == Kind::PgRevoke) value:drop_behavior() { value })? {
                let users = Node::new(Kind::Users, roles).value(u64::from(op.1 || option.is_some()) | behavior.unwrap_or(0));
                (users, by.unwrap_or_else(Node::missing))
            }

        rule pg_relation_privileges() -> Node =
            op:pg_privilege_action() rights:pg_privilege_modes() kw("on")
            targets:(kind:(kw("function") { "function" } / kw("routine") { "routine" } / kw("procedure") { "procedure" })
                names:(pg_function_reference(Kind::FunctionPrivilegeObject) ++ ("," _)) {
                Node::new(Kind::TableList, names).text(kind.into())
            } / kw("all") kind:(kw("tables") { "tables" } / kw("sequences") { "sequences" })
                kw("in") kw("schema") names:pg_role_names() {
                Node::new(Kind::TableList, names).text(kind.into())
            } / kw("all") kind:(kw("functions") { "functions" } / kw("routines") { "routines" }
                / kw("procedures") { "procedures" }) kw("in") kw("schema") names:pg_role_names() {
                Node::new(Kind::TableList, names).text(kind.into())
            } / kw("large") kw("object") ids:((id:digit_text() !cont() _ {
                Node::new(Kind::Ident, vec![]).text(id.into())
            }) ++ ("," _)) {
                Node::new(Kind::TableList, ids).text("large object".into())
            } / kind:(kw("schema") { "schema" } / kw("database") { "database" }
                / kw("language") { "language" }) names:pg_role_names() {
                Node::new(Kind::TableList, names).text(kind.into())
            } / kind:(kw("sequence") { "sequence" } / kw("table") { "table" }
                / kw("type") { "type" } / kw("domain") { "domain" })?
                names:((name:relation_name() {? Node::relation(name) }) ++ ("," _)) {
                Node::new(Kind::TableList, names).text(kind.unwrap_or("table").into())
            })
            users:pg_grantees(op, true) {
                Node::new(op.0, vec![rights, targets, users.0, users.1])
            }

        rule pg_default_options() -> Node
            = kw("for") (kw("role") / kw("user")) roles:(pg_role_spec() ++ ("," _)) { Node::new(Kind::Roles, roles) }
            / kw("in") kw("schema") names:pg_role_names() { Node::new(Kind::TableList, names) }

        rule pg_default_privileges() -> Node =
            kw("alter") kw("default") kw("privileges") options:pg_default_options()*
            op:pg_privilege_action() rights:pg_privilege_modes() kw("on")
            kind:(kw("tables") { "table" } / kw("sequences") { "sequence" }
                / (kw("functions") / kw("routines")) { "function" }
                / kw("types") { "type" } / kw("schemas") { "schema" }
                / kw("large") kw("objects") { "large object" })
            users:pg_grantees(op, false) {
                let targets = Node::new(Kind::PgDefaultPrivileges, options).text(kind.into());
                Node::new(op.0, vec![rights, targets, users.0, users.1])
            }

        rule pg_role_names() -> Vec<Node>
            = names:((name:ident() { Node::name(name) }) ++ ("," _)) { names }

        rule pg_member_option() -> &'static str
            = kw("admin") { "admin" } / kw("inherit") { "inherit" } / kw("set") { "set" }

        rule pg_role_spec() -> Node =
              (kw("current_user") / kw("current_role")) { Node::new(Kind::CurrentUser, vec![]) }
            / kw("session_user") { Node::new(Kind::PgSetAuthorization, vec![]) }
            / name:ident() { Node::name(name) }

        rule pg_grantor() -> Node = kw("granted") kw("by") role:pg_role_spec() { role }

        rule pg_role_membership() -> Node = change:(
              kw("grant") roles:pg_role_names() kw("to") members:pg_role_names()
              opts:(kw("with") items:((key:pg_member_option()
                  value:(kw("option") { true } / kw("true") { true } / kw("false") { false }) {
                      Node::new(Kind::Privilege,vec![]).text(key.into()).value(value.into())
                  }) ++ ("," _)) { items })? by:pg_grantor()? {
                  Node::new(Kind::PgGrantMembers, vec![Node::new(Kind::Roles, roles),
                      Node::new(Kind::Users, members), Node::new(Kind::Privileges, opts.unwrap_or_default()),
                      by.unwrap_or_else(Node::missing)])
              }
            / kw("revoke") opt:(key:pg_member_option() kw("option") kw("for") {
                  Node::new(Kind::Privilege,vec![]).text(key.into())
              })? roles:pg_role_names() kw("from") members:pg_role_names()
              by:pg_grantor()? behavior:drop_behavior() {
                  Node::new(Kind::PgRevokeMembers, vec![Node::new(Kind::Roles, roles),
                      Node::new(Kind::Users, members), Node::new(Kind::Privileges, opt.into_iter().collect()),
                      by.unwrap_or_else(Node::missing)]).value(behavior)
              }
            / kw("alter") kw("group") role:ident()
              kind:(kw("add") { Kind::PgGrantMembers } / kw("drop") { Kind::PgRevokeMembers })
              kw("user") members:pg_role_names() {
                  Node::new(kind, vec![Node::new(Kind::Roles, vec![Node::name(role)]),
                      Node::new(Kind::Users, members), Node::new(Kind::Privileges, vec![]), Node::missing()]).value(1)
              }
        ) { change }

        rule pg_role_attribute() -> Node
            = pair:(kw("login") { ("login", true) } / kw("nologin") { ("login", false) }
                / kw("inherit") { ("inherit", true) } / kw("noinherit") { ("inherit", false) }
                / kw("superuser") { ("superuser", true) } / kw("nosuperuser") { ("superuser", false) }
                / kw("createrole") { ("createrole", true) } / kw("nocreaterole") { ("createrole", false) }
                / kw("createdb") { ("createdb", true) } / kw("nocreatedb") { ("createdb", false) }
                / kw("replication") { ("replication", true) } / kw("noreplication") { ("replication", false) }
                / kw("bypassrls") { ("bypassrls", true) } / kw("nobypassrls") { ("bypassrls", false) }) {
                Node::new(Kind::Privilege,vec![]).text(pair.0.into()).value(pair.1.into())
            }

            / kw("connection") kw("limit") sign:("-" _)? size:type_size() {?
                let n = size.text.as_str().parse::<i32>().map_err(|_| "connection limit")?;
                let limit = if sign.is_some() { -n } else { n };
                Ok(Node::new(Kind::Privilege, vec![]).text("connection limit".into()).value(limit as u64))
            }
            / kw("encrypted")? kw("password") value:(kw("null") { None } / value:string() { Some(value) }) {
                Node::new(Kind::Password, value.into_iter().collect())
            }

        rule pg_role_initial() -> Node
            = kw("sysid") type_size() { Node::new(Kind::Privilege, vec![]).text("sysid".into()) }
            / kind:(kw("admin") { Kind::Roles } / (kw("user") / kw("role")) { Kind::Users }
                / kw("in") (kw("role") / kw("group")) { Kind::ListedRoles })
              names:pg_role_names() { Node::new(kind, names) }

        rule pg_role() -> Node = command:(
            kw("create") kind:((kw("role") / kw("group")) { Kind::PgCreateRole } / kw("user") { Kind::PgCreateUser })
                name:ident() opts:(kw("with")? opts:(pg_role_attribute() / pg_role_initial())+ { opts })? {
                    Node::new(kind, opts.unwrap_or_default()).text(name.text)
                }
            / kw("alter") (kw("role") / kw("user")) name:ident() kw("rename") kw("to") dest:ident() {
                Node::new(Kind::PgRenameRole, vec![Node::name(name),Node::name(dest)])
            }
            / kw("alter") (kw("role") / kw("user")) name:ident() kw("with")?
                opts:pg_role_attribute()+ {
                Node::new(Kind::PgAlterRole, opts).text(name.text)
            }
            / kw("drop") kw("owned") kw("by") roles:(pg_role_spec() ++ ("," _)) behavior:drop_behavior() {
                  Node::new(Kind::PgDropOwned, roles).value(behavior)
              }
            / kw("reassign") kw("owned") kw("by") roles:(pg_role_spec() ++ ("," _)) kw("to") target:pg_role_spec() {
                  Node::new(Kind::PgReassignOwned, vec![Node::new(Kind::Roles, roles), target])
              }
            / kw("drop") (kw("role") / kw("user") / kw("group")) present:if_exists()? names:pg_role_names() {
                Node::new(if present.is_some() { Kind::PgDropRoleIfExists } else { Kind::PgDropRole }, names)
            }
            / action:(kw("set") local:kw("local")? { (false, local.is_some()) } / kw("reset") { (true, false) })
                kind:(kw("session")? kw("role") { Kind::PgSetRole } / kw("session") kw("authorization") { Kind::PgSetAuthorization })
                (enabled(!action.0 && kind == Kind::PgSetRole) (kw("to") / "=" _))?
                role:(enabled(action.0) { Node::missing() }
                    / kw("default") { Node::missing() }
                    / enabled(kind == Kind::PgSetRole) kw("none") { Node::missing() }
                    / name:ident() { Node::name(name) } / string()) { role.with_kind(kind).value(action.1 as u64) }
        ) { command }

        rule pg_declare_cursor() -> Node
            = kw("declare") name:ident() binary:kw("binary")? kw("insensitive")?
              scroll:(kw("scroll") { 1 } / kw("no") kw("scroll") { 2 })?
              kw("cursor") hold:(kw("with") kw("hold") { true } / kw("without") kw("hold") { false })?
              kw("for") select:select(0) {
                Node::new(Kind::PgDeclareCursor, vec![select]).text(name.text)
                    .value(scroll.unwrap_or(0)
                        | if binary.is_some() { Node::CURSOR_BINARY } else { 0 }
                        | if hold == Some(true) { Node::CURSOR_HOLD } else { 0 })
            }
        rule pg_cursor() -> Node
            = pg_declare_cursor() / command:pg_cursor_command() { command }
        rule routine_command() -> RoutineCommand
            = kw("declare") ident() kw("cursor") kw("with") kw("hold") kw("for") select(0) {
                RoutineCommand::HoldCursor
            }
            / statement:$(sql_statement()) { RoutineCommand::Sql(statement.to_vec()) }
        pub rule routine_commands() -> Vec<RoutineCommand>
            = _ commands:(routine_command() ++ (";" _)) (";" _)? { commands }
        rule sql_statement() -> Node
            = pg_cursor() / select_statement() / pg_copy() / pg_extended_statistics() / pg_publication()
            / pg_role() / pg_default_privileges() / pg_relation_privileges() / pg_role_membership()
            / write_statement() / transaction() / ddl() / explain_creation() / explain()
            / pg_setting() / setting() / alter_system() / prepared_statement() / pg_maintenance() / lock_tables()
        rule statement() -> Node = _ value:sql_statement() { value }
        #[no_eof]
        pub rule statement_end() -> usize = (statement() / _) (";" / ![_]) end:position!() { end }
        pub rule query() -> Node = value:(
                value:statement() (";" _)* { value }
                / text:$(_ (";" _)*) { Node::new(Kind::EmptyQuery,vec![]).value(u64::from(text.iter().any(|byte| !byte.is_ascii_whitespace() && *byte!=b';'))) }
            ) { value }
    }
}
