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

use crate::{access, ddl, load_data, select_into, lex::{decode_string as decode, reserved}, node::*, SqlMode};
use std::borrow::Cow;
use crate::budget::Budget;
use crate::diagnostic::Diagnostics;

fn identifier(text: &str, mode: SqlMode) -> String {
    if mode.postgres { text.to_ascii_lowercase() } else { text.to_owned() }
}

pub enum RoutineCommand {
    Sql(Vec<u8>),
    HoldCursor,
}

/// Parse the complete quoted body. Delimiters in literals and nested
/// statements are consumed by the same grammar as top-level SQL.
pub fn routine_commands(source: &[u8], bounds: crate::StackBounds) -> Option<Vec<RoutineCommand>> {
    let mode = SqlMode { postgres: true, ansi_quotes: true, no_backslash_escapes: true, ..SqlMode::default() };
    sql::routine_commands(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

use crate::block::*;

const RAISE_OPTION: &str = "unrecognized RAISE statement option";
const CURSOR_FROM: &str = "expected FROM or IN";
const RAISE_ASSIGNMENT: &str = r#"syntax error, expected "=""#;

pub fn block_returning(source: &[u8], bounds: crate::StackBounds) -> Option<&[u8]> {
    let mode = SqlMode {
        postgres: true, ansi_quotes: true, no_backslash_escapes: true,
        pipes_as_concat: true, ..SqlMode::default()
    };
    sql::returning_all(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

pub fn anonymous_block(source: &[u8], bounds: crate::StackBounds) -> Result<Block, crate::ParseFailure> {
    let mode = SqlMode {
        postgres: true, ansi_quotes: true, no_backslash_escapes: true,
        pipes_as_concat: true, ..SqlMode::default()
    };
    let budget = Budget::new(bounds);
    let diagnostics = Diagnostics::default();
    sql::anonymous_block(source, mode, true, &budget, &diagnostics)
        .map_err(|error| {
            if let Some(offset) = budget.failure() {
                return crate::ParseFailure::at(crate::ParseErrorKind::StackLimit, "stack depth limit exceeded", crate::Span { start: offset, end: offset });
            }
            let detail = error.expected.tokens()
                .find(|token| matches!(*token, RAISE_OPTION | RAISE_ASSIGNMENT | CURSOR_FROM))
                .unwrap_or("syntax error");
            let mut diagnostic = crate::ParseFailure::syntax(source, mode, error, &diagnostics);
            diagnostic.diagnostic.detail = detail.into();
            diagnostic
        })
}

/// A single local composite, initialized by independent field assignments.
pub struct RecordBody {
    pub schema: Option<String>,
    pub ty: String,
    pub fields: Vec<(String, Node)>,
}

pub fn record_body(source: &[u8], bounds: crate::StackBounds) -> Option<RecordBody> {
    let mode = SqlMode { postgres: true, ansi_quotes: true, no_backslash_escapes: true, ..SqlMode::default() };
    sql::record_body(source, mode, true, &Budget::new(bounds), &Diagnostics::default()).ok()
}

pub fn postgres_object_name(text: &str) -> Option<(Option<String>, String)> {
    let mode = SqlMode { postgres: true, ansi_quotes: true, ..SqlMode::default() };
    sql::object_name(text.as_bytes(), mode, false, &Budget::lexical_scan(), &Diagnostics::default()).ok()
}

pub(crate) struct ExecutableComment {
    pub start: usize,
    content: usize,
    close: usize,
    pub end: usize,
}

impl ExecutableComment {
    pub(crate) fn is_complete(&self) -> bool {
        self.close < self.end
    }
}

pub(crate) struct ExpandedSql<'sql> {
    pub text: Cow<'sql, [u8]>,
    pub comments: Vec<ExecutableComment>,
}

pub(crate) fn executable_sql<'sql>(
    sql: &'sql [u8],
    mode: SqlMode,
    execute: bool,
) -> Result<Cow<'sql, [u8]>, peg::error::ParseError<usize>> {
    executable_sql_with_comments(sql, mode, execute).map(|expanded| expanded.text)
}

pub(crate) fn executable_sql_with_comments<'sql>(
    sql: &'sql [u8],
    mode: SqlMode,
    execute: bool,
) -> Result<ExpandedSql<'sql>, peg::error::ParseError<usize>> {
    if mode.postgres || !sql.windows(3).any(|bytes| bytes == b"/*!") {
        return Ok(ExpandedSql { text: Cow::Borrowed(sql), comments: Vec::new() });
    }
    let spans = sql::executable_comments(sql, mode, false, &Budget::lexical_scan(), &Diagnostics::default())?;
    if spans.is_empty() {
        return Ok(ExpandedSql { text: Cow::Borrowed(sql), comments: spans });
    }
    let mut bytes = sql.to_vec();
    for &ExecutableComment { start, content, close, end } in &spans {
        if execute {
            bytes[start..content].fill(b' ');
            bytes[close..end].fill(b' ');
        } else {
            bytes[start + 2..close].fill(b' ');
        }
    }
    Ok(ExpandedSql { text: Cow::Owned(bytes), comments: spans })
}

fn reserved_in_routine(word: &str) -> bool {
    [
        "select", "from", "by", "limit", "desc", "on", "using", "index",
        "or", "not", "in", "is", "null", "exists", "insert", "replace",
        "update", "delete", "set", "into", "default", "create", "drop", "table",
        "database", "unique", "commit", "rollback", "case", "when", "then", "else",
        "for", "lock", "with",
        "alter", "analyze", "before", "bigint", "binary", "binlog", "blob", "cache", "call",
        "change", "char", "character", "charset", "checksum", "collate", "condition", "continue",
        "current_user", "cursor", "deallocate", "dec", "decimal", "declare", "describe",
        "deterministic", "do", "double", "each", "elseif", "errors", "execute", "exit", "explain",
        "fetch", "float", "float4", "float8", "flush", "get", "grant", "if", "inout", "int",
        "int1", "int2", "int3", "int4", "int8", "integer", "iterate", "kill", "leave", "load",
        "logs", "long", "longblob", "longtext", "loop", "master", "mediumblob", "mediumint",
        "mediumtext", "middleint", "modifies", "numeric", "optimize", "out", "precision",
        "prepare", "privileges", "procedure", "query", "read", "reads", "real", "release",
        "rename", "repeat", "reset", "resignal", "return", "revoke", "savepoint", "show", "signal",
        "slave", "smallint", "sql", "sqlexception", "sqlstate", "sqlwarning", "start", "stop",
        "tables", "temporary", "tinyblob", "tinyint", "tinytext", "trigger", "truncate",
        "unsigned", "until", "varbinary", "varchar", "varcharacter", "varying", "view", "warnings",
        "while", "zerofill",
    ]
    .iter()
    .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

fn keyword_function(word: &str) -> bool {
    ["current_timestamp", "localtime", "localtimestamp", "current_date", "current_time",
        "current_user", "utc_timestamp", "utc_date", "utc_time"]
        .iter().any(|name| word.eq_ignore_ascii_case(name))
}

fn chain(first: Node, rest: Vec<(String, Node)>) -> Result<Node, &'static str> {
    rest.into_iter()
        .try_fold(first, |left, (op, right)| Node::binary(op, left, right))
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
    Compare(String, Node),
    Like(bool, Node, Option<Node>),
    SoundsLike(Node),
    Between(bool, Node, Node),
    In(bool, Node, usize),
    Member(Node, usize),
    ArrayMember(Node, usize),
    ArrayComparison(String, bool, Node, usize),
    Is(bool, Node),
    Distinct(bool, Node),
}

impl Tail {
    fn apply(self, value: Node) -> Result<Node, &'static str> {
        let start=value.start;
        match self {
            Tail::Compare(op, right) => Node::binary(op, value, right),
            Tail::Distinct(negated, right) => {
                let equal = Node::binary("<=>".into(), value, right)?;
                if negated { Ok(equal) } else { Node::unary("not", equal, start) }
            }
            Tail::SoundsLike(right) => {
                let soundex=|value:Node| {
                    let (start,end)=(value.start,value.end);
                    Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("soundex".into()),vec![value]).expression(start,end)
                };
                Node::binary("=".into(),soundex(value)?,soundex(right)?)
            },
            Tail::Like(negated,right,escape) => {
                let end=escape.as_ref().map_or(right.end,|value| value.end);
                let mut children=vec![value,right];
                if let Some(mut escape)=escape {
                    if escape.kind==Kind::String && escape.text.is_empty() { escape.text="\\".into(); }
                    children.push(escape);
                }
                Node::binary_operands(if negated { "not like" } else { "like" }.into(),children).expression(start,end)
            },
            Tail::Between(negated, low, high) => { let end=high.end; Node::new(Kind::Between, vec![value, low, high]).value(u64::from(negated)).expression(start, end) },
            Tail::In(negated, right, end) => Node::new(Kind::In, vec![value, right]).value(u64::from(negated)).expression(start, end),
            Tail::Member(right,end) => Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("JSON_MEMBER_OF".into()),vec![value,right]).expression(start,end),
            Tail::ArrayComparison(symbol, all, right, end) =>
                Node::callable(Kind::ArrayComparison, vec![value, right])
                    .text(symbol.into()).value(all.into()).expression(start, end),
            Tail::ArrayMember(right,end) => Node::callable(Kind::ArrayMembership,vec![value,right]).expression(start,end),
            Tail::Is(negated, test) => { let end=test.end; Node::new(Kind::Is, vec![value, test]).value(u64::from(negated)).expression(start, end) },
        }
    }
}

peg::parser! {
    pub grammar sql(mode: SqlMode, pl: bool, budget: &Budget, diagnostics: &Diagnostics) for [u8] {
        rule opaque_comment_token()
            = "'" ("''" / enabled(!mode.no_backslash_escapes) "\\" [_] / !"'" [_])* "'"
            / "\"" ("\"\"" / enabled(!mode.ansi_quotes && !mode.no_backslash_escapes) "\\" [_] / !"\"" [_])* "\""
            / "`" ("``" / !"`" [_])* "`"
            / "/*" !"!" (!"*/" [_])* "*/"
            / line_comment()
        rule executable_comment_start() -> (usize,usize)
            = start:position!() "/*!" ([b'0'..=b'9']*<5>)? content:position!() { (start,content) }
        pub rule executable_comments() -> Vec<ExecutableComment> = spans:(
                outer:executable_comment_start()
                nested:(opaque_comment_token() { None }
                    / marker:executable_comment_start() {
                        Some(ExecutableComment { start:marker.0,content:marker.1,close:marker.1,end:marker.1 })
                    }
                    / !"*/" [_] { None })* close:position!() "*/" end:position!() {
                    let mut spans=vec![ExecutableComment { start:outer.0,content:outer.1,close,end }];
                    spans.extend(nested.into_iter().flatten());
                    spans
                }
                / opaque_comment_token() { vec![] }
                / ((![b'\''|b'"'|b'`'|b'/'|b'-'|b'#'] [_])+ / !"/*!" [_]) { vec![] }
            )* { spans.into_iter().flatten().collect() }
        rule syntax_text(value: rule<&'input [u8]>) -> &'input str
            = bytes:value() {? std::str::from_utf8(bytes).map_err(|_| "UTF-8 syntax text") }
        rule space() = [b' ' | b'\t' | b'\r' | b'\n' | b'\x0b' | b'\x0c']
        rule line_comment() = ("--" &(space() / ![_]) / "#" enabled(!mode.postgres)) (!"\n" [_])*
        rule block_comment() = "/*" (enabled(mode.postgres) / !"!") (!"*/" [_])* "*/"
        rule _() = quiet!{(space() / block_comment() / line_comment())*}
        rule hint_gap() = quiet!{(space() / !"/*+" block_comment())*}
        rule cont() = [b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'\x80'..=b'\xff']
        rule pg_literal_start() = ("$" / [b'e'|b'E'] "'") enabled(mode.postgres)
        rule word() = !pg_literal_start() [b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | b'\x80'..=b'\xff'] cont()*
        rule keyword(word: &'static str) -> ()
            = quiet!{#{|input: &[u8], pos| {
                if input.get(pos..pos+word.len()).is_some_and(|text| text.eq_ignore_ascii_case(word.as_bytes())) {
                    peg::RuleResult::Matched(pos+word.len(), ())
                } else { peg::RuleResult::Failed }
            }} !cont() !("." cont())} / expected!(word)
        rule kw(word: &'static str) -> () = keyword(word) _
        rule distinct_keyword() = kw("distinct") / kw("distinctrow") / kw("unique")
        rule hint_slot() -> Option<Vec<Node>> = hint_gap() value:hints()? !"/*+" _ { value }
        rule unterminated_token() -> &'static str
            = "/*" (!"*/" [_])* ![_] { "unterminated block comment" }
            / "'" ("''" / enabled(!mode.no_backslash_escapes) "\\" [_] / !"'" [_])* ![_] { "unterminated string literal" }
            / "\"" ("\"\"" / enabled(!mode.ansi_quotes && !mode.no_backslash_escapes) "\\" [_] / !"\"" [_])* ![_] {
                if mode.ansi_quotes { "unterminated quoted identifier" } else { "unterminated string literal" }
            }
            / "`" ("``" / !"`" [_])* ![_] { "unterminated quoted identifier" }
        rule quoted_hex_token() = [b'x'|b'X'] "'" (!"'" [_])* "'"
        rule quoted_bit_diagnostic() -> &'static str
            = [b'b'|b'B'] "'" text:$((!"'" [_])*) "'" {
                if text.iter().all(|byte| matches!(byte,b'0'|b'1')) { "" }
                else { "invalid binary literal" }
            }
        pub rule object_name() -> (Option<String>, String)
            = _ schema:(schema:qualified_ident() "." _ { schema.text })? name:qualified_ident()
                { (schema, name.text) }
        pub rule diagnostic_token(offset: usize) -> (crate::Span, &'static str) = tokens:(space()* span:(
            value:(temporal_literal() / number()) { (crate::Span { start:value.start,end:value.end },"") }
            / start:position!() detail:(quoted_hex_token() { "" } / quoted_bit_diagnostic() / unterminated_token()) end:position!() {
                (crate::Span { start,end },detail)
            }
            / start:position!() (pg_string() {} / opaque_comment_token() / cont()+ ("." (cont()+ / opaque_comment_token()))*
                / "<=>" / "<=" / ">=" / "<>" / "!=" / ":=" / "<<" / ">>" / "||" / "&&" / [_]) end:position!() {
                    (crate::Span { start,end },"")
                }) { span })* space()* end:position!() {
                tokens.into_iter().find(|(span,detail)| offset<span.end || !detail.is_empty() && span.start<=offset)
                    .unwrap_or((crate::Span { start:end,end },""))
            }
        rule depth(level: usize)
            = offset:position!() {?
                budget.checkpoint(offset)?;
                if level < MAX_DEPTH { Ok(()) } else { Err("SQL nesting below 1024 levels") }
            }
        rule enabled(value: bool) = quiet!{ {? if value { Ok(()) } else { Err("SQL mode") } } }
        rule reserved_word() = text:syntax_text(<$(word())>) {? if reserved(text, mode.postgres) && !(mode.postgres && (text.eq_ignore_ascii_case("return") || text.eq_ignore_ascii_case("sqlstate"))) { Ok(()) } else { Err("reserved keyword") } }
        rule ident() -> Name
            = quiet!{ start:position!() text:syntax_text(<$("`" ("``" / !"`" [_])* "`")>) end:position!() _
                { Name { text: text[1..text.len()-1].replace("``", "`"), quoted: true, start, end } }
            / enabled(mode.ansi_quotes) start:position!() text:syntax_text(<$("\"" ("\"\"" / !"\"" [_])* "\"")>) end:position!() _
                { Name { text: text[1..text.len()-1].replace("\"\"", "\""), quoted: true, start, end } }
            / !reserved_word() start:position!() text:syntax_text(<$(word())>) end:position!() _
                { Name { text: identifier(text,mode), quoted: false, start, end } }
            / !(number() / binary_literal() / ("0X" hex_digit()+ / "0B" [b'0'|b'1']+) !cont())
                start:position!() text:syntax_text(<$([b'0'..=b'9']+ word())>) end:position!() _
                { Name { text: identifier(text,mode), quoted: false, start, end } }
            } / expected!("identifier")
        rule name_keyword() -> Name
            = &reserved_word() !(kw("all") / kw("distinct") / kw("from") / kw("select")
                / kw("straight_join") / kw("unique") / kw("when") / kw("both") / kw("leading") / kw("trailing")
                / kw("high_priority") / kw("sql_big_result") / kw("sql_small_result") / kw("sql_calc_found_rows"))
                start:position!() text:syntax_text(<$(word())>) end:position!() _
                { Name { text: identifier(text,mode), quoted: false, start, end } }
        rule dotted_ident() -> Name = ident() / name_keyword()
        rule qualified_ident() -> Name = ident()
            / !pg_literal_start() start:position!() text:syntax_text(<$(cont()+)>) end:position!() _
            { Name { text: identifier(text,mode), quoted: false, start, end } }
        rule qualified_name() -> Vec<Name>
            = &quiet!{(cont()+ / ident()) _ "."} !([b'0'..=b'9']+ _ ".")
                first:qualified_ident() dot:position!() "." _ rest:(qualified_ident() ++ ("." _)) end:position!() {?
            if pl && mode.postgres && !first.quoted && type_func_name_keyword(&first.text) {
                return Err(diagnostics.record("column identifier",crate::Span {start:dot,end:dot+1},end));
            }
            let mut parts=vec![first];parts.extend(rest);Ok(parts)
        }
        rule name() -> Vec<Name>
            = qualified_name() / first:ident() !(enabled(pl && mode.postgres) "." _ qualified_ident()) { vec![first] }
        rule column_name() -> Vec<Name>
            = "." _ first:qualified_ident() "." _ last:qualified_ident() { vec![first,last] }
            / name()
        rule relation_name() -> Vec<Name>
            = "." ![b'0'..=b'9'] _ !(kw("true") / kw("false") / kw("null")) name:dotted_ident() { vec![name] }
            / name()
        rule expression_name() -> Vec<Name>
            = column_name()
            / quiet!{ name:name_keyword() enabled(keyword_function(&name.text)) { vec![name] } }
            / enabled(!mode.postgres) start:position!() name:syntax_text(<$(word())>) end:position!() _ &"("
                enabled(["int2","int4","int8","float4","float8","numeric","varchar"].iter().any(|s|name.eq_ignore_ascii_case(s)))
                { vec![Name { text: name.into(), quoted:false, start, end }] }
            / start:position!() name:(kw("database") { "database" } / kw("schema") { "schema" }
                / kw("replace") { "replace" } / kw("insert") { "insert" }
                / kw("left") { "left" } / kw("right") { "right" } / kw("mod") { "mod" } / kw("if") { "if" } / kw("repeat") { "repeat" }) &"("
                { vec![Name { text: name.into(), quoted: false, start, end: start + name.len() }] }
        rule implicit_alias_keyword() = kw("except") / kw("intersect") / kw("minus") / kw("window") / enabled(mode.postgres) (kw("offset") / kw("returning") / kw("into"))
        rule alias() -> Name = (kw("as") / !implicit_alias_keyword()) value:ident() { value }
        rule table_alias() -> Name = !(kw("full") kw("outer")? kw("join") / (kw("use") / kw("force") / kw("ignore"))) value:alias() { value }
        rule number() -> Node
            = enabled(mode.postgres) start:position!() "0" value:(
                [b'x'|b'X'] digits:$(("_"? hex_digit())+) { (16, digits) }
                / [b'b'|b'B'] digits:$(("_"? [b'0'|b'1'])+) { (2, digits) }
                / [b'o'|b'O'] digits:$(("_"? [b'0'..=b'7'])+) { (8, digits) }
            ) !cont() end:position!() _ {?
                Node::radix_integer(value.0, value.1, start, end)
            }
            / start:position!() text:syntax_text(<$(
                [b'0'..=b'9']+ (
                    "." !(enabled(mode.postgres) ".") [b'0'..=b'9']* ([b'e' | b'E'] [b'+' | b'-']? [b'0'..=b'9']+)?
                    / [b'e' | b'E'] ([b'+' | b'-'] [b'0'..=b'9']+ / [b'0'..=b'9']+ !cont())
                    / !cont()
                )
                / "." [b'0'..=b'9']+ ([b'e' | b'E'] [b'+' | b'-']? [b'0'..=b'9']+)?
            )>) end:position!() _
                {? Node::number(text, start, end) }
        rule string_segment(quote: rule<()>) -> &'input [u8]
            = text:$(quote() (quote() quote() / enabled(!mode.no_backslash_escapes) "\\" [_]
                / !(quote() / enabled(!mode.no_backslash_escapes) "\\") [_])* quote()) { text }
        rule string_gap() = [b' '|b'\t'|b'\n'|b'\r'|b'\x0c']+ / "--" [b'\n'|b'\r']
        rule string_token(quote: rule<()>) -> Node
            = start:position!() parts:(string_segment(&quote) ++ string_gap()) end:position!() _ {?
                let mut text=decode(parts[0],mode.no_backslash_escapes);
                let children=if parts.len()>1 { vec![Node::new(Kind::StringColumnName,vec![]).bytes(text.clone())] } else { vec![] };
                for part in &parts[1..] { text.extend_from_slice(&decode(part,mode.no_backslash_escapes)); }
                Node::new(Kind::String,children).bytes(text).expression(start,end)
            }
        rule pg_string() -> Cow<'input, [u8]> = #{|input: &'input [u8], pos| {
            match crate::lex::postgres::string(&input[pos..], mode) {
                Ok(Some(token)) => peg::RuleResult::Matched(pos + token.len, token.text),
                _ => peg::RuleResult::Failed,
            }
        }}
        rule string() -> Node = quiet!{
            start:position!() text:pg_string() end:position!() _ {?
                Node::new(Kind::String, vec![]).bytes(text.into_owned()).expression(start, end)
            }
            / string_token(<"'">)
            / enabled(!mode.ansi_quotes) value:string_token(<"\"">) { value }} / expected!("string literal")
        rule string_expression() -> Node
            = charset_literal()
            / &("n'" / "N'") start:position!() [b'n'|b'N'] value:string_token(<"'">) {
                let end=value.end;value.with_kind(Kind::NationalString).at(start,end)
            }
            / first:string() rest:(enabled(!mode.postgres) part:string() { part })* {?
            if rest.is_empty() { Ok(first) }
            else {
                let (start,end)=(first.start,rest.last().unwrap().end);
                let mut args=vec![first];args.extend(rest);
                Node::named_call(Kind::StringConcat,Node::new(Kind::Ident,vec![]).text("concat".into()),args).expression(start,end)
            }
        }
        rule null_literal() -> Node
            = start:position!() kw("null") {? Node::new(Kind::Null, vec![]).expression(start, start+4) }
            / start:position!() "\\N" end:position!() _ {? Node::new(Kind::Null, vec![]).expression(start,end) }
        rule boolean_literal() -> Node
            = start:position!() kw("true") {? Node::new(Kind::Bool, vec![]).value(1).expression(start, start+4) }
            / start:position!() kw("false") {? Node::new(Kind::Bool, vec![]).value(0).expression(start, start+5) }
        rule bool_null() -> Node = null_literal() / boolean_literal()
        rule signed_literal() -> Node
            = start:position!() op:syntax_text(<$([b'+' | b'-'])>) _ value:number() {? Node::unary(op,value,start) }
            / temporal_literal() / binary_literal() / number() / string_expression() / bool_null()
        rule temporal_kind() -> Kind = keyword("date") { Kind::DateLiteral }
            / keyword("time") { Kind::TimeLiteral } / keyword("timestamp") { Kind::TimestampLiteral }
        rule temporal_literal() -> Node = start:position!() kind:temporal_kind() _
            text:("'" text:$([^b'\'']*) "'" { text } / "\"" text:$([^b'"']*) "\"" { text }) end:position!() _ {?
                Node::new(kind,vec![]).bytes(text.to_vec()).expression(start,end)
            }
        rule parameter() -> Node
            = start:position!() "?" end:position!() _ {? Node::new(Kind::Parameter, vec![]).expression(start, end) }
            / start:position!() "$" digits:syntax_text(<$([b'0'..=b'9']+)>) (!cont() / enabled(mode.postgres) &"$") end:position!() _ {?
                let slot = digits.parse::<u16>().ok().filter(|slot| *slot > 0).ok_or("valid parameter number")?;
                Node::new(Kind::Parameter, vec![]).text(format!("${slot}").into()).value(u64::from(slot - 1)).expression(start, end)
            }
            / start:position!() text:syntax_text(<$(":" ([b'0'..=b'9']+ !cont()
                / word() ("." word())?))>) end:position!() _ {?
                if let Some((name,_))=text[1..].split_once('.') {
                    if !name.eq_ignore_ascii_case("new") && !name.eq_ignore_ascii_case("old") { return Err("NEW or OLD row binding"); }
                }
                Node::new(Kind::Parameter, vec![]).text(text.into()).expression(start, end)
            }
        rule hex_digit() = [b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F']
        rule binary_literal() -> Node
            = start:position!() [b'x'|b'X'] "'" text:syntax_text(<$(enabled(mode.postgres) hex_digit()* / (hex_digit() hex_digit())*)>) "'" end:position!() _ {?
                Node::new(Kind::HexString,vec![]).text(text.into()).expression(start,end)
            }
            / enabled(!mode.postgres) start:position!() "0x" text:syntax_text(<$(hex_digit()+)>) !cont() end:position!() _ {?
                Node::new(Kind::HexString,vec![]).text(text.into()).expression(start,end)
            }
            / start:position!() text:([b'b'|b'B'] "'" text:syntax_text(<$([b'0'|b'1']*)>) "'" { text }
                / enabled(!mode.postgres) "0b" text:syntax_text(<$([b'0'|b'1']+)>) !cont() { text }) end:position!() _ {?
                Node::new(Kind::BitString,vec![]).text(text.into()).expression(start,end)
            }
        rule scope() -> u64 = quiet!{ value:syntax_text(<$(word())>) _ {?
            if value.eq_ignore_ascii_case("global") { Ok(1) }
            else if value.eq_ignore_ascii_case("session") || value.eq_ignore_ascii_case("local") { Ok(2) }
            else { Err("variable scope") }
        }} / expected!("GLOBAL, SESSION or LOCAL")
        rule system_variable() -> Node = start:position!() "@@" scope:(value:scope() "." _ { value })? name:ident() {
            let end=name.end;
            Node::new(Kind::SystemVariable, vec![]).text(name.text).value(scope.unwrap_or(0)).at(start,end)
        }
        rule quoted_variable(quote: rule<()>) -> (String,usize)
            = text:syntax_text(<$(quote() (quote() quote() / !quote() (cont() / "." / "/" / "%" / "'" / "\"" / "`"))* quote())>)
                end:position!() _ {? String::from_utf8(decode(text.as_bytes(),true)).map(|text| (text,end)).map_err(|_| "UTF-8 variable name") }
        rule user_variable() -> Node = quiet!{start:position!() "@" !"@" name:(
                quoted_variable(<"'">) / quoted_variable(<"\"">) / quoted_variable(<"`">)
                / text:syntax_text(<$((cont() / ".")+)>) end:position!() { (text.into(),end) }
                / end:position!() ![b'\''|b'"'|b'`'] { (String::new(),end) }
            ) _ {
                Node::new(Kind::UserVariable,vec![]).text(name.0).at(start,name.1)
        }} / expected!("user variable")
        rule atom(level: usize) -> Node
            = temporal_literal() / binary_literal() / number() / string_expression() / bool_null() / parameter()
            / enabled(mode.postgres) start:position!() &(ident() [b'\'']) target:pg_cast_type() value:string() {?
                let end=value.end;
                let name=Node::new(Kind::Ident,vec![]).text("cast".into()).at(start,start);
                Node::named_call(Kind::Cast,name,vec![value,target]).expression(start,end)
            }
            / depth(level) start:position!() "{" _
                !(temporal_kind() (space()+ / "--" [b'\n'|b'\r'])? [b'\''|b'"'])
                action:ident() operand:expr(level+1) "}" end:position!() _ {?
                Node::odbc_escape(&action.text,operand,start,end)
            }
            / depth(level) value:collection_expression(level+1) { value }
            / depth(level) value:date_function(level+1) { value }
            / depth(level) value:string_function(level+1) { value }
            / depth(level) value:json_function(level+1) { value }
            / depth(level) start:position!() value:(kw("cast") "(" _ value:expr(level+1) kw("as") target:(cast_type() / pg_cast_type()) array:kw("array")? ignore:kw("ignore")? { (value,target,ignore.is_some(),array.is_some()) }
                / kw("convert") "(" _ value:expr(level+1) "," _ target:cast_type() { (value,target,false,false) }) ")" end:position!() _ failure:position!() {?
                let result=Node::named_call(Kind::Cast,Node::new(Kind::Ident,vec![]).text("cast".into()).at(start,start+4),vec![value.0,value.1])
                    .value(u64::from(value.2) | (u64::from(value.3) << 1)).expression(start,end);
                result.map_err(|message| diagnostics.record(message,crate::Span { start,end },failure))
            }
            / depth(level) start:position!() kw("case") operand:expr(level+1)?
                branches:(kw("when") condition:expr(level+1) kw("then") value:expr(level+1)
                    { Node::new(Kind::When, vec![condition,value]) })+
                default:(kw("else") value:expr(level+1) { value })? end:position!() kw("end") {?
                    Node::new(Kind::Case, vec![Node::optional(operand),Node::new(Kind::WhenList,branches),
                        default.unwrap_or_else(|| Node::new(Kind::DefaultNull,vec![]))]).expression(start,end+3)
                }
            / depth(level) start:position!() function:(kw("default") { (Kind::DefaultValue,"default") }
                / kw("values") { (Kind::Function,"values") }) "(" _ value:column() ")" end:position!() _ {?
                Node::named_call(function.0,Node::new(Kind::Ident,vec![]).text(function.1.into()),vec![value]).expression(start,end)
            }
            / system_variable()
            / depth(level) value:user_variable() assigned:(":=" _ value:expr(level+1) { value })? {?
                let (start,end)=(value.start,assigned.as_ref().map_or(value.end,|value| value.end));
                match assigned {
                    Some(assigned) => Node::new(Kind::UserAssignment,vec![value.with_kind(Kind::UserVariableTarget),assigned]),
                    None => Node::new(Kind::GetUserVariable,vec![value]),
                }.expression(start,end)
            }
            / enabled(mode.postgres) depth(level) start:position!() kw("array") body:pg_array_body(level) {
                let mut body = body;
                body.start = start;
                body
            }
            / enabled(mode.postgres) depth(level) start:position!() kw("array") "(" _ query:select(level+1) ")" end:position!() _
                {? Node::callable(Kind::ArrayLiteral,vec![query]).expression(start,end) }
            / depth(level) start:position!() "(" _ query:select(level+1) ")" end:position!() _
                {? query.expression(start, end) }
            / depth(level) start:position!() "(" _ first:expr(level+1) rest:("," _ values:expr_list(level+1) { values })? ")" end:position!() _ {?
                match rest {
                    None => Node::new(Kind::Parenthesized,vec![first]).expression(start,end),
                    Some(rest) => { let mut values=vec![first]; values.extend(rest); Node::new(Kind::ExprList,values).expression(start,end) }
                }
            }
            / depth(level) value:fulltext_search(level+1) { value }
            / depth(level) start:position!() kw("row") "(" _ values:(expr(level+1) ** ("," _)) ")" end:position!() _ {?
                if !mode.postgres && values.len() < 2 { return Err("row values"); }
                Node::new(Kind::ExprList,values).expression(start,end)
            }
            / depth(level) start:position!() kw("exists") "(" _ query:select(level+1) ")" end:position!() _
                {? Node::new(Kind::Exists, vec![query]).expression(start, end) }
            / depth(level) start:position!() enabled(!mode.postgres) function:window_value(level+1) kw("over") window:window(level+1) {?
                let end=window.end;
                Node::new(Kind::WindowFunction,vec![function,window]).expression(start,end)
            }
            / depth(level) start:position!() listagg:(kw("group_concat") { false } / kw("listagg") { true }) "(" _
                modifier:(distinct_keyword() { Node::new(Kind::Distinct,vec![]) })?
                arguments:expr_list(level+1) order:(kw("order") kw("by") values:(order_item(level+1) ++ ("," _)) { values })?
                separator:(kw("separator") value:string() { Node::new(Kind::Separator,vec![value]) })? ")" close:position!() _
                enabled(!mode.postgres || order.is_some() || separator.is_some())
                window:(kw("over") value:window(level+1) { value })? !(enabled(window.is_none()) kw("over")) {?
                    let end=window.as_ref().map_or(close,|value| value.end);
                    if listagg && window.is_none() { return Err("OVER clause for LISTAGG"); }
                    let mut value=Node::callable(Kind::GroupConcat,arguments);
                    value.children.extend(modifier);
                    if let Some(order)=order { value.children.push(Node::new(Kind::Order,order)); }
                    value.children.extend(separator);
                    match window { Some(window) => Node::new(Kind::WindowFunction,vec![value,window]),None => value }.expression(start,end)
                }
            / depth(level) start:position!() names:name() column_end:position!() op:syntax_text(<$("->>" / "->")>) _ path:string_expression() {?
                let end=path.end;
                let value=Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("JSON_EXTRACT".into()),vec![Node::column(names,false,start,column_end)?,path]);
                let value=if op=="->>" { Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("JSON_UNQUOTE".into()),vec![value]) } else { value };
                value.expression(start,end)
            }
            / depth(level) start:position!() "." _ names:expression_name() {?
                if names.len()!=2 { return Err("table and column name"); }
                let end=names[1].end;Node::column(names,false,start,end)
            }
            / depth(level) start:position!() !([b'x'|b'X'] "'") parts:expression_name() tail:("." _ "*" end:position!() _ { (None, end) }
                / enabled(parts.len()!=1 || parts[0].quoted || !(mode.postgres && parts[0].text == "substring")
                    && (mode.postgres || !["array_agg","group_concat","listagg"].iter().any(|name| parts[0].text.eq_ignore_ascii_case(name)))
                    && (mode.postgres || !parts[0].text.eq_ignore_ascii_case("point"))
                    && !["row","match","score","json_query","json_value","trim","position","weight_string","char","character","array","map",
                    "array_map","array_filter","array_first","array_sortby","vector_distance","vector_similarity","get_format","cast","convert",
                    "date_add","date_sub","adddate","subdate","timestampadd","timestampdiff","extract"]
                    .iter().any(|name| parts[0].text.eq_ignore_ascii_case(name)))
                    &"(" valid_function(parts.as_slice(),start)
                    "(" _ modifier:(distinct_keyword() { Kind::Distinct } / kw("all") { Kind::All })?
                    args:(enabled(if mode.postgres { modifier.is_none() } else {
                            parts.len()==1 && !parts[0].quoted && parts[0].text.eq_ignore_ascii_case("count")
                                && modifier!=Some(Kind::Distinct)
                        }) value:star() { vec![value] }
                        / values:(function_argument(level+1) ++ ("," _))? { values.unwrap_or_default() }) ")" close:position!() _
                    window:(kw("over") value:window(level+1) { value })? followed_by_over:(&kw("over") { true } / { false })
                    { let end=window.as_ref().map_or(close,|value| value.end); (Some((modifier, args,window,followed_by_over)), end) })? failure:position!()
                {? let name_end=parts.last().unwrap().end; match tail {
                    None => {
                        let end=parts.last().unwrap().end;
                        let keyword_function=parts.len()==1 && !parts[0].quoted && keyword_function(&parts[0].text);
                        if keyword_function { Node::call(parts,None,vec![],None,false,start,end) }
                        else { Node::column(parts,false,start,end) }
                    },
                    Some((None, end)) => Node::column(parts, true, start, end),
                    Some((Some((modifier, arguments, window, followed_by_over)), end)) =>
                        (if mode.postgres && !(parts.len() == 1 && !parts[0].quoted &&
                            matches!(parts[0].text.as_str(), "now" | "current_timestamp" | "localtimestamp")) {
                            if window.is_none() && followed_by_over { Err("OVER clause") }
                            else { Node::named_function(parts, modifier, arguments, window, start, end) }
                        } else {
                            Node::call(parts, modifier, arguments, window, followed_by_over, start, end)
                        }).map_err(|message| diagnostics.record(message,crate::Span { start,end:name_end },failure)),
                } }
            / enabled(pl) depth(level) start:position!() text:syntax_text(<$(keyword("force") / keyword("cascade"))>) end:position!() _ {?
                Node::column(vec![Name { text:text.to_owned(),quoted:false,start,end }],false,start,end)
            }
        rule valid_function(parts: &[Name], start: usize) = failure:position!() {?
            if parts.len()!=1 || parts[0].quoted || (valid_function_name(&parts[0].text)
                && (mode.postgres || !parts[0].text.eq_ignore_ascii_case("unnest"))) { Ok(()) }
            else { Err(diagnostics.record("invalid function name",crate::Span { start,end:parts[0].end },failure)) }
        }
        rule star() -> Node = start:position!() "*" end:position!() _ {? Node::new(Kind::Star, vec![]).expression(start, end) }
        rule function_argument(level: usize) -> Node
            = enabled(mode.postgres) kw("variadic") value:expr(level) &")" {
                Node::new(Kind::Variadic, vec![value])
            }
            / value:expr(level)
            alias:(enabled(!value.is_wildcard()) kw("as")? label:(name:ident() { Node::name(name) } / string()) { label })? {
                match alias {
                    Some(alias) => { let (start,end)=(value.start,alias.end); Node::new(Kind::AliasedArgument,vec![value,alias]).at(start,end) },
                    None => value,
                }
            }
        rule lambda(level: usize) -> Node = parameters:(name:ident() { vec![name] }
                / "(" _ names:(ident() ++ ("," _)) ")" _ { names }) "->" _ value:expr(level) {
                Node::new(Kind::Lambda,vec![Node::new(Kind::ExprList,parameters.into_iter().map(Node::name).collect()),value])
            }
        rule vector_metric() -> Node = value:(kw("cosine") { 0 } / kw("dot") { 1 } / kw("euclidean") { 2 } / kw("manhattan") { 3 }) {
            Node::new(Kind::HiddenInt,vec![]).value(value)
        }
        rule collection_expression(level: usize) -> Node = start:position!() value:(
                "[" _ args:expr_list(level) "]" { Node::callable(Kind::ArrayLiteral,args) }
                / kind:(kw("array") { Kind::ArrayLiteral } / kw("map") { Kind::MapLiteral })
                    "(" _ args:expr_list(level) ")" { Node::callable(kind,args) }
                / kw("array_agg") "(" _ distinct:(distinct_keyword() { true })? value:expr(level)
                    order:(kw("order") kw("by") keys:(order_item(level) ++ ("," _)) { keys })? ")"
                    enabled(!mode.postgres || order.is_some()) {
                    let mut result = if mode.postgres {
                        Node::named_call(Kind::Function, Node::new(Kind::Ident, vec![]).text("array_agg".into()), vec![value])
                    } else {
                        Node::callable(Kind::ArrayAgg, vec![value])
                    };
                    if distinct.is_some() { result.children.push(Node::new(Kind::Distinct,vec![])); }
                    if let Some(keys)=order { result.children.push(Node::new(Kind::Order,keys)); }
                    result
                }
                / kind:(kw("array_map") { Kind::ArrayMap } / kw("array_filter") { Kind::ArrayFilter }
                    / kw("array_first") { Kind::ArrayFirst } / kw("array_sortby") { Kind::ArraySortBy })
                    "(" _ function:lambda(level) "," _ args:expr_list(level) ")" {
                    let mut result=Node::callable(kind,args);result.children.push(function);result
                }
                / kind:(kw("vector_distance") { Kind::VectorDistance } / kw("vector_similarity") { Kind::VectorSimilarity })
                    "(" _ left:expr(level) "," _ right:expr(level) metric:("," _ value:vector_metric() { value })? ")" {
                    let mut result=Node::callable(kind,vec![left,right]);result.children.extend(metric);result
                }
                / enabled(!mode.postgres) kw("point") "(" _ x:expr(level) "," _ y:expr(level) ")" { Node::callable(Kind::Point,vec![x,y]) }
            ) end:position!() _ {? value.expression(start,end) }
        rule charset_literal() -> Node = start:position!() charset:((kw("_utf8") / kw("_utf8mb4") / kw("_utf8mb3")) { "utf8mb4" } / kw("_binary") { "binary" })
            value:(string() / binary_literal()) {
                let end=value.end;
                Node::new(Kind::CharsetLiteral,vec![Node::new(Kind::Charset,vec![]).text(charset.into()),value]).at(start,end)
            }
        rule trim_arguments(level: usize) -> Vec<Node>
            = direction:(kw("both") { 0 } / kw("leading") { 1 } / kw("trailing") { 2 })
                remove:expr(level)? kw("from") value:expr(level) {
                    let mut args=vec![Node::new(Kind::DefaultInt,vec![]).value(direction)];
                    args.extend(remove);args.push(value);args
                }
            / first:expr(level) rest:(kw("from") value:expr(level) { value })? {
                match rest { Some(value) => vec![Node::new(Kind::DefaultInt,vec![]),first,value],None => vec![first] }
            }
        rule json_query_response() -> Node
            = kw("error") { Node::new(Kind::HiddenInt,vec![]) }
            / start:position!() kw("null") { Node::new(Kind::NullClause,vec![]).value(1).at(start,start+4) }
        rule json_query_responses() -> Vec<Node> = clauses:((value:(json_query_response()
                    / kw("empty") kind:(kw("array") { 3 } / kw("object") { 4 })? { Node::new(Kind::HiddenInt,vec![]).value(kind.unwrap_or(2)) })
                kw("on") slot:(kw("error") { 0 } / kw("empty") { 1 }) { (slot,value) })*)
            mismatch:(value:(json_query_response() / kw("dot") { Node::new(Kind::HiddenInt,vec![]).value(3) }) kw("on") kw("mismatch") { value })? {?
                let mut responses=[None,None];
                for (slot,value) in clauses { if responses[slot].replace(value).is_some() { return Err("duplicate JSON response clause"); } }
                let mut values:Vec<_>=responses.into_iter().map(|value| value.unwrap_or_else(|| Node::new(Kind::HiddenInt,vec![]).value(5))).collect();
                values.push(mismatch.unwrap_or_else(|| Node::new(Kind::HiddenInt,vec![]).value(2)));Ok(values)
            }
        rule json_wrapper() -> u64
            = kw("without") array:kw("array")? kw("wrapper") { u64::from(array.is_some()) }
            / kw("with") conditional:(kw("unconditional") { false } / kw("conditional") { true })? array:kw("array")? kw("wrapper") {
                match conditional { None => 2+u64::from(array.is_some()),Some(value) => 4+u64::from(value)+2*u64::from(array.is_some()) }
            }
        rule json_returning_type() -> Node = target:(kw("returning") target:cast_type() { target })? {
            target.unwrap_or_else(|| Node::new(Kind::CastType,vec![Node::new(Kind::HiddenInt,vec![]).value(512)]).text("char".into()))
        }
        rule json_function(level: usize) -> Node = start:position!() kw("json_query") "(" _ data:expr(level) "," _ path:string_expression()
            target:json_returning_type() truncate:kw("truncate")?
            scalars:(kw("allow") kw("scalars") { 0 } / kw("disallow") kw("scalars") { 1 })? pretty:kw("pretty")? ascii:kw("ascii")?
            wrapper:json_wrapper()? asis:kw("asis")? responses:json_query_responses() multivalue:kw("multivalue")? ")" end:position!() _ {?
                let mut children=vec![data,path,target];
                children.extend([u64::from(truncate.is_some()),scalars.unwrap_or(2),u64::from(pretty.is_some()),u64::from(ascii.is_some()),wrapper.unwrap_or(8),u64::from(asis.is_some())]
                    .into_iter().map(|value| Node::new(Kind::HiddenInt,vec![]).value(value)));
                children.extend(responses);children.push(Node::new(Kind::HiddenInt,vec![]).value(u64::from(multivalue.is_some())));
                Node::new(Kind::JsonQuery,children).expression(start,end)
            }
            / start:position!() kw("json_value") "(" _ data:expr(level) "," _ path:string_expression()
                target:json_returning_type() truncate:kw("truncate")? ascii:kw("ascii")? options:json_options() ")" end:position!() _ {?
                    let mut children=vec![data,path,target,Node::new(Kind::HiddenInt,vec![]).value(u64::from(truncate.is_some())),Node::new(Kind::HiddenInt,vec![]).value(u64::from(ascii.is_some()))];
                    children.extend(options.into_children());Node::new(Kind::JsonValue,children).expression(start,end)
                }
        rule fulltext_argument(level: usize) -> Node
            = ![b'+'|b'-'] value:signed_literal() { value } / system_variable() / parameter()
            / value:atom(level) {?
                if crate::expression::is_call_expression(&value) || matches!(value.kind,Kind::Binary|Kind::JsonValue|Kind::JsonQuery) { Ok(value) }
                else { Err("literal or function search argument") }
            }
        rule fulltext_boosted_column() -> Node = column:column() "^" _ boost:signed_literal() {
            Node::new(Kind::MatchColumn,vec![column,boost])
        }
        rule fulltext_search(level: usize) -> Node = start:position!() kw("match") "(" _ columns:(column() ++ ("," _)) ")" _ kw("against") "(" _ search:fulltext_argument(level)
            search_mode:(kw("in") kw("natural") kw("language") kw("mode") expansion:(kw("with") kw("query") kw("expansion"))? { u64::from(expansion.is_some()) }
                / kw("in") kw("boolean") kw("mode") { 2 } / kw("with") kw("query") kw("expansion") { 3 }
                / kw("in") kw("match") kw("phrase") kw("mode") { 4 })? ")" end:position!() _ {?
                Node::new(Kind::MatchAgainst,vec![Node::new(Kind::MatchColumns,columns),search]).value(search_mode.unwrap_or(0)).expression(start,end)
            }
            / start:position!() kw("match") "(" _ columns:(fulltext_boosted_column() ++ ("," _))
                "," _ search:fulltext_argument(level) "," _ options:fulltext_argument(level) ")" end:position!() _ {?
                Node::new(Kind::ElasticMatch,vec![Node::new(Kind::MatchColumns,columns),search,options]).expression(start,end)
            }
            / start:position!() kw("score") "(" _ ")" end:position!() _ {?
                Node::new(Kind::MatchScore,vec![]).expression(start,end)
            }
        rule weight_level() -> Node = start:position!() value:type_size()
            descending:(kw("asc") { false } / kw("desc") { true })? reverse:kw("reverse")? end:position!() {
                Node::new(Kind::WeightStringLevel,vec![value])
                    .value(u64::from(descending==Some(true)) | (u64::from(reverse.is_some()) << 1)).at(start,end)
            }
        rule weight_levels() -> Vec<Node>
            = start:position!() first:type_size() "-" _ last:type_size() end:position!() {
                vec![Node::new(Kind::WeightStringLevel,vec![first,last]).at(start,end)]
            }
            / levels:(weight_level() ++ ("," _)) { levels }
        rule weight_string(level: usize) -> Node = start:position!() kw("weight_string") "(" _ value:expr(level)
            tail:("," _ length:type_size() "," _ weights:type_size() "," _ flags:type_size() "," _ binary:type_size() {
                    (vec![length,weights,flags,binary],None,None)
                }
                / as_type:(start:position!() kw("as") binary:(kw("binary") { true } / (kw("char") / kw("character")) { false })
                    "(" _ weights:type_size() ")" end:position!() _ {
                        Node::new(Kind::WeightStringType,vec![weights]).value(u64::from(binary)).at(start,end)
                    })?
                  levels:(start:position!() kw("level") levels:weight_levels() end:position!() {
                      Node::new(Kind::WeightStringLevels,levels).at(start,end)
                  })? { (vec![],as_type,levels) }) ")" end:position!() _ {?
                let mut arguments=vec![value];arguments.extend(tail.0);
                let mut call=Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("weight_string".into()),arguments);
                call.children.extend(tail.1);call.children.extend(tail.2);
                call.expression(start,end)
            }
        // PostgreSQL gram.y: SUBSTRING has its own argument grammar. SUBSTR
        // is an ordinary identifier and goes through the general call rule.
        rule postgres_substring(level: usize) -> Node
            = enabled(mode.postgres) start:position!() keyword("substring") name_end:position!() _ "(" _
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
            = kw("from") position:expr(level) length:(kw("for") value:expr(level) { value })? {
                (position, length)
            }
            / kw("for") length:expr(level) position:(kw("from") value:expr(level) { value })? {?
                if let Some(position) = position {
                    return Ok((position, Some(length)));
                }
                // FOR alone means substring(value, 1, length::int4).
                let (start, end) = (length.start, length.end);
                let cast = Node::new(Kind::Ident, vec![]).text("cast".into()).at(start, start);
                let int4 = Node::new(Kind::CastType, vec![]).text("int4".into()).at(end, end);
                let length = Node::named_call(Kind::Cast, cast, vec![length, int4]).expression(start, end)?;
                Ok((Node::number("1", start, start)?, Some(length)))
            }
        rule string_function(level: usize) -> Node = weight_string(level) / postgres_substring(level) / start:position!() function:(
                kw("position") "(" _ needle:bit_or(level) kw("in") haystack:expr(level) { ("position",vec![needle,haystack]) }
                / enabled(!mode.postgres) (kw("substr") / kw("substring")) "(" _ value:expr(level)
                    rest:("," _ position:expr(level) length:("," _ value:expr(level) { value })? { (position,length) }
                        / kw("from") position:expr(level) length:(kw("for") value:expr(level) { value })? { (position,length) }) {
                    let mut args=vec![value,rest.0];args.extend(rest.1);("substr",args)
                }
                / kw("convert") "(" _ value:expr(level) kw("using") !kw("default") charset:charset_name() { ("convert",vec![value,charset]) }
                / (kw("char") / kw("character")) "(" _ args:expr_list(level) charset:(kw("using") value:charset_name() { value })? {
                    let mut args=args;args.push(Node::optional(charset));("char",args)
                }
                / kw("trim") "(" _ args:trim_arguments(level) {
                    if !mode.postgres {
                        ("trim", args)
                    } else if args.len() == 1 {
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
            = start:position!() function:(kw("date_add") { ("date_add",false) } / kw("date_sub") { ("date_sub",false) }
                / kw("adddate") { ("date_add",true) } / kw("subdate") { ("date_sub",true) }) "(" _ date:expr(level) "," _
                interval:(kw("interval") value:expr(level) unit:date_unit() { (value,unit) }
                    / enabled(function.1) value:expr(level) { (value,Node::new(Kind::DateUnit,vec![]).text("day".into())) }) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text(function.0.into()),vec![date,interval.0,interval.1]).expression(start,end)
            }
            / start:position!() function:(kw("timestampadd") { "timestampadd" } / kw("timestampdiff") { "timestampdiff" })
                "(" _ unit:date_unit() "," _ left:expr(level) "," _ right:expr(level) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text(function.into()),vec![unit,left,right]).expression(start,end)
            }
            / start:position!() kw("extract") "(" _ unit:date_unit() kw("from") value:expr(level) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("extract".into()),vec![unit,value]).expression(start,end)
            }
            / start:position!() kw("get_format") "(" _
                unit:(kw("date") { 0 } / kw("time") { 1 } / (kw("datetime") / kw("timestamp")) { 2 })
                "," _ format:expr(level) ")" end:position!() _ {?
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("get_format".into()),
                    vec![Node::new(Kind::HiddenInt,vec![]).value(unit),format]).expression(start,end)
            }
            / start:position!() kw("interval") "(" _ first:expr(level) "," _ rest:expr_list(level) ")" end:position!() _ {?
                let mut arguments=vec![first];arguments.extend(rest);
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("interval".into()),arguments).expression(start,end)
            }
        rule field_operand(level: usize) -> Node = value:atom(level)
            field:("." _ name:(name:ident() { Node::name(name) } / enabled(mode.postgres) s:star() { s }) { name })? {?
            if let Some(name) = field {
                let start=value.start;
                let end=name.end;
                Node::new(Kind::FieldSelect,vec![value,name]).expression(start,end)
            } else { Ok(value) }
        }
        rule subscripted(level: usize) -> Node = value:field_operand(level)
            keys:(enabled(mode.postgres) "[" _ key:expr(level+1) "]" end:position!() _ { (key,end) })* {?
                let Some(&(_, end)) = keys.last() else { return Ok(value) };
                let start = value.start;
                let mut arguments = vec![value];
                arguments.extend(keys.into_iter().map(|(key, _)| key));
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("element_at".into()),arguments).expression(start,end)
            }
        rule typed_atom(level: usize) -> Node = value:subscripted(level) casts:("::" _ target:pg_cast_type() { target })* {?
            casts.into_iter().try_fold(value, |value, target| {
                let (start,end) = (value.start,target.end);
                let name = Node::new(Kind::Ident,vec![]).text("cast".into()).at(start,start);
                Node::named_call(Kind::Cast,name,vec![value,target]).expression(start,end)
            })
        }
        rule expression_collation() -> Node
            = enabled(mode.postgres) ns:ident() "." _ name:qualified_ident() {
                Node::new(Kind::Collation,vec![]).text(format!("{}.{}",ns.text,name.text)).at(ns.start,name.end)
            }
            / enabled(mode.postgres) name:qualified_ident() { Node::name(name) }
            / collation_name()
        rule collated(level: usize) -> Node = value:typed_atom(level) collations:(at:position!() kw("collate") value:expression_collation() { let end=value.end;value.with_kind(Kind::Collation).at(at,end) })* {?
            collations.into_iter().try_fold(value,|value,collation| {
                let (start,end)=(value.start,collation.end);
                Node::named_call(Kind::SetCollation,Node::new(Kind::Ident,vec![]).text("set_collation".into()),vec![value,collation]).expression(start,end)
            })
        }
        rule unary_parts(level: usize) -> (Vec<(usize, &'input str)>, Node)
            = ops:(start:position!() op:syntax_text(<$([b'+' | b'-' | b'!' | b'~'])>) _ { (start, op) }
                / enabled(mode.high_not_precedence) start:position!() kw("not") !"." { (start, "not") }
                / start:position!() kw("binary") !"." { (start, "binary") })* value:collated(level) { (ops,value) }
        rule unary(level: usize) -> Node = parts:unary_parts(level) {?
            parts.0.into_iter().rev().try_fold(parts.1, |value, (start, op)| Node::unary(op,value,start))
        }
        rule angle_operator() = [b'<'|b'>'] [b'<'|b'>'] [b'<'|b'>']+
        rule bit_or(level: usize) -> Node = value:precedence!{
            left:(@) enabled(mode.postgres) symbol:syntax_text(<$(angle_operator() / "&&" / "&" / "|" !"|" / "@>" / "<@" / "!~*" / "!~" / "~*" / "~")>) _ !(kw("any") / kw("some") / kw("all")) right:@ {
                let (left, right): (Node, Node) = (left?, right?);
                let (start, end) = (left.start, right.end);
                Node::new(Kind::QualifiedOperator, vec![Node::missing(),left,right])
                    .text(symbol.into()).expression(start,end)
            }
            left:(@) enabled(mode.postgres) kw("operator") "(" _ schema:qualified_ident() "." _
                symbol:syntax_text(<$(angle_operator() / "&&" / "@>" / "<@" / "!~*" / "!~" / "~*" / "~" / "<=" / ">=" / "<>" / "!=" / "||" / "&" / "|" / "=" / "<" / ">" / "+" / "-" / "*" / "/" / "%")>) _
                ")" _ right:@ {
                let (left, right): (Node, Node) = (left?, right?);
                let (start, end) = (left.start, right.end);
                let symbol = if symbol == "!=" { "<>" } else { symbol };
                Node::new(Kind::QualifiedOperator, vec![Node::name(schema),left,right])
                    .text(symbol.into()).expression(start,end)
            }
            --
            left:(@) enabled(!mode.postgres) "|" !"|" _ right:@ { Node::binary("|".into(),left?,right?) }
            --
            left:(@) enabled(!mode.postgres) "&" !"&" _ right:@ { Node::binary("&".into(),left?,right?) }
            --
            left:(@) op:syntax_text(<$("<<" / ">>")>) _ right:@ { Node::binary(op.into(),left?,right?) }
            --
            left:(@) op:syntax_text(<$("+" / "-")>) _ kw("interval") depth(level) quantity:expr(level+1) unit:date_unit() {
                let date=left?;let (start,end)=(date.start,unit.end);
                let function=if op=="+" { "date_add" } else { "date_sub" };
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text(function.into()),vec![date,quantity,unit]).expression(start,end)
            }
            start:position!() kw("interval") depth(level) quantity:expr(level+1) unit:date_unit() "+" _ right:@ {
                let date:Node=right?;let end=date.end;
                Node::named_call(Kind::Function,Node::new(Kind::Ident,vec![]).text("date_add".into()),vec![date,quantity,unit]).expression(start,end)
            }
            left:(@) at:position!() op:syntax_text(<$("+" / "-")>) _ right:@ {
                Node::binary(op.into(),left?,right?).map(|expr| expr.value(at as u64))
            }
            --
            left:(@) at:position!() op:(s:syntax_text(<$("*" / "/" / "%")>) _ { s }
                / enabled(!mode.postgres) kw("div") { "div" }
                / enabled(!mode.postgres) kw("mod") { "mod" }) right:@ {
                Node::binary(op.into(),left?,right?).map(|expr| expr.value(at as u64))
            }
            --
            left:(@) "^" enabled(!mode.postgres) _ right:@ { Node::binary("^".into(),left?,right?) }
            --
            value:simple_expr(level) { Ok(value) }
        } {? value }
        rule simple_expr(level: usize) -> Node = left:unary(level)
            rest:(enabled(mode.pipes_as_concat) "||" _ right:unary(level) { ("concat".into(),right) })* {? chain(left,rest) }
        rule comparison_tail(level: usize) -> Tail
            = op:(enabled(pl) "==" { "=" } / value:syntax_text(<$("<=>" / "<=" / ">=" / "<>" / "!=" / "=" / "<" / ">")>) { value }) _
                tail:(enabled(op!="<=>") start:position!() kind:(kw("all") { Kind::All } / (kw("any") / kw("some")) { Kind::Any })
                    "(" _ query:select(level+1) ")" end:position!() _ {?
                        Node::new(kind,vec![query]).expression(start,end).map(|right| Tail::Compare(op.into(),right))
                    }
                    / enabled(op=="=") start:position!() kw("all") "(" _ value:expr(level+1) ")" end:position!() _ {?
                        Node::new(Kind::All,vec![value]).expression(start,end).map(|right| Tail::Compare(op.into(),right))
                    }
                    / enabled(op=="=") (kw("any") / kw("some")) "(" _ value:expr(level+1) ")" end:position!() _ { Tail::ArrayMember(value,end) }
                    / right:predicate(level) { Tail::Compare(op.into(),right) }) { tail }
            / enabled(mode.postgres) op:syntax_text(<$("!~*" / "!~" / "~*" / "~")>) _
                all:(kw("all") { true } / (kw("some") / kw("any")) { false })
                "(" _ value:expr(level+1) ")" end:position!() _ { Tail::ArrayComparison(op.into(), all, value, end) }
            / enabled(mode.postgres) kw("is") negated:kw("not")? kw("distinct") kw("from") right:predicate(level) {
                Tail::Distinct(negated.is_some(), right)
            }
            / kw("is") negated:kw("not")? test:null_literal() { Tail::Is(negated.is_some(), test) }
            / enabled(mode.postgres) start:position!() negated:(kw("isnull") { false } / kw("notnull") { true }) {?
                Node::new(Kind::Null, vec![]).expression(start, start + if negated { 7 } else { 6 })
                    .map(|test| Tail::Is(negated, test))
            }
        rule predicate_tail(level: usize) -> Tail
            = kw("sounds") kw("like") right:simple_expr(level) { Tail::SoundsLike(right) }
            / kw("member") kw("of")? "(" _ value:simple_expr(level+1) ")" end:position!() _ { Tail::Member(value,end) }
            / negated:kw("not")? tail:(kw("between") low:bit_or(level) kw("and") high:predicate(level+1) { Tail::Between(false, low, high) }
                / kw("like") right:simple_expr(level) escape:(kw("escape") value:simple_expr(level) { value })? { Tail::Like(false,right,escape) }
                / (kw("regexp") / kw("rlike")) right:bit_or(level) { Tail::Compare("regexp".into(),right) }
                / kw("in") "(" _ values:(query:select(level+1) &")" { query } / values:expr_list(level+1) { Node::new(Kind::ExprList, values) }) ")" end:position!() _ { Tail::In(false, values, end) })
                { match tail {
                    Tail::Between(_, low, high) => Tail::Between(negated.is_some(), low, high),
                    Tail::In(_, values, end) => Tail::In(negated.is_some(), values, end),
                    Tail::Like(_, right, escape) => Tail::Like(negated.is_some(), right, escape),
                    Tail::Compare(op, right) => Tail::Compare(if negated.is_some() { "not regexp".into() } else { op },right),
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
        rule not_expr(level: usize) -> Node = ops:(enabled(!mode.high_not_precedence) start:position!() kw("not") !"." { start })* value:bool_primary(level) {?
            ops.into_iter().rev().try_fold(value, |value, start| { Node::unary("not", value, start) })
        }
        rule and_expr(level: usize) -> Node = left:not_expr(level) rest:((kw("and") / enabled(!mode.postgres) "&&" _) right:not_expr(level) { right })* {? boolean_chain("and", left, rest) }
        rule xor_expr(level: usize) -> Node = left:and_expr(level) rest:(enabled(!mode.postgres) kw("xor") right:and_expr(level) { ("xor".into(), right) })* {? chain(left, rest) }
        rule expr(level: usize) -> Node = left:xor_expr(level) rest:((kw("or") / enabled(!mode.pipes_as_concat) "||" _) right:xor_expr(level) { right })* {? boolean_chain("or", left, rest) }
        rule pg_array_body(level: usize) -> Node
            = depth(level) start:position!() "[" _
              args:((pg_array_body(level+1) ++ ("," _)) / expr_list(level+1) / &"]" { Vec::new() }) "]" end:position!() _
                {? Node::callable(Kind::ArrayConstructor, args).expression(start, end) }
        rule expr_list(level: usize) -> Vec<Node> = values:(expr(level) ++ ("," _)) { values }
        rule projection_label() -> Node
            = start:position!() text:$("`" ("``" / !"`" [_])* "`") end:position!() _ {
                Node::new(Kind::Ident,vec![]).bytes(decode(text,true)).value(1).at(start,end)
            }
            / enabled(mode.ansi_quotes) start:position!() text:$("\"" ("\"\"" / !"\"" [_])* "\"") end:position!() _ {
                Node::new(Kind::Ident,vec![]).bytes(decode(text,true)).value(1).at(start,end)
            }
            / name:ident() { Node::name(name) }
            / enabled(!mode.postgres) label:string() { label }
        rule item(level: usize) -> Node = expression:(star() / expr(level)) alias:(enabled(!expression.is_wildcard()) value:(
                enabled(mode.postgres) kw("as") name:qualified_ident() { Node::name(name) }
                / (kw("as") / !implicit_alias_keyword()) label:projection_label() { label }
            ) { value })? { Node::projection(expression, alias) }
        rule json_response() -> (Node,Node) = kw("error") { (Node::new(Kind::HiddenInt,vec![]),Node::new(Kind::HiddenNull,vec![])) }
            / start:position!() kw("null") { (Node::new(Kind::NullClause,vec![]).value(1).at(start,start+4),Node::new(Kind::HiddenNull,vec![])) }
            / kw("default") value:signed_literal() { (Node::new(Kind::HiddenInt,vec![]).value(2),value) }
        rule json_options() -> Node
            = empty:(response:json_response() kw("on") kw("empty") { response })?
                error:(response:json_response() kw("on") kw("error") { response })? {
            let default=|| (Node::new(Kind::HiddenInt,vec![]).value(3),Node::new(Kind::HiddenNull,vec![]));
            let (empty_kind,empty_value)=empty.unwrap_or_else(default);let (error_kind,error_value)=error.unwrap_or_else(default);
            Node::new(Kind::Link,vec![empty_kind,empty_value,error_kind,error_value,Node::new(Kind::Link,vec![Node::new(Kind::HiddenInt,vec![]).value(3),Node::new(Kind::HiddenInt,vec![]).value(3)])])
        }
        rule json_column(level: usize) -> Node
            = depth(level) kw("nested") kw("path")? path:string() kw("columns") "(" _ columns:(json_column(level+1) ++ ("," _)) ")" _ {
                Node::new(Kind::JsonColumn,vec![path,Node::new(Kind::ExprList,columns)]).value(5)
            }
            / name:ident() kw("for") kw("ordinality") { Node::new(Kind::JsonColumn,vec![Node::name(name),Node::new(Kind::HiddenInt,vec![])]).value(1) }
            / name:ident() data_type:data_type() collation:(kw("collate") value:collation_name() { value.with_kind(Kind::Collation) })? end:position!()
                exists:kw("exists")? kw("path") path:string()
                options:(enabled(exists.is_none()) value:json_options() { value }
                    / { Node::new(Kind::Link,vec![Node::new(Kind::HiddenInt,vec![]).value(3),Node::new(Kind::HiddenInt,vec![]).value(3)]) }) {
                let mut data_type=data_type;
                data_type.children.extend(collation);
                data_type.end=end;
                Node::new(Kind::JsonColumn,vec![Node::name(name),data_type,Node::new(Kind::HiddenInt,vec![]),path,options]).value(if exists.is_some() { 2 } else { 4 })
            }
        rule json_table(level: usize) -> Node = kw("json_table") "(" _ document:expr(level+1) "," _ path:string() kw("columns") "(" _ columns:(json_column(level+1) ++ ("," _)) ")" _ ")" _ alias:table_alias()? {
            let mut children=vec![document,path,Node::new(Kind::Link,vec![Node::new(Kind::HiddenInt,vec![]).value(3),Node::new(Kind::HiddenInt,vec![]).value(3)]),Node::new(Kind::ExprList,columns)];
            if let Some(alias)=alias { children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)])); }
            Node::new(Kind::JsonTable,children)
        }
        rule table_collection(level: usize) -> Node = source:(
            kw("table") "(" _ value:expr(level+1) ")" _ { (value,false) }
            / enabled(mode.postgres) kw("lateral")? &(qualified_ident() ("." _ qualified_ident())? "(") value:atom(level) { (value,true) }
        ) ordinality:(enabled(source.1) kw("with") kw("ordinality"))? alias:table_alias()?
            columns:(
                enabled(source.1 && alias.is_some()) "(" _ names:(ident() ++ ("," _)) ")" _ {
                    Node::new(Kind::DerivedColumns,names.into_iter().map(Node::name).collect())
                }
                / enabled(source.1) (enabled(alias.is_some()) / kw("as")) "(" _ fields:(output_parameter(false) ++ ("," _)) ")" _ {
                    Node::new(Kind::ExprList,fields)
                }
            )? {
            let mut children=vec![source.0];
            children.extend(columns);
            if let Some(alias)=alias { children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)])); }
            Node::new(Kind::TableCollection,children).value(if ordinality.is_some() { 2 } else { u64::from(source.1) })
        }
        rule unnest_unary(level: usize) -> Node = parts:unary_parts(level) {?
            let mut operand=&parts.1;
            while operand.kind==Kind::SetCollation {
                operand=&crate::expression::call_arguments(operand)[0];
            }
            if operand.kind==Kind::UserAssignment { return Err("parenthesized assignment"); }
            parts.0.into_iter().rev().try_fold(parts.1, |value, (start, op)| Node::unary(op,value,start))
        }
        rule unnest_argument(level: usize) -> Node = first:unnest_unary(level)
            rest:(enabled(mode.pipes_as_concat) "||" _ value:unnest_unary(level) { ("concat".into(),value) })* {? chain(first,rest) }
        rule unnest_table(level: usize) -> Node = depth(level) start:position!() kw("unnest") "(" _
            arguments:(unnest_argument(level+1) ++ ("," _)) ")" _
            alias:(name:table_alias() columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })? { (name,columns) })?
            end:position!() {?
                let mut children=vec![Node::new(Kind::ExprList,arguments)];
                if let Some((alias,columns))=alias {
                    children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)]));
                    if let Some(columns)=columns {
                        children.push(Node::new(Kind::DerivedColumns,columns.into_iter().map(Node::name).collect()));
                    }
                }
                Node::new(Kind::UnnestTable,children).expression(start,end)
            }
        rule hybrid_search_literal() -> Node = value:signed_literal() {?
            if value.kind==Kind::Unary { Err("literal") } else { Ok(value) }
        }
        rule hybrid_search_table() -> Node = kw("hybrid_search") "(" _ table:hybrid_search_literal() "," _
            parameters:(hybrid_search_literal() / user_variable()) ")" _ alias:table_alias()? {?
                Node::table(Node::new(Kind::HybridSearchTable,vec![table,parameters]),alias)
            }
        rule relation(level: usize) -> Node = json_table(level) / table_collection(level) / unnest_table(level) / hybrid_search_table() / only:(enabled(mode.postgres) kw("only"))? lateral:(kw("lateral") &"(")? source:("(" _ query:select(level+1) ")" _ { query }
            / name:relation_name() {? Node::relation(name) }) partition:use_partition()? sample:sample()? snapshot:snapshot(level)?
            alias:table_alias()?
            columns:(enabled(source.kind==Kind::Select || (mode.postgres && alias.is_some())) "(" _ names:(ident() ++ ("," _)) ")" _ { names })? indexes:table_index_hint()* {?
                if lateral.is_some() && source.kind!=Kind::Select { return Err("derived table"); }
                if (partition.is_some() || sample.is_some() || !indexes.is_empty()) && source.kind==Kind::Select { return Err("base table"); }
                let mut table=Node::table(source,alias)?.value(only.is_some().into());
                if !indexes.is_empty() { table.children.push(Node::new(Kind::TableIndexHints,indexes)); }
                table.children.extend(partition);
                table.children.extend(sample);
                table.children.extend(snapshot);
                if let Some(columns)=columns {
                    table.children.push(Node::new(Kind::DerivedColumns,columns.into_iter().map(Node::name).collect()));
                }
                if lateral.is_some() { table.children.push(Node::new(Kind::Lateral,vec![])); }
                Ok(table)
            }
            / depth(level) "(" _ first:table(level+1) rest:("," _ value:table(level+1) { value })* ")" _
                alias:(enabled(mode.postgres && first.kind == Kind::JoinedTable) name:table_alias() { name })? {?
                let mut value=rest.into_iter().try_fold(first, |left,right| {
                    crate::query::joined_table(Kind::InnerJoin,left,right,Node::missing())
                })?;
                if let Some(alias) = alias {
                    value.children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)]));
                }
                value.children.push(Node::new(Kind::ParenthesizedTable,vec![]));
                Ok(value)
            }
        rule snapshot(level: usize) -> Node = kw("as") kw("of") kw("snapshot") value:expr(level) {
            Node::new(Kind::Snapshot,vec![value,Node::new(Kind::Ident,vec![])])
        }
        rule sample_number(integer: bool) -> Node
            = value:(enabled(integer) value:type_size() { value } / enabled(!integer) value:number() { value }) {
                let kind=match value.kind {
                    Kind::Int => Kind::SampleInt,
                    Kind::Number | Kind::Double if !integer => Kind::SampleDecimal,
                    kind => kind,
                };
                value.with_kind(kind)
            }
        rule sample() -> Node = kw("sample") method:(kw("block") { 2 } / kw("hybrid") { 3 })?
            scope:(kw("all") { Kind::All } / kw("base") { Kind::SampleBase } / kw("incr") { Kind::SampleIncremental })?
            "(" _ percent:sample_number(false) ")" _ seed:(kw("seed") "(" _ value:sample_number(true) ")" _ { value })? {
                Node::new(Kind::Sample,vec![Node::new(Kind::DefaultInt,vec![]).value(method.unwrap_or(1)),percent,Node::optional(seed),Node::new(scope.unwrap_or(Kind::All),vec![])])
            }
        rule use_partition() -> Node = kw("partition") "(" _ names:partition_names(true) ")" _ {
            Node::new(Kind::UsePartition,vec![names])
        }
        rule table_index_hint() -> Node = kind:(kw("use") { Kind::Use } / kw("force") { Kind::Force } / kw("ignore") { Kind::Ignore })
            (kw("index") / kw("key")) (kw("for") (kw("join") / ((kw("order") / kw("group")) kw("by"))))?
            "(" _ names:((name:ident() { Node::name(name) } / start:position!() kw("primary") { Node::new(Kind::Ident,vec![]).text("PRIMARY".into()).at(start,start+7) }) ** ("," _)) ")" _ {?
                if names.is_empty() && kind!=Kind::Use { Err("index name") }
                else { Ok(Node::new(Kind::TableIndexHint,vec![Node::new(kind,vec![]),Node::list(Kind::Names,names)])) }
            }
        rule join(level: usize) -> (Kind, Node, Node)
            = kw("natural") kind:((kw("left") kw("outer")?) { Kind::LeftJoin }
                / (kw("right") kw("outer")?) { Kind::RightJoin } / (kw("full") kw("outer")?) { Kind::FullJoin }
                / kw("inner") { Kind::InnerJoin })? kw("join") relation:relation(level) {
                (kind.unwrap_or(Kind::InnerJoin),relation,Node::new(Kind::NaturalJoin,vec![]))
            }
            / kind:(kw("straight_join") { Kind::StraightJoin }
                / kind:((kw("left") kw("outer")?) { Kind::LeftJoin }
                    / (kw("right") kw("outer")?) { Kind::RightJoin } / (kw("full") kw("outer")?) { Kind::FullJoin }
                    / kw("inner") { Kind::InnerJoin } / kw("cross") { Kind::InnerJoin })?
                    kw("join") { kind.unwrap_or(Kind::InnerJoin) })
            relation:table(level+1)
            condition:(kw("on") value:expr(level) { Node::new(Kind::JoinOn,vec![value]) }
                / kw("using") "(" _ names:(ident() ++ ("," _)) ")" _ { Node::new(Kind::ColumnList, names.into_iter().map(Node::name).collect()) })? {?
                if matches!(kind, Kind::LeftJoin | Kind::RightJoin | Kind::FullJoin) && condition.is_none() { Err("join condition") }
                else { Ok((kind, relation, condition.unwrap_or_else(Node::missing))) }
            }
        rule table(level: usize) -> Node = value:table_reference(level,false) { value }
        rule table_reference(level: usize, escaped: bool) -> Node = depth(level)
            head:(value:relation(level) { (value,false) }
                / "{" _ kw("oj") value:table_reference(level+1,true) "}" _
                    alias:(enabled(value.kind==Kind::Table && !crate::query::table_has_alias(&value)) name:table_alias() { name })? {
                    let mut value=value;
                    if let Some(alias)=alias { value.children.push(Node::new(Kind::TableAlias,vec![Node::name(alias)])); }
                    (value,true)
                })
            joins:join(level)* {?
                if escaped && head.1 && joins.is_empty() { return Err("table factor or joined table"); }
                joins.into_iter().try_fold(head.0, |left, (kind, right, condition)| {
                    crate::query::associate_join(kind,left,right,condition)
                })
            }
        rule order_item(level: usize) -> Node = expression:expr(level)
            direction:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc })?
            nulls:(kw("nulls") value:(kw("first") { 1 } / kw("last") { 2 }) { value })? {
                Node::new(Kind::SortKey, vec![expression, Node::new(direction.unwrap_or(Kind::Asc), vec![])])
                    .value(nulls.unwrap_or(0))
            }
        rule null_treatment() -> Node = kind:(kw("respect") { Kind::Respect } / kw("ignore") { Kind::Ignore }) kw("nulls") { Node::new(kind,vec![]) }
        rule window_value(level: usize) -> Node
            = &(kw("first_value") / kw("last_value")) name:qualified_ident() "(" _ values:expr_list(level)?
                nulls:(value:null_treatment() ")" _ { Some(value) } / ")" _ value:null_treatment()? { value }) {
                let mut result=Node::named_call(Kind::Function,Node::name(name),values.unwrap_or_default());result.children.extend(nulls);result
            }
            / &(kw("lead") / kw("lag")) name:qualified_ident() "(" _ first:expr(level)?
                rest:(enabled(first.is_some()) nulls:null_treatment() rest:("," _ values:expr_list(level) { values })? ")" _ { (rest.unwrap_or_default(),Some(nulls)) }
                    / rest:(enabled(first.is_some()) "," _ values:expr_list(level) { values })? ")" _ nulls:null_treatment()? { (rest.unwrap_or_default(),nulls) }) {
                let mut arguments:Vec<_>=first.into_iter().collect(); arguments.extend(rest.0);
                let mut result=Node::named_call(Kind::Function,Node::name(name),arguments);result.children.extend(rest.1);result
            }
            / &kw("nth_value") name:qualified_ident() "(" _ values:expr_list(level)? ")" _
                from:(kw("from") kind:(kw("first") { Kind::First } / kw("last") { Kind::Last }) { Node::new(kind,vec![]) })?
                nulls:null_treatment()? {
                let mut result=Node::named_call(Kind::Function,Node::name(name),values.unwrap_or_default());result.children.extend(from);result.children.extend(nulls);result
            }
        rule window_bound(level: usize) -> Node
            = kw("current") kw("row") { Node::new(Kind::WindowBound,vec![]).value(1) }
            / value:(start:position!() kw("unbounded") {
                    Node::new(Kind::WindowInterval,vec![Node::new(Kind::Ident,vec![]).text("unbounded".into())]).text("unbounded".into()).value(1).at(start,start+9)
                }
                / value:(number() / parameter()) {
                    let (start,end)=(value.start,value.end);
                    Node::new(Kind::WindowInterval,vec![value]).value(1).at(start,end)
                }
                / start:position!() kw("interval") value:expr(level+1) unit:date_unit() {
                    let end=unit.end;
                    Node::new(Kind::WindowInterval,vec![value,unit]).at(start,end)
                }) direction:(kw("preceding") { 1 } / kw("following") { 2 }) {
                    Node::new(Kind::WindowBound,vec![value,Node::new(Kind::HiddenInt,vec![]).value(direction)]).value(2)
                }
        rule window_frame(level: usize) -> Node = kind:(kw("rows") { 1 } / kw("range") { 2 })
            bounds:(kw("between") first:window_bound(level) kw("and") last:window_bound(level) { (1,vec![first,last]) }
                / first:window_bound(level) { (2,vec![first]) }) {
                let mut children=vec![Node::new(Kind::HiddenInt,vec![]).value(kind)];
                children.extend(bounds.1);
                Node::new(Kind::WindowFrame,children).value(bounds.0)
            }
        rule window_name() -> Name = !(kw("rows") / kw("commit") / kw("end") / kw("except")
            / kw("intersect") / kw("lateral") / kw("minus") / kw("over") / kw("rollback") / kw("window")) name:ident() { name }
        rule window_spec(level: usize) -> Node = start:position!() "(" _ name:window_name()?
            partition:(kw("partition") kw("by") values:expr_list(level) { values })?
            order:(kw("order") kw("by") values:(order_item(level) ++ ("," _)) { values })?
            frame:window_frame(level)? ")" end:position!() _ {
                let mut spec=vec![];
                if let Some(partition)=partition { spec.push(Node::new(Kind::ExprList,partition)); }
                if let Some(order)=order { spec.push(Node::new(Kind::Order,order)); }
                spec.extend(frame);
                let mut children=vec![Node::new(Kind::WindowSpec,spec)];children.extend(name.map(Node::name));
                Node::new(Kind::Window,children).at(start,end)
            }
        rule window(level: usize) -> Node = window_spec(level) / name:window_name() {
            let (start,end)=(name.start,name.end);
            Node::new(Kind::Window,vec![Node::name(name)]).at(start,end)
        }
        rule named_window(level: usize) -> Node = name:window_name() kw("as") window:window_spec(level) {
            Node::new(Kind::NamedWindow,vec![Node::name(name),window])
        }
        rule limit_value() -> Node = parameter() / type_size()
        rule limit_expr() -> Node = limit_value() / enabled(pl) value:column() { value }
        rule limit() -> Node = kw("limit") first:limit_expr() tail:(kw("offset") value:limit_expr() (enabled(mode.postgres) (kw("row") / kw("rows")))? { (false, value) } / "," _ value:limit_expr() { (true, value) })? {
            match tail {
                Some((true, count)) => Node::new(Kind::CommaLimit, vec![first, count]),
                Some((false, offset)) => Node::new(Kind::Limit, vec![first, offset]),
                None => Node::new(Kind::Limit, vec![first]),
            }
        }
        rule query_limit() -> Node
            = enabled(mode.postgres) kw("offset") offset:limit_expr() (kw("row") / kw("rows"))?
              count:(kw("limit") value:limit_expr() { value })? {
                Node::new(Kind::Limit, vec![Node::optional(count), offset])
            }
            / value:limit() { value }
        rule lock_wait() -> Node
            = kw("skip") kw("locked") { Node::new(Kind::SkipLocked,vec![]) }
            / start:position!() (kw("nowait") / kw("no_wait")) { Node::new(Kind::LockWait,vec![]).at(start,start) }
            / kw("wait") start:position!() text:syntax_text(<$([b'0'..=b'9']+ ("." [b'0'..=b'9']+)?)>) end:position!() _ {?
                let mut value=Node::number(text,start,end)?;
                value.kind=if matches!(value.kind,Kind::Int|Kind::Uint) { Kind::LockWait } else { Kind::LockWaitDecimal };
                Ok(value)
            }
        rule lock() -> Node
            = kw("for") kw("update") wait:lock_wait()? { wait.unwrap_or_else(|| Node::new(Kind::LockWait,vec![]).value(u64::MAX)) }
            / enabled(!mode.postgres) kw("lock") kw("in") kw("share") kw("mode") { Node::new(Kind::LockWait,vec![]).value(u64::MAX) }
        rule hint_string() -> Node
            = start:position!() text:$("'" ("''" / "\\" [_] / !"'" [_])* "'") end:position!() _ {
                Node::new(Kind::String,vec![]).bytes(decode(text,false)).at(start,end)
            }
        rule hint_name() -> Name
            = start:position!() text:syntax_text(<$("\"" ("\"\"" / !"\"" [_])+ "\"")>) end:position!() _ {
                Name { text:text[1..text.len()-1].replace("\"\"","\""),quoted:true,start,end }
            }
            / start:position!() text:syntax_text(<$(word())>) end:position!() _ { Name { text:text.into(),quoted:false,start,end } }
            / ident()
        rule hint_qb_name() -> Node = name:hint_name() {
            let mut name=name;name.text.make_ascii_uppercase();Node::name(name)
        }
        rule hint_qb() -> Node = "@" _ name:hint_qb_name() { name }
        rule hint_qb_names() -> Node = "(" _ names:(hint_qb_name() ++ (("," _)?)) ")" _ {
            Node::new(Kind::HintQbNames,names)
        }
        rule hint_relation() -> Node = names:(hint_name() ++ ("." _)) qb:hint_qb()? {?
            Ok(Node::new(Kind::HintRelation,vec![Node::relation(names)?,Node::optional(qb)]))
        }
        rule hint_leading_item(level: usize) -> Node = depth(level)
            value:("(" _ value:hint_leading(level+1) ")" _ { value } / hint_relation()) { value }
        rule hint_leading(level: usize) -> Node = first:hint_leading_item(level) rest:(("," _)? value:hint_leading_item(level) { value })* {
            rest.into_iter().fold(first,|left,right| Node::new(Kind::Link,vec![left,right]))
        }
        rule hint_join_item() -> Node
            = "(" _ tables:(hint_relation() ++ (("," _)?)) ")" _ { Node::new(Kind::HintTables,tables) }
            / hint_relation()
        rule distribute_method() -> Node = kind:(kw("all") { Kind::DistributeAll }
                / kw("none") { Kind::DistributeNone }
                / kw("partition") { Kind::DistributePartition }
                / kw("random") { Kind::DistributeRandom }
                / kw("hash") { Kind::DistributeHash }
                / kw("broadcast") { Kind::DistributeBroadcast }
                / kw("local") { Kind::DistributeLocal }
                / kw("bc2host") { Kind::DistributeBc2Host }
                / kw("range") { Kind::DistributeRange }
                / kw("list") { Kind::DistributeList }
                / kw("basic") { Kind::DistributeBasic }
                / kw("hash_local") { Kind::DistributeHashLocal }) { Node::new(kind,vec![]) }
        rule window_distribution() -> Node =
            indexes:("(" _ ids:((("+" _)? value:hint_integer() { value }) ++ (("," _)?)) ")" _ { ids })?
            method:distribute_method()
            flags:(kw("partition_sort") { 1 } / kw("pushdown") { 2 } / kw("wf_topn") { 4 })* {
                let mut children=vec![method];children.extend(indexes.unwrap_or_default());
                Node::new(Kind::WindowDistribution,children).value(flags.into_iter().fold(0,|flags,value| flags|value))
            }
        rule hint_option() -> Node
            = kw("leading") "(" _ qb:hint_qb()? tables:hint_leading(0) ")" _ { Node::new(Kind::Leading,vec![Node::optional(qb),tables]) }
            / kw("ordered") qb:("(" _ value:hint_qb()? ")" _ { value })? {
                Node::new(Kind::Ordered,vec![Node::optional(qb.flatten())])
            }
            / kind:(kw("begin_outline_data") { Kind::BeginOutline } / kw("end_outline_data") { Kind::EndOutline }) { Node::new(kind,vec![]) }
            / kw("pq_distribute") "(" _ qb:hint_qb()? tables:hint_join_item()
                methods:(("," _)? outer:distribute_method() ("," _)? inner:distribute_method() { (outer,inner) })? ")" _ {
                    let (outer,inner)=methods.unwrap_or_else(|| (Node::missing(),Node::missing()));
                    Node::new(Kind::PqDistribute,vec![Node::optional(qb),tables,outer,inner])
                }
            / kind:(kw("px_join_filter") { Kind::JoinFilter } / kw("no_px_join_filter") { Kind::NoJoinFilter }
                / kw("px_part_join_filter") { Kind::PartJoinFilter } / kw("no_px_part_join_filter") { Kind::NoPartJoinFilter })
                "(" _ qb:hint_qb()? table:hint_relation()
                build:(tables:hint_join_item() target:hint_relation()? { (tables,target) })? ")" _ {
                    let (tables,target)=build.map_or((None,None),|(tables,target)| (Some(tables),target));
                    Node::new(kind,vec![Node::optional(qb),table,Node::optional(tables),Node::optional(target)])
                }
            / kw("pq_distribute_window") "(" _ qb:hint_qb()? ("," _)?
                options:(window_distribution() ++ (("," _)?)) ")" _ {
                    let mut children=vec![Node::optional(qb)];children.extend(options);
                    Node::new(Kind::PqDistributeWindow,children)
                }
            / kw("pq_map") "(" _ qb:hint_qb()? tables:hint_join_item() ")" _ { Node::new(Kind::PqMap,vec![Node::optional(qb),tables]) }
            / kw("pq_set") "(" _ qb:hint_qb() target:(!distribute_method() value:hint_qb_name() { value })?
                methods:(distribute_method() ** (("," _)?)) ")" _ { Node::new(Kind::PqSet,vec![qb,Node::optional(target),Node::list(Kind::DistributeMethods,methods)]) }
            / kw("pq_subquery") "(" _ qb:hint_qb()? ("," _)? names:hint_qb_names()?
                methods:(distribute_method() ** (("," _)?)) ")" _ {
                    Node::new(Kind::PqSubquery,vec![Node::optional(qb),Node::optional(names),
                        Node::list(Kind::DistributeMethods,methods)])
                }
            / kind:(kw("pq_gby") { Kind::PqGroupBy } / kw("pq_distinct") { Kind::PqDistinct }) "(" _ qb:hint_qb()?
                method:distribute_method() sort:(enabled(kind==Kind::PqGroupBy) ("," _)? value:type_size() { value })? ")" _ {
                    Node::new(kind,vec![Node::optional(qb),method,Node::optional(sort)])
                }
            / kind:(kw("gby_pushdown") { Kind::GroupByPushdown } / kw("no_gby_pushdown") { Kind::NoGroupByPushdown }
                / kw("use_hash_distinct") { Kind::HashDistinct } / kw("no_use_hash_distinct") { Kind::NoHashDistinct }
                / kw("distinct_pushdown") { Kind::DistinctPushdown } / kw("no_distinct_pushdown") { Kind::NoDistinctPushdown }
                / kw("use_hash_set") { Kind::HashSet } / kw("no_use_hash_set") { Kind::NoHashSet })
                qb:("(" _ qb:hint_qb()? ")" _ { qb })? { Node::new(kind,vec![Node::optional(qb.flatten())]) }
            / kw("dbms_stats") { Node::new(Kind::DbmsStats,vec![]) }
            / kind:(kw("enable_parallel_dml") { Kind::EnableParallelDml } / kw("disable_parallel_dml") { Kind::DisableParallelDml }
                / kw("enable_parallel_das_dml") { Kind::EnableParallelDasDml } / kw("disable_parallel_das_dml") { Kind::DisableParallelDasDml }
                / kw("gather_optimizer_statistics") { Kind::GatherStatistics } / kw("no_gather_optimizer_statistics") { Kind::NoGatherStatistics }
                / kw("trace_log") { Kind::TraceLog }
                / kw("no_query_transformation") { Kind::NoQueryTransformation }
                / kw("no_cost_based_query_transformation") { Kind::NoCostBasedQueryTransformation }
                / kw("cursor_sharing_exact") { Kind::CursorSharingExact }
                / kw("no_parallel") { Kind::NoParallel }) { Node::new(kind,vec![]) }
            / kind:(kw("tracing") { Kind::Tracing } / kw("stat") { Kind::Stat } / kw("blocking") { Kind::Blocking })
                "(" _ targets:(enabled(kind==Kind::Blocking) value:hint_string() { vec![value] }
                    / ids:((("+" _)? value:hint_integer() { value }) ++ (("," _)?)) { ids }) ")" _ {
                    Node::new(kind,targets)
                }
            / kw("dop") "(" _ ("+" _)? fragment:hint_integer() "," _ ("+" _)? degree:hint_integer() ")" _ {
                Node::new(Kind::Dop,vec![fragment,degree])
            }
            / kw("dml_parallel") "(" _ value:type_size() ")" _ { Node::new(Kind::DmlParallel,vec![value]) }
            / kw("query_timeout") "(" _ value:type_size() ")" _ { Node::new(Kind::QueryTimeout,vec![value]) }
            / kw("log_level") "(" _ value:(&"'" value:load_string() { value } / name:hint_name() { Node::name(name) }) ")" _ {
                Node::new(Kind::LogLevel,vec![value])
            }
            / kw("load_batch_size") "(" _ size:hint_integer() buffer:("," _ &"'" value:load_string() { value })? ")" _ {
                let mut children=vec![size];children.extend(buffer);Node::new(Kind::LoadBatchSize,children)
            }
            / kw("topk") "(" _ minimum:type_size() precision:type_size() ")" _ { Node::new(Kind::TopK,vec![minimum,precision]) }
            / kw("read_consistency") "(" _ level:(kw("weak") { 3 } / kw("strong") { 4 } / kw("frozen") { 2 }) ")" _ { Node::new(Kind::ReadConsistency,vec![]).value(level) }
            / kw("frozen_version") "(" _ version:hint_integer() ")" _ { Node::new(Kind::FrozenVersion,vec![version]) }
            / kw("dynamic_sampling") "(" _ value:(value:type_size() { Node::new(Kind::DynamicSampling,vec![value]) }
                / qb:hint_qb()? table:hint_relation() ("," _)? level:type_size() blocks:(("," _)? value:type_size() { value })? {
                    Node::new(Kind::TableDynamicSampling,vec![Node::optional(qb),table,level,Node::optional(blocks)])
                }) ")" _ { value }
            / kw("parallel") "(" _ value:(value:type_size() { Node::new(Kind::Parallel,vec![value]) }
                / kw("manual") { Node::new(Kind::Parallel,vec![]).value(1) }
                / kw("auto") { Node::new(Kind::Parallel,vec![]).value(2) }
                / qb:hint_qb()? table:hint_relation() ("," _)? value:type_size() { Node::new(Kind::TableParallel,vec![Node::optional(qb),table,value]) }) ")" _ { value }
            / kind:(kw("full") { Kind::FullScan } / kw("use_das") { Kind::UseDas } / kw("no_use_das") { Kind::NoUseDas })
                "(" _ qb:hint_qb()? table:hint_relation() ")" _ { Node::new(kind,vec![Node::optional(qb),table]) }
            / kw("union_merge") "(" _ qb:hint_qb()? table:hint_relation()
                names:(hint_name() ++ (("," _)?)) ")" _ {
                    Node::new(Kind::UnionMerge,vec![Node::optional(qb),table,
                        Node::list(Kind::Names,names.into_iter().map(Node::name).collect())])
                }
            / kind:(kw("index") { Kind::IndexScan } / kw("no_index") { Kind::NoIndex }
                / kw("index_asc") { Kind::IndexAsc } / kw("index_desc") { Kind::IndexDesc })
                "(" _ qb:hint_qb()? table:hint_relation() ("," _)? index:hint_name()
                prefix:(enabled(kind!=Kind::NoIndex) negative:("-" _)? value:type_size() {
                    let mut value=value;if negative.is_some() { value.value=value.value.wrapping_neg(); } value
                })? ")" _ { Node::new(kind,vec![Node::optional(qb),table,Node::name(index),Node::optional(prefix)]) }
            / kind:(kw("use_nl") { Kind::UseNl } / kw("no_use_nl") { Kind::NoUseNl }
                / kw("use_nl_materialization") { Kind::UseNlMaterialization } / kw("no_use_nl_materialization") { Kind::NoUseNlMaterialization }
                / kw("use_hash") { Kind::UseHash } / kw("no_use_hash") { Kind::NoUseHash }
                / kw("use_merge") { Kind::UseMerge } / kw("no_use_merge") { Kind::NoUseMerge })
                "(" _ qb:hint_qb()? tables:(hint_join_item() ++ (("," _)?)) ")" _ {
                    Node::new(kind,vec![Node::optional(qb),Node::new(Kind::JoinHintTables,tables)])
                }
            / kw("use_plan_cache") "(" _ policy:(kw("none") { 1 } / kw("default") { 2 }) ")" _ { Node::new(Kind::UsePlanCache,vec![]).value(policy) }
            / kind:(kw("use_concat") { Kind::UseConcat } / kw("no_expand") { Kind::NoExpand })
                args:("(" _ qb:hint_qb()? condition:(enabled(kind==Kind::UseConcat) value:string() { value })? ")" _ { (qb,condition) })? {
                    let (qb,condition)=args.unwrap_or_default();Node::new(kind,vec![Node::optional(qb),Node::optional(condition)])
                }
            / kind:(kw("merge") { Kind::MergeView } / kw("no_merge") { Kind::NoMergeView })
                args:("(" _ qb:hint_qb()? target:(enabled(kind==Kind::MergeView) direction:("<" _ { 1 } / ">" _ { 0 }) name:hint_qb_name() { (direction,name) })? ")" _ { (qb,target) })? {
                    let (qb,target)=args.unwrap_or_default();
                    let (direction,target)=target.unwrap_or_else(|| (0,Node::missing()));
                    Node::new(kind,vec![Node::optional(qb),target]).value(direction)
                }
            / kw("semi_to_inner") args:("(" _ qb:hint_qb()? tables:(hint_join_item() ++ (("," _)?))? ")" _ { (qb,tables) })? {
                    let (qb,tables)=args.unwrap_or_default();
                    let mut children=vec![Node::optional(qb)];
                    if let Some(tables)=tables { children.push(Node::new(Kind::JoinHintTables,tables)); }
                    Node::new(Kind::SemiToInner,children)
                }
            / kind:(kw("eliminate_join") { Kind::EliminateJoin } / kw("no_eliminate_join") { Kind::NoEliminateJoin }
                / kw("left_to_anti") { Kind::LeftToAnti } / kw("no_left_to_anti") { Kind::NoLeftToAnti }
                / kw("place_group_by") { Kind::PlaceGroupBy } / kw("no_place_group_by") { Kind::NoPlaceGroupBy }
                / kw("win_magic") { Kind::WindowMagic } / kw("no_win_magic") { Kind::NoWindowMagic })
                args:("(" _ qb:hint_qb()? tables:(enabled(matches!(kind,Kind::EliminateJoin|Kind::LeftToAnti|Kind::PlaceGroupBy|Kind::WindowMagic))
                    tables:(hint_join_item() ++ (("," _)?)) { tables })? ")" _ { (qb,tables) })? {
                    let (qb,tables)=args.unwrap_or_default();
                    Node::new(kind,vec![Node::optional(qb),Node::list(Kind::JoinHintTables,tables.unwrap_or_default())])
                }
            / kind:(kw("count_to_exists") { Kind::CountToExists } / kw("no_count_to_exists") { Kind::NoCountToExists })
                args:("(" _ qb:hint_qb()? names:(enabled(kind==Kind::CountToExists)
                    names:(hint_qb_name() ++ (("," _)?)) { names })? ")" _ { (qb,names) })? !"(" {
                    let (qb,names)=args.unwrap_or_default();
                    Node::new(kind,vec![Node::optional(qb),Node::list(Kind::HintQbNames,names.unwrap_or_default())])
                }
            / kind:(kw("materialize") { Kind::Materialize } / kw("coalesce_sq") { Kind::CoalesceSubqueries })
                args:("(" _ qb:hint_qb()? groups:hint_qb_names()* ")" _ { (qb,groups) })? {
                    let (qb,groups)=args.unwrap_or_default();
                    let mut children=vec![Node::optional(qb)];
                    if !groups.is_empty() { children.push(Node::new(Kind::HintQbGroups,groups)); }
                    Node::new(kind,children)
                }
            / kind:(kw("use_distributed_dml") { Kind::UseDistributedDml }
                / kw("no_use_distributed_dml") { Kind::NoUseDistributedDml })
                qb:("(" _ qb:hint_qb()? ")" _ { qb })? !"(" {
                    Node::new(kind,vec![Node::optional(qb.flatten())])
                }
            / kind:(kw("no_rewrite") { Kind::NoRewrite }
                / kw("outer_to_inner") { Kind::OuterToInner } / kw("no_outer_to_inner") { Kind::NoOuterToInner }
                / kw("unnest") { Kind::Unnest } / kw("no_unnest") { Kind::NoUnnest }
                / kw("simplify_group_by") { Kind::SimplifyGroupBy } / kw("no_simplify_group_by") { Kind::NoSimplifyGroupBy }
                / kw("pred_deduce") { Kind::PredicateDeduce } / kw("no_pred_deduce") { Kind::NoPredicateDeduce }
                / kw("project_prune") { Kind::ProjectPrune } / kw("no_project_prune") { Kind::NoProjectPrune }
                / kw("no_semi_to_inner") { Kind::NoSemiToInner }
                / kw("no_coalesce_sq") { Kind::NoCoalesceSubqueries }
                / kw("push_pred_cte") { Kind::PushPredCte }
                / kw("no_push_pred_cte") { Kind::NoPushPredCte }
                / kw("replace_const") { Kind::ReplaceConst }
                / kw("no_replace_const") { Kind::NoReplaceConst }
                / kw("simplify_order_by") { Kind::SimplifyOrderBy }
                / kw("no_simplify_order_by") { Kind::NoSimplifyOrderBy }
                / kw("simplify_distinct") { Kind::SimplifyDistinct }
                / kw("no_simplify_distinct") { Kind::NoSimplifyDistinct }
                / kw("simplify_winfunc") { Kind::SimplifyWinfunc }
                / kw("no_simplify_winfunc") { Kind::NoSimplifyWinfunc }
                / kw("simplify_expr") { Kind::SimplifyExpr }
                / kw("no_simplify_expr") { Kind::NoSimplifyExpr }
                / kw("simplify_limit") { Kind::SimplifyLimit }
                / kw("no_simplify_limit") { Kind::NoSimplifyLimit }
                / kw("simplify_subquery") { Kind::SimplifySubquery }
                / kw("no_simplify_subquery") { Kind::NoSimplifySubquery }
                / kw("fast_minmax") { Kind::FastMinmax }
                / kw("no_fast_minmax") { Kind::NoFastMinmax }
                / kw("simplify_set") { Kind::SimplifySet }
                / kw("no_simplify_set") { Kind::NoSimplifySet }
                / kw("push_limit") { Kind::PushLimit }
                / kw("no_push_limit") { Kind::NoPushLimit }
                / kw("pullup_expr") { Kind::PullupExpr }
                / kw("no_pullup_expr") { Kind::NoPullupExpr }
                / kw("aggr_first_unnest") { Kind::AggrFirstUnnest }
                / kw("no_aggr_first_unnest") { Kind::NoAggrFirstUnnest }
                / kw("join_first_unnest") { Kind::JoinFirstUnnest }
                / kw("no_join_first_unnest") { Kind::NoJoinFirstUnnest }
                / kw("decorrelate") { Kind::Decorrelate }
                / kw("no_decorrelate") { Kind::NoDecorrelate }
                / kw("use_late_materialization") { Kind::UseLateMaterialization }
                / kw("no_use_late_materialization") { Kind::NoUseLateMaterialization }
                / kw("transform_distinct_agg") { Kind::TransformDistinctAgg }
                / kw("no_transform_distinct_agg") { Kind::NoTransformDistinctAgg }
                / kw("push_subq") { Kind::PushSubq }
                / kw("no_push_subq") { Kind::NoPushSubq }
                / kw("inline") { Kind::Inline })
                qb:("(" _ qb:hint_qb()? ")" _ { qb })? { Node::new(kind,vec![Node::optional(qb.flatten())]) }
            / kind:(kw("use_hash_aggregation") { Kind::HashAggregate } / kw("no_use_hash_aggregation") { Kind::NoHashAggregate })
                args:("(" _ qb:hint_qb()?
                    sort:(enabled(kind==Kind::NoHashAggregate)
                        value:(kw("no_partition_sort") { 0 } / kw("partition_sort") { 1 }) { value })?
                    ")" _ { (qb,sort.unwrap_or(u64::MAX)) })? {
                    let (qb,sort)=args.unwrap_or((None,u64::MAX));
                    Node::new(kind,vec![Node::optional(qb)]).value(sort)
                }
            / kw("qb_name") "(" _ name:hint_qb_name() ")" _ { Node::new(Kind::QbName,vec![name]) }
            / kw("opt_param") "(" _ name:hint_string() ("," _)? value:(
                hint_string()
                / start:position!() sign:("-" _ { "-" } / "+" _ { "+" })? value:type_size() {?
                    match sign { Some(sign) => Node::unary(sign,value,start),None => Ok(value) }
                }
            ) ")" _ { Node::new(Kind::OptParam,vec![name,value]) }
        rule hints() -> Vec<Node> = "/*+" _ options:((value:hint_option() { value }
                / (&[b'\''|b'"'|b'`'] opaque_comment_token() / cont()+
                    / ![b'\''|b'"'|b'`'] !"*/" [_]) _ { Node::missing() })*) "*/" _ {
            options.into_iter().filter(|value| value.kind!=Kind::Missing).collect()
        }
        rule select(level: usize) -> Node = value:query_expression(level) {? Node::select(value) }
        rule with_clause(level: usize) -> Node = kw("with") recursive:kw("recursive")?
            tables:(common_table(level,recursive.is_some()) ++ ("," _)) {
                Node::new(Kind::WithClause,tables).value(u64::from(recursive.is_some()))
            }
        rule common_table(level: usize,recursive: bool) -> Node = name:ident()
            columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })? kw("as") "(" _ query:query_expression(level+1) ")" _ {?
                query.into_cte(name,columns.unwrap_or_default(),recursive)
            }
        rule set_operator() -> Kind
            = kw("union") modifier:(kw("all") { Kind::UnionAll } / distinct_keyword() { Kind::Union })? { modifier.unwrap_or(Kind::Union) }
            / kw("intersect") { Kind::Intersect }
            / (kw("except") / kw("minus")) { Kind::Except }
        rule query_expression(level: usize) -> Box<Select> = depth(level) with:with_clause(level)? first:query_term(level)
            rest:((kind:set_operator() right:query_term(level) { (kind,right) })*)
            order:(kw("order") kw("by") values:(order_item(level) ++ ("," _)) { values })?
            approximate:(start:position!() (kw("approx") / kw("approximate")) end:position!() { Node::new(Kind::Approximate,vec![]).at(start,end) })?
            limit:query_limit()? parameters:(enabled(approximate.is_some()) value:vector_parameters() { value })? lock:lock()? into:select_into(level)? {?
                let value=rest.into_iter().try_fold(first,|left,(kind,right)| left.combine(kind,right))?;
                let mut value=value.finish(order.unwrap_or_default(),limit,lock,into,approximate,parameters)?;
                value.with=with.or(value.with);Ok(value)
            }
        rule vector_parameter_value() -> Node
            = value:number() { value.with_kind(Kind::Number) }
            / value:bool_null() {? if value.kind==Kind::Bool { Ok(value) } else { Err("boolean vector query parameter") } }
            / name:ident() { Node::name(name) }
        rule vector_parameters() -> Node = kw("parameters") value:vector_parameter_list() { value }
        rule vector_parameter_list() -> Node = "(" _ start:position!()
            values:((name:ident() "=" _ value:vector_parameter_value() { Node::new(Kind::VectorParameter,vec![Node::name(name),value]) }) ++ ("," _)) end:position!() ")" _ {
                Node::new(Kind::VectorParameters,values).at(start,end)
            }
        rule query_term(level: usize) -> Box<Select>
            = "(" _ value:query_expression(level+1) ")" _ { let mut value=value;value.parenthesized=true;value }
            / select_query(level) / values_query(level)
            / enabled(mode.postgres) depth(level) kw("table") name:relation_name() {?
                let mut query = Box::<Select>::default();
                query.projection = vec![Node::projection(Node::new(Kind::Star,vec![]), None)];
                query.from = vec![Node::table(Node::relation(name)?, None)?];
                Ok(query)
            }
        rule select_into(level: usize) -> Node = start:position!() kw("into") value:(
                kw("outfile") filename:load_string() options:output_options(level) {
                    options.into_node(Kind::IntoOutfile,filename)
                }
                / kw("dumpfile") filename:load_string() {
                    select_into::FileOutput::default().into_node(Kind::IntoDumpfile,filename)
                }
                / !kw("outfile") variables:((user_variable() / name:ident() { Node::name(name) }) ++ ("," _)) {
                    Node::new(Kind::IntoVariables,vec![Node::new(Kind::IntoVariableList,variables)])
                }) end:position!() { value.at(start,end) }
        rule output_options(level: usize) -> select_into::FileOutput
            = kw("format") ("=" _)? "(" _ values:(output_format_option(level) ++ (("," _)?)) ")" _ file_options:output_file_option()* {
                select_into::FileOutput { external_format:values,file_options,..Default::default() }
            }
            / charset:(charset_keyword() !kw("default") value:charset_name() { value })?
                fields:((kw("fields") / kw("columns")) values:load_field_option()+ { values })?
                lines:(kw("lines") values:load_line_option()+ { values })? file_options:output_file_option()* {
                    select_into::FileOutput { charset,fields:fields.unwrap_or_default(),lines:lines.unwrap_or_default(),file_options,..Default::default() }
                }
        rule output_bool() -> Node = value:bool_null() {? if value.kind==Kind::Bool { Ok(value) } else { Err("boolean file option") } }
        rule output_file_option() -> Node
            = kw("single") ("=" _)? value:output_bool() { Node::new(Kind::OutputSingle,vec![value]) }
            / kind:(kw("max_file_size") { Kind::OutputMaxFileSize } / kw("buffer_size") { Kind::OutputBufferSize })
                ("=" _)? value:(load_integer() / load_string()) { Node::new(kind,vec![value]) }
        rule output_format_option(level: usize) -> Node
            = kind:(kw("type") { Kind::OutputFormatType } / kw("encoding") { Kind::OutputEncoding }
                    / kw("file_extension") { Kind::OutputFileExtension }) "=" _ value:load_string() { Node::new(kind,vec![value]) }
            / kind:(kw("field_delimiter") { Kind::LoadFieldTerminated } / kw("line_delimiter") { Kind::LoadLineTerminated }
                    / kw("escape") { Kind::LoadEscaped } / kw("field_optionally_enclosed_by") { Kind::LoadOptionallyEnclosed }
                    / kw("field_enclosed_by") { Kind::LoadEnclosed }) "=" _ depth(level) start:position!() value:expr(level+1) end:position!() {
                        Node::new(kind,vec![value]).at(start,end)
                    }
            / kw("skip_header") "=" _ value:load_integer() { Node::new(Kind::OutputSkipHeader,vec![value]) }
            / kind:(kw("skip_blank_lines") { Kind::OutputSkipBlankLines } / kw("trim_space") { Kind::OutputTrimSpace }
                    / kw("empty_field_as_null") { Kind::OutputEmptyFieldAsNull } / kw("parse_header") { Kind::OutputParseHeader }
                    / kw("ignore_last_empty_column") { Kind::OutputIgnoreLastEmptyColumn }) "=" _ value:output_bool() { Node::new(kind,vec![value]) }
            / kw("null_if") "=" _ "(" _ depth(level) start:position!() values:(expr(level+1) ++ ("," _)) end:position!() ")" _ {
                Node::new(Kind::OutputNullIf,vec![Node::new(Kind::ValueList,values)]).at(start,end)
            }
            / kind:(kw("compression") { Kind::OutputCompression } / kw("binary_format") { Kind::OutputBinaryFormat })
                "=" _ value:(load_string() / name:ident() { Node::name(name) }) { Node::new(kind,vec![value]) }
        rule select_option() -> Node
            = kind:(distinct_keyword() { Kind::Distinct } / kw("all") { Kind::All }
                / kw("sql_calc_found_rows") { Kind::FoundRows } / kw("straight_join") { Kind::StraightJoin }) { Node::new(kind,vec![]) }
            / (kw("sql_no_cache") / kw("sql_cache") / kw("high_priority") / kw("sql_small_result")
                / kw("sql_big_result") / kw("sql_buffer_result")) { Node::missing() }
        rule group_by(level: usize) -> Node = kw("group") kw("by") keys:((value:expr(level)
                direction:(kw("asc") { Kind::Asc } / kw("desc") { Kind::Desc })? {
                    let mut children=vec![value];children.extend(direction.map(|kind| Node::new(kind,vec![])));
                    Node::new(Kind::SortKey,children)
                }) ++ ("," _)) rollup:(kw("with") kw("rollup") { Node::new(Kind::Rollup,vec![]) })? {
                    let mut children=vec![Node::new(Kind::SortList,keys)];children.extend(rollup);Node::new(Kind::GroupBy,children)
                }
        rule pg_into_table() -> Node
            = enabled(mode.postgres) kw("into") temp:temporary()? unlogged:kw("unlogged")?
              kw("table")? name:relation_name() {?
                let mut children = vec![Node::relation(name)?];
                children.extend(temp);
                Ok(Node::new(Kind::PgIntoTable,children).value(unlogged.is_some().into()))
            }

        rule select_statement() -> Node = query:query_expression(0) {?
            let mut query = query;
            if let Some(into) = query.into.take_if(|n| n.kind == Kind::PgIntoTable) {
                let unlogged = into.value;
                let mut children = into.into_children();
                children.push(Node::select(query)?);
                Ok(Node::new(Kind::CreateTable, children).value(unlogged))
            } else {
                Node::select(query)
            }
        }

        rule select_query(level: usize) -> Box<Select> = depth(level) keyword("select") hints:hint_slot() options:select_option()* projection:(item(level) ++ ("," _)) into:(pg_into_table() / select_into(level))?
            from:(kw("from") tables:(kw("dual") { vec![] } / tables:(table(level) ++ ("," _)) { tables }) { tables })?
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
            = enabled(mode.postgres) depth(level) kw("values") rows:(row() ++ ("," _)) {?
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
                let mut values = queries.try_fold(first, |left, right| left.combine(Kind::UnionAll, right))?;
                if let Some(set) = &mut values.set { set.value = 1; }
                Ok(values)
            }
            / depth(level) kw("values") rows:((kw("row") value:row() { value }) ++ ("," _)) {
                let values=Node::new(Kind::Values,vec![Node::new(Kind::ValuesRows,rows)]);
                let projection=Node::new(Kind::Projection,vec![Node::new(Kind::Star,vec![])]);
                let mut query=Box::<Select>::default();
                query.projection=vec![projection];query.from=vec![Node::new(Kind::Table,vec![values])];query
            }
        rule column() -> Node = start:position!() names:column_name() {? let end = names.last().unwrap().end; Node::column(names, false, start, end) }
        rule insert_column() -> Node = start:position!() names:column_name() wildcard:("." _ "*" end:position!() _ { end })? {?
            let end = wildcard.unwrap_or_else(|| names.last().unwrap().end); Node::column(names, wildcard.is_some(), start, end)
        }
        rule expr_or_default() -> Node = kw("default") !"(" { Node::new(Kind::Default, vec![]) } / expr(0)
        rule array_target() -> Node = enabled(mode.postgres) start:position!()
            column:column() keys:("[" _ key:expr(0) "]" _ { key })+ end:position!() {
                let mut children = vec![column];
                children.extend(keys);
                Node::new(Kind::ArrayTarget, children).at(start, end)
            }
        rule assignment() -> Node = target:(array_target() / column()) "=" _ value:expr_or_default() {
            Node::new(Kind::Assignment, vec![target, value])
        }
        rule assignments() -> Vec<Node> = values:(assignment() ++ ("," _)) { values }
        rule row() -> Node = "(" _ first:expr_or_default()? rest:("," _ value:expr_or_default() { value })* ")" _ {
            let mut values:Vec<Node>=first.into_iter().collect();
            if values.is_empty() && !rest.is_empty() { values.push(Node::missing()); }
            values.extend(rest);
            Node::new(Kind::ValueVector,values)
        }
        rule identity_override() -> u64 = kw("overriding")
            kind:(kw("system") { 1u64 } / kw("user") { 2u64 }) kw("value") { kind }
        rule merge_insert() -> Node = merge_matched() / merge_unmatched()
        rule merge_matched() -> Node = enabled(mode.postgres) kw("merge") kw("into") name:relation_name()
            alias:(!kw("using") value:table_alias() { value })? kw("using") source:table(0)
            kw("on") predicate:expr(0) kw("when") kw("matched")
            condition:(kw("and") test:expr(0) { test })? kw("then")
            action:(kw("update") kw("set") updates:assignments() { Some(updates) } / kw("delete") { None })
            unmatched:(kw("when") kw("not") kw("matched") kw("then") kw("insert")
                columns:("(" _ columns:(insert_column() ++ ("," _)) ")" _ { columns })?
                kw("values") "(" _ values:(expr_or_default() ++ ("," _)) ")" _ { (columns.unwrap_or_default(), values) })? {?
                let target = Node::relation(name)?;
                let table = Node::table(target.copy_subtree(), alias)?;
                let mut matched = Node::merge_matched(table.copy_subtree(), source.copy_subtree(), predicate.copy_subtree(), condition, action)?;
                if let Some((columns, values)) = unmatched {
                    let join = crate::query::joined_table(Kind::AntiJoin, source, table, Node::new(Kind::JoinOn,vec![predicate]))?;
                    matched.children.push(Node::merge_insert(target, join, None, columns, values, 0)?);
                }
                Ok(matched)
            }
        rule merge_unmatched() -> Node = enabled(mode.postgres) kw("merge") kw("into") name:relation_name()
            alias:(!kw("using") value:table_alias() { value })? kw("using") source:table(0)
            kw("on") predicate:expr(0)
            (kw("when") kw("matched") kw("then") kw("do") kw("nothing"))?
            kw("when") kw("not") kw("matched") (kw("by") kw("target"))?
            filter:(kw("and") condition:expr(0) { condition })? kw("then") kw("insert")
            columns:("(" _ columns:(insert_column() ++ ("," _)) ")" _ { columns })?
            overriding:identity_override()?
            values:(kw("values") "(" _ entries:(expr_or_default() ++ ("," _)) ")" _ { entries }
                / enabled(columns.is_none()) kw("default") kw("values") { Vec::new() }) {?
                let target = Node::relation(name)?;
                let join = crate::query::joined_table(Kind::AntiJoin, source, Node::table(target.copy_subtree(), alias)?,
                    Node::new(Kind::JoinOn, vec![predicate]))?;
                Node::merge_insert(target, join, filter, columns.unwrap_or_default(), values, overriding.unwrap_or_default())
            }
        rule pg_conflict() -> Node = enabled(mode.postgres) kw("on") kw("conflict")
            inference:("(" _ name:ident() ")" _ { Node::new(Kind::ColumnList, vec![Node::name(name)]) }
                / kw("on") kw("constraint") name:ident() { Node::name(name) })
            kw("do") action:(kw("update") kw("set") values:assignments() { Node::new(Kind::AssignList, values) }
                / kw("select") lock:(kw("for") kw("update"))?
                    filter:(kw("where") value:expr(0) { value })? {
                    Node::new(Kind::Select, filter.into_iter().collect()).value(lock.is_some().into())
                }
                / kw("nothing") { Node::missing() })
            returning:(kw("returning") fields:(column() ++ ("," _)) { fields })? {
                Node::new(Kind::PgConflict, vec![inference, action, Node::new(Kind::ColumnList, returning.unwrap_or_default())])
            }
        rule insert() -> Node = replace:(keyword("insert") { false } / keyword("replace") { true }) hints:hint_slot()
            (kw("low_priority") / kw("high_priority"))? ignore:(enabled(!replace) kw("ignore"))? kw("into")? table:relation_name() partition:use_partition()?
            columns:("(" _ columns:((array_target() / insert_column()) ** ("," _)) ")" _ { columns })?
            overriding:(enabled(mode.postgres && !replace) kind:identity_override() { kind })?
            values:((kw("values") / kw("value")) rows:(row() ++ ("," _)) { Node::new(Kind::ValueList, rows) }
                / enabled(!replace && columns.is_none()) kw("default") kw("values") {
                    Node::new(Kind::ValueList, vec![Node::new(Kind::ValueVector, vec![])])
                }
                / enabled(columns.is_none()) kw("set") values:assignments() { Node::new(Kind::AssignList, values) }
                / select(0))
            alias:(enabled(matches!(values.kind,Kind::ValueList|Kind::AssignList)) kw("as") name:ident()
                columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })? { (name,columns.unwrap_or_default()) })?
            duplicate:(enabled(!replace) kw("on") kw("duplicate") kw("key") kw("update") values:assignments() { values })?
            conflict:(enabled(!replace && duplicate.is_none() && values.kind == Kind::ValueList) action:pg_conflict() { action })? {?
                let mut children=vec![Node::relation(table)?];children.extend(partition);
                let table=Node::new(Kind::Table,children);
                Node::insert(replace, ignore.is_some(), table, columns.unwrap_or_default(), values, alias, duplicate.unwrap_or_default(), hints.unwrap_or_default())
                    .map(|node| {
                        let node = node.value(overriding.unwrap_or_default());
                        match conflict {
                            Some(action) => Node::new(Kind::Insert, vec![node, action]),
                            None => node,
                        }
                    })
            }
        rule write_condition() -> Node
            = kw("current") kw("of") cursor:ident() { Node::new(Kind::CurrentOf,vec![]).text(cursor.text) }
            / expr(0)
        rule update() -> Node = with:with_clause(0)? keyword("update") hints:hint_slot() kw("low_priority")? ignore:kw("ignore")?
            tables:(table(0) ++ ("," _)) kw("set") values:assignments()
            from:(enabled(mode.postgres) kw("from") sources:(table(0) ++ ("," _)) { sources })?
            filter:(kw("where") value:write_condition() { value })?
            order:(kw("order") kw("by") values:(order_item(0) ++ ("," _)) { values })?
            limit:limit()? {?
                let mut children=vec![Node::new(Kind::FromList,tables),Node::new(Kind::AssignList,values)];
                children.extend(with);
                let mut filter = filter;
                let source = if let Some(from) = from {
                    let mut query = Box::<Select>::default();
                    query.from = from;
                    query.filter = filter.take();
                    query.projection.push(Node::projection(Node::new(Kind::Null,vec![]), None));
                    Some(Node::select(query)?)
                } else { None };
                if let Some(filter)=filter { children.push(Node::new(Kind::Where,vec![filter])); }
                if let Some(order)=order { children.push(Node::new(Kind::Order,order)); }
                children.extend(limit);
                if let Some(hints)=hints { children.push(Node::new(Kind::Hints,hints)); }
                if ignore.is_some() { children.push(Node::new(Kind::Ignore,vec![])); }
                let target = Node::new(Kind::Update, children);
                Ok(match source {
                    Some(source) => Node::new(Kind::Update, vec![target, source]),
                    None => target,
                })
            }
        rule delete_target() -> Node = name:name() ("." _ "*" _)? {? Node::relation(name) }
        rule delete_tables() -> Node
            = targets:(delete_target() ++ ("," _)) kw("from") tables:(table(0) ++ ("," _)) {
                Node::new(Kind::DeleteTables,vec![Node::new(Kind::DeleteTargets,targets),Node::new(Kind::FromList,tables)])
            }
            / kw("from") targets:(delete_target() ++ ("," _)) kw("using") tables:(table(0) ++ ("," _)) {
                Node::new(Kind::DeleteTables,vec![Node::new(Kind::DeleteTargets,targets),Node::new(Kind::FromList,tables)])
            }
            / kw("from") start:position!() table:relation(0) end:position!() {?
                if table.kind!=Kind::Table || table.children[0].kind!=Kind::Relation
                    || table.children.iter().any(|child| child.kind==Kind::ParenthesizedTable) {
                    return Err(diagnostics.record("DELETE target must be a base table",crate::Span { start,end },end));
                }
                Ok(Node::new(Kind::DeleteTables,vec![Node::new(Kind::FromList,vec![table])]))
            }
        rule delete() -> Node = with:with_clause(0)? keyword("delete") hints:hint_slot() ignore:kw("ignore")? (kw("low_priority") / kw("quick"))*
            tables:delete_tables() filter:(kw("where") value:write_condition() { value })?
            order:(enabled(tables.children.len()==1) kw("order") kw("by") values:(order_item(0) ++ ("," _)) { values })?
            limit:(enabled(tables.children.len()==1) value:limit() { value })? {
                let mut children=tables.into_children();
                children.extend(with);
                if let Some(filter)=filter { children.push(Node::new(Kind::Where,vec![filter])); }
                if let Some(order)=order { children.push(Node::new(Kind::Order,order)); }
                children.extend(limit);
                if let Some(hints)=hints { children.push(Node::new(Kind::Hints,hints)); }
                if ignore.is_some() { children.push(Node::new(Kind::Ignore,vec![])); }
                Node::new(Kind::Delete,children)
            }
        rule read_access() -> Node
            = start:position!() kw("read") kind:(kw("only") { Kind::ReadOnly } / kw("write") { Kind::ReadWrite }) end:position!() {
                Node::new(kind,vec![]).at(start,end)
            }
        rule consistent_snapshot() -> Node
            = start:position!() kw("with") kw("consistent") kw("snapshot") end:position!() {
                Node::new(Kind::ConsistentSnapshot,vec![]).at(start,end)
            }
        rule transaction_options() -> Vec<Node>
            = snapshot:consistent_snapshot() access:("," _ value:read_access() { value })? {
                let mut options=vec![snapshot]; options.extend(access); options
            }
            / access:read_access() snapshot:("," _ value:consistent_snapshot() { value })? {
                let mut options=vec![access]; options.extend(snapshot); options
            }
        rule transaction() -> Node
            = kw("savepoint") name:ident() { Node::new(Kind::Savepoint,vec![]).text(name.text).at(name.start,name.end) }
            / kw("release") kw("savepoint")? name:ident() { Node::new(Kind::ReleaseSavepoint,vec![]).text(name.text).at(name.start,name.end) }
            / kw("rollback") kw("work")? kw("to") kw("savepoint")? name:ident() {
                Node::new(Kind::RollbackSavepoint,vec![]).text(name.text).at(name.start,name.end)
            }
            / options:(enabled(mode.postgres) kw("begin") (kw("work") / kw("transaction"))? access:read_access()? { access.into_iter().collect() }
                / kw("begin") kw("work")? { vec![] } / kw("start") kw("transaction") options:transaction_options()? { options.unwrap_or_default() }) {
                Node::new(Kind::Begin,options)
            }
            / (kw("commit") / enabled(mode.postgres) kw("end"))
                (kw("work") / enabled(mode.postgres) kw("transaction"))? { Node::new(Kind::Commit,vec![]) }
            / (kw("rollback") / enabled(mode.postgres) kw("abort"))
                (kw("work") / enabled(mode.postgres) kw("transaction"))? { Node::new(Kind::Rollback,vec![]) }
        rule if_not_exists() -> Node = kw("if") kw("not") kw("exists") { Node::new(Kind::IfNotExists, vec![]) }
        rule drop_behavior() -> u64 = kw("cascade") { 2 } / kw("restrict") { 0 } / { 0 }
        rule if_exists() -> Node = kw("if") kw("exists") { Node::new(Kind::IfExists, vec![]) }
        rule temporary() -> Node = (kw("temporary") / enabled(mode.postgres) kw("temp")) { Node::new(Kind::Temporary,vec![]) }
        rule geometry_type() -> Node = start:position!() kind:(kw("geometry") { 0 }
            / kw("point") { 1 } / kw("linestring") { 2 } / kw("polygon") { 3 }
            / kw("multipoint") { 4 } / kw("multilinestring") { 5 } / kw("multipolygon") { 6 }
            / (kw("geometrycollection") / kw("geomcollection")) { 7 }) end:position!() {
            Node::new(Kind::DataType,vec![]).text("geometry".into()).value(kind).at(start,end)
        }
        rule pg_type_name() -> &'static str
            = kw("bool") { "bool" } / kw("int2") { "smallint" } / kw("int4") { "int" } / kw("int8") { "bigint" }
            / kw("varchar") { "varchar" } / kw("bpchar") { "char" } / kw("text") { "text" }
        // A speculative qualifier must not advance syntax errors past
        // an unknown unqualified type.
        rule pg_type_schema() = quiet!{schema:$(word()) _ "." _ enabled(schema.eq_ignore_ascii_case(b"pg_catalog"))}
        rule type_name() -> &'static str
            = pg_type_schema()? name:pg_type_name() { name }
            / (kw("tinyint") / kw("int1")) { "tinyint" } / kw("smallint") { "smallint" }
            / (kw("mediumint") / kw("int3") / kw("middleint")) { "mediumint" }
            / (kw("int") / kw("integer")) { "int" } / kw("bigint") { "bigint" }
            / enabled(mode.postgres) kw("float") { "double" }
            / (kw("float") / kw("float4")) { "float" } / ((kw("double") / kw("float8")) kw("precision")?) { "double" }
            / kw("real") kw("precision")? { if mode.postgres || mode.real_as_float { "float" } else { "double" } }
            / (kw("decimal") / kw("dec") / kw("numeric") / kw("number") / kw("fixed")) { "decimal" }
            / kw("boolean") { "boolean" }
            / (kw("varcharacter") / (kw("char") / kw("character")) kw("varying")) { "varchar" }
            / (kw("char") / kw("character")) { "char" }
            / (kw("long") / kw("mediumtext")) kw("varbinary") { "mediumblob" }
            / (kw("long") / kw("mediumtext")) (kw("varchar") / kw("varcharacter"))? { "mediumtext" }
            / kw("blob") { "blob" }
            / kw("tinytext") { "tinytext" } / kw("tinyblob") { "tinyblob" }
            / kw("mediumblob") { "mediumblob" } / kw("string") { "string" }
            / kw("longtext") { "longtext" } / kw("longblob") { "longblob" }
            / kw("varbinary") { "varbinary" } / kw("binary") { "binary" }
            / kw("datetime") { "datetime" } / kw("timestamp") { "timestamp" }
            / kw("time") { "time" } / kw("date") { "date" } / kw("year") { "year" } / kw("json") { "json" }
            / kw("bit") { "bit" }
        rule type_size() -> Node = start:position!() text:syntax_text(<$([b'0'..=b'9']+)>) !cont() end:position!() _ {? Node::number(text, start, end) }
        rule fractional_type_size() -> Node
            = start:position!() text:syntax_text(<$([b'0'..=b'9']+ "." [b'0'..=b'9']* / "." [b'0'..=b'9']+)>) !cont() end:position!() _ {?
                Node::number(text,start,end)
            }
        rule string_length() -> Node = fractional_type_size() / type_size()
        rule charset_keyword() = kw("charset") / (kw("character") / kw("char")) kw("set")
        rule pg_cast_type() -> Node
            = start:position!() target:(
                enabled(mode.postgres) schema:qualified_ident() "." _ name:qualified_ident() { (Some(Node::name(schema)), name.text) }
                / name:pg_type_alias() { (None, name) })
              parameters:("(" _ values:(type_size() ++ ("," _)) ")" _ { values })? array:(enabled(mode.postgres) "[" _ type_size()? "]" _)* end:position!() {
                let (schema, name) = target;
                let name = if !array.is_empty() { format!("_{name}") } else {name};
                let mut children = parameters.unwrap_or_default();
                if let Some(schema) = schema { children.insert(0, schema); }
                Node::new(Kind::CastType,children).text(name).at(start,end)
            }
        rule pg_type_alias() -> String
            = (kw("smallint") { "int2".into() } / (kw("int") / kw("integer")) { "int4".into() }
                / kw("bigint") { "int8".into() } / kw("boolean") { "bool".into() }
                / kw("real") { "float4".into() } / kw("double") kw("precision") { "float8".into() }
                / kw("decimal") { "numeric".into() }
                / kw("character") kw("varying") { "varchar".into() }
                / "\"char\"" _ { "\"char\"".into() }
                / (kw("char") / kw("character")) { "char".into() }
                / value:syntax_text(<$(word())>) _ { value.to_ascii_lowercase() }
                / value:ident() { value.text })
        rule cast_type() -> Node
            = start:position!() (kw("nchar") / kw("national") (kw("char") / kw("character")))
                parameters:("(" _ value:string_length() ")" _ { vec![value] })? end:position!() {?
                let mut value=Node::data_type("char",parameters.unwrap_or_default(),None,false,start,end)?;
                value.kind=Kind::CastType;
                value.children.push(Node::new(Kind::Charset,vec![]).text("utf8mb4".into()));
                Ok(value)
            }
            / start:position!() name:(kw("signed") (kw("int") / kw("integer"))? { "signed" }
                / kw("unsigned") (kw("int") / kw("integer"))? { "unsigned" } / kw("binary") { "binary" }
                / (kw("char") / kw("character")) { "char" }
                / (kw("decimal") / kw("dec") / kw("numeric") / kw("number") / kw("fixed")) { "decimal" }
                / (kw("double") kw("precision")? / kw("float8")) { "double" } / (kw("float") / kw("float4")) { "float" } / kw("json") { "json" }
                / kw("datetime") { "datetime" } / kw("date") { "date" } / kw("time") { "time" } / kw("year") { "year" })
            parameters:("(" _ values:(enabled(matches!(name,"char"|"binary")) value:string_length() { vec![value] }
                / values:(type_size() ++ ("," _)) { values }) ")" _ { values })?
            charset:(enabled(name=="char") charset_keyword() !kw("default") value:charset_name() {
                let literal=value.kind==Kind::String;value.with_kind(Kind::Charset).value(u64::from(literal))
            })? (enabled(name=="char" && charset.is_none()) kw("binary"))? end:position!() {?
                let mut parameters=parameters.unwrap_or_default();
                let max=match name { "signed"|"unsigned"|"double"|"json" => 0,"decimal" => 2,_ => 1 };
                if parameters.len()>max { Err("invalid cast type parameters") }
                else { parameters.extend(charset);Ok(Node::new(Kind::CastType,parameters).text(name.into()).at(start,end)) }
            }
            / !kw("geometry") value:geometry_type() { value.with_kind(Kind::CastType) }
        rule serial_type() -> Node
            = enabled(mode.postgres) start:position!() name:(
                (kw("smallserial") / kw("serial2")) { "smallint" }
                / (kw("serial") / kw("serial4")) { "int" }
                / (kw("bigserial") / kw("serial8")) { "bigint" }) end:position!() {?
                Node::data_type(name, vec![], None, false, start, end)
            }
            / enabled(!mode.postgres) start:position!() kw("serial") end:position!() {?
                Node::data_type("bigint",vec![],Some(true),false,start,end)
            }
        rule national_type(routine: bool) -> Node = start:position!() name:(
                (kw("nvarchar") / kw("nchar") (kw("varchar") / kw("varcharacter"))
                    / kw("national") ((kw("char") / kw("character")) kw("varying") / kw("varchar") / kw("varcharacter"))) { "varchar" }
                / (kw("nchar") / kw("national") (kw("char") / kw("character"))) { "char" })
            parameters:("(" _ value:string_length() ")" _ { vec![value] })?
            binary:kw("binary")? collation:(enabled(routine) kw("collate") value:collation_name() { value.with_kind(Kind::Collation) })? end:position!() {?
                let parameters=parameters.unwrap_or_else(|| if routine { vec![Node::new(Kind::Int,vec![]).value(1)] } else { vec![] });
                let mut value=Node::data_type(name,parameters,None,false,start,end)?;
                value.children.push(Node::new(Kind::Charset,vec![]).text("utf8mb4".into()));
                if binary.is_some() { value.children.push(Node::new(Kind::BinaryAttribute,vec![]).value(1)); }
                value.children.extend(collation);
                Ok(value)
            }
        rule routine_data_type() -> Node = serial_type() / national_type(true)
            / value:data_type() collation:(enabled(matches!(value.kind,Kind::EnumType|Kind::SetType)
                    || matches!(value.text.as_str(),"char"|"varchar"|"tinytext"|"text"|"mediumtext"|"longtext"|"string"))
                kw("collate") value:collation_name() { value.with_kind(Kind::Collation) })? end:position!() {
                    let mut value=value;
                    value.children.extend(collation);
                    value.end=end;
                    value
                }
        rule data_type() -> Node = collection_type(0)
        rule collection_type(level: usize) -> Node = depth(level) start:position!() value:(
                kw("array") "(" _ value:collection_type(level+1) ")" end:position!() _ {
                    Node::new(Kind::CollectionType,vec![value]).at(start,end)
                }
                / kw("vector") "(" _ length:type_size() ")" end:position!() _ {
                    Node::new(Kind::CollectionType,vec![length]).value(1).at(start,end)
                }
                / kw("map") "(" _ key:collection_type(level+1) "," _ value:collection_type(level+1) ")" end:position!() _ {
                    Node::new(Kind::CollectionType,vec![key,value]).value(2).at(start,end)
                }
                / kw("sparsevector") { Node::new(Kind::CollectionType,vec![]).value(3).at(start,start+12) }
                / scalar_type()
            ) dimensions:("[" _ (enabled(mode.postgres) type_size())? "]" end:position!() _ { end })* {?
                dimensions.into_iter().try_fold(value,|value,end| Node::new(Kind::CollectionType,vec![value]).expression(start,end))
            }
        // Preserve the identifier separately from the storage declaration.
        // Catalog lookup (including missing schema errors) needs a snapshot.
        rule declared_type() -> (&'static str, Option<Node>)
            = enabled(mode.postgres) target:(
                schema:qualified_ident() "." _ name:qualified_ident() { (Some(Node::name(schema)), name) }
                / &(pg_type_name() / kw("interval")) name:qualified_ident() { (None, name) }
                / !type_name() name:ident() { (None, name) }
            ) {
                let (schema, name) = target;
                let physical = match name.text.as_str() {
                    "float4" => "float", "float8" => "double", "date" => "date", "timestamp" => "timestamp",
                    "int2" => "smallint", "int4" => "int", "int8" => "bigint",
                    "bool" => "bool", "varchar" => "varchar", "bpchar" => "char", "text" => "text",
                    _ => "named",
                };
                let reference = Node::new(Kind::TypeReference, schema.into_iter().collect()).text(name.text);
                (physical, Some(reference))
            }
            / name:type_name() { (name, None) }
        rule scalar_type() -> Node
            = start:position!() kind:(kw("enum") { Kind::EnumType } / kw("set") { Kind::SetType })
                "(" _ values:((binary_literal() / string()) ++ ("," _)) ")" _ binary:(kw("binary") { Node::new(Kind::BinaryAttribute,vec![]).value(1) })?
                charset:(charset_keyword() !kw("default") value:charset_name() { value.with_kind(Kind::Charset) })? end:position!() {
                    Node::new(kind,vec![Node::optional(charset),Node::missing(),Node::optional(binary),Node::new(Kind::StringList,values)]).at(start,end)
                }
            / enabled(!mode.postgres) g:geometry_type() { g }
            / national_type(false)
            / start:position!() declaration:declared_type() name:({ declaration.0 })
            parameters:("(" _ values:(enabled(matches!(name,"char"|"varchar"|"binary"|"varbinary"|"text"|"blob"))
                value:string_length() { vec![value] } / enabled(name=="float") value:fractional_type_size() { vec![value] }
                / values:(type_size() ++ ("," _)) { values }) ")" _ { values })?
            unsigned:(kw("unsigned") { true } / kw("signed") { false })? zerofill:kw("zerofill")? binary:kw("binary")?
            charset:(charset_keyword() !kw("default") value:charset_name() { value.with_kind(Kind::Charset) })? end:position!() {?
                let span=crate::Span { start,end };
                let mut value=Node::data_type(name, parameters.unwrap_or_default(), unsigned, zerofill.is_some(), start, end)
                    .map_err(|message| diagnostics.record(message,span,end))?;
                if (binary.is_some() || charset.is_some())
                    && !matches!(name,"char"|"varchar"|"tinytext"|"text"|"mediumtext"|"longtext"|"string") {
                    return Err(diagnostics.record("character type",span,end));
                }
                if binary.is_some() { value.children.push(Node::new(Kind::BinaryAttribute,vec![]).value(1)); }
                value.children.extend(charset);
                value.children.extend(declaration.1);
                Ok(value)
            }
        rule pg_not_null() -> Node
            = enabled(mode.postgres) name:(kw("constraint") name:ident() { name })?
              kw("not") kw("null") column:ident() local:(kw("no") kw("inherit"))? {
                let node = Node::new(Kind::NotNull, vec![Node::name(column)]).value(local.is_some().into());
                if let Some(name) = name { node.text(name.text) } else { node }
            }
        rule nulls_not_distinct() -> bool
            = enabled(mode.postgres) kw("nulls") neg:kw("not")? kw("distinct") { neg.is_some() }
        rule generated_column_attribute() -> Node
            = kw("not") kw("null") local:(enabled(mode.postgres) kw("no") kw("inherit"))? {
                Node::new(Kind::NotNull, vec![]).value(local.is_some().into())
            }
            / start:position!() kw("null") end:position!() { Node::new(Kind::Nullable, vec![]).at(start,end) }
            / kw("visible") { Node::new(Kind::ColumnVisible, vec![]) }
            / kw("invisible") { Node::new(Kind::ColumnInvisible, vec![]) }
            / kw("constraint") name:ident() kw("unique") nnd:nulls_not_distinct() {
                Node::new(Kind::UniqueKey,vec![]).text(name.text).value(nnd.into())
            }
            / kw("constraint") name:ident() kind:(kw("primary") kw("key") { Kind::ColumnPrimaryKey }
                / kw("unique") { Kind::UniqueKey } / kw("not") kw("null") { Kind::NotNull })
                local:(enabled(mode.postgres && kind == Kind::NotNull) kw("no") kw("inherit"))? {
                Node::new(kind, vec![]).text(name.text).value(local.is_some().into())
            }
            / kw("primary")? kw("key") { Node::new(Kind::ColumnPrimaryKey, vec![]) }
            / kw("unique") kw("key")? nnd:nulls_not_distinct()? { Node::new(Kind::UniqueKey, vec![]).value(nnd.unwrap_or(false).into()) }
            / kw("comment") value:string() { Node::new(Kind::ColumnComment, vec![value]) }
            / kw("srid") value:type_size() { Node::new(Kind::Srid,vec![value]) }
            / value:check_constraint() (enabled(mode.postgres) kw("not") kw("valid"))? { value }
        rule current_timestamp() -> Node
            = &(keyword("current_timestamp") / keyword("now") / keyword("localtime") / keyword("localtimestamp"))
                value:atom(0) {?
                    if value.kind==Kind::CurrentTimestamp { Ok(value) }
                    else { Err("CURRENT_TIMESTAMP") }
                }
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
        rule column_attribute() -> Node
            = enabled(mode.postgres) identity:identity_definition() { identity }
            / constraint:constraint_name()? key:reference_clause() {
                ddl::ForeignKey { constraint, ..key }.into_node()
            }
            / generated_column_attribute()
            / enabled(mode.postgres) storage:pg_storage() { storage }
            / storage_chunk()
            / kw("auto_increment") { Node::new(Kind::AutoIncrement, vec![]) }
            / begin:position!() kw("default") value:expr(0) end:position!() { Node::new(Kind::ColumnDefault, vec![value]).at(begin,end) }
            / kw("on") kw("update") value:current_timestamp() { Node::new(Kind::OnUpdate,vec![value]) }
            / kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) }
            / kw("column_format") (kw("default") / kw("fixed") / kw("dynamic")) { Node::missing() }
            / kw("storage") (kw("default") / kw("disk") / kw("memory")) { Node::missing() }
            / kw("skip_index") "(" _ ("," _ &skip_index_kind())? kinds:(skip_index_kind() ** ("," _)) ")" _ {
                Node::new(Kind::ColumnSkipIndex,kinds)
            }
        rule skip_index_kind() -> Node
            = kw("min_max") { Node::new(Kind::SkipIndexMinMax,vec![]) }
            / kw("sum") { Node::new(Kind::SkipIndexSum,vec![]) }
        rule primary_key_header() -> String
            = kw("constraint") name:ident()? kw("primary") kw("key") { name.map(|n| n.text).unwrap_or_default() }
            / kw("primary") kw("key") name:ident()? { name.map(|n| n.text).unwrap_or_default() }
        rule like_option() -> u64
            = kw("defaults") { 1 } / kw("constraints") { 2 } / kw("indexes") { 4 }
            / kw("generated") { 8 } / kw("identity") { 16 } / kw("comments") { 32 }
            / kw("statistics") { 64 } / kw("storage") { 128 } / kw("compression") { 256 }
            / kw("all") { 511 }
        rule like_clause() -> Node
            = enabled(mode.postgres) kw("like") name:relation_name()
                options:(include:(kw("including") { true } / kw("excluding") { false })
                    flag:like_option() { (include,flag) })* {?
                let mask = options.into_iter().fold(0, |bits,(include,flag)| if include {bits|flag} else {bits & !flag});
                Ok(Node::new(Kind::TableLikeSource,vec![Node::relation(name)?]).value(mask))
            }
        rule pg_exclusion() -> Node
            = enabled(mode.postgres) name:(kw("constraint") n:ident() { Node::name(n) })?
                kw("exclude") (kw("using") kw("btree"))? "(" _
                keys:((key:index_column(false, false) kw("with") "=" _ { key }) ++ ("," _)) ")" _
                include:index_include()?
                predicate:(kw("where") "(" _ condition:expr(0) ")" _ { condition })? {
                Node::new(Kind::PgExclusion, vec![
                    Node::optional(name), Node::optional(predicate), Node::new(Kind::IndexColumns, keys),
                    Node::new(Kind::IndexInclude, include.unwrap_or_default()),
                ])
            }
        rule table_element() -> Node
            = like_clause()
            / pg_exclusion()
            / pg_not_null()
            / value:check_constraint() (enabled(mode.postgres) kw("not") kw("valid"))? { value }
            / foreign_key()
            / constraint:primary_key_header() method:index_method()? "(" _ names:(ident() ++ ("," _)) ")" _
                include:index_include()? method_end:index_method()? comment:(kw("comment") value:string() { value })? {
                let mut args = vec![Node::new(Kind::ColumnList, names.into_iter().map(Node::name).collect()), Node::optional(method_end.or(method)), Node::optional(comment)];
                if let Some(names) = include { args.push(Node::new(Kind::IndexInclude,names)); }
                Node::new(Kind::PrimaryKey, args).text(constraint)
            }
            / index_definition(false)
            / column_definition()
        rule constraint_name() -> Node = kw("constraint") name:ident()? {
            Node::new(Kind::CheckConstraint,vec![name.map(Node::name).unwrap_or_else(Node::missing)])
        }
        rule reference_option() -> Node = kw("on") delete:(kw("update") { false } / kw("delete") { true })
            action:(kw("restrict") { Kind::Restrict } / kw("cascade") { Kind::Cascade }
                / kw("set") kw("null") { Kind::SetNull } / kw("no") kw("action") { Kind::NoAction }
                / kw("set") kw("default") { Kind::SetDefault }) {
                Node::new(Kind::ReferenceOption,vec![Node::new(action,vec![])]).value(u64::from(delete))
            }
        rule constraint_property() -> Node
            = enabled(mode.postgres) start:position!() property:(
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
                full:(kw("match") value:(kw("simple") { false } / kw("full") { mode.postgres } / enabled(!mode.postgres) kw("partial") { false }) { value })?
                options:reference_option()* properties:constraint_property()* {?
                Ok(ddl::ForeignKey {
                    columns:Vec::new(), parent:Node::relation(table)?,
                    parent_columns:parent.unwrap_or_default().into_iter().map(Node::name).collect(),
                    properties, actions:options, constraint:None, index_name:None, match_full:full.unwrap_or(false),
                })
            }
        rule foreign_key() -> Node = constraint:constraint_name()? kw("foreign") kw("key") index:ident()?
            "(" _ columns:(ident() ++ ("," _)) ")" _ key:reference_clause() {
                ddl::ForeignKey {
                    columns:columns.into_iter().map(Node::name).collect(),
                    constraint, index_name:index.map(Node::name), ..key
                }.into_node()
            }
        rule check_state() -> Kind
            = kw("not") kw("enforced") { Kind::NotEnforced } / kw("enforced") { Kind::Enforced }
        rule add_check() -> Node = kw("add") value:check_constraint() invalid:(kw("not") kw("valid"))? { value.value(if invalid.is_some() { 2 } else { 1 }) }
        rule validate_constraint() -> Node = kw("validate") kw("constraint") name:ident() { Node::new(Kind::ValidateConstraint,vec![Node::name(name)]) }
        rule drop_constraint() -> Node = kw("drop") kw("constraint") present:if_exists()? name:ident() behavior:drop_behavior() { Node::new(Kind::DropConstraint,vec![Node::name(name)]).value(behavior | present.is_some() as u64) }
        rule check_constraint() -> Node = name:constraint_name()?
            kw("check") "(" _ start:position!() value:expr(0) end:position!() ")" _
            local:(enabled(mode.postgres) kw("no") kw("inherit"))?
            state:(check_state() / &(kw("not") kw("valid")) { Kind::Enforced } / !kw("not") { Kind::Enforced })
            duplicate:(enabled(mode.postgres) offset:position!() state:check_state() end:position!() { Node::new(state,vec![]).at(offset,end) })? {
                let enforcement = Node::new(state,duplicate.into_iter().collect()).value(local.is_some().into());
                Node::new(Kind::CheckConstraint,vec![Node::optional(name),value.at(start,end),enforcement]).value(1)
            }
        rule pg_column_attribute() -> Node
            = begin:position!() kw("generated") kw("always") kw("as") "(" _ start:position!() value:expr(0) end:position!() ")" _
              storage:(kw("virtual") { Kind::VirtualColumn } / kw("stored") { Kind::StoredColumn })? finish:position!() {
                let mut nodes = vec![value.at(start,end)];
                nodes.extend(storage.map(|kind| Node::new(kind,vec![])));
                Node::new(Kind::GeneratedColumn, nodes).at(begin,finish)
            }
            / column_attribute()
        rule column_definition() -> Node
            = name:column() data_type:serial_type() attributes:column_attribute()* position:column_position()? {
                let mut attributes=attributes;
                if mode.postgres {
                    attributes.push(Node::new(Kind::SerialColumn, vec![]));
                } else {
                    attributes.extend([Node::new(Kind::NotNull,vec![]),Node::new(Kind::AutoIncrement,vec![]),Node::new(Kind::UniqueKey,vec![])]);
                }
                ddl::Column { name, data_type, tail:ddl::ColumnTail { attributes, position, ..Default::default() } }.into_node()
            }
            / name:column() data_type:data_type() tail:(
                enabled(mode.postgres)
                collation:(kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })?
                attributes:pg_column_attribute()* position:column_position()? {
                    ddl::ColumnTail::postgres(attributes, position, collation)
                }
                / collation:(kw("collate") value:expression_collation() { value.with_kind(Kind::Collation) })?
                generated:(kw("generated") kw("always"))?
                kw("as") "(" _ start:position!() value:expr(0) end:position!() ")" _
                storage:(kind:(kw("virtual") { Kind::VirtualColumn } / kw("stored") { Kind::StoredColumn }) { Node::new(kind,vec![]) })?
                attributes:generated_column_attribute()* position:column_position()? {
                    ddl::ColumnTail {
                        attributes, position, collation,
                        generation:Some(ddl::GeneratedColumn { expression:value.at(start,end), storage, always:generated.is_some(), offset:start }),
                    }
                }
                / attributes:column_attribute()* position:column_position()? {
                    ddl::ColumnTail { attributes, position, ..Default::default() }
                }) {
                ddl::Column { name, data_type, tail }.into_node()
            }
        rule column_position() -> Node
            = kw("first") { Node::new(Kind::ColumnFirst,vec![]) }
            / kind:(kw("before") { Kind::ColumnBefore } / kw("after") { Kind::ColumnAfter }) name:ident() { Node::new(kind,vec![Node::name(name)]) }
        rule parallel_option() -> Node
            = kw("parallel") ("=" _)? value:type_size() {
                Node::new(Kind::Parallel,vec![value])
            }
            / kw("noparallel") { Node::new(Kind::Parallel,vec![Node::new(Kind::Int,vec![]).value(1)]) }
        rule storage_chunk() -> Node = kw("chunk") value:(string() / type_size()) {
            Node::new(Kind::StorageChunk,vec![value])
        }
        rule json_storage() -> Node = kw("json") "(" _ column:ident() ")" _ kw("store") kw("as")
            "(" _ chunks:storage_chunk()+ ")" _ {
                let mut children=vec![Node::name(column)];children.extend(chunks);
                Node::new(Kind::JsonStorage,children)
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
            = enabled(mode.postgres) kw("inherits") "(" _
                parents:((name:relation_name() {? Node::relation(name) }) ++ ("," _)) ")" _ {
                Node::new(Kind::Inherits, parents)
            }
        rule pg_relation_options() -> Node
            = enabled(mode.postgres) kw("with") "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgRelationOptions, items)
            }
            / enabled(mode.postgres) kw("without") kw("oids") { Node::new(Kind::PgRelationOptions, vec![]) }
        rule table_option() -> Node
            = kw("organization") ("=" _)? kind:(kw("index") { Kind::OrganizationIndex } / kw("heap") { Kind::OrganizationHeap }) { Node::new(Kind::Organization,vec![Node::new(kind,vec![])]) }
            / kw("default")? charset_keyword() ("=" _)? value:charset_name() { Node::new(Kind::TableCharset,vec![value]) }
            / kw("default")? kw("collate") ("=" _)? value:collation_name() { value.with_kind(Kind::Collation) }
            / parallel_option()
            / read_access()
            / kw("engine") ("=" _)? value:collation_name() { Node::new(Kind::Engine,vec![value]) }
            / kind:(kw("progressive_merge_num") { Kind::ProgressiveMergeNum }
                / kw("auto_increment_cache_size") { Kind::AutoIncrementCacheSize }) ("=" _)? value:type_size() {
                Node::new(kind,vec![value])
            }
            / kw("delay_key_write") ("=" _)? kw("all") { Node::missing() }
            / kw("pack_keys") ("=" _)? kw("default") { Node::missing() }
            / (kw("checksum") / kw("avg_row_length") / kw("delay_key_write") / kw("pack_keys")
                / kw("key_block_size") / kw("max_rows") / kw("min_rows")) ("=" _)? type_size() { Node::missing() }
            / (kw("stats_auto_recalc") / kw("stats_persistent") / kw("stats_sample_pages"))
                ("=" _)? (kw("default") / type_size()) { Node::missing() }
            / (kw("password") / kw("connection") / (kw("data") / kw("index")) kw("directory"))
                ("=" _)? string() { Node::missing() }
            / kw("insert_method") ("=" _)? (kw("no") / kw("first") / kw("last")) { Node::missing() }
            / kw("union") ("=" _)? "(" _ (relation_name() ** ("," _)) ")" _ { Node::missing() }
            / kw("micro_index_clustered") ("=" _)? value:(kw("true") { 1 } / kw("false") { 0 }) {
                Node::new(Kind::MicroIndexClustered,vec![Node::new(Kind::Bool,vec![]).value(value)])
            }
            / json_storage()
            / kind:(kw("compression") { Kind::Compression } / kw("comment") { Kind::ColumnComment }
                / kw("semistruct_encoding_type") { Kind::SemistructEncodingType }
                / kw("table_mode") { Kind::TableMode }) ("=" _)? value:string() { Node::new(kind,vec![value]) }
            / kw("auto_increment") ("=" _)? value:(fractional_type_size() / type_size()) {
                Node::new(Kind::TableAutoIncrement,vec![value])
            }
            / kind:(kw("block_size") { Kind::BlockSize }
                / kw("tablet_size") { Kind::TabletSize } / kw("pctfree") { Kind::PctFree }
                / (kw("lob_inrow_threshold") / kw("default_lob_inrow_threshold")) { Kind::LobInrowThreshold }) ("=" _)? value:type_size() { Node::new(kind,vec![value]) }
            / kw("row_format") ("=" _)? value:(kw("redundant") { 1 } / kw("compact") { 2 }
                / (kw("dynamic") / kw("default")) { 3 } / kw("compressed") { 4 } / kw("condensed") { 5 }) {
                    Node::new(Kind::StoreFormat,vec![Node::new(Kind::HiddenInt,vec![]).value(value)])
                }
        rule database_option() -> Node
            = kw("default")? charset_keyword() ("=" _)? !kw("default") value:charset_name() { value.with_kind(Kind::Charset) }
            / kw("default")? kw("collate") ("=" _)? value:collation_name() { value.with_kind(Kind::Collation) }
            / read_access()
        rule index_method() -> Node = kw("using") value:(kw("btree") { Node::missing() } / kw("hash") { Node::new(Kind::UsingHash,vec![]) }) { value }
        rule index_column(fulltext: bool, allow_opclass: bool) -> Node = value:(&(ident() "(" _ ![b'0'..=b'9']) start:position!() value:expr(0) end:position!() { (value.at(start,end),Node::missing()) }
                / name:ident() prefix:("(" _ value:type_size() ")" _ { value })? { (Node::name(name),Node::optional(prefix)) }
                / "(" _ start:position!() value:expr(0) end:position!() ")" _ { (value.at(start,end),Node::missing()) })
            class:(enabled(allow_opclass) !(kw("asc") / kw("desc") / kw("nulls")) name:relation_name() {? Node::relation(name) })?
            direction:(start:position!() kind:(kw("asc") { Kind::Asc } / enabled(!fulltext) kw("desc") { Kind::Desc }) end:position!() { Node::new(kind,vec![]).at(start,end) })? {
                let direction=Node::optional(direction);
                let mut parts = vec![value.0, value.1, direction];
                parts.extend(class);
                Node::new(Kind::IndexColumn, parts)
            }
        rule index_visibility() -> Node
            = visibility:(kw("visible") { 0 } / kw("invisible") { 1 }) { Node::new(Kind::IndexVisibility,vec![]).value(visibility) }
        rule index_option() -> Node
            = global:(kw("global") { true } / kw("local") { false }) {
                Node::new(Kind::IndexScope,vec![Node::new(Kind::HiddenInt,vec![]).value(u64::from(global)),Node::new(Kind::String,vec![]).text(if global { "GLOBAL" } else { "LOCAL" }.into())])
            }
            / kw("storing") "(" _ names:(ident() ++ ("," _)) ")" _ { Node::new(Kind::StoringColumns,names.into_iter().map(Node::name).collect()) }
            / index_visibility()
            / index_method()
            / parallel_option()
            / kw("comment") value:string() { Node::new(Kind::ColumnComment,vec![value]) }
            / kw("block_size") ("=" _)? value:type_size() { Node::new(Kind::BlockSize,vec![value]) }
            / kw("key_block_size") ("=" _)? type_size() { Node::missing() }
            / kw("with") kw("rowid") { Node::missing() }
            / kw("with") value:vector_parameter_list() { value }
        rule fulltext_property() -> Node
            = kind:(kw("min_token_size") { Kind::ParserMinTokenSize } / kw("max_token_size") { Kind::ParserMaxTokenSize }
                / kw("ngram_token_size") { Kind::ParserNgramTokenSize } / kw("min_ngram_size") { Kind::ParserMinNgramSize }
                / kw("max_ngram_size") { Kind::ParserMaxNgramSize }) "=" _ value:type_size() { Node::new(kind,vec![value]) }
            / kind:(kw("stopword_table") { Kind::ParserStopwordTable } / kw("dict_table") { Kind::ParserDictTable }
                / kw("quantifier_table") { Kind::ParserQuantifierTable } / kw("ik_mode") { Kind::ParserIkMode }) "=" _ value:string() { Node::new(kind,vec![value]) }
        rule fulltext_option() -> Node
            = kw("with") kw("parser") name:ident() { Node::new(Kind::ParserName,vec![Node::name(name)]) }
            / kw("parser_properties") ("=" _)? "(" _ values:(fulltext_property() ++ ("," _ / "")) ")" _ { Node::new(Kind::ParserProperties,values) }
        rule index_include() -> Vec<Node>
            = enabled(mode.postgres) kw("include") "(" _ names:(ident() ++ ("," _)) ")" _ {
                names.into_iter().map(Node::name).collect()
            }
        rule index_kind() -> u64 = kw("unique") { 1 } / kw("spatial") { 2 } / kw("fulltext") { 3 } / kw("vector") { 6 }
        rule index_definition(allow_constraint_partition: bool) -> Node
            = constraint:(kw("constraint") name:ident()? { name })?
            kind:(kind:index_kind() (enabled(kind!=6) (kw("key") / kw("index"))? / (kw("key") / kw("index"))) { kind }
                / (kw("key") / kw("index")) { 0 }) enabled(constraint.is_none() || kind==1)
            nnd:(enabled(kind==1) x:nulls_not_distinct() { x })?
            name:ident()? method:(enabled(kind!=6) value:index_method() { value })? "(" _ columns:(index_column(kind==3, false) ++ ("," _)) ")" _ include:(enabled(kind==1) cols:index_include() {cols})? options:index_options(kind==3)
            partition:(enabled(kind<2 && (constraint.is_none() || allow_constraint_partition)) value:partition_option() { value })? {
                ddl::Index {
                    kind:kind | (u64::from(nnd.unwrap_or(false)) << 3), name:name.or(constraint.flatten()).map(Node::name), table:None, columns, options, method, partition, predicate:None, include:include.unwrap_or_default(),
                    if_not_exists:false, hints:vec![],
                }.into_node()
            }
        rule index_options(fulltext: bool) -> Node = values:((index_option() / enabled(fulltext) value:fulltext_option() { value })*) {
            Node::list(Kind::TableOptions,values.into_iter().filter(|value| value.kind!=Kind::Missing).collect())
        }
        rule pg_partition_element() -> Node = check_constraint()
            / name:ident() (kw("with") kw("options"))? options:column_attribute()+ {
                Node::new(Kind::PgPartitionColumn,options).text(name.text).at(name.start,name.end)
            }
        rule pg_partition_column() -> Node
            = expression:collated(0) class:relation_name()? {?
                let mut args = vec![expression];
                if let Some(class) = class { args.push(Node::relation(class)?); }
                Ok(Node::new(Kind::PgPartitionElement,args))
            }
        rule pg_partition_key() -> Node = enabled(mode.postgres) kw("partition") kw("by")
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

        rule partition_header(sub: bool) -> ddl::Partition = kind:(kw("key") { Kind::KeyPartition } / kw("hash") { Kind::HashPartition }
                / kw("range") columns:kw("columns")? { if columns.is_some() { Kind::RangeColumnsPartition } else { Kind::RangePartition } }
                / kw("list") columns:kw("columns")? { if columns.is_some() { Kind::ListColumnsPartition } else { Kind::ListPartition } })
            "(" _ start:position!() expressions:(enabled(kind==Kind::KeyPartition) names:(ident() ** ("," _)) { names.into_iter().map(Node::name).collect() }
                / enabled(matches!(kind,Kind::RangeColumnsPartition|Kind::ListColumnsPartition)) names:(ident() ++ ("," _)) { names.into_iter().map(Node::name).collect() }
                / enabled(matches!(kind,Kind::HashPartition|Kind::RangePartition|Kind::ListPartition)) value:expr(0) { vec![value] }) enabled(!(sub && kind==Kind::KeyPartition && expressions.is_empty())) ")" _ {?
                let end=expressions.last().map_or(start,|expression| expression.end);
                let hash=matches!(kind,Kind::KeyPartition|Kind::HashPartition);
                let expression=if hash {
                    Node::named_call(if kind==Kind::KeyPartition { Kind::PartitionKeyFunction } else { Kind::PartitionHashFunction },
                        Node::new(Kind::Ident,vec![]).text(if kind==Kind::KeyPartition { "partition_key" } else { "partition_hash" }.into()),expressions)
                } else { Node::new(Kind::ExprList,expressions) };
                Ok(ddl::Partition { kind, expression, start, end, count:None, elements:None, subpartition:None, template:false })
            }
        rule partition_count() -> Node = kw("partitions") value:type_size() { value }
        rule partition_options() -> (Option<Node>,Option<Node>)
            = count:partition_count() sub:subpartition_option()? { (Some(count),sub) }
            / sub:subpartition_option() count:partition_count()? { (count,Some(sub)) }
            / { (None,None) }
        rule partition_option() -> Node = kw("partition") kw("by") header:partition_header(false) options:partition_options()
            elements:partition_elements(header.kind,options.1.as_ref().map(|sub| sub.kind))? {?
                if matches!(header.kind,Kind::ListPartition|Kind::ListColumnsPartition) && elements.is_none() { return Err("list partitions"); }
                let partition=ddl::Partition { count:options.0, subpartition:options.1, elements, ..header };
                Ok(Node::new(Kind::PartitionOption,vec![partition.into_node()]))
            }
        rule subpartition_option() -> Node = kw("subpartition") kw("by") header:partition_header(true)
            template:(kw("subpartition") kw("template") elements:subpartition_elements(header.kind) { elements })?
            count:(enabled(template.is_none() && matches!(header.kind,Kind::KeyPartition|Kind::HashPartition)) kw("subpartitions") value:type_size() { value })? {
                ddl::Partition { template:template.is_some(), elements:template, count, ..header }.into_node()
            }
        rule partition_elements(kind: Kind,subkind: Option<Kind>) -> Node = "(" _
            elements:((kw("partition") value:partition_element(kind,subkind) { value }) ++ ("," _)) ")" _ {
                Node::new(Kind::Partitions,elements)
            }
        rule subpartition_elements(kind: Kind) -> Node = "(" _
            elements:((kw("subpartition") value:partition_element(kind,Some(Kind::Missing)) { value }) ++ ("," _)) ")" _ {
                let list=match kind {
                    Kind::KeyPartition|Kind::HashPartition => Kind::HashSubpartitions,
                    Kind::RangePartition|Kind::RangeColumnsPartition => Kind::RangeSubpartitions,
                    _ => Kind::ListSubpartitions,
                };
                Node::new(list,elements)
            }
        rule partition_element(kind: Kind,subkind: Option<Kind>) -> Node = name:relation_name()
            bound:(enabled(matches!(kind,Kind::RangePartition|Kind::RangeColumnsPartition)) kw("values") kw("less") kw("than")
                    values:("(" _ values:((kw("maxvalue") { Node::new(Kind::MaxValue,vec![]) } / expr(0)) ++ ("," _)) ")" _ { values }
                        / kw("maxvalue") { vec![Node::new(Kind::MaxValue,vec![])] }) { (Kind::RangePartitionElement,Node::new(Kind::ExprList,values)) }
                / enabled(matches!(kind,Kind::ListPartition|Kind::ListColumnsPartition)) kw("values") kw("in") "(" _
                    value:(kw("default") { Node::new(Kind::Default,vec![]) } / values:expr_list(0) { Node::new(Kind::ExprList,values) }) ")" _ { (Kind::ListPartitionElement,value) }
                / enabled(matches!(kind,Kind::KeyPartition|Kind::HashPartition)) { (Kind::HashPartitionElement,Node::missing()) })
            engine:(kw("engine") "=" _ value:collation_name() { Node::new(Kind::Engine,vec![value]) })?
            elements:(enabled(subkind!=Some(Kind::Missing)) values:(
                subpartition_elements(subkind.unwrap_or(Kind::RangePartition))
                / enabled(subkind.is_none()) value:(subpartition_elements(Kind::ListPartition)
                    / subpartition_elements(Kind::HashPartition)) { value }) { values })? {?
                Ok(ddl::PartitionEntry { kind:bound.0, name:Node::relation(name)?, values:bound.1, engine, subpartitions:elements }.into_node())
            }
        rule rename_table() -> Node = from:relation_name() kw("to") to:relation_name() {?
            Ok(Node::new(Kind::RenameTableAction,vec![Node::relation(from)?,Node::relation(to)?]))
        }
        rule alter_column() -> Node
            = kw("add") kw("column")? absent:if_not_exists()? values:("(" _ values:(column_definition() ++ ("," _)) ")" _ storage:json_storage()? {
                    let mut values=values;values.extend(storage);values
                } / value:column_definition() { vec![value] }) { Node::new(Kind::ColumnAdd,values).value(absent.is_some() as u64) }
            / kw("drop") kw("column")? present:if_exists()? name:column() behavior:drop_behavior() { Node::new(Kind::ColumnDrop,vec![name]).value(behavior | present.is_some() as u64) }
            / kw("modify") kw("column")? value:column_definition() { Node::new(Kind::ColumnModify,vec![value]) }
            / kw("change") kw("column")? name:column() value:column_definition() { Node::new(Kind::ColumnChange,vec![name,value]) }
            / kw("rename") (kw("column") / enabled(mode.postgres)) from:ident() kw("to") to:ident() {?
                let (start,end)=(from.start,from.end);
                Ok(Node::new(Kind::ColumnRename,vec![Node::column(vec![from],false,start,end)?,Node::name(to)]))
            }
            / kw("alter") kw("column")? name:column() action:(kw("set") { 1 } / kw("drop") { 0 }) kw("not") kw("null") {
                Node::new(Kind::ColumnAlter,vec![name]).value(action)
            }
            / kw("alter") kw("column")? name:column() (kw("set") kw("data"))? kw("type") ty:data_type()
                collation:(enabled(mode.postgres) at:position!() kw("collate") value:expression_collation() {
                    let end = value.end;
                    value.with_kind(Kind::Collation).at(at, end)
                })?
                using:(kw("using") value:expr(0) { value })? {
                let mut parts = vec![name,ty];
                parts.extend(collation);
                parts.extend(using);
                Node::new(Kind::ColumnAlter,parts).value(1)
            }
            / enabled(mode.postgres) kw("alter") kw("column")? name:column() expr:(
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
            = !kw("vector") value:index_definition(true) { value.with_kind(Kind::IndexAdd) }
            / constraint:(kw("constraint") name:ident() { Node::name(name) })? kw("primary") kw("key") "(" _ names:(ident() ++ ("," _)) ")" _ include:index_include()? options:index_options(false) {
                let mut args = vec![Node::new(Kind::ColumnList,names.into_iter().map(Node::name).collect()),options,Node::optional(constraint)];
                if let Some(names) = include { args.push(Node::new(Kind::IndexInclude,names)); }
                Node::new(Kind::PrimaryKey,args)
            }
        rule alter_index() -> Node
            = kw("add") value:(alter_key_definition()
                / "(" _ value:alter_key_definition() ")" _ { value }) { value }
            / kw("drop") (kw("index") / kw("key")) name:ident() { Node::new(Kind::IndexDrop,vec![Node::name(name)]) }
            / kw("drop") kw("primary") kw("key") { Node::new(Kind::PrimaryKeyDrop,vec![]) }
            / kw("rename") (kw("index") / kw("key")) from:ident() kw("to") to:ident() { Node::new(Kind::IndexRename,vec![Node::name(from),Node::name(to)]) }
            / keyword("alter") hint_slot() kw("index") name:ident() value:(
                index_visibility()
                / value:parallel_option() { Node::new(Kind::IndexParallel,value.into_children()) }) {
                let (kind,flags)=(value.kind,value.value);
                let mut children=vec![Node::name(name)];children.extend(value.into_children());
                Node::new(kind,children).value(flags)
            }
        rule partition_names(spaced: bool) -> Node = names:(ident() ++ ("," _ / enabled(spaced))) !"," { Node::new(Kind::Names,names.into_iter().map(Node::name).collect()) }
        rule alter_partition() -> Node
            = value:partition_option() { Node::new(Kind::Repartition,value.into_children()) }
            / kw("exchange") kw("partition") name:ident() kw("with") kw("table") table:relation_name() kw("without") kw("validation") {?
                Ok(Node::new(Kind::PartitionExchange,vec![Node::name(name),Node::relation(table)?]))
            }
            / kw("add") kw("partition") start:position!()
                values:(value:partition_elements(Kind::RangePartition,None) { value.with_kind(Kind::RangePartitions) }
                    / partition_elements(Kind::ListPartition,None)) end:position!() {
                Node::new(Kind::PartitionAdd,values.into_children()).at(start,end)
            }
            / kw("modify") kw("partition") parent:relation_name() kw("add") kw("subpartition")
                elements:(subpartition_elements(Kind::RangePartition) / subpartition_elements(Kind::ListPartition)) {?
                Ok(Node::new(Kind::SubpartitionAdd,vec![Node::relation(parent)?,elements]))
            }
            / truncate:(kw("truncate") { true } / kw("drop") { false })
                sub:(kw("subpartition") { true } / kw("partition") { false })
                names:(partition_names(truncate) / enabled(!truncate) "(" _ names:partition_names(false) ")" _ { names }) {
                let kind=match (sub,truncate) {
                    (false,false)=>Kind::PartitionDrop,(false,true)=>Kind::PartitionTruncate,
                    (true,false)=>Kind::SubpartitionDrop,(true,true)=>Kind::SubpartitionTruncate,
                };
                Node::new(kind,vec![names,Node::missing()])
            }
        rule pg_statistics(index: bool) -> Node
            = kw("alter") kw("column")? column:(
                start:position!() number:sequence_number() end:position!() {
                    Node::new(Kind::HiddenInt,vec![]).value(number).at(start,end)
                }
                / name:ident() { Node::name(name) }
            ) kw("set") kw("statistics") target:(kw("default") { u64::MAX } / sequence_number()) {
                Node::new(Kind::PgStatistics,vec![column,Node::new(Kind::HiddenInt,vec![]).value(target)]).value(index.into())
            }
        rule pg_alter_options() -> Node = enabled(mode.postgres) reset:(kw("set") { false } / kw("reset") { true })
                "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                    Node::new(Kind::PgRelationOptions, items).value(reset.into())
                }
        rule alter_action() -> Node
            = enabled(mode.postgres) kw("set") unlogged:(kw("logged") { false } / kw("unlogged") { true }) {
                Node::new(Kind::AlterPersistence, vec![]).value(unlogged.into())
            }
            / enabled(mode.postgres) kw("set") kw("schema") dest:ident() { Node::new(Kind::SetSchema, vec![]).text(dest.text) }
            / enabled(mode.postgres) kw("not") kw("of") { Node::new(Kind::TableOf, vec![]) }
            / enabled(mode.postgres) kw("of") ty:relation_name() {?
                Ok(Node::new(Kind::TableOf, vec![Node::relation(ty)?]))
            }
            / pg_alter_options()
            / add_check()
            / enabled(mode.postgres) kw("add")
                constraint:(kw("constraint") name:ident() { Node::name(name) })?
                start:position!() primary:(kw("primary") kw("key") { true } / kw("unique") { false })
                kw("using") kw("index") index:ident() end:position!() {
                Node::new(Kind::PgUsingIndex, constraint.into_iter().collect()).text(index.text).value(primary.into()).at(start,end)
            }
            / kw("add") value:pg_exclusion() { value }
            / enabled(mode.postgres) kw("replica") kw("identity")
              action:(kw("default") { Node::new(Kind::PgReplicaIdentity, vec![]).text("d".into()) }
                / kw("nothing") { Node::new(Kind::PgReplicaIdentity, vec![]).text("n".into()) }
                / kw("full") { Node::new(Kind::PgReplicaIdentity, vec![]).text("f".into()) }
                / kw("using") kw("index") idx:ident() {
                    Node::new(Kind::PgReplicaIdentity, vec![Node::name(idx)]).text("i".into())
                }) { action }
            / enabled(mode.postgres) kw("cluster") kw("on") index:ident() {
                Node::name(index).with_kind(Kind::PgCluster)
            }
            / enabled(mode.postgres) kw("set") kw("without") kw("cluster") {
                Node::new(Kind::PgCluster, vec![])
            }
            / enabled(mode.postgres) kw("set") kw("without") kw("oids") {
                Node::new(Kind::PgWithoutOids,vec![])
            }
            / enabled(mode.postgres) kw("alter") kw("column")? name:ident() kw("set") storage:pg_storage() {
                Node::new(storage.kind(),vec![storage]).text(name.text)
            }
            / enabled(mode.postgres) action:pg_statistics(false) { action }
            / enabled(mode.postgres) kw("alter") kw("column")? name:ident()
              reset:(kw("set") { false } / kw("reset") { true })
              "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgAttributeOptions,items).text(name.text).value(reset.into())
            }
            / enabled(mode.postgres) detach:kw("no")? kw("inherit") parent:relation_name() {?
                Ok(Node::new(Kind::PgInheritance, vec![Node::relation(parent)?]).value(detach.is_some().into()))
            }
            / enabled(mode.postgres) kw("owner") kw("to") name:ident() { Node::name(name).with_kind(Kind::PgOwner) }
            / enabled(mode.postgres) kw("rename") kw("constraint") src:ident() kw("to") dest:ident() {
                Node::new(Kind::RenameConstraint, vec![Node::name(src), Node::name(dest)])
            }
            / enabled(mode.postgres) kw("alter") kw("constraint") name:ident() local:kw("no")? kw("inherit") {
                Node::new(Kind::ConstraintInheritance, vec![Node::name(name)]).value(local.is_some().into())
            }
            / enabled(mode.postgres) kw("alter") kw("constraint") name:ident() properties:constraint_property()+ {
                Node::new(Kind::AlterConstraintProperties,properties).text(name.text)
            }
            / kw("add") value:pg_not_null() invalid:(kw("not") kw("valid"))? {
                let flags = value.value | (u64::from(invalid.is_some()) << 1);
                value.value(flags)
            }
            / validate_constraint()
            / kw("drop") (kw("check") / kw("constraint")) "(" _ names:(ident() ++ ("," _)) ")" _ {
                Node::new(Kind::CheckConstraintDrop,names.into_iter().map(Node::name).collect())
            }
            / kw("drop") kw("check") name:ident() { Node::new(Kind::CheckConstraintDrop,vec![Node::name(name)]) }
            / keyword("alter") hint_slot() check_only:(kw("check") { true } / kw("constraint") { false })
                name:ident() state:check_state() {
                Node::new(Kind::AlterCheckConstraint,vec![Node::name(name),Node::new(state,vec![])]).value(u64::from(check_only))
            }
            / value:(kw("add") value:foreign_key()
                invalid:(enabled(mode.postgres) kw("not") kw("valid") rest:constraint_property()* { rest })? {
                    let mut key = value;
                    if let Some(properties) = invalid {
                        key.children.extend(properties);
                        key = key.value(1);
                    }
                    key
                }
                / kw("drop") kw("foreign") kw("key") name:ident() { Node::new(Kind::ForeignKeyDrop,vec![Node::name(name)]) }) {
                value
            }
            / drop_constraint()
            / alter_index()
            / alter_column()
            / kw("force") { Node::new(Kind::TableForce,vec![]) }
            / kw("convert") kw("to") (kw("character") / kw("char")) kw("set") !kw("default")
                charset:charset_name() collation:(kw("collate") value:collation_name() { value })? {
                Node::new(Kind::ConvertTableCharset,vec![charset,Node::optional(collation)])
            }
            / kw("rename") kw("to")? name:relation_name() {? Ok(Node::new(Kind::TableRename,vec![Node::relation(name)?])) }
            / kw("set")? options:table_option()+ {
                Node::new(Kind::TableOptions,options.into_iter().filter(|option| option.kind!=Kind::Missing).collect())
            }
            / kw("algorithm") ("=" _)? (kw("default") / kw("inplace") / kw("copy") / kw("instant")) { Node::missing() }
            / kw("lock") ("=" _)? (kw("default") / kw("none") / kw("shared") / kw("exclusive")) { Node::missing() }
        rule view_definition() -> Node = view_mode:(keyword("create") hint_slot() replace:(kw("or") kw("replace"))? { (false,replace.is_some()) }
                / keyword("alter") hint_slot() { (true,false) })
            (kw("algorithm") "=" _ (kw("undefined") / kw("merge") / kw("temptable")))?
            definer:(kw("definer") "=" _ value:(kw("current_user") ("(" _ ")" _)? { Node::new(Kind::CurrentUser,vec![]) }
                / account()) { Node::new(Kind::Definer,vec![value]) })? (kw("sql") kw("security") kw("definer"))?
            temp:(enabled(mode.postgres) temporary())? kw("view") name:relation_name()
            columns:("(" _ names:(ident() ++ ("," _)) ")" _ { names })?
            options:(enabled(mode.postgres) kw("with") "(" _ items:(pg_relation_option() ++ ("," _)) ")" _ {
                Node::new(Kind::PgRelationOptions, items)
            })? kw("as")
            start:position!() query:select(0) end:position!()
            check:(kw("with") local:(kw("local") { true } / kw("cascaded") { false })? kw("check") kw("option") { if local==Some(true) { 1 } else { 2 } })? {?
                Ok(ddl::View {
                    relation:Node::relation(name)?, columns:columns.unwrap_or_default().into_iter().map(Node::name).collect(),
                    temporary:temp.is_some(), options, query:query.at(start,end), definer, replace:view_mode.1, alter:view_mode.0, check:check.unwrap_or(0),
                }.into_node())
            }
        rule outline_query_end(start: usize, end: usize) -> usize = #{|input: &[u8], pos| {
            let mut tokens = crate::prefix::Tokens::new(&input[start..end], mode);
            let mut last = 0;
            loop {
                match tokens.next() {
                    Ok(Some(token)) => last = token.end,
                    Ok(None) => break peg::RuleResult::Matched(pos, start + last),
                    Err(()) => break peg::RuleResult::Failed,
                }
            }
        }}
        rule outline_query() -> Node = start:position!() query:(select(0) / insert() / update() / delete())
            end:position!() end:outline_query_end(start,end) {
            query.at(start,end)
        }
        rule outline_body() -> ddl::OutlineBody
            = statement:outline_query() target:(kw("to") query:outline_query() { query })? {
                ddl::OutlineBody::Statement { statement,target }
            }
        rule outline_definition() -> Node
            = keyword("create") hint_slot() replace:(kw("or") kw("replace"))? format:kw("format")?
                kw("outline") name:ident() kw("on") body:(outline_body()
                    / value:string() kw("using") keyword("hint") hint_gap() start:position!() hints:hints() end:position!() {
                        ddl::OutlineBody::SqlId { value,hint:Node::new(Kind::Hints,hints).at(start,end) }
                    }) {?
                Ok(ddl::Outline { kind:Kind::CreateOutline,relation:Node::relation(vec![name])?,
                    body:Some(body),format:format.is_some(),replace:replace.is_some() }.into_node())
            }
            / kw("alter") format:kw("format")? kw("outline") name:ident() kw("add") body:outline_body() {?
                Ok(ddl::Outline { kind:Kind::AlterOutline,relation:Node::relation(vec![name])?,
                    body:Some(body),format:format.is_some(),replace:false }.into_node())
            }
            / kw("drop") format:kw("format")? kw("outline") name:relation_name() {?
                Ok(ddl::Outline { kind:Kind::DropOutline,relation:Node::relation(name)?,
                    body:None,format:format.is_some(),replace:false }.into_node())
            }
        rule operator_name() -> Node
            = schema:(s:qualified_ident() "." _ {s})? start:position!()
                symbol:syntax_text(<$([b'<'|b'>'|b'='|b'!'|b'~'|b'@'|b'#'|b'%'|b'^'|b'&'|b'|'|b'+'|b'-'|b'*'|b'/']+)>) end:position!() _ {?
                let text = if symbol == "!=" { "<>".into() } else { symbol.into() };
                Node::relation(schema.into_iter().chain([Name {text, quoted: true, start, end}]).collect())
            }

        rule operator_property() -> (usize,Node)
            = (kw("procedure") / kw("function")) "=" _ name:relation_name() {? Ok((0,Node::relation(name)?)) }
            / kw("leftarg") "=" _ ty:data_type() { (1,ty) }
            / kw("rightarg") "=" _ ty:data_type() { (2,ty) }
            / kw("restrict") "=" _ name:relation_name() {? Ok((3,Node::relation(name)?)) }

        rule operator_member() -> Node
            = kw("operator") number:sequence_number() name:operator_name()
                types:("(" _ left:data_type() "," _ right:data_type() ")" _ { vec![left, right] })? {
                let mut args = vec![name];
                args.extend(types.unwrap_or_default());
                Node::new(Kind::OperatorMember, args).value(number)
            }
            / kw("function") number:sequence_number() name:relation_name()
                "(" _ left:data_type() "," _ right:data_type() ")" _ {?
                Ok(Node::new(Kind::SupportMember, vec![left, right, Node::relation(name)?]).value(number))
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
            / (kw("inout") / kw("in") / kw("variadic"))? arg:sql_argument(false) { arg }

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

        rule output_parameter(allow_column: bool) -> Node
            = name:ident() ty:function_type(allow_column) { Node::new(Kind::FunctionArgument,vec![ty,Node::name(name)]).value(1) }

        rule input_parameter() -> Node
            = kw("in")? arg:sql_argument(true) default:((kw("default") / "=" _) value:expr(0) { value })? {
                let mut arg = arg;
                if let Some(value) = default {
                    if arg.children.len() == 1 { arg.children.push(Node::missing()); }
                    arg.children.push(value);
                }
                arg
            }

        // SQL routines currently support a single result projection. Capture
        // it separately so $n belongs to the routine, not the outer command.
        rule standard_sql_body() -> Node
            = kw("begin") kw("atomic") source:$(select(0)) ";" _ kw("end") {
                Node::new(Kind::String, vec![]).bytes(source.to_vec()).value(2)
            }
            / kw("return") value:$(expr(0)) {
                Node::new(Kind::String, vec![]).bytes([b"SELECT ".as_slice(),value].concat()).value(1)
            }

        rule sql_body() -> Node = string()

        rule function_strictness() -> bool
            = (kw("strict") / kw("returns") kw("null") kw("on") kw("null") kw("input")) { true }
            / kw("called") kw("on") kw("null") kw("input") { false }
        rule sql_function_option() -> (u8, Option<Node>)
            = kw("language") kw("sql") { (0,None) }
            / kw("language") kw("plpgsql") { (5,None) }
            / kw("language") kw("internal") { (13,None) }
            / kw("security") kw("definer") { (14,None) }
            / kw("security") kw("invoker") { (15,None) }
            / kw("set") kw("client_min_messages") ("=" _ / kw("to")) kw("error") { (16,None) }
            / kw("language") kw("wasm") { (17,None) }
            / kw("as") module:sql_body() "," _ symbol:sql_body() {
                (1,Some(Node::new(Kind::ExprList, vec![module, symbol])))
            }
            / kw("as") body:sql_body() { (1,Some(body)) }
            / kw("immutable") { (2,None) }
            / kw("parallel") code:(kw("unsafe") {8} / kw("restricted") {9} / kw("safe") {10}) { (code,None) }
            / kw("leakproof") { (11,None) }
            / kw("not") kw("leakproof") { (12,None) }
            / kw("stable") { (3,None) }
            / kw("volatile") { (4,None) }
            / strict:function_strictness() { (if strict {6} else {7},None) }

        rule block_depth(level: usize) = offset:position!() {? budget.block_depth(level, offset) }
        rule block_expr() -> BlockExpr
            = start:position!() value:expr(0) end:position!() { BlockExpr::new(start, end, &value) }
        rule block_predicate() -> BlockExpr
            = value:block_expr() tail:(&kw("from") block_read_tail() end:position!() { end })? {
                if let Some(end) = tail {
                    BlockExpr { span:crate::Span { start:value.span.start, end }, reference:None, row:None }
                } else {
                    value
                }
            }
        rule block_name() -> BlockName
            = &"$" p:parameter() { BlockName { label:None, name:String::from_utf8_lossy(p.as_text()).into_owned() } }
            / label:(name:qualified_ident() "." _ { name.text })? name:ident() { BlockName { label, name:name.text } }
        rule block_type() -> (Option<String>, String)
            = s:ident() "." _ ty:qualified_ident() { (Some(s.text), ty.text) }
            / ty:pg_type_alias() { (None, ty) }
        rule cursor_scroll() -> bool
            = kw("no") kw("scroll") { false } / kw("scroll") { true }
        rule cursor_parameter() -> CursorParameter
            = offset:position!() name:ident() ty:block_type() {
                CursorParameter { offset, name:name.text, schema:ty.0, ty:ty.1 }
            }
        rule block_decl_path() -> Vec<String>
            = names:((&"$" p:parameter() { String::from_utf8_lossy(p.as_text()).into_owned() }
                / name:qualified_ident() { name.text }) ++ ("." _)) { names }
        rule block_declaration() -> BlockDeclaration
            = !kw("begin") offset:position!() name:ident() kind:block_declaration_kind() ";" _ {
                BlockDeclaration { offset, name:name.text, kind }
            }
        rule block_variable_type() -> BlockVariableType
            = path:block_decl_path() percent:position!() "%" _ kw("type") {
                if path.len() > 3 { BlockVariableType::Invalid { offset:percent } }
                else { BlockVariableType::Reference(path) }
            }
            / (kw("char") / kw("character")) varying:kw("varying")? {
                BlockVariableType::Character { varying:varying.is_some(), keyword:true }
            }
            / kw("varchar") { BlockVariableType::Character { varying:true, keyword:true } }
            / (s:ident() enabled(s.text == "pg_catalog") "." _)? ty:qualified_ident()
              enabled(matches!(ty.text.as_str(), "varchar" | "bpchar")) {
                BlockVariableType::Character { varying:ty.text == "varchar", keyword:false }
            }
            / target:(s:ident() "." _ ty:qualified_ident() { (Some(s.text), ty.text) }
                    / "\"char\"" _ { (None, "char".into()) }
                    / ty:pg_type_alias() { (None, ty) })
              rowtype:("%" _ kw("rowtype"))? {
                BlockVariableType::Named { schema:target.0, name:target.1, rowtype:rowtype.is_some() }
            }
        rule block_type_modifier() -> BlockTypeModifier
            = open:position!() "(" _ sign:(offset:position!() ("+" / "-") _ { offset })?
              start:position!() size:type_size()? comma:position!() more:("," _ type_size())* ")" _ {
                let end = size.map_or(start, |n| n.end);
                BlockTypeModifier { open, sign, size:crate::Span { start, end }, comma:(!more.is_empty()).then_some(comma) }
            }
        rule block_declaration_kind() -> BlockDeclarationKind
            = scroll:cursor_scroll()? kw("cursor")
              parameters:("(" _ args:(cursor_parameter() ++ ("," _)) ")" _ { args })?
              (kw("for") / kw("is")) query:$(select(0)) {
                BlockDeclarationKind::Cursor(CursorDeclaration {
                    scroll, parameters:parameters.unwrap_or_default(), query:query.trim_ascii_end().to_vec()
                })
            }
            / kw("alias") kw("for") offset:position!() target:block_decl_path() {
                BlockDeclarationKind::Alias { offset, target }
            }
            / constant:kw("constant")? start:position!() ty:block_variable_type() modifier:block_type_modifier()?
              array:kw("array")? bounds:(open:position!() "[" _ pos:position!() n:type_size()? "]" _ {
                  (open, n.is_none().then_some(pos))
              })* end:position!()
              not_null:(offset:position!() kw("not") kw("null") { offset })?
              default:(((":=" / "=") _ / kw("default")) value:block_expr() { value })? {
                let mut ty = ty;
                if array.is_some() && !matches!(ty, BlockVariableType::Reference(_) | BlockVariableType::Named { rowtype:true, .. }) {
                    let invalid = bounds.first().and_then(|b| b.1).or_else(|| bounds.get(1).map(|b| b.0));
                    if let Some(offset) = invalid { ty = BlockVariableType::Invalid { offset }; }
                }
                BlockDeclarationKind::Variable(BlockVariable {
                    constant:constant.is_some(), not_null, ty, type_span:crate::Span { start, end }, modifier,
                    array_dims:bounds.len().max(usize::from(array.is_some())), default,
                })
            }
        rule block_from() = kw("from") (table(0) ++ ("," _)) (kw("where") expr(0))?
        rule block_read_tail()
            = (kw("from") (table(0) ++ ("," _)))? (kw("where") expr(0))?
              group_by(0)? (kw("having") expr(0))?
              (kw("order") kw("by") (order_item(0) ++ ("," _)))? query_limit()? lock()?
        rule returning_list() -> Vec<Node>
            = enabled(mode.postgres) kw("returning") items:(item(0) ++ ("," _)) { items }
        rule write_statement() -> Node
            = write:(insert() / update() / delete()) items:returning_list()? {?
                match items {
                    Some(items) => write.with_returning(items),
                    None => Ok(write),
                }
            }
        rule returning_write() -> &'input [u8]
            = source:$((insert() / update() / delete()) returning_list()) { source.trim_ascii_end() }
        pub rule returning_all() -> &'input [u8] = _ value:returning_write() (";" _)? { value }
        rule block_into() -> BlockInto
            = kw("into") strict:kw("strict")? targets:(block_name() ++ ("," _)) {
                BlockInto { strict:strict.is_some(), targets }
            }
        rule block_using() -> Vec<BlockExpr>
            = kw("using") args:(block_expr() ++ ("," _)) { args }
        rule raise_level() -> RaiseLevel
            = kw("exception") { RaiseLevel::Exception }
            / kw("warning") { RaiseLevel::Warning }
            / kw("notice") { RaiseLevel::Notice }
            / kw("info") { RaiseLevel::Info }
            / kw("log") { RaiseLevel::Log }
            / kw("debug") { RaiseLevel::Debug }
        rule raise_source() -> RaiseSource
            = message:string() arguments:("," _ arg:block_expr() { arg })* {
                RaiseSource::Format { format:message.as_text().to_vec(), arguments }
            }
            / kw("sqlstate") code:string() {
                RaiseSource::SqlState {
                    code:code.as_text().to_vec(),
                    span:crate::Span { start:code.start, end:code.end },
                }
            }
            / &kw("using") { RaiseSource::Using }
            / !kw("sqlstate") name:ident() { RaiseSource::Condition(name.text) }
        rule raise_field() -> RaiseField
            = kw("errcode") { RaiseField::Errcode }
            / kw("message") { RaiseField::Message }
            / kw("detail") { RaiseField::Detail }
            / kw("hint") { RaiseField::Hint }
            / kw("column") { RaiseField::Column }
            / kw("constraint") { RaiseField::Constraint }
            / kw("datatype") { RaiseField::Datatype }
            / kw("table") { RaiseField::Table }
            / kw("schema") { RaiseField::Schema }
            / expected!(RAISE_OPTION)
        rule raise_option() -> RaiseOption
            = field:raise_field() (":=" / "=" / expected!(RAISE_ASSIGNMENT)) _ value:block_expr() {
                RaiseOption { field, value }
            }
        rule routine_command() -> RoutineCommand
            = kw("declare") ident() kw("cursor") kw("with") kw("hold") kw("for") select(0) {
                RoutineCommand::HoldCursor
            }
            / statement:$(sql_statement()) { RoutineCommand::Sql(statement.to_vec()) }
        pub rule routine_commands() -> Vec<RoutineCommand>
            = _ commands:(routine_command() ++ (";" _)) (";" _)? { commands }
        rule block_label() -> String
            = "<<" _ name:qualified_ident() ">>" _ { name.text }
        rule block_label_ref() -> (usize,String)
            = name:qualified_ident() { (name.start,name.text) }
        rule cursor_variable() -> CursorRef
            = start:position!() name:block_name() end:position!() {
                CursorRef { span:crate::Span {start,end}, name }
            }
        rule cursor_argument() -> CursorArgument
            = offset:position!() name:(key:qualified_ident() (":=" / "=>") _ { key.text })?
              expr:block_expr() { CursorArgument { offset, name, value:expr.span } }
        rule bound_cursor() -> CursorOpen
            = cursor:cursor_variable() args:("(" _ args:(cursor_argument() ** ("," _)) ")" _ { args })? {
                CursorOpen { cursor, scroll:None, source:CursorSource::Bound(args) }
            }
        rule cursor_open() -> CursorOpen
            = cursor:cursor_variable() scroll:cursor_scroll()? kw("for") source:(
                kw("execute") query:block_expr() using:block_using()? {
                    CursorSource::Dynamic(query, using.unwrap_or_default())
                }
                / query:$(select(0)) { CursorSource::Static(query.trim_ascii_end().to_vec()) }
              ) { CursorOpen { cursor, scroll, source } }
            / value:bound_cursor() { value }
        rule cursor_direction() -> CursorDirection<BlockExpr>
            = kw("next") { CursorDirection::Next }
            / kw("prior") { CursorDirection::Prior }
            / kw("first") { CursorDirection::First }
            / kw("last") { CursorDirection::Last }
            / kw("absolute") count:block_expr() { CursorDirection::Absolute(count) }
            / kw("relative") count:block_expr() { CursorDirection::Relative(count) }
            / kw("forward") &(kw("from") / kw("in")) { CursorDirection::Next }
            / kw("backward") &(kw("from") / kw("in")) { CursorDirection::Prior }
            / kw("backward") count:cursor_count() { CursorDirection::Backward(count) }
            / kw("forward") count:cursor_count() { CursorDirection::Forward(count) }
            / kw("all") { CursorDirection::Forward(None) }
            / count:block_expr() { CursorDirection::Count(count) }
        rule cursor_count() -> Option<BlockExpr>
            = kw("all") { None } / value:block_expr() { Some(value) }
        rule cursor_fetch() -> (CursorDirection<BlockExpr>, CursorRef)
            = direction:cursor_direction() (kw("from") / kw("in") / expected!(CURSOR_FROM))
              cursor:cursor_variable() { (direction,cursor) }
            / (kw("from") / kw("in"))? cursor:cursor_variable() { (CursorDirection::Next,cursor) }
        rule block_targets() -> Vec<(crate::Span, BlockName)>
            = targets:((start:position!() name:block_name() end:position!()
              { (crate::Span {start,end}, name) }) ++ ("," _)) { targets }
        rule cursor_action() -> CursorAction
            = kw("open") open:cursor_open() { CursorAction::Open(open) }
            / kw("close") cursor:cursor_variable() { CursorAction::Close(cursor) }
            / kw("fetch") fetch:cursor_fetch() kw("into") into:block_targets() {
                CursorAction::Fetch { cursor:fetch.1, direction:fetch.0, into:Some(into) }
            }
            / kw("move") fetch:cursor_fetch() {
                CursorAction::Fetch { cursor:fetch.1, direction:fetch.0, into:None }
            }
        rule for_source() -> BlockForSource
            = kw("execute") query:block_expr() using:block_using()? {
                BlockForSource::Dynamic { query, using:using.unwrap_or_default() }
            }
            / reverse:kw("reverse")?
              lower:block_expr() ".." _ upper:block_expr() step:(kw("by") value:block_expr() { value })? {
                BlockForSource::Integer { reverse:reverse.is_some(), lower, upper, step }
            }
            / reverse:(offset:position!() kw("reverse") { offset })? query:$(select(0)) {
                BlockForSource::Static { reverse, query:query.trim_ascii_end().to_vec() }
            }
            / open:bound_cursor() { BlockForSource::Cursor(Box::new(open)) }
        rule loop_control() -> BlockLoopKind
            = kw("while") condition:block_predicate() { BlockLoopKind::While(condition) }
            / kw("for") targets:block_targets() kw("in") source:for_source() {
                BlockLoopKind::For { targets, source }
            }
            / kw("foreach") targets:((start:position!() name:block_name() end:position!()
                { (crate::Span {start,end}, name) }) ++ ("," _))
              slice:(kw("slice") n:syntax_text(<$([b'0'..=b'9']+)>) _ {?
                n.parse::<i32>().map(|n| n as usize).map_err(|_| "slice dimension")
              })? kw("in") kw("array") array:block_expr() {
                BlockLoopKind::Foreach { targets, slice:slice.unwrap_or(0), array }
            }
            / &kw("loop") { BlockLoopKind::Loop }
        rule block_assignment_expr(subscripted: bool) -> crate::block::BlockAssignmentExpr
            = start:position!() value:expr(0) end:position!() {
                crate::block::BlockAssignmentExpr {
                    expr:BlockExpr::new(start,end,&value),
                    unknown_literal:matches!(value.unparenthesized().kind, Kind::String | Kind::Null),
                    subquery:subscripted && value.contains_subquery(),
                }
            }
        rule block_statements(level: usize) -> Vec<BlockStatement>
            = items:(offset:position!() action:block_action(level) end:position!() ";" _ { BlockStatement { offset, end, action } })* { items }
        rule block_action(level: usize) -> BlockAction
            = name:quiet!{ target:block_name() &("[" / ":=" / "=") { target } }
              subscripts:("[" _ key:block_assignment_expr(true) "]" _ { key })*
              (":=" / "=") _ rhs:block_assignment_expr(!subscripts.is_empty())
              tail:(block_from() end:position!() { end })? {
                let mut value = rhs;
                if let Some(end) = tail {
                    value.expr.span.end = end;
                    value.expr.reference = None;
                    value.expr.row = None;
                    value.unknown_literal = false;
                    value.subquery = true;
                }
                BlockAction::Assign { name, subscripts, value }
            }
            / cursor:cursor_action() { BlockAction::Cursor(Box::new(cursor)) }
            / block:statement_block(level) { BlockAction::Block(block) }
            / kw("if") block_depth(level) condition:block_predicate() kw("then")
              then_body:block_statements(level+1) other:(kw("else") body:block_statements(level+1) { body })?
              kw("end") kw("if") {
                BlockAction::If { condition, then_body, else_body:other.unwrap_or_default() }
            }
            / &("<<" / kw("for") / kw("foreach") / kw("while") / kw("loop")) block_depth(level)
              label:block_label()? offset:position!() kind:loop_control() kw("loop")
              body:block_statements(level+1) kw("end") kw("loop") end_label:block_label_ref()? {
                BlockAction::Loop(Box::new(BlockLoop { offset, label, end_label, kind, body }))
            }
            / is_exit:(kw("exit") { true } / kw("continue") { false })
              label:(!kw("when") name:block_label_ref() { name })?
              condition:(kw("when") value:block_expr() { value })? {
                BlockAction::Exit { is_exit, label, condition }
            }
            / kw("execute") query:block_expr() args:(
                into:block_into() using:block_using()? { (Some(into), using.unwrap_or_default()) }
                / using:block_using()? into:block_into()? { (into, using.unwrap_or_default()) }
            ) {
                BlockAction::Execute { query, into:args.0, using:args.1 }
            }
            / kw("get") stacked:(kw("stacked") {true} / kw("current")? {false}) kw("diagnostics")
              items:((pos:position!() name:block_name() (":=" / "=") _ kind:qualified_ident() { (name,kind.text,pos) }) ++ ("," _)) {
                BlockAction::Diagnostics { stacked, items }
            }
            / kw("perform") sql:$(&kw("from") block_read_tail()) {
                BlockAction::Perform([b"SELECT 1 ".as_slice(),sql].concat())
            }
            / kw("perform") sql:$((item(0) ++ ("," _)) block_read_tail()) {
                BlockAction::Perform([b"SELECT ".as_slice(),sql].concat())
            }
            / source:returning_write() into:block_into() { BlockAction::Returning { source:source.to_vec(), into } }
            / value:$(merge_insert() / write_statement()) { BlockAction::Write(value.to_vec()) }
            / kw("return") kw("next") value:block_expr()? { BlockAction::ReturnNext(value) }
            / kw("return") kw("query") kw("execute") query:block_expr() using:block_using()? {
                BlockAction::ReturnQueryExecute { query, using:using.unwrap_or_default() }
            }
            / kw("return") kw("query") value:$(select_statement()) { BlockAction::ReturnQuery(value.trim_ascii_end().to_vec()) }
            / kw("return") value:block_expr()? { BlockAction::Return(value) }
            / kw("assert") condition:block_expr() message:("," _ value:block_expr() { value })? {
                BlockAction::Assert { condition, message }
            }
            / kw("raise") &";" { BlockAction::Rethrow }
            / kw("raise") level:raise_level()? source:raise_source()
              options:(kw("using") items:(raise_option() ++ ("," _)) { items })? {
                BlockAction::Raise {
                    level:level.unwrap_or(RaiseLevel::Exception), source, options:options.unwrap_or_default(),
                }
            }
            / start:position!() parts:(
                prefix:$(with_clause(0)? kw("select")) into:block_into() end:position!() tail:$((item(0) ++ ("," _)) block_read_tail()) { (prefix,into,end,tail) }
                / prefix:$(with_clause(0)? kw("select") (item(0) ++ ("," _))) into:block_into() end:position!() tail:$(block_read_tail()) { (prefix,into,end,tail) }
            ) {
                let (prefix,into,end,tail)=parts;
                let mut query=prefix.to_vec();
                query.resize(end-start,b' ');
                query.extend_from_slice(tail);
                BlockAction::Read { into, query }
            }
            / query:$(with_clause(0)? kw("select") (item(0) ++ ("," _)) block_read_tail()) into:block_into() {
                BlockAction::Read { into,query:query.to_vec() }
            }
            / kw("null") { BlockAction::Null }
            / value:$(ddl()) { BlockAction::Utility(value.to_vec()) }
        rule block_condition() -> BlockCondition
            = kw("sqlstate") offset:position!() value:string() {
                BlockCondition { offset, value:String::from_utf8_lossy(value.as_text()).into_owned(), code:true }
            }
            / offset:position!() name:qualified_ident() {
                BlockCondition { offset, value:name.text, code:false }
            }
        rule block_handler(level: usize) -> BlockHandler
            = kw("when") conditions:(block_condition() ++ kw("or")) kw("then") body:block_statements(level) {
                BlockHandler { conditions, body }
            }
        rule statement_block(level: usize) -> Block
            = &("<<" / kw("declare") / kw("begin")) block_depth(level)
              label:block_label()?
              declarations:(kw("declare") items:block_declaration()* { items })?
              offset:position!() kw("begin") body:block_statements(level+1)
              handlers:(kw("exception") items:block_handler(level+1)+ { items })? kw("end")
              end_label:block_label_ref()? {
                Block { offset, label, end_label, declarations:declarations.unwrap_or_default(), body, handlers:handlers.unwrap_or_default(), print_strict_params:None, variable_conflict:None }
            }
        rule pl_directive() -> Directive
            = "#" _ kw("print_strict_params") flag:(kw("on") { true } / kw("off") { false }) { Directive::PrintStrict(flag) }
            / "#" _ kw("variable_conflict") option:(kw("error") { VariableConflict::Error }
                / kw("use_variable") { VariableConflict::UseVariable }
                / kw("use_column") { VariableConflict::UseColumn }) { Directive::Conflict(option) }
        pub rule anonymous_block() -> Block
            = _ directives:pl_directive()* parsed:statement_block(0) (";" _)? {
                let mut block = parsed;
                for directive in directives {
                    match directive {
                        Directive::Conflict(mode) => block.variable_conflict = Some(mode),
                        Directive::PrintStrict(print) => block.print_strict_params = Some(print),
                    }
                }
                block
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
                    Kind::CreateSequence | Kind::CreateTable | Kind::CreateIndex |
                    Kind::CreateView | Kind::CreateStatementTrigger => Ok(element.at(start,end)),
                    _ => Err("schema element"),
                }
            }
        rule rule_new_row()
            = kw("select") kw("new") "." _ "*" _
            / kw("values") "(" _ kw("new") "." _ "*" _ ")" _
        rule ddl() -> Node
            = enabled(mode.postgres) kw("create") kind:text_search_kind() name:relation_name()
              "(" _ opts:(support_option() ++ ("," _)) ")" _ {?
                let mut args = vec![Node::relation(name)?];
                args.extend(opts);
                Ok(Node::new(Kind::PgSupportCreate, args).text(kind))
            }
            / enabled(mode.postgres) kw("create") kw("conversion") name:relation_name()
              kw("for") from:string() kw("to") to:string() kw("from") proc:relation_name() {?
                Ok(Node::new(Kind::PgSupportCreate, vec![Node::relation(name)?, from, to,
                    Node::relation(proc)?]).text("conversion".into()))
            }
            / enabled(mode.postgres) kw("alter") kind:support_kind() name:relation_name()
              kw("set") kw("schema") ns:ident() {?
                Ok(Node::new(Kind::PgSupportMove, vec![Node::relation(name)?, Node::name(ns)]).text(kind))
            }
            / enabled(mode.postgres) kw("drop") kind:support_kind() name:relation_name() behavior:drop_behavior() {?
                Ok(Node::new(Kind::PgSupportDrop, vec![Node::relation(name)?]).text(kind).value(behavior))
            }
            / enabled(mode.postgres) kw("create") kw("rule") name:ident() kw("as")
              kw("on") kw("insert") kw("to") view:relation_name() kw("do") kw("instead")
              kw("insert") kw("into") target:relation_name() rule_new_row() {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?, Node::relation(target)?]).text(name.text))
            }
            / enabled(mode.postgres) kw("create") kw("rule") name:ident() kw("as")
              kw("on") kw("update") kw("to") view:relation_name() kw("do") kw("also")?
              kw("insert") kw("into") target:relation_name() rule_new_row() {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?, Node::relation(target)?]).text(name.text).value(1))
            }
            / enabled(mode.postgres) kw("drop") kw("rule") name:ident() kw("on") view:relation_name() {?
                Ok(Node::new(Kind::PgRule, vec![Node::relation(view)?]).text(name.text))
            }
            / enabled(mode.postgres) kw("create") kw("extension") skip:(kw("if") kw("not") kw("exists"))? name:ident() {
                Node::name(name).with_kind(Kind::PgCreateExtension).value(skip.is_some().into())
            }
            / enabled(mode.postgres) kw("drop") kw("extension") skip:if_exists()? name:ident() behavior:drop_behavior() {
                Node::name(name).with_kind(Kind::PgDropExtension).value(behavior | u64::from(skip.is_some()))
            }
            / enabled(mode.postgres) kw("do") (kw("language") kw("plpgsql"))? body:sql_body() {
                body.with_kind(Kind::PgDo)
            }
            / view_definition()
            / enabled(mode.postgres) kw("create") replace:(kw("or") kw("replace"))? kw("function")
                name:relation_name() "(" _ ")" _ kw("returns") kw("trigger")
                body:(kw("language") kw("plpgsql") kw("as") source:sql_body() { source }
                    / kw("as") source:sql_body() kw("language") kw("plpgsql") { source }) {?
                Ok(Node::new(Kind::CreateTriggerFunction,vec![Node::relation(name)?,body]).value(replace.is_some() as u64))
            }
            / enabled(mode.postgres) kw("set") kw("constraints") kw("all") kw("immediate") {
                Node::new(Kind::PgConstraintsImmediate, vec![])
            }
            / enabled(mode.postgres) kw("create") kw("constraint") kw("trigger") name:ident()
              kw("after") kw("insert") kw("on") table:relation_name() kw("deferrable")?
              kw("initially") kw("deferred") kw("for") kw("each") kw("row")
              kw("execute") (kw("procedure") / kw("function")) function:relation_name() "(" _ ")" _ {?
                // tgtype uses the low six bits. The deferred flag belongs to the syntax only.
                Ok(Node::new(Kind::CreateStatementTrigger, vec![
                    Node::name(name), Node::relation(table)?, Node::relation(function)?, Node::missing(),
                ]).value(64 | 4 | 1))
            }
            / enabled(mode.postgres) kw("create") kw("trigger") name:ident()
                timing:(kw("before") {2} / kw("after") {0})
                events:((kw("insert") {4} / kw("delete") {8} / kw("update") {16} / kw("truncate") {32}) ++ kw("or"))
                kw("on") table:relation_name()
                refs:(kw("referencing") names:(
                    new:(kw("old") {0} / kw("new") {1}) kw("table") kw("as")? alias:ident()
                    { Node::name(alias).value(new) }
                )+ { names })?
                row:(kw("for") kw("each")?
                    level:(kw("statement") {0} / kw("row") {1}) {level})?
                kw("execute") (kw("procedure") / kw("function")) function:relation_name() "(" _
                args:((string() / number() / name:ident() { Node::name(name) }) ** ("," _)) ")" _ {?
                let mut kind = timing | row.unwrap_or(0);
                for event in events {
                    if kind & event != 0 { return Err("distinct trigger events"); }
                    kind |= event;
                }
                let mut children = vec![Node::name(name), Node::relation(table)?, Node::relation(function)?];
                children.push(Node::new(Kind::ColumnList, refs.unwrap_or_default()));
                children.extend(args);
                Ok(Node::new(Kind::CreateStatementTrigger, children).value(kind))
            }
            / enabled(mode.postgres) kw("drop") kw("trigger") exists:if_exists()? name:ident()
                kw("on") table:relation_name() behavior:drop_behavior() {?
                let mut args = vec![Node::name(name),Node::relation(table)?];
                args.extend(exists);
                Ok(Node::new(Kind::DropStatementTrigger,args).value(behavior))
            }
            / enabled(mode.postgres) kw("alter") kw("sequence") exists:if_exists()? name:relation_name()
                options:(sequence_type() / sequence_owner() / sequence_option() / sequence_restart())+ {?
                    let mut args = vec![Node::relation(name)?];
                    args.extend(options);
                    Ok(Node::new(Kind::AlterSequence,args).value(exists.is_some().into()))
                }
            / enabled(mode.postgres) kw("alter") kw("sequence")
                name:relation_name() kw("set") unlogged:(kw("logged") { false } / kw("unlogged") { true }) {?
                Ok(Node::new(Kind::AlterPersistence,vec![Node::relation(name)?]).value(unlogged.into()))
            }
            / enabled(mode.postgres) kw("alter") kw("table") parent:relation_name()
                command:(kw("attach") kw("partition") child:relation_name() bound:pg_partition_bound() { (child,Some(bound),0) }
                    / kw("detach") kw("partition") child:relation_name()
                        mode:(kw("concurrently") { 1 } / kw("finalize") { 2 })? { (child,None,mode.unwrap_or(0)) }) {?
                let (child,bound,mode)=command;
                let mut nodes=vec![Node::relation(parent)?,Node::relation(child)?];
                nodes.extend(bound);
                Ok(Node::new(Kind::AlterPartitionMembership,nodes).value(mode))
            }
            / enabled(mode.postgres) kw("create") kw("table") table:relation_name() kw("of") ty:relation_name()
                options:("(" _ elements:(pg_partition_element() ** ("," _)) ")" _ { elements })? {?
                let mut nodes = vec![Node::relation(table)?, Node::relation(ty)?];
                nodes.extend(options.unwrap_or_default());
                Ok(Node::new(Kind::CreateTypedTable, nodes))
            }
            / enabled(mode.postgres) kw("create") temporary:temporary()? unlogged:kw("unlogged")? kw("table") child:relation_name() kw("partition") kw("of")
                parent:relation_name() options:("(" _ elements:(pg_partition_element() ** ("," _)) ")" _ {elements})?
                bound:pg_partition_bound() key:pg_partition_key()? storage:pg_relation_options()? {?
                let mut nodes=vec![Node::relation(child)?,Node::relation(parent)?,bound,Node::optional(key)];
                nodes.push(Node::optional(temporary));
                nodes.push(Node::optional(storage));
                nodes.extend(options.unwrap_or_default());
                Ok(Node::new(Kind::CreatePartition,nodes).value(unlogged.is_some().into()))
            }
            / enabled(mode.postgres) kw("comment") kw("on") kw("function")
                target:pg_function_reference(Kind::FunctionPrivilegeObject) kw("is")
                comment:(value:string() {Some(value)} / kw("null") {None}) {
                Node::new(Kind::CommentFunction, vec![target, Node::optional(comment)])
            }
            / enabled(mode.postgres) kw("comment") kw("on")
                target:(kw("constraint") constraint:ident() kw("on") domain:(kw("domain") &relation_name() !kw("is"))? {
                        (if domain.is_some() { 5 } else { 3 }, Some(Node::name(constraint)))
                    }
                    / kw("sequence") { (4,None) }
                    / kw("view") { (6,None) }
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
            / enabled(mode.postgres) kw("create") kw("cast")
                "(" _ source:data_type() kw("as") target:data_type() ")" _
                kw("with") kw("function") name:expression_name()
                signature:("(" _ args:(data_type() ** ("," _)) ")" _ { Node::new(Kind::ExprList, args) })?
                context:(kw("as") kw("assignment") {1} / kw("as") kw("implicit") {2} / {0}) {?
                let mut args = vec![source, target, Node::relation(name)?];
                args.extend(signature);
                Ok(Node::new(Kind::CreateCast, args).value(context))
            }
            / enabled(mode.postgres) kw("drop") kw("cast") exists:if_exists()?
                "(" _ source:data_type() kw("as") target:data_type() ")" _ behavior:drop_behavior() {
                let mut args = vec![source, target];
                args.extend(exists);
                Node::new(Kind::DropCast, args).value(behavior)
            }
            / enabled(mode.postgres) kw("create") kw("operator") kw("class") name:relation_name() default:kw("default")?
                kw("for") kw("type") input:data_type() kw("using") method:ident()
                kw("as") members:(operator_member() ++ ("," _)) {?
                let mut args = vec![Node::relation(name)?, Node::name(method), input];
                args.extend(members);
                Ok(Node::new(Kind::CreateOperatorClass,args).value(default.is_some().into()))
            }
            / enabled(mode.postgres) kw("alter") kw("operator")
                kind:(kw("class") {Kind::TransferOperatorClass} / kw("family") {Kind::TransferOperatorFamily})
                name:relation_name() kw("using") method:ident() kw("set") kw("schema") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?,Node::name(method),Node::name(dest)]))
            }
            / enabled(mode.postgres) kw("create") kw("operator") name:operator_name()
                "(" _ properties:(operator_property() ++ ("," _)) ")" _ {?
                let mut args = [None, None, None, None];
                for (index, node) in properties {
                    if args[index].replace(node).is_some() { return Err("duplicate operator property"); }
                }
                let [Some(proc), left, Some(right), restrict] = args else {return Err("operator properties")};
                let mut arguments = vec![name, Node::optional(left), right, proc];
                arguments.extend(restrict);
                Ok(Node::new(Kind::CreateOperator, arguments))
            }
            / enabled(mode.postgres) kw("alter") kw("operator") name:operator_name()
                "(" _ left:data_type() "," _ right:data_type() ")" _ kw("set") kw("schema") dest:ident() {
                Node::new(Kind::TransferOperator, vec![name,left,right,Node::name(dest)])
            }
            / enabled(mode.postgres) kw("drop") kw("operator") name:operator_name()
                "(" _ left:(kw("none") { Node::missing() } / data_type()) "," _ right:data_type() ")" _ behavior:drop_behavior() {
                Node::new(Kind::DropOperator, vec![name,left,right]).value(behavior)
            }
            / enabled(mode.postgres) kw("drop") kw("operator")
                kind:(kw("class") {Kind::DropOperatorClass} / kw("family") {Kind::DropOperatorFamily})
                exists:if_exists()? name:relation_name() kw("using") method:ident() behavior:drop_behavior() {?
                let mut args = vec![Node::relation(name)?, Node::name(method)];
                args.extend(exists);
                Ok(Node::new(kind,args).value(behavior))
            }
            / enabled(mode.postgres) kw("create") kw("aggregate") name:relation_name()
                "(" _ input:data_type() ")" _ "(" _ kw("sfunc") "=" _ transition:relation_name()
                "," _ kw("stype") "=" _ state:data_type() ")" _ {?
                Ok(Node::new(Kind::PgCreateAggregate, vec![
                    Node::relation(name)?, input, Node::relation(transition)?, state,
                ]))
            }
            / enabled(mode.postgres) kw("call") name:relation_name() "(" _ args:(expr(0) ** ("," _)) ")" _ {?
                Ok(Node::new(Kind::PgCall, vec![Node::relation(name)?, Node::new(Kind::ExprList,args)]))
            }
            / enabled(mode.postgres) kw("create") replace:(kw("or") kw("replace"))? procedure:(kw("function") { false } / kw("procedure") { true }) name:relation_name()
                "(" _ args:((kw("out") arg:sql_argument(true) { arg.value(1) }
                    / kw("inout") arg:input_parameter() { arg.value(2) }
                    / kw("variadic") arg:input_parameter() { arg.value(3) } / input_parameter()) ** ("," _)) ")" _
                result:(enabled(procedure) { (false, Node::missing(), Vec::new()) } / kw("returns") value:(
                    kw("table") "(" _ outputs:(output_parameter(true) ++ ("," _)) ")" _ { (true, Node::missing(), outputs) }
                    / set:kw("setof")? ty:function_type(true) { (set.is_some(), ty, Vec::new()) }
                ) { value } / enabled(args.iter().any(|a| matches!(a.value, 1 | 2))) { (false, Node::missing(), Vec::new()) })
                options:sql_function_option()* standard:standard_sql_body()? finish:position!() {?
                let mut parallel = None;
                let mut leakproof = None;
                let mut security = None;
                let mut errors_only = false;
                let (mut language, mut body, mut volatility, mut strict) = (None, None, None, None);
                for (key, value) in options {
                    match key {
                        0 | 5 | 13 | 17 if language.is_none() => language = Some(key),
                        1 if body.is_none() => body = value,
                        2..=4 if volatility.is_none() => volatility = Some(key),
                        6 | 7 if strict.is_none() => strict = Some(key == 6),
                        8..=10 if parallel.is_none() => parallel = Some(key - 8),
                        11 | 12 if leakproof.is_none() => leakproof = Some(key == 11),
                        14 | 15 if security.is_none() => security = Some(key == 14),
                        16 if !errors_only => errors_only = true,
                        _ => return Err("conflicting or redundant options"),
                    }
                }
                let plpgsql = language == Some(5);
                let wasm = language == Some(17);
                if wasm != body.as_ref().is_some_and(|node| node.kind == Kind::ExprList) {
                    return Err("WASM requires module and export");
                }
                let body = match (body, standard) {
                    (Some(source), None) if language.is_some() => source.value(0),
                    (None, Some(source)) if !plpgsql && language != Some(9) => source,
                    _ => return Err("function body"),
                };
                if procedure && (language != Some(0) || volatility.is_some() || strict.is_some() || parallel.is_some()) {
                    return Err("SQL procedure options");
                }
                let (set, result, outputs) = result;
                if !plpgsql {
                    if let Some(reference) = args.iter().map(|a| &a.children[0]).chain([&result])
                        .find(|ty| ty.kind == Kind::ColumnTypeReference) {
                        let span = match reference.children.as_slice() {
                            [_, _, column] => crate::Span { start:reference.start, end:column.end },
                            _ => {
                                let start = reference.value as usize;
                                crate::Span { start, end:start+1 }
                            }
                        };
                        return Err(diagnostics.record("PL/pgSQL type reference", span, finish));
                    }
                }
                if !plpgsql && !procedure && (result.kind == Kind::Missing || args.iter().any(|a| a.value == 2)) {
                    return Err("PL/pgSQL function with output parameters");
                }
                if !outputs.is_empty() && args.iter().any(|a| matches!(a.value, 1 | 2)) {
                    return Err("RETURNS TABLE without OUT parameters");
                }
                let mut args = args;
                args.extend(outputs);
                let mode = u64::from(replace.is_some()) * 64 + u64::from(strict.unwrap_or(false)) * 32 + u64::from(plpgsql) * 16 + u64::from(volatility.unwrap_or(4)) * 2 + u64::from(set);
                let mode = mode | (u64::from(parallel.unwrap_or(0)) << 7) | (u64::from(leakproof.unwrap_or(false)) << 9);
                let mode = mode | (u64::from(language == Some(13)) << 10) | (u64::from(security.unwrap_or(false)) << 11)
                    | (u64::from(errors_only) << 12) | (u64::from(procedure) << 13);
                Ok(Node::new(Kind::CreateSqlFunction, vec![Node::relation(name)?, Node::new(Kind::ExprList,args),result,body]).value(mode))
            }
            / enabled(mode.postgres) kw("alter") kw("function") target:pg_function_reference(Kind::AlterSqlFunction)
                kw("owner") kw("to") owner:ident() {
                let mut target = target;
                target.children.push(Node::name(owner).with_kind(Kind::PgOwner));
                target
            }
            / enabled(mode.postgres) kw("alter") kw("function") name:relation_name()
                "(" _ args:(signature_parameter() ** ("," _)) ")" _
                action:(strict:function_strictness() { (strict, None) }
                    / kw("set") kw("schema") dest:ident() { (false, Some(Node::name(dest))) }) {?
                let mut nodes = vec![Node::relation(name)?, Node::new(Kind::ExprList,args)];
                nodes.extend(action.1);
                Ok(Node::new(Kind::AlterSqlFunction, nodes).value(action.0.into()))
            }
            / enabled(mode.postgres) kw("alter") kind:(kw("type") { Kind::RenameType } / kw("domain") { Kind::RenameDomain })
                name:relation_name() kw("rename") kw("to") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?, Node::name(dest)]))
            }
            / enabled(mode.postgres) kw("alter") kind:(kw("type") { Kind::MoveComposite } / kw("domain") { Kind::MoveDomain })
                name:relation_name() kw("set") kw("schema") dest:ident() {?
                Ok(Node::new(kind, vec![Node::relation(name)?, Node::name(dest)]))
            }
            / enabled(mode.postgres) kw("drop") kind:(kw("function") { "function" }
                / kw("procedure") { "procedure" } / kw("aggregate") { "aggregate" }) exists:if_exists()?
                targets:(pg_function_reference(Kind::DropSqlFunction) ++ ("," _)) behavior:drop_behavior() {
                let mut targets = targets;
                for target in &mut targets { target.value = u64::from(exists.is_some()); target.text = kind.into(); }
                Node::new(Kind::DropSqlFunction, targets).value(behavior)
            }
            / enabled(mode.postgres) kw("alter") kw("domain") name:relation_name()
                change:(add_check() / validate_constraint() / drop_constraint()) {?
                Ok(Node::new(Kind::AlterDomain, vec![Node::relation(name)?, change]))
            }
            / enabled(mode.postgres) kw("create") kw("domain") name:relation_name() kw("as")? base:data_type()
                default:(kw("default") value:expr(0) { value })?
                checks:check_constraint()* {?
                let mut children = vec![Node::relation(name)?, base, Node::optional(default)];
                children.extend(checks);
                Ok(Node::new(Kind::CreateDomain, children))
            }
            / enabled(mode.postgres) kw("drop") kind:(kw("type") { Kind::DropType } / kw("domain") { Kind::DropDomain })
                exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let targets = names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(kind, targets).value(behavior | u64::from(exists.is_some())))
            }
            / enabled(mode.postgres) kw("create") kw("type") name:relation_name() kw("as")
                kw("range") "(" _ options:(range_option() ++ ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(options);
                Ok(Node::new(Kind::CreateRange, children))
            }
            / enabled(mode.postgres) kw("create") kw("type") name:relation_name() kw("as")
                kw("enum") "(" _ labels:(string() ** ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(labels);
                Ok(Node::new(Kind::CreateEnum, children))
            }
            / enabled(mode.postgres) kw("create") kw("type") name:relation_name() kw("as")
                "(" _ fields:(table_element() ** ("," _)) ")" _ {?
                let mut children = vec![Node::relation(name)?];
                children.extend(fields);
                Ok(Node::new(Kind::CreateComposite, children))
            }
            / enabled(mode.postgres) kw("alter") kw("type") name:relation_name()
                actions:(composite_action() ++ ("," _)) {?
                let mut parts = vec![Node::relation(name)?];
                parts.extend(actions);
                Ok(Node::new(Kind::AlterComposite, parts))
            }
            / outline_definition()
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
            / kw("alter") kw("view") name:relation_name() action:(
                enabled(mode.postgres) kw("alter") kw("column")? col:ident()
                    value:(kw("set") kw("default") expr:expr(0) { expr } / kw("drop") kw("default") { Node::missing() }) {
                        (4, vec![Node::name(col),value])
                    }
                / options:pg_alter_options() { (3,vec![options]) }
                / kw("rename") kw("to") dest:ident() { (0,vec![Node::name(dest)]) }
                / kw("rename") kw("column")? src:ident() kw("to") dest:ident() { (1,vec![Node::name(src),Node::name(dest)]) }
                / kw("set") kw("schema") dest:ident() { (2,vec![Node::name(dest)]) }
            ) {?
                let mut children=vec![Node::relation(name)?];
                children.extend(action.1);
                Ok(Node::new(Kind::AlterView,children).value(action.0))
            }
            / kw("drop") kw("view") exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let views=names.into_iter().map(Node::relation).collect::<Result<Vec<_>,_>>()?;
                Ok(Node::new(Kind::DropView,vec![Node::missing(),Node::optional(exists),Node::new(Kind::ViewList,views)]).value(behavior))
            }
            / enabled(mode.postgres) kw("create") persistence:(kw("unlogged") { 2 } / temporary() { 4 })? kw("sequence")
                absent:if_not_exists()? name:relation_name() options:(sequence_type() / sequence_owner() / sequence_option())* {?
                let mut children=vec![Node::relation(name)?];
                children.extend(options);
                Ok(Node::new(Kind::CreateSequence,children).value(absent.is_some() as u64 | persistence.unwrap_or(0)))
            }
            / kw("create") kw("schema") absent:if_not_exists()? spec:(
                enabled(mode.postgres) owner:schema_authorization() { (Node::missing(),owner) }
                / name:ident() owner:(enabled(mode.postgres) value:schema_authorization() { value })? {
                    (Node::name(name),Node::optional(owner))
                }
            ) elements:(enabled(mode.postgres) element:schema_element() { element })* {
                let mut nodes = vec![spec.0,spec.1];
                nodes.extend(elements);
                Node::new(Kind::CreateSchema, nodes).value(absent.is_some() as u64)
            }
            / enabled(mode.postgres) kw("alter") kw("schema") name:ident() kw("owner") kw("to") dest:ident() {
                Node::new(Kind::PgSchemaOwner, vec![Node::name(name),Node::name(dest)])
            }
            / kw("alter") kw("schema") name:ident() kw("rename") kw("to") dest:ident() {
                Node::new(Kind::RenameSchema, vec![Node::name(name),Node::name(dest)])
            }
            / kw("create") kw("database") absent:if_not_exists()? name:ident() options:database_option()* {
                Node::new(Kind::CreateDatabase, vec![Node::optional(absent), Node::name(name), Node::list(Kind::DatabaseOptions,options)])
            }
            / enabled(mode.postgres) kw("alter") kw("database") name:ident() kw("owner") kw("to") role:pg_role_spec() {
                Node::new(Kind::PgDatabaseOwner, vec![Node::name(name), role])
            }
            / keyword("alter") hint_slot() (kw("database") / kw("schema"))
                name:(!(kw("default") / kw("charset") / kw("character") / kw("collate") / kw("read") / kw("set")) name:ident() { Node::name(name) })?
                kw("set")? options:database_option()+ {
                Node::new(Kind::AlterDatabase,vec![Node::optional(name),Node::new(Kind::DatabaseOptions,options)])
            }
            / keyword("create") hint_slot() temporary:temporary()? kw("table") absent:if_not_exists()? name:relation_name()
                enabled(!mode.postgres) source:(kw("like") name:relation_name() { name } / "(" _ kw("like") name:relation_name() ")" _ { name }) {?
                Ok(ddl::TableLike { relation:Node::relation(name)?, source:Node::relation(source)?,
                    temporary:temporary.is_some(), if_not_exists:absent.is_some() }.into_node())
            }
            / keyword("create") hints:hint_slot() temporary:temporary()? unlogged:(enabled(mode.postgres) kw("unlogged"))? kw("table") absent:if_not_exists()? name:relation_name()
                aliases:("(" _ names:(ident() ++ ("," _)) ")" _ &kw("as") { names })?
                elements:("(" _ elements:(table_element() ** ("," _)) ")" _ { elements })?
                inherits:pg_inherits()?
                options:((value:table_option() ("," _)? { value })*) partition:(pg_partition_key() / partition_option())?
                storage:pg_relation_options()?
                query:(modifier:(kw("ignore") { Kind::Ignore } / kw("replace") { Kind::Replace })? query:(kw("as") e:execute_named() { e } / (kw("as") / !(enabled(mode.postgres) kw("with"))) s:select(0) { s })
                    data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? { (modifier,query,data.unwrap_or(true)) })? {?
                if aliases.is_some() && query.is_none() { return Err("AS SELECT"); }
                if elements.is_none() && query.is_none() { return Err("table columns or SELECT"); }
                Ok(ddl::CreateTable {
                    relation:Node::relation(name)?, elements:elements.unwrap_or_default(), storage, inherits,
                    options:options.into_iter().filter(|option| option.kind!=Kind::Missing).collect(), partition,
                    query:query.map(|(modifier,query,data)| ddl::TableQuery { query, modifier, data, aliases:aliases.unwrap_or_default().into_iter().map(Node::name).collect(), hints:hints.unwrap_or_default() }),
                    temporary:temporary.is_some(), if_not_exists:absent.is_some(),
                }.into_node().value(unlogged.is_some().into()))
            }
            / keyword("create") hints:hint_slot() kind:index_kind()? kw("index") concurrent:(enabled(mode.postgres) kw("concurrently"))? absent:if_not_exists()?
                name:(enabled(mode.postgres && absent.is_none()) &kw("on") { None } / value:name() { Some(value) })
                method:index_method()? kw("on") table:relation_name()
                pg_method:(enabled(mode.postgres && method.is_none()) value:(index_method()
                    / kw("using") name:(kw("brin") { "brin" } / kw("gin") { "gin" } / kw("gist") { "gist" }
                        / kw("spgist") { "spgist" } / kw("rtree") { "rtree" }) {
                        Node::new(Kind::PgIndexMethod, vec![]).text(name.into())
                    }) { value })?
                "(" _ columns:(index_column(kind==Some(3), mode.postgres) ++ ("," _)) ")" _ include:index_include()? nnd:(enabled(kind==Some(1)) x:nulls_not_distinct() { x })? options:index_options(kind==Some(3)) partition:partition_option()?
                predicate:(enabled(mode.postgres) kw("where") e:expr(0) { e })? {?
                Ok(ddl::Index {
                    kind:kind.unwrap_or(0) | (u64::from(nnd.unwrap_or(false)) << 3) | (u64::from(concurrent.is_some()) << 4), name:name.map(Node::relation).transpose()?, table:Some(Node::relation(table)?),
                    columns, include:include.unwrap_or_default(), options, method:method.or(pg_method), partition, predicate, if_not_exists:absent.is_some(), hints:hints.unwrap_or_default(),
                }.into_node())
            }
            / kw("drop") kw("index") name:ident() kw("on") table:relation_name() {?
                Ok(Node::new(Kind::DropIndex,vec![Node::name(name),Node::relation(table)?]))
            }
            / kw("drop") kind:(kw("index") { Kind::DropNamedIndex } / enabled(mode.postgres) kw("sequence") { Kind::DropSequence })
                exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let targets=names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(kind, targets).value(exists.is_some() as u64 | behavior))
            }
            / kw("drop") kw("schema") exists:if_exists()? names:(ident() ++ ("," _)) behavior:drop_behavior() {
                Node::new(Kind::DropSchema,names.into_iter().map(Node::name).collect()).value(exists.is_some() as u64 | behavior)
            }
            / kw("drop") kw("database") exists:if_exists()? name:ident() {
                Node::new(Kind::DropDatabase, vec![Node::optional(exists), Node::name(name)])
            }
            / kw("drop") temporary:temporary()? (kw("table") / kw("tables")) exists:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let tables=names.into_iter().map(Node::relation).collect::<Result<Vec<_>, _>>()?;
                Ok(Node::new(Kind::DropTable, vec![Node::optional(temporary), Node::optional(exists), Node::new(Kind::TableList, tables)]).value(behavior))
            }
            / enabled(mode.postgres) kw("cluster") name:relation_name()
              index:(kw("using") idx:ident() { Node::name(idx) })? {?
                let mut children = vec![Node::relation(name)?];
                children.extend(index);
                Ok(Node::new(Kind::ClusterTable, children))
            }
            / enabled(mode.postgres) kw("reindex") reindex:(
                kind:(kw("index") { Kind::ReindexIndex } / kw("table") { Kind::ReindexTable })
                concurrent:kw("concurrently")? name:relation_name() {?
                    Ok(Node::new(kind, vec![Node::relation(name)?]).value(concurrent.is_some() as u64))
                }
                / kw("schema") name:ident() { Node::name(name).with_kind(Kind::ReindexSchema) }
            ) { reindex }
            / enabled(mode.postgres) kw("truncate") kw("table")?
              targets:(inheritance_target() ++ ("," _))
              restart:(kw("restart") kw("identity") {1} / kw("continue") kw("identity") {0} / {0})
              behavior:drop_behavior() { Node::new(Kind::TruncateTable,targets).value(behavior | restart) }
            / enabled(!mode.postgres) kw("truncate") kw("table")? name:relation_name() {? Ok(Node::new(Kind::TruncateTable,vec![Node::relation(name)?])) }
            / kw("optimize") kw("table") names:(relation_name() ++ ("," _)) {?
                Ok(Node::new(Kind::OptimizeTable,vec![Node::new(Kind::TableList,names.into_iter().map(Node::relation).collect::<Result<Vec<_>,_>>()?)]))
            }
            / kw("rename") kw("table") values:(rename_table() ++ ("," _)) { Node::new(Kind::RenameTables,values) }
            / enabled(mode.postgres) kw("alter") kw("index") present:if_exists()? name:relation_name()
                actions:(kw("rename") kw("to") dest:ident() {?
                    Ok(vec![Node::new(Kind::TableRename, vec![Node::relation(vec![dest])?]).value(1)])
                } / fields:(pg_statistics(true) ++ ("," _)) { fields }) {?
                Ok(Node::new(Kind::AlterTable, vec![Node::relation(name)?, Node::list(Kind::AlterTableActions, actions),
                    Node::optional(present), Node::list(Kind::Hints, vec![])]))
            }
            / keyword("alter") hints:hint_slot() kw("table") present:if_exists()? only:(enabled(mode.postgres) kw("only"))? name:relation_name() actions:(first:(alter_partition() / alter_action())? rest:("," _ value:alter_action() { value })* {
                let mut actions=vec![];actions.extend(first);actions.extend(rest);actions
            }) {?
                Ok(Node::new(Kind::AlterTable,vec![Node::relation(name)?,Node::list(Kind::AlterTableActions,actions.into_iter().filter(|value| value.kind!=Kind::Missing).collect()),Node::optional(present),Node::list(Kind::Hints,hints.unwrap_or_default())]).value(only.is_some().into()))
            }
            / enabled(!pl) kw("use") name:ident() { Node::new(Kind::UseDatabase, vec![Node::name(name)]) }
        rule setting_keyword() -> Node
            = start:position!() value:(kw("on") { "ON" } / kw("binary") { "BINARY" }) { Node::new(Kind::String,vec![]).text(value.into()).at(start,start+value.len()) }
            / kw("default") !"(" { Node::new(Kind::Default,vec![]) }
        rule setting_value() -> Node = setting_keyword() / expr(0)
        rule binary_name() -> Node = start:position!() kw("binary") {
            Node::new(Kind::Ident,vec![]).text("binary".into()).at(start,start+6)
        }
        rule charset_name() -> Node = kw("default") { Node::new(Kind::Default,vec![]) }
            / value:binary_name() { value.with_kind(Kind::CharsetName) }
            / string() / name:ident() { Node::name(name).with_kind(Kind::CharsetName) }
        rule collation_name() -> Node = binary_name() / string() / name:ident() { Node::name(name) }
        rule assignment_name(scoped: bool) -> Name
            = (enabled(scoped) / !kw("password")) name:ident() { name }
        rule assignment_scope() -> u64 = kw("global") { 1 } / kw("session") { 2 }
        rule variable_assignment() -> Node
            = kw("names") charset:charset_name() collation:(kw("collate") value:collation_name() { value })? {
                Node::new(Kind::SetNames,vec![charset,Node::optional(collation)])
            }
            / charset_keyword() charset:charset_name() { Node::new(Kind::SetCharset,vec![charset]) }
            / variable:user_variable() (":=" / "=" / kw("to")) _ value:expr(0) {
                Node::new(Kind::VariableValue,vec![variable,value]).value(2)
            }
            / scope:assignment_scope()? variable:(system_variable() / name:assignment_name(scope.is_some()) { Node::name(name) })
                (":=" / "=" / kw("to")) _ value:setting_value() {
                let assignment_scope=scope.unwrap_or(if variable.kind==Kind::SystemVariable { variable.value } else { 0 });
                let value=Node::setting_value(&variable,value);
                Node::new(Kind::VariableValue,vec![variable,value]).value(assignment_scope)
            }
        rule isolation_level() -> Node = kw("isolation") kw("level") value:(kw("read") kw("uncommitted") { 0 }
                / kw("read") kw("committed") { 1 } / kw("repeatable") kw("read") { 2 } / kw("serializable") { 3 }) {
            Node::new(Kind::HiddenInt,vec![]).value(value)
        }
        rule transaction_characteristics() -> Node
            = access:read_access() isolation:("," _ value:isolation_level() { value })? {
                let access=if access.kind==Kind::ReadOnly { 2 } else { 4 };
                Node::new(Kind::TransactionCharacteristics,vec![Node::new(Kind::HiddenInt,vec![]).value(access),Node::optional(isolation)])
            }
            / isolation:isolation_level() access:("," _ value:read_access() { value })? {
                let access=access.map(|node| Node::new(Kind::HiddenInt,vec![]).value(if node.kind==Kind::ReadOnly { 2 } else { 4 }));
                Node::new(Kind::TransactionCharacteristics,vec![Node::optional(access),isolation])
            }
        rule parameter_identifier() -> String
            = namespace:qualified_ident() enabled(namespace.text == "plpgsql") "." _ name:qualified_ident() {
                format!("{}.{}", namespace.text, name.text)
            }
            / name:qualified_ident() { name.text }
        rule parameter_name() -> String
            = kw("time") kw("zone") { "timezone".into() }
            / kw("transaction") kw("isolation") kw("level") { "transaction_isolation".into() }
            / parameter_identifier()
        rule parameter_values() -> Vec<Node>
            = kw("default") { vec![] }
            / values:((string() / n:syntax_text(<$([b'+'|b'-']? [b'0'..=b'9']+ ("." [b'0'..=b'9']+)?)>) _ {
                Node::new(Kind::String,vec![]).text(n.into())
            } / name:qualified_ident() { Node::name(name) }) ++ ("," _)) { values }
        rule parameter_assignment() -> Node
            = kw("time") kw("zone") values:parameter_values() { Node::new(Kind::SetParameter,values).text("timezone".into()) }
            / name:parameter_name() kw("from") kw("current") {
                Node::new(Kind::SetParameter,vec![Node::new(Kind::ParameterFromCurrent,vec![])]).text(name)
            }
            / name:parameter_identifier() ("=" _ / kw("to")) values:parameter_values() {
                Node::new(Kind::SetParameter,values).text(name)
            }
        rule parameter_action() -> Node
            = kw("reset") name:parameter_name() { Node::new(Kind::ResetParameter, vec![]).text(name) }
            / kw("set") value:parameter_assignment() { value }
        rule enabled_pg_setting() -> Node = enabled(mode.postgres) action:pg_setting() { action }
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
                Node::new(kind,dir.into_iter().collect()).text(name.text)
            }
            / kw("close") name:(kw("all") { String::new() } / n:ident() { n.text }) {
                Node::new(Kind::PgCloseCursor,vec![]).text(name)
            }
        rule pg_setting() -> Node
            = kw("discard") kw("sequences") { Node::new(Kind::DiscardSequences, vec![]) }
            / command:pg_cursor_command() { command }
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
                &(";" / ![_]) {
                if local == Some(true) { action.with_kind(Kind::SetLocalParameter) } else { action }
            }
        rule setting() -> Node
            = kw("set") scope:scope()? kw("transaction") options:transaction_characteristics() {
                Node::new(Kind::SetTransaction,vec![Node::new(Kind::HiddenInt,vec![]).value(scope.unwrap_or(0)),options])
            }
            / kw("set") assignments:(variable_assignment() ++ ("," _)) {
                let mut scope = 2;
                let assignments = assignments.into_iter().map(|assignment| {
                    if assignment.kind != Kind::VariableValue || assignment.children[0].kind == Kind::UserVariable {
                        return assignment;
                    }
                    if assignment.value != 0 {
                        scope = assignment.value;
                    }
                    assignment.value(scope)
                }).collect();
                Node::new(Kind::VariableSet, assignments)
            }
        rule show_condition() -> Node
            = kw("like") value:string() escape:(kw("escape") value:string() { value })? {
                let escape=escape.unwrap_or_else(|| Node::new(Kind::String,vec![]).text("\\".into()));
                Node::new(Kind::LikeClause,vec![value,escape])
            }
            / kw("where") value:expr(0) { Node::new(Kind::Where,vec![value]) }
        rule show_database() -> Node = (kw("from") / kw("in")) name:ident() { Node::new(Kind::FromList,vec![Node::name(name)]) }
        rule show_limit() -> Node = kw("limit") first:type_size() second:("," _ value:type_size() { value })? {
            match second { Some(second) => Node::new(Kind::ShowLimit,vec![first,second]),
                None => Node::new(Kind::ShowLimit,vec![Node::missing(),first]) }
        }
        rule show_modifiers() -> u64 = extended:kw("extended")? full:kw("full")? {
            u64::from(full.is_some()) | (u64::from(extended.is_some()) << 1)
        }
        rule show_body() -> Node
            = kw("grants") user:(kw("for") value:(kw("current_user") ("(" _ ")" _)? { Node::missing() } / account()) { value })?
                roles:(enabled(user.as_ref().is_some_and(|user| user.kind!=Kind::Missing)) kw("using") values:roles() { values })? {
                    Node::new(Kind::ShowGrants,vec![Node::optional(user),Node::new(Kind::Roles,roles.unwrap_or_default())])
                }
            / kw("parameters") condition:show_condition()?
                selector:(marker:ident() ("=" _)? target:(string() / kw("all") { Node::new(Kind::String,vec![]).text("all".into()) } / name:ident() { Node::name(name) }) {
                    Node::new(Kind::RuntimeSelector,vec![target]).text(marker.text)
                })? { Node::new(Kind::ShowParameters,vec![Node::optional(condition),Node::optional(selector)]) }
            / kw("trace") format:(kw("format") "=" _ value:string() { value })? condition:show_condition()? {
                let format=format.unwrap_or_else(|| Node::new(Kind::String,vec![]).text("ROW".into()));
                Node::new(Kind::ShowTrace,vec![Node::optional(condition),format])
            }
            / full:kw("full")? kw("processlist") { Node::new(Kind::ShowProcesslist,vec![Node::new(Kind::HiddenInt,vec![]).value(u64::from(full.is_some()))]) }
            / kind:(charset_keyword() { Kind::ShowCharset } / kw("collation") { Kind::ShowCollation })
                condition:show_condition()? { Node::new(kind,vec![Node::optional(condition)]) }
            / extended:kw("extended")? (kw("index") / kw("indexes") / kw("keys")) (kw("from") / kw("in")) table:relation_name() database:show_database()? filter:(kw("where") value:expr(0) { value })? {?
                Ok(Node::new(Kind::ShowIndexes,vec![Node::relation(table)?,Node::optional(database),Node::where_clause(filter),Node::new(Kind::HiddenInt,vec![]).value(u64::from(extended.is_some()))]))
            }
            / (kw("databases") / kw("schemas")) status:kw("status")? condition:show_condition()? {
                Node::new(Kind::ShowDatabases,vec![Node::optional(condition),Node::missing()]).value(u64::from(status.is_some()))
            }
            / modifiers:show_modifiers() kw("tables") database:show_database()? condition:show_condition()? {
                Node::new(Kind::ShowTables,vec![Node::optional(database),Node::optional(condition),Node::new(Kind::Int,vec![]).value(modifiers)])
            }
            / kind:(kw("table") kw("status") { Kind::ShowTableStatus }
                / kw("procedure") kw("status") { Kind::ShowProcedureStatus }
                / kw("function") kw("status") { Kind::ShowFunctionStatus }
                / kw("triggers") { Kind::ShowTriggers }) database:show_database()? condition:show_condition()? {
                Node::new(kind,vec![Node::optional(database),Node::optional(condition)])
            }
            / (kw("profile") / kw("profiles")) { Node::new(Kind::ShowProfile,vec![]) }
            / kw("storage")? kw("engines") { Node::new(Kind::ShowEngines,vec![]) }
            / kw("engine") (string() / ident() / kw("all"))
                (kw("status") / kw("mutex")) { Node::new(Kind::ShowEngine,vec![]) }
            / kw("privileges") { Node::new(Kind::ShowPrivileges,vec![]) }
            / kw("recyclebin") { Node::new(Kind::ShowRecyclebin,vec![]) }
            / kw("open") kw("tables") show_database()? condition:show_condition()? {
                Node::new(Kind::ShowOpenTables,vec![Node::optional(condition)])
            }
            / modifiers:show_modifiers() (kw("columns") / kw("fields")) (kw("from") / kw("in")) table:relation_name() database:show_database()? condition:show_condition()? {?
                Ok(Node::new(Kind::ShowColumns,vec![Node::new(Kind::Int,vec![]).value(modifiers),Node::relation(table)?,Node::optional(database),Node::optional(condition)]))
            }
            / scope:scope()? kw("variables") condition:show_condition()? {
                Node::new(Kind::ShowVariables,vec![Node::new(Kind::Int,vec![]).value(scope.unwrap_or(0)),Node::optional(condition)])
            }
            / scope:scope()? kw("status") condition:show_condition()? {
                Node::new(Kind::ShowStatus,vec![Node::new(Kind::Int,vec![]).value(scope.unwrap_or(0)),Node::optional(condition)])
            }
            / kw("create") kind:(kw("table") { Kind::ShowCreateTable } / kw("view") { Kind::ShowCreateView }
                / kw("procedure") { Kind::ShowCreateProcedure } / kw("function") { Kind::ShowCreateFunction }
                / kw("trigger") { Kind::ShowCreateTrigger }) name:relation_name() {? Ok(Node::new(kind,vec![Node::relation(name)?])) }
            / kw("create") kw("user") user:user_spec(false) {
                Node::new(Kind::ShowCreateUser,vec![Node::new(Kind::Users,vec![user])])
            }
            / kw("create") (kw("database") / kw("schema")) absent:if_not_exists()? name:ident() { Node::new(Kind::ShowCreateDatabase,vec![Node::optional(absent),Node::name(name)]) }
            / kind:(kw("warnings") { Kind::ShowWarnings } / kw("errors") { Kind::ShowErrors }) limit:show_limit()? { Node::new(kind,vec![Node::optional(limit)]) }
            / kw("count") "(" _ "*" _ ")" _ kind:(kw("warnings") { Kind::ShowWarnings } / kw("errors") { Kind::ShowErrors }) {
                Node::new(kind,vec![Node::missing()]).value(1)
            }
        rule check_table_option() = kw("for") kw("upgrade") / kw("quick") / kw("fast")
            / kw("medium") / kw("extended") / kw("changed")
        rule show() -> Node
            = kw("show") value:show_body() { value }
            / enabled(!pl) kw("check") kw("table") tables:((name:relation_name() {? Node::relation(name) }) ++ ("," _)) check_table_option()* {
                Node::new(Kind::CheckTable,tables)
            }
            / (kw("describe") / kw("desc") / kw("explain")) table:relation_name()
                column:(value:(string() / name:ident() { Node::new(Kind::String,vec![]).text(name.text) }) {
                    Node::new(Kind::LikeClause,vec![value,Node::new(Kind::String,vec![]).text("\\".into())])
                })? {? Ok(Node::new(Kind::ShowColumns,vec![Node::new(Kind::Int,vec![]),Node::relation(table)?,Node::missing(),Node::optional(column)])) }
        rule config_value() -> Node = kw("default") { Node::new(Kind::Default,vec![]) }
            / string() / temporal_literal() / bool_null() / system_variable() / number()
            / start:position!() "-" _ value:number() {? Node::unary("-",value,start) }
        rule config_assignment() -> Node = name:ident() ("=" _ / kw("to"))
            value:(config_value() / ident:qualified_ident() { Node::new(Kind::String,vec![]).text(ident.text) })
            comment:(kw("comment") value:string() { value })? {
                Node::new(Kind::ConfigAction,vec![Node::name(name),value,Node::optional(comment)])
            }
        rule tracepoint_option() -> Node
            = kw("tp_name") ("=" _)? name:(string() / name:ident() { Node::name(name) }) { Node::new(Kind::TracepointName,vec![name]) }
            / kind:(kw("tp_no") { Kind::TracepointNumber } / kw("occur") { Kind::TracepointOccurrence }
                / kw("frequency") { Kind::TracepointFrequency } / kw("error_code") { Kind::TracepointError }
                / kw("match") { Kind::TracepointMatch }) ("=" _)? value:type_size() { Node::new(kind,vec![value]) }
        rule cache_type() -> Node = value:(kw("plan") { "plan" } / kw("pl") { "pl" } / kw("ps") { "ps" } / kw("lib") { "lib" }) {
            Node::new(Kind::CacheType,vec![]).text(value.into())
        }
        rule flush_privileges() -> Node = kw("flush") (kw("local") / kw("no_write_to_binlog"))? kw("privileges") {
            Node::new(Kind::FlushPrivileges,vec![])
        }
        rule flush_cache() -> Node = kw("flush") value:(
            cache:cache_type() kw("cache")
            namespace:(kw("namespace") ("=" _)? value:string() { Node::new(Kind::CacheNamespace,vec![value]) })?
            id:(kw("sql_id") ("=" _)? value:string() { Node::new(Kind::SqlId,vec![value]) }
                / kw("schema_id") ("=" _)? value:limit_value() { Node::new(Kind::SchemaId,vec![value]) })?
            databases:(kw("databases") ("=" _)? value:string() { Node::new(Kind::DatabaseList,vec![value]) })? kw("global")? {
                Node::new(Kind::FlushCache,vec![cache,Node::optional(namespace),Node::optional(id),Node::optional(databases)])
            }
            / kw("sql") cache:cache_type() kw("global")? { Node::new(Kind::FlushCache,vec![cache,Node::missing(),Node::missing(),Node::missing()]) }
            / kw("kvcache") name:(kw("cache") ("=" _)? value:collation_name() { Node::new(Kind::CacheName,vec![value]) })? { Node::new(Kind::FlushKvCache,vec![Node::optional(name)]) }
        ) { value }
        rule alter_system() -> Node = kw("alter") kw("system") value:(
            flush_cache()
            / kw("flush") kw("dag") kw("warnings") { Node::new(Kind::FlushDagWarnings,vec![]) }
            / kw("refresh") kw("io") kw("calibration")
                storage:(kw("storage") ("=" _)? value:string() { value })?
                entries:(kw("calibration_info") ("=" _)? "(" _ ("," _ &string())? values:(string() ** ("," _)) ")" _ {
                    Node::new(Kind::StringList,values)
                })? {
                    Node::new(Kind::RefreshIoCalibration,vec![Node::optional(storage),Node::optional(entries)])
                }
            / kind:(kw("switchover") kw("to") target:(kw("primary") { Kind::SwitchoverToPrimary } / kw("standby") { Kind::SwitchoverToStandby }) { target }
                / kw("activate") kw("standby") { Kind::ActivateStandby }) verify:kw("verify")? {
                    Node::new(kind,vec![]).value(u64::from(verify.is_some()))
                }
            / kind:(kw("suspend") { Kind::SuspendMerge } / kw("resume") { Kind::ResumeMerge }) kw("merge") { Node::new(kind,vec![]) }
            / kw("clear") kw("merge") kw("error") { Node::new(Kind::ClearMergeError,vec![]) }
            / kw("cancel") kw("task") id:string() { Node::new(Kind::CancelTask,vec![id]) }
            / kind:(kw("major") { 1 } / kw("minor") { 2 }) kw("freeze")
                tablet:(kw("tablet_id") "=" _ value:load_integer() { value })? {
                Node::new(Kind::Freeze,vec![Node::new(Kind::HiddenInt,vec![]).value(kind),Node::missing(),Node::optional(tablet)])
            }
            / kw("checkpoint") { Node::new(Kind::Freeze,vec![Node::new(Kind::HiddenInt,vec![]).value(1),Node::missing(),Node::missing()]) }
            / kw("set_tp") ("," _ &tracepoint_option())? options:(tracepoint_option() ** ("," _)) { Node::new(Kind::SetTracepoint,vec![Node::list(Kind::TracepointOptions,options),Node::missing()]) }
            / kw("reset") kw("all") { Node::new(Kind::ResetConfig,vec![Node::new(Kind::ConfigList,vec![])]) }
            / kw("reset") actions:((name:ident() { Node::new(Kind::ConfigAction,vec![Node::name(name)]) }) ++ ("," _)) {
                Node::new(Kind::ResetConfig,vec![Node::new(Kind::ConfigList,actions)])
            }
            / kw("set")? actions:(config_assignment() ++ ("," _)) { Node::new(Kind::SetConfig,vec![Node::new(Kind::ConfigList,actions)]) }
        ) { value }
        rule account_name() -> Node = string() / name:ident() { Node::name(name) }
        rule account() -> Node = name:account_name() host:user_variable()? {
            Node::new(Kind::UserHost,vec![name,Node::optional(host)])
        }
        rule account_principal() -> Node
            = kw("current_user") ("(" _ ")" _)? { Node::new(Kind::CurrentUser,vec![]) }
            / account()
        rule named_account_spec() -> Node = principal:account() { Node::new(Kind::UserSpec,vec![principal]) }
        rule password() -> Node = value:string() { value.with_kind(Kind::Password) }
        rule authentication() -> Node = kw("identified")
            plugin:(kw("with") value:account_name() { Node::new(Kind::AuthenticationPlugin,vec![value]) })?
            password:(kw("by") encoded:kw("password")? value:password() {
                    (if encoded.is_some() { Kind::EncodedAuthentication } else { Kind::PlaintextAuthentication },value)
                }
                / kw("as") value:password() { (Kind::EncodedAuthentication,value) }) {
                let mut children=vec![password.1];
                children.extend(plugin);
                Node::new(password.0,children)
            }
        rule user_spec(authenticated: bool) -> Node = principal:account_principal()
            auth:(enabled(authenticated) value:authentication() { value })? {
            let mut children=vec![principal];
            children.extend(auth);
            Node::new(Kind::UserSpec,children)
        }
        rule privilege_name() -> &'static str
            = kw("create") kw("ai") kw("model") { "create ai model" }
            / kw("alter") kw("ai") kw("model") { "alter ai model" }
            / kw("drop") kw("ai") kw("model") { "drop ai model" }
            / kw("access") kw("ai") kw("model") { "access ai model" }
            / kw("create") kw("user") { "create user" }
            / kw("grant") kw("option") { "grant option" }
            / kw("create") kw("view") { "create view" }
            / kw("show") kw("view") { "show view" }
            / kw("show") kw("databases") { "show databases" }
            / kw("replication") kw("slave") { "replication slave" }
            / kw("replication") kw("client") { "replication client" }
            / kw("alter") kw("system") { "alter system" }
            / kw("alter") kw("routine") { "alter routine" }
            / kw("create") kw("routine") { "create routine" }
            / kw("lock") kw("tables") { "lock tables" }
            / kw("create") kw("role") { "create role" }
            / kw("drop") kw("role") { "drop role" }
            / kw("alter") { "alter" }
            / kw("create") { "create" }
            / kw("delete") { "delete" }
            / kw("drop") { "drop" }
            / kw("insert") { "insert" }
            / kw("update") { "update" }
            / kw("select") { "select" }
            / kw("index") { "index" }
            / kw("super") { "super" }
            / kw("process") { "process" }
            / kw("file") { "file" }
            / kw("execute") { "execute" }
            / kw("shutdown") { "shutdown" }
            / kw("reload") { "reload" }
            / kw("references") { "references" }
            / kw("trigger") { "trigger" }
            / kw("read") { "read" }
            / kw("write") { "write" }
            / kw("usage") { "usage" }
        rule privilege() -> Node = name:privilege_name()
            columns:(enabled(matches!(name,"select"|"insert"|"update"|"references")) "(" _ names:(ident() ++ ("," _)) ")" _ { names })? {?
                let children=columns.map(|names| vec![Node::new(Kind::ColumnList,names.into_iter().map(Node::name).collect())]).unwrap_or_default();
                Ok(Node::new(Kind::Privilege,children).text(name.into()))
            }
        rule privileges() -> Vec<Node> = kw("all") kw("privileges")? { vec![Node::new(Kind::Privilege,vec![]).text("all".into())] }
            / values:((privilege() / named_account_spec()) ++ ("," _)) { values }
        rule privilege_target() -> Node = object:privilege_object()?
            first:("*" _ { Node::new(Kind::Star,vec![]) } / name:ident() { Node::name(name) })
            second:("." _ value:("*" _ { Node::new(Kind::Star,vec![]) } / name:ident() { Node::name(name) }) { value })? {
                access::privilege_target(object,first,second)
            }
        rule privilege_object() -> Node = kind:(kw("table") { Kind::TablePrivilegeObject }
            / kw("procedure") { Kind::ProcedurePrivilegeObject } / kw("function") { Kind::FunctionPrivilegeObject }) {
            Node::new(kind,vec![])
        }
        rule accounts() -> Node = values:(user_spec(false) ++ ("," _)) { Node::new(Kind::Users,values) }
        rule roles() -> Vec<Node> = values:(named_account_spec() ++ ("," _)) { values }
        rule granted_roles() -> Vec<Node> = values:((!privilege_name() value:named_account_spec() { value }) ++ ("," _)) { values }
        rule ignore_unknown_user() -> Node = kw("ignore") kw("unknown") kw("user") { Node::new(Kind::IgnoreUnknownUser,vec![]) }
        rule role_selection(session: bool) -> Node
            = kw("all") except:(enabled(session) kw("except") roles:granted_roles() { roles })? {
                match except {
                    Some(roles) => Node::new(Kind::AllExceptRoles,vec![Node::new(Kind::Roles,roles)]),
                    None => Node::new(Kind::AllRoles,vec![]),
                }
            }
            / kind:(kw("none") { Kind::NoRoles } / enabled(session) kw("default") { Kind::DefaultRoles }) {
                Node::new(kind,vec![])
            }
            / roles:roles() { Node::new(Kind::ListedRoles,vec![Node::new(Kind::Roles,roles)]) }
        rule role_statement() -> Node
            = kw("create") kw("role") absent:if_not_exists()? roles:roles() {
                let mut children=vec![Node::new(Kind::Users,roles)];
                children.extend(absent);
                Node::new(Kind::CreateRole,children)
            }
            / kw("drop") kw("role") exists:if_exists()? roles:accounts() {
                let mut children=vec![roles];
                children.extend(exists);
                Node::new(Kind::DropRole,children)
            }
            / kw("grant") roles:granted_roles() kw("to") users:accounts() option:(kw("with") kw("admin") kw("option") { Node::new(Kind::WithAdminOption,vec![]) })? {
                let mut children=vec![Node::new(Kind::Roles,roles),users];
                children.extend(option);
                Node::new(Kind::GrantRole,children)
            }
            / kw("revoke") exists:if_exists()? roles:granted_roles() kw("from") users:accounts()
                ignore:ignore_unknown_user()? {
                    let mut children=vec![Node::new(Kind::Roles,roles),users];
                    children.extend(exists);
                    children.extend(ignore);
                    Node::new(Kind::RevokeRole,children)
                }
            / kw("set") kw("role") selection:role_selection(true) { Node::new(Kind::SetRole,vec![selection]) }
            / kw("set") kw("default") kw("role") selection:role_selection(false) kw("to") users:accounts() { Node::new(Kind::SetDefaultRole,vec![users,selection]) }
            / kw("alter") kw("user") user:user_spec(false) kw("default") kw("role") selection:role_selection(false) { Node::new(Kind::AlterUserDefaultRole,vec![Node::new(Kind::Users,vec![user]),selection]) }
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
            = kw("lock") (kw("table") / kw("tables")) tables:(table_lock() ++ ("," _)) {
                Node::new(Kind::LockTables,tables)
            }
            / kw("lock") targets:(enabled(mode.postgres) kw("table")? names:(inheritance_target() ++ ("," _)) { names }
                / kw("table") name:relation_name() {? Ok(vec![Node::relation(name)?]) })
                requested:(kw("in") lock:relation_lock_mode() kw("mode") { lock })?
                nowait:kw("nowait")? {
                let mode = requested.unwrap_or(crate::RelationLockMode::AccessExclusive);
                Node::new(Kind::LockRelation, targets).value((mode as u64) << 1 | u64::from(nowait.is_some()))
            }
            / enabled(!pl) kw("unlock") (kw("table") / kw("tables")) { Node::new(Kind::UnlockTables,vec![]) }
        rule table_lock() -> Node = name:relation_name()
            alias:(kw("as") name:ident() { name })?
            write:(kw("read") kw("local")? { false } / kw("low_priority")? kw("write") { true }) {?
                Ok(Node::new(Kind::TableLock,vec![Node::table(Node::relation(name)?,alias)?])
                    .value(u64::from(write)))
            }
        rule kill() -> Node = kw("kill") query:(kw("query") { true } / kw("connection") { false })? target:expr(0) {
            Node::new(Kind::Kill,vec![Node::new(Kind::Bool,vec![]).value(u64::from(query.unwrap_or(false))),target])
        }
        rule restore_table() -> Node = kw("flashback") kw("table") source:relation_name()
            kw("to") kw("before") kw("drop") target:(kw("rename") kw("to") value:relation_name() { value })? {?
                let mut children=vec![Node::relation(source)?];
                if let Some(target)=target { children.push(Node::relation(target)?); }
                Ok(Node::new(Kind::RestoreTable,children))
            }
        rule restore_database() -> Node = kw("flashback") (kw("database") / kw("schema")) source:ident()
            kw("to") kw("before") kw("drop") target:(kw("rename") kw("to") name:ident() { name })? {
                let mut children=vec![Node::name(source)];children.extend(target.map(Node::name));
                Node::new(Kind::RestoreDatabase,children)
            }
        rule purge() -> Node = kw("purge") value:(kw("recyclebin") { Node::new(Kind::PurgeRecyclebin,vec![]) }
            / kind:(kw("table") { Kind::PurgeTable } / kw("index") { Kind::PurgeIndex }) name:relation_name() {? Ok(Node::new(kind,vec![Node::relation(name)?])) }
            / (kw("database") / kw("schema")) name:ident() { Node::new(Kind::PurgeDatabase,vec![Node::name(name)]) }) { value }
        rule account_tls() -> Node = kw("require") value:(
            kw("none") { Node::new(Kind::TlsNone,vec![]) }
            / kw("ssl") { Node::new(Kind::TlsSsl,vec![]) }
            / kw("x509") { Node::new(Kind::TlsX509,vec![]) }
            / options:(account_tls_option() ++ (kw("and")?)) { Node::new(Kind::TlsOptions,options) }
        ) { value }
        rule account_tls_option() -> Node = kind:(kw("cipher") { Kind::TlsCipher }
            / kw("issuer") { Kind::TlsIssuer } / kw("subject") { Kind::TlsSubject }) value:string() {
            value.with_kind(kind)
        }
        rule account_resource_limits() -> Vec<Node> = kw("with") limits:(
            kind:(kw("max_connections_per_hour") { Kind::MaxConnectionsPerHour }
                / kw("max_user_connections") { Kind::MaxUserConnections }) value:number() {
                Node::new(kind,vec![value])
            })+ { limits }
        rule account_statement() -> Node
            = kw("create") kw("user") absent:if_not_exists()? users:(user_spec(true) ++ ("," _)) tls:account_tls()? limits:account_resource_limits()? {
                let mut children=vec![Node::new(Kind::Users,users)];
                children.extend(absent);
                children.extend(tls);
                children.extend(limits.into_iter().flatten());
                Node::new(Kind::CreateUser,children)
            }
            / kw("rename") kw("user") pairs:(
                source:named_account_spec() kw("to") target:named_account_spec() {
                    Node::new(Kind::AccountRename,vec![source,target])
                }) ++ ("," _) { Node::new(Kind::RenameUser,pairs) }
            / kw("drop") kw("user") exists:if_exists()? users:accounts() {
                let mut children=vec![users];
                children.extend(exists);
                Node::new(Kind::DropUser,children)
            }
            / kw("alter") kw("user") users:accounts() kw("account") locked:(kw("lock") { true } / kw("unlock") { false }) {
                Node::new(Kind::LockUser,vec![users]).value(u64::from(locked))
            }
            / kw("alter") kw("user") user:user_spec(false) tls:account_tls() {
                Node::new(Kind::SetPassword,vec![Node::new(Kind::Users,vec![user]),tls])
            }
            / kw("alter") kw("user") user:user_spec(false) limits:account_resource_limits() {
                let mut children=vec![Node::new(Kind::Users,vec![user])];
                children.extend(limits);
                Node::new(Kind::SetPassword,children)
            }
            / kw("alter") kw("user") user:account_principal() auth:authentication() {
                Node::new(Kind::SetPassword,vec![Node::new(Kind::Users,vec![Node::new(Kind::UserSpec,vec![user,auth])])])
            }
            / kw("set") kw("password") user:(kw("for") user:account() { user })? "=" _
                auth:(kw("password") "(" _ password:password() ")" _ { Node::new(Kind::PlaintextAuthentication,vec![password]) }
                    / password:password() { Node::new(Kind::EncodedAuthentication,vec![password]) }) {
                    let user=user.unwrap_or_else(|| Node::new(Kind::CurrentUser,vec![]));
                    Node::new(Kind::SetPassword,vec![Node::new(Kind::Users,vec![Node::new(Kind::UserSpec,vec![user,auth])])])
                }
            / kw("grant") privileges:privileges() kw("on") target:privilege_target()
                kw("to") users:(user_spec(true) ++ ("," _)) option:(kw("with") kw("grant") kw("option") { Node::new(Kind::WithGrantOption,vec![]) })? {
                    let mut children=vec![Node::new(Kind::Privileges,privileges),target,Node::new(Kind::Users,users)];
                    children.extend(option);
                    Node::new(Kind::Grant,children)
                }
            / kw("revoke") exists:if_exists()? kw("all") kw("privileges")? "," _ kw("grant") kw("option") kw("from") users:accounts() ignore:ignore_unknown_user()? {
                let mut children=vec![users];
                children.extend(exists);
                children.extend(ignore);
                Node::new(Kind::RevokeAll,children)
            }
            / kw("revoke") exists:if_exists()? privileges:privileges() kw("on") target:privilege_target() kw("from") users:accounts() ignore:ignore_unknown_user()? {
                let mut children=vec![Node::new(Kind::Privileges,privileges),target,users];
                children.extend(exists);
                children.extend(ignore);
                Node::new(Kind::Revoke,children)
            }
        rule routine_reserved_word() = text:syntax_text(<$(word())>) {?
            if reserved_in_routine(text) { Ok(()) } else { Err("routine keyword") }
        }
        rule pl_ident() -> Name
            = !routine_reserved_word() value:(ident()
            / &reserved_word() start:position!() text:syntax_text(<$(word())>) end:position!() _
                { Name { text: identifier(text,mode), quoted: false, start, end } }) { value }
        rule package_routine() -> Node = start:position!() function:(kw("procedure") { false } / kw("function") { true }) name:pl_ident() params:routine_parameters(false,true)
            result:(enabled(function) kw("return") value:routine_data_type() { value })? end:position!() {?
                if function && result.is_none() { return Err("function return type"); }
                let mut children=vec![Node::name(name),params];
                if function { children.extend([Node::optional(result),Node::missing()]); }
                children.push(Node::missing());
                Ok(Node::new(if function { Kind::SubFunctionDeclaration } else { Kind::SubProcedureDeclaration },children).at(start,end))
            }
        rule package_declaration(body: bool) -> Node
            = start:position!() declaration:package_routine() definition:(enabled(body) value:pl_statement(0) { value })? end:position!() {
                match definition { Some(value) => Node::new(if declaration.kind==Kind::SubFunctionDeclaration { Kind::SubFunctionDefinition } else { Kind::SubProcedureDefinition },vec![declaration,value]).at(start,end),None => declaration }
            }
            / enabled(body) kw("pragma") kw("interface") "(" _ kw("c") "," _ name:pl_ident() ")" _ { Node::new(Kind::InterfacePragma,vec![Node::name(name)]) }
            / pl_declaration(0)
        rule package_block() -> Node = start:position!() kw("package") body:kw("body")? name:routine_name()
            rights:(enabled(body.is_none()) kw("authid") value:(kw("current_user") { 1 } / kw("definer") { 0 }) { Node::new(Kind::InvokeRights,vec![]).value(value) })?
            contents_start:position!() declarations:((value:package_declaration(body.is_some()) ";" _ { value })*)
            statements:(enabled(body.is_some()) value:pl_statements(0) { value })? kw("end") tail:pl_ident()? end:position!() {
                let declarations=Node::list(if body.is_some() { Kind::PackageBodyStatements } else { Kind::PackageStatements },declarations).at(contents_start,end);
                let middle=if body.is_some() { vec![declarations,Node::optional(statements)] } else { vec![Node::list(Kind::RoutineClauses,rights.into_iter().collect()),declarations] };
                let mut children=vec![name];children.extend(middle);children.push(tail.map(Node::name).unwrap_or_else(Node::missing));
                Node::new(if body.is_some() { Kind::PackageBody } else { Kind::Package },children).at(start,end)
            }
        rule package_statement() -> Node
            = kw("create") replace:(kw("or") kw("replace"))? value:package_block() {
                Node::new(if value.kind==Kind::PackageBody { Kind::CreatePackageBody } else { Kind::CreatePackage },vec![value]).value(u64::from(replace.is_some()))
            }
            / kw("drop") kw("package") body:kw("body")? name:routine_name() { Node::new(Kind::DropPackage,vec![name]).value(if body.is_some() { 2 } else { 0 }) }
        rule routine_name() -> Node = parts:(pl_ident() ++ ("." _)) {?
            if parts.len()>2 { return Err("routine name has at most two parts"); }
            let mut names:Vec<_>=(parts.len()..2).map(|_| Node::missing()).collect();
            names.extend(parts.into_iter().map(Node::name));
            Ok(Node::new(Kind::RoutineName,names))
        }
        rule routine_default() -> Node = kw("default") start:position!() value:expr(0) end:position!() {
            Node::new(Kind::PlDefault,vec![value]).at(start,end)
        }
        rule row_type() -> Node = parts:(pl_ident() ++ ("." _)) "%" _ kw("rowtype") {?
            if parts.len()>3 { return Err("row type has at most three name parts"); }
            let mut names:Vec<_>=(parts.len()..3).map(|_| Node::missing()).collect();
            names.extend(parts.into_iter().map(Node::name));
            Ok(Node::new(Kind::RowType,vec![Node::new(Kind::PlTypeAccess,vec![Node::new(Kind::PlCallName,names),Node::missing()]),Node::missing()]))
        }
        rule routine_parameter(function: bool,row_types: bool) -> Node
            = direction:(enabled(!function) value:(kw("inout") { 2 } / kw("out") { 1 } / kw("in") { 0 }) { value })?
                name:pl_ident() data_type:(routine_data_type() / enabled(row_types) value:row_type() { value }) default:(enabled(!function) value:routine_default() { value })? {
                let mut children=vec![Node::name(name),data_type];
                if !function { children.push(Node::optional(default)); }
                Node::new(Kind::RoutineParameter,children).value(direction.unwrap_or(0))
            }
        rule routine_parameters(function: bool,row_types: bool) -> Node = "(" start:position!() _ values:(routine_parameter(function,row_types) ** ("," _)) end:position!() ")" _ {
            Node::list(Kind::RoutineParameters,values).at(start,end)
        }
        rule routine_characteristic(alter: bool) -> Node
            = kw("comment") value:string() { value.with_kind(Kind::ColumnComment) }
            / kw("language") kw("sql") { Node::missing() }
            / enabled(!alter) kw("not") kw("deterministic") { Node::missing() }
            / enabled(!alter) kw("deterministic") { Node::new(Kind::Deterministic,vec![]) }
            / value:(kw("contains") kw("sql") { 0 } / kw("no") kw("sql") { 1 }
                / kw("reads") kw("sql") kw("data") { 2 } / kw("modifies") kw("sql") kw("data") { 3 }) {
                Node::new(Kind::DataAccess,vec![]).value(value)
            }
            / kw("sql") kw("security") value:(kw("definer") { 0 } / kw("invoker") { 2 }) { Node::new(Kind::InvokeRights,vec![]).value(value) }
        rule routine_definition(internal: bool, level: usize) -> Node = start:position!() function:(kw("procedure") { false } / enabled(internal || !mode.postgres) kw("function") { true })
            absent:if_not_exists()? name:routine_name() params:routine_parameters(function,internal)
            result:(enabled(function) kw("returns") value:routine_data_type() { value })? enabled(!function || result.is_some())
            clauses:routine_characteristic(false)* body:pl_statement(level) end:position!() {?
                let mut children=vec![Node::missing(),name,params];
                if function { children.push(Node::optional(result)); }
                children.push(Node::list(Kind::RoutineClauses,clauses.into_iter().filter(|node| node.kind!=Kind::Missing).collect()));
                children.push(body);
                Ok(Node::new(if function { Kind::CreateFunction } else { Kind::CreateProcedure },children).value(u64::from(absent.is_some())).at(start,end))
            }
        rule trigger_source(level: usize) -> Node = start:position!() kw("trigger") absent:if_not_exists()? name:routine_name()
            after:(kw("before") { false } / kw("after") { true })
            event:(kw("insert") { Kind::Insert } / kw("update") { Kind::Update } / kw("delete") { Kind::Delete })
            kw("on") table:routine_name() kw("for") kw("each") kw("row")
            order:(value:(kw("follows") { 1 } / kw("precedes") { 2 }) name:routine_name() { Node::new(Kind::TriggerOrder,vec![name]).value(value) })?
            body:pl_statement(level) end:position!() {
                Node::new(Kind::TriggerSource,vec![name,Node::new(Kind::TriggerDefinition,
                    vec![Node::new(event,vec![]),table,Node::optional(order),body]).value(u64::from(after)).at(start,end)])
                    .value(u64::from(absent.is_some()))
            }
        pub rule trigger() -> Node = _ value:trigger_source(0) (";" _)* { value }
        rule routine_statement(level: usize) -> Node
            = kw("create") definer:(kw("definer") "=" _ value:(kw("current_user") ("(" _ ")" _)? {
                Node::new(Kind::UserHost,vec![Node::new(Kind::Ident,vec![]).text("CURRENT_USER".into()),Node::missing()])
            } / name:account_name() start:position!() "@%" end:position!() _ {
                Node::new(Kind::UserHost,vec![name,Node::new(Kind::UserVariable,vec![]).text("%".into()).at(start,end)])
            } / account()) { value })? mut_value:(routine_definition(false,level) / enabled(!mode.postgres) source:trigger_source(level) { Node::new(Kind::CreateTrigger,vec![Node::missing(),source]) }) {
                let mut value=mut_value;value.children[0]=Node::optional(definer);value
            }
            / kw("drop") kind:(enabled(!mode.postgres) kw("procedure") { Kind::DropProcedure } / enabled(!mode.postgres) kw("function") { Kind::DropFunction } / enabled(!mode.postgres) kw("trigger") { Kind::DropTrigger }) exists:if_exists()? name:routine_name() {
                Node::new(kind,vec![name]).value(u64::from(exists.is_some()))
            }
            / kw("alter") kind:(kw("procedure") { Kind::AlterProcedure } / enabled(!mode.postgres) kw("function") { Kind::AlterFunction }) name:routine_name() clauses:routine_characteristic(true)* {
                Node::new(kind,vec![name,Node::list(Kind::RoutineClauses,clauses.into_iter().filter(|node| node.kind!=Kind::Missing).collect())])
            }
        rule pl_expression(level: usize) -> Node = value:expr(level) {? value.pl_expression() }
        rule pl_statements(level: usize) -> Node = values:((value:pl_statement(level) ";" _ { value })*) { Node::list(Kind::PlStatements,values) }
        rule pl_block(level: usize) -> Node = kw("begin")
            declarations:(values:((value:pl_declaration(level) ";" _ { value })+) (";" _)* { values })?
            statements:pl_statements(level) kw("end") {
                Node::new(Kind::PlBlock,vec![Node::list(Kind::PlDeclarations,declarations.unwrap_or_default()),statements])
            }
        rule sql_state() -> Node = kw("sqlstate") kw("value")? value:string() { Node::new(Kind::SqlState,vec![value]) }
        rule pl_condition() -> Node = value:(type_size() / sql_state()) { Node::new(Kind::PlCondition,vec![value]) }
        rule handler_condition() -> Node
            = kw("sqlexception") { Node::new(Kind::SqlException,vec![]) }
            / kw("sqlwarning") { Node::new(Kind::SqlWarning,vec![]) }
            / kw("not") kw("found") { Node::new(Kind::SqlNotFound,vec![]) }
            / pl_condition() / value:pl_ident() { Node::name(value) }
        rule pl_declaration(level: usize) -> Node = start:position!() kw("declare") value:(
            kind:(kw("continue") { 1 } / kw("exit") { 0 }) kw("handler") kw("for") conditions:(handler_condition() ++ ("," _)) body:pl_statement(level+1) {
                Node::new(Kind::PlHandler,vec![Node::new(Kind::PlHandlerConditions,conditions),Node::new(Kind::PlStatements,vec![body])]).value(kind)
            }
            / name:pl_ident() kw("condition") kw("for") value:pl_condition() { Node::new(Kind::PlConditionDeclaration,vec![Node::name(name),value]) }
            / name:pl_ident() kw("cursor") kw("for") start:position!() query:select(level+1) end:position!() {
                Node::new(Kind::PlCursor,vec![Node::name(name),Node::missing(),Node::missing(),Node::new(Kind::PlSql,vec![query]).at(start,end)])
            }
            / names:(pl_ident() ++ ("," _)) data_type:routine_data_type() default:routine_default()? {
                Node::new(Kind::PlDeclaration,vec![Node::new(Kind::PlIdentifiers,names.into_iter().map(Node::name).collect()),data_type,Node::optional(default)])
            }
        ) end:position!() { value.at(start,end) }
        rule pl_if(level: usize) -> Node = condition:pl_expression(level) kw("then") body:pl_statements(level) alternative:pl_else(level)? {
            Node::new(Kind::PlIf,vec![condition,body,Node::optional(alternative)])
        }
        rule pl_else(level: usize) -> Node
            = kw("elseif") value:pl_if(level) { Node::new(Kind::PlElse,vec![Node::new(Kind::PlStatements,vec![value])]) }
            / kw("else") body:pl_statements(level) { Node::new(Kind::PlElse,vec![body]) }
        rule pl_control(level: usize) -> Node
            = kw("loop") body:pl_statements(level) kw("end") kw("loop") { Node::new(Kind::PlLoop,vec![body]) }
            / kw("while") condition:pl_expression(level) kw("do") body:pl_statements(level) kw("end") kw("while") { Node::new(Kind::PlWhile,vec![condition,body]) }
            / kw("repeat") body:pl_statements(level) kw("until") condition:pl_expression(level) kw("end") kw("repeat") { Node::new(Kind::PlRepeat,vec![body,condition]) }
        rule pl_setting(level: usize) -> Node = kw("set") assignments:((
            variable:(start:position!() scope:assignment_scope() name:assignment_name(true) {
                    let end=name.end; Node::new(Kind::SystemVariable,vec![]).text(name.text).value(scope).at(start,end)
                } / user_variable() / system_variable()
                / start:position!() parts:qualified_name() enabled(parts.len()==2) end:position!() {? Node::column(parts,false,start,end) }
                / &quiet!{ident() "."} start:position!() first:ident() "." _ second:ident() end:position!() {? Node::column(vec![first,second],false,start,end) }
                / name:assignment_name(false) { Node::name(name) }) (":=" / "=" / kw("to")) _
                value:(enabled(variable.kind!=Kind::UserVariable) keyword:setting_keyword() { keyword } / expr(level)) {?
                let value=Node::routine_setting_value(&variable,value)?;
                let scope=if variable.kind==Kind::SystemVariable && variable.value!=0 { variable.value } else { 2 };
                Ok(Node::new(Kind::VariableValue,vec![variable,value]).value(scope))
            }
        ) ++ ("," _)) { Node::new(Kind::VariableSet,assignments) }
        rule call_argument() -> Node = start:position!() first:expr(0) second:("=>" _ value:expr(0) { value })? end:position!() {?
            match second { Some(value) => Node::new(Kind::PlNamedArgument,vec![first,value]).expression(start,end),None => Ok(first) }
        }
        rule pl_call() -> Node = start:position!() kw("call") names:(pl_ident() ++ ("." _))
            arguments:("(" _ values:(call_argument() ** ("," _)) ")" _ { values })? end:position!() {?
                if names.len()>3 { return Err("routine name has at most three parts"); }
                let mut parts:Vec<_>=(names.len()..3).map(|_| Node::missing()).collect();parts.extend(names.into_iter().map(Node::name));
                Ok(Node::new(Kind::PlCall,vec![Node::new(Kind::PlCallName,parts),Node::list(Kind::PlCallArguments,arguments.unwrap_or_default())]).at(start,end))
            }
        rule signal_item_name() -> (&'static str,u64)
            = kw("class_origin") { ("CLASS_ORIGIN",0) } / kw("subclass_origin") { ("SUBCLASS_ORIGIN",1) }
            / kw("constraint_catalog") { ("CONSTRAINT_CATALOG",2) } / kw("constraint_schema") { ("CONSTRAINT_SCHEMA",3) }
            / kw("constraint_name") { ("CONSTRAINT_NAME",4) } / kw("catalog_name") { ("CATALOG_NAME",5) }
            / kw("schema_name") { ("SCHEMA_NAME",6) } / kw("table_name") { ("TABLE_NAME",7) }
            / kw("column_name") { ("COLUMN_NAME",8) } / kw("cursor_name") { ("CURSOR_NAME",9) }
            / kw("message_text") { ("MESSAGE_TEXT",10) } / kw("mysql_errno") { ("MYSQL_ERRNO",11) }
        rule pl_signal() -> Node = kind:(kw("signal") { Kind::PlSignal } / kw("resignal") { Kind::PlResignal })
            condition:(sql_state() / !kw("set") value:pl_ident() { Node::name(value) })?
            items:(kw("set") values:((name:signal_item_name() "=" _ value:(string() / number() / bool_null() / user_variable() / system_variable() / names:(pl_ident() ++ ("." _)) {? Node::column(names,false,0,0) }) {
                Node::new(Kind::PlSignalItem,vec![value]).value(name.1)
            }) ++ ("," _)) { values })? {?
                if kind==Kind::PlSignal && condition.is_none() { Err("SIGNAL condition") }
                else { Ok(Node::new(kind,vec![Node::optional(condition),Node::list(Kind::PlSignalItems,items.unwrap_or_default())])) }
            }
        rule diagnostics_target() -> Node = user_variable() / parameter() / name:pl_ident() { Node::name(name) }
        rule diagnostics_item(condition: bool) -> Node = target:diagnostics_target() "=" _ name:(
            enabled(condition) name:(kw("returned_sqlstate") { "RETURNED_SQLSTATE" } / name:signal_item_name() { name.0 }) { name }
            / enabled(!condition) name:((kw("number") / kw("dec")) { "NUMBER" } / kw("row_count") { "ROW_COUNT" }) { name }
        ) { Node::binary_operands("=".into(),vec![target,Node::new(Kind::String,vec![]).text(name.into())]) }
        rule diagnostics() -> Node = kw("get") current:(kw("current") { 1 } / kw("stacked") { 0 })? kw("diagnostics")
            condition:(kw("condition") value:(user_variable() / parameter() / string() / type_size() / name:pl_ident() { Node::name(name) }) { value })?
            items:(diagnostics_item(condition.is_some()) ++ ("," _)) {
                Node::new(Kind::Diagnostics,vec![Node::new(Kind::Bool,vec![]).value(u64::from(condition.is_some())),Node::new(Kind::Bool,vec![]).value(current.unwrap_or(1)),Node::optional(condition),Node::new(Kind::Link,items)])
            }
        rule pl_do(level: usize) -> Node = kw("do") values:(pl_expression(level) ++ ("," _)) ("," _)* {
            Node::new(Kind::PlDo,values)
        }
        rule anonymous_statement() -> Node = start:position!() value:(pl_do(0) / pl_signal()) end:position!() {
            Node::new(Kind::PlBlock,vec![Node::new(Kind::PlDeclarations,vec![]),
                Node::new(Kind::PlStatements,vec![value.at(start,end)])]).at(start,end)
        }
        rule pl_statement(level: usize) -> Node = depth(level) start:position!() value:(
            label:(quiet!{ name:pl_ident() ":" _ { name } }) body:(pl_block(level+1) / pl_control(level+1)) tail:pl_ident()? {
                Node::new(if body.kind==Kind::PlBlock { Kind::PlLabeledBlock } else { Kind::PlLabeledControl },vec![Node::name(label),body,tail.map(Node::name).unwrap_or_else(Node::missing)])
            }
            / pl_block(level+1) / pl_control(level+1)
            / kw("if") body:pl_if(level+1) kw("end") kw("if") { body }
            / kw("case") value:pl_expression(level+1)?
                arms:((kw("when") condition:pl_expression(level+1) kw("then") body:pl_statements(level+1) { Node::new(Kind::PlWhen,vec![condition,body]) })+)
                alternative:pl_else(level+1)? kw("end") kw("case") { Node::new(Kind::PlCase,vec![Node::optional(value),Node::new(Kind::WhenList,arms),Node::optional(alternative)]) }
            / kw("return") value:pl_expression(level+1) { Node::new(Kind::PlReturn,vec![value]) }
            / kind:(kw("leave") { Kind::PlLeave } / kw("iterate") { Kind::PlIterate }) label:pl_ident() { Node::new(kind,vec![Node::name(label),Node::missing()]) }
            / kw("open") name:pl_ident() { Node::new(Kind::PlOpen,vec![Node::name(name),Node::missing(),Node::missing()]) }
            / kw("close") name:pl_ident() { Node::new(Kind::PlClose,vec![Node::name(name)]) }
            / kw("fetch") (kw("next") kw("from") / kw("from"))? name:pl_ident() kw("into") variables:((value:pl_expression(level+1) {
                crate::routine::cursor_fetch_target(value)
            }) ++ ("," _)) {
                Node::new(Kind::PlFetch,vec![Node::name(name),Node::new(Kind::IntoVariables,vec![Node::new(Kind::PlInto,variables)])])
            }
            / routine_statement(level+1) / pl_call() / pl_signal() / pl_do(level+1) / pl_setting(level+1)
            / !kw("begin") statement:sql_statement() {?
                if statement.kind==Kind::VariableSet && !(statement.children.len()==1
                    && matches!(statement.children[0].kind,Kind::SetNames | Kind::SetCharset)) {
                    Err("routine variable assignment")
                } else { Ok(Node::new(Kind::PlSql,vec![statement])) }
            }
        ) end:position!() { value.at(start,end) }
        pub rule routine_body() -> Node = _ value:(anonymous_statement() / package_block() / kw("create") value:routine_definition(true,0) { value }
            / value:routine_definition(true,0) { value.into_children().into_iter().last().unwrap() } / pl_statement(0)) (";" _)* { value }
        rule execute_named() -> Node
            = enabled(mode.postgres) kw("execute") name:ident() {
                Node::new(Kind::Execute,vec![]).text(name.text).at(name.start,name.end)
            }
        rule prepared_statement() -> Node
            = enabled(mode.postgres) kw("prepare") name:ident()
              types:("(" _ types:(data_type() ++ ("," _)) ")" _ { types })? kw("as")
              start:position!() query:(select(0) / write_statement()) end:position!() {
                let mut children = types.unwrap_or_default();
                children.push(query);
                Node::new(Kind::Prepare, children).text(name.text).at(start,end)
            }
            / enabled(mode.postgres) kw("execute") name:ident() "(" _ args:expr_list(0) ")" _ {
                Node::new(Kind::Execute, args).text(name.text).value(1)
            }
            / kw("prepare") name:ident() kw("from") source:(string() / quiet!{binary_literal()} / user_variable()) {
                Node::new(Kind::Prepare,vec![source]).text(name.text)
            }
            / kw("execute") name:ident() args:(kw("using") args:(user_variable() ++ ("," _)) { args })? {
                Node::new(Kind::Execute,args.unwrap_or_default()).text(name.text)
            }
            / kw("deallocate") kw("prepare")? kw("all") { Node::new(Kind::Deallocate,vec![]) }
            / enabled(mode.postgres) kw("deallocate") kw("prepare")? name:ident() { Node::new(Kind::Deallocate,vec![]).text(name.text) }
            / (kw("deallocate") / kw("drop")) kw("prepare") name:ident() { Node::new(Kind::Deallocate,vec![]).text(name.text) }
        rule pg_maintenance() -> Node
            = enabled(mode.postgres) options:(
                kw("analyze") { (false, true) }
                / kw("vacuum") analyze:(kw("analyze") / "(" _ kw("analyze") ")" _ { () })? { (true, analyze.is_some()) }
            ) table:relation_name() columns:("(" _ fields:(ident() ++ ("," _)) ")" _ { fields })? {?
                if !options.1 && columns.is_some() { return Err("ANALYZE"); }
                let mut children = vec![Node::relation(table)?];
                children.extend(columns.unwrap_or_default().into_iter().map(Node::name));
                Ok(Node::new(Kind::PgMaintenance, children).value(u64::from(options.0) | (u64::from(options.1) << 1)))
            }
        rule analyze() -> Node = kw("analyze") kw("table") value:(
                table:(names:relation_name() {? Node::relation(names) }) kw("update") kw("histogram") kw("on")
                columns:(ident() ++ ("," _)) buckets:(kw("with") value:type_size() kw("buckets") {
                    Node::new(Kind::StatsBucketCount,vec![value])
                })? {
                    let mut children=vec![Node::new(Kind::TableList,vec![table]),
                        Node::new(Kind::ColumnList,columns.into_iter().map(Node::name).collect())];
                    children.extend(buckets);
                    Node::new(Kind::Analyze,children).value(1)
                }
                / table:(names:relation_name() {? Node::relation(names) }) kw("drop") kw("histogram") kw("on")
                columns:(ident() ++ ("," _)) {
                    Node::new(Kind::Analyze,vec![Node::new(Kind::TableList,vec![table]),
                        Node::new(Kind::ColumnList,columns.into_iter().map(Node::name).collect())]).value(2)
                }
                / tables:((names:relation_name() {? Node::relation(names) }) ++ ("," _)) {
                    Node::new(Kind::Analyze,vec![Node::new(Kind::TableList,tables)])
                }
            ) { value }
        rule stats_size() -> Node = kw("size") value:(
                value:(kw("auto") { 0 } / kw("repeat") { 1 } / kw("skewonly") { 2 }) { Node::new(Kind::HiddenInt,vec![]).value(value) }
                / value:number() { Node::new(Kind::StatsBucketCount,vec![value]) }
            ) { value }
        rule stats_column() -> Node
            = column:("(" _ names:(ident() ++ ("," _)) ")" _ {
                    Node::new(Kind::StatsExtension,vec![Node::new(Kind::ColumnList,names.into_iter().map(Node::name).collect()),Node::missing()])
                } / !kw("size") !kw("for") name:ident() { Node::new(Kind::Column,vec![Node::missing(),Node::name(name),Node::missing()]) }) size:stats_size()? {
                Node::new(Kind::StatsColumn,vec![column,Node::optional(size)])
            }
            / size:stats_size() { Node::new(Kind::StatsColumn,vec![Node::missing(),size]) }
        rule stats_method() -> Node = kw("for") method:(
                kw("all") scope:(kw("indexed") { 1 } / kw("hidden") { 2 })? kw("columns") size:stats_size()? {
                    Node::new(Kind::StatsAll,vec![Node::new(Kind::HiddenInt,vec![]).value(scope.unwrap_or(0)),Node::optional(size)])
                }
                / kw("columns") columns:(first:stats_column() rest:(("," _)? value:stats_column() { value })* {
                    let mut columns=vec![first];columns.extend(rest);columns
                })? {
                    Node::new(Kind::StatsColumns,columns.unwrap_or_else(|| vec![Node::new(Kind::StatsColumn,vec![Node::missing(),Node::missing()])]))
                }
            ) { method }
        pub rule statistics_options() -> Node = _ methods:stats_method()+ (";" _)* { Node::new(Kind::StatsOptions,methods) }
        pub rule expression_list() -> Node = _ values:expr_list(0) { Node::new(Kind::ExprList, values) }
        pub rule expression() -> Node = _ value:expr(0) { value }
        rule explain_option() -> Option<Kind>
            = kw("costs") (kw("off") / kw("false") / "0" _) { Some(Kind::ExplainCostsOff) }
            / kw("verbose") (kw("on") / kw("true") / "1" _)? { Some(Kind::ExplainVerboseCostsOff) }
            / kw("timing") (kw("off") / kw("false") / "0" _) { None }
        rule explain() -> Node = (kw("explain") / kw("describe") / kw("desc")) hints()?
            format:(enabled(mode.postgres) "(" _ options:(explain_option() ++ ("," _)) ")" _ {?
                    if !options.contains(&Some(Kind::ExplainCostsOff)) { Err("COSTS OFF") }
                    else if options.contains(&Some(Kind::ExplainVerboseCostsOff)) { Ok(Kind::ExplainVerboseCostsOff) }
                    else { Ok(Kind::ExplainCostsOff) }
                }
                / kw("basic") { Kind::ExplainBasic } / kw("outline") { Kind::ExplainOutline }
                / kw("extended") { Kind::ExplainExtended } / kw("extended_noaddr") { Kind::ExplainExtendedNoAddr }
                / kw("partitions") { Kind::ExplainPartitions } / kw("planregress") { Kind::ExplainPlanRegress }
                / kw("format") "=" _ kind:(kw("traditional") { Kind::ExplainTraditional } / kw("json") { Kind::ExplainJson }) { kind })?
            display:(kw("pretty") { Kind::ExplainPretty } / kw("pretty_color") { Kind::ExplainPrettyColor })?
            into:(enabled(format.is_none() && display.is_none()) kw("into") name:ident() { Node::name(name) })?
            statement_id:(enabled(format.is_none() && display.is_none()) kw("set") kw("statement_id") "=" _ value:(string_expression() / number() / bool_null() / binary_literal() / temporal_literal()) {
                if value.kind==Kind::StringConcat {
                    let text=crate::expression::call_arguments(&value).iter().flat_map(|part| part.text.as_bytes().iter().copied()).collect();
                    Node::new(Kind::String,vec![]).bytes(text).at(value.start,value.end)
                } else { value }
            })?
            value:(select(0) / insert() / update() / delete()) {
                let mut children=vec![];
                children.extend(format.map(|kind| Node::new(kind,vec![])));
                children.extend(display.map(|kind| Node::new(kind,vec![])));
                if let Some(into)=into { children.push(Node::new(Kind::ExplainIntoTable,vec![into])); }
                if let Some(statement_id)=statement_id { children.push(Node::new(Kind::ExplainStatementId,vec![statement_id])); }
                children.push(value);
                Node::new(Kind::Explain,children)
        }
        rule load_string() -> Node = start:position!() text:(string_segment(<"'">)
                / enabled(!mode.ansi_quotes) value:string_segment(<"\"">) { value }) end:position!() _ {
            Node::new(Kind::String,vec![]).bytes(decode(text,mode.no_backslash_escapes)).at(start,end)
        }
        rule load_text() -> Node = load_string() / binary_literal()
        rule load_integer() -> Node = type_size()
        rule hint_integer() -> Node = type_size()
        rule load_field_option() -> Node
            = kw("terminated") kw("by") value:load_text() { Node::new(Kind::LoadFieldTerminated,vec![value]) }
            / optional:kw("optionally")? kw("enclosed") kw("by") value:load_text() {
                Node::new(if optional.is_some() { Kind::LoadOptionallyEnclosed } else { Kind::LoadEnclosed },vec![value])
            }
            / kw("escaped") kw("by") value:load_text() { Node::new(Kind::LoadEscaped,vec![value]) }
        rule load_line_option() -> Node
            = kw("starting") kw("by") value:load_text() { Node::new(Kind::LoadLineStarting,vec![value]) }
            / kw("terminated") kw("by") value:load_text() { Node::new(Kind::LoadLineTerminated,vec![value]) }
        rule load_prefix() -> Option<Vec<Node>>
            = keyword("load") space()+ keyword("data") hints:hint_slot() { hints }
            / kw("load") kw("data") { None }
        rule load_extended_option()
            = (kw("logfile") / kw("badfile")) ("=" _)? load_string()
            / kw("reject") kw("limit") ("=" _)? load_integer()
        rule load_data() -> Node = hints:load_prefix() local:kw("local")? kw("infile") filename:load_string()
            duplicate:(kw("ignore") { crate::LoadDuplicate::Ignore } / kw("replace") { crate::LoadDuplicate::Replace })?
            kw("into") kw("table") table:relation_name()
            partitions:(kw("partition") "(" _ names:(ident() ++ ("," _)) ")" _ { names.into_iter().map(Node::name).collect() })?
            compression:(kw("compression") ("=" _)? value:(load_string() / name:ident() { Node::name(name) }) { value })?
            charset:((kw("character") / kw("char")) kw("set") value:charset_name() { value })?
            fields:((kw("fields") / kw("columns")) values:load_field_option()+ { values })?
            lines:(kw("lines") values:load_line_option()+ { values })?
            ignore_rows:((kw("ignore") / kw("generated")) value:load_integer() (kw("lines") / kw("rows")) { value })?
            input_fields:("(" _ values:((column() / user_variable()) ** ("," _)) ")" _ { values })?
            assignments:(kw("set") values:assignments() { values })? load_extended_option()* {?
                let mut formats=fields.unwrap_or_default();formats.extend(lines.unwrap_or_default());
                Ok(load_data::LoadData {
                    table:Node::relation(table)?,filename,local:local.is_some(),
                    duplicate:duplicate.unwrap_or(crate::LoadDuplicate::Stop),compression,charset,ignore_rows,
                    formats,fields:input_fields.unwrap_or_default(),assignments:assignments.unwrap_or_default(),
                    partitions:partitions.unwrap_or_default(),hints:hints.unwrap_or_default(),
                }.into_node())
            }
        rule pg_copy() -> Node = enabled(mode.postgres) kw("copy") table:relation_name()
            columns:("(" _ names:((name:ident() { Node::name(name) }) ++ ("," _)) ")" _ { names })?
            source:(kw("from") file:(kw("stdin") { None } / path:string() { Some(path) }) { (Kind::PgCopyFrom, file) }
                / kw("to") kw("stdout") { (Kind::PgCopyTo, None) })
            csv:(kw("with")? header:(
                kw("csv") flag:kw("header")? { flag.is_some() }
                / "(" _ kw("format") kw("csv")
                    flag:("," _ kw("header") yes:(kw("false") { false } / kw("true") { true })? { yes.unwrap_or(true) })?
                    ")" _ { flag.unwrap_or(false) }
            ) { header })? {?
                let mut children = vec![Node::relation(table)?, Node::optional(source.1)];
                children.extend(columns.unwrap_or_default());
                let format = match csv { None => 0, Some(false) => 1, Some(true) => 2 };
                Ok(Node::new(source.0, children).value(format))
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

        rule pg_materialized_view() -> Node = enabled(mode.postgres) command:(
            kw("create") kw("materialized") kw("view") name:relation_name()
            kw("as") start:position!() query:select(0) end:position!()
            data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? {?
                Ok(Node::new(Kind::PgCreateMaterializedView, vec![Node::relation(name)?, query.at(start,end)])
                    .value(data.unwrap_or(true).into()))
            }
            / kw("refresh") kw("materialized") kw("view") concurrently:kw("concurrently")?
              name:relation_name() data:(kw("with") no:kw("no")? kw("data") { no.is_none() })? {?
                Ok(Node::new(Kind::PgRefreshMaterializedView, vec![Node::relation(name)?])
                    .value(u64::from(data.unwrap_or(true)) | (u64::from(concurrently.is_some()) << 1)))
            }
            / kw("drop") kw("materialized") kw("view") present:if_exists()? names:(relation_name() ++ ("," _)) behavior:drop_behavior() {?
                let names = names.into_iter().map(Node::relation).collect::<Result<Vec<_>,_>>()?;
                Ok(Node::new(Kind::PgDropMaterializedView, names).value(behavior | u64::from(present.is_some())))
            }
        ) { command }

        rule pg_policy() -> Node = enabled(mode.postgres) kw("create") kw("policy") name:ident()
            kw("on") table:relation_name() kw("using") "(" _ predicate:expr(0) ")" _ {?
                Ok(Node::new(Kind::PgCreatePolicy, vec![Node::name(name), Node::relation(table)?, predicate]))
            }

        rule pg_extended_statistics() -> Node = enabled(mode.postgres) command:(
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

        rule pg_publication() -> Node = enabled(mode.postgres) command:(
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
            roles:((kw("group")? name:ident() { Node::name(name) }) ++ ("," _))
            option:(enabled(op.0 == Kind::PgGrant) kw("with") kw("grant") kw("option"))?
            by:(enabled(allow_grantor) role:pg_grantor() { role })?
            behavior:(enabled(op.0 == Kind::PgRevoke) value:drop_behavior() { value })? {
                let users = Node::new(Kind::Users, roles).value(u64::from(op.1 || option.is_some()) | behavior.unwrap_or(0));
                (users, by.unwrap_or_else(Node::missing))
            }

        rule pg_relation_privileges() -> Node = enabled(mode.postgres)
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
            } / kw("large") kw("object") ids:((id:syntax_text(<$([b'0'..=b'9']+)>) !cont() _ {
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

        rule pg_default_privileges() -> Node = enabled(mode.postgres)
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

        rule pg_role_membership() -> Node = enabled(mode.postgres) change:(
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

        rule pg_role_initial() -> Node
            = kind:(kw("admin") { Kind::Roles } / (kw("user") / kw("role")) { Kind::Users }
                / kw("in") (kw("role") / kw("group")) { Kind::ListedRoles })
              names:pg_role_names() { Node::new(kind, names) }

        rule pg_role() -> Node = enabled(mode.postgres) command:(
            kw("create") kind:((kw("role") / kw("group")) { Kind::PgCreateRole } / kw("user") { Kind::PgCreateUser })
                name:ident() opts:(kw("with")? opts:(pg_role_attribute() / pg_role_initial())+ { opts })? {
                    Node::new(kind, opts.unwrap_or_default()).text(name.text)
                }
            / kw("alter") (kw("role") / kw("user")) name:ident() kw("rename") kw("to") dest:ident() {
                Node::new(Kind::PgRenameRole, vec![Node::name(name),Node::name(dest)])
            }
            / kw("alter") (kw("role") / kw("user")) name:ident() kw("with")?
                opts:(pg_role_attribute() / kw("password") value:(kw("null") { 0 } / string() { 1 }) {
                    Node::new(Kind::Password, vec![]).value(value)
                })+ {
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
                role:(enabled(action.0) { Node::missing() }
                    / kw("default") { Node::missing() }
                    / enabled(kind == Kind::PgSetRole) kw("none") { Node::missing() }
                    / name:ident() { Node::name(name) } / string()) { role.with_kind(kind).value(action.1 as u64) }
        ) { command }

        rule sql_statement() -> Node = select_statement() / pg_copy() / pg_materialized_view() / pg_policy() / pg_extended_statistics() / pg_publication() / pg_role() / pg_default_privileges() / pg_relation_privileges() / pg_role_membership() / merge_insert() / write_statement() / transaction() / ddl() / account_statement() / role_statement() / explain() / show() / enabled_pg_setting() / setting() / flush_privileges() / alter_system() / prepared_statement() / diagnostics() / pg_maintenance() / analyze() / lock_tables() / load_data() / kill() / purge() / restore_table() / restore_database()
        rule statement() -> Node = _ value:(package_statement() / routine_statement(0) / enabled(!mode.postgres) call:pl_call() { call } / enabled(!mode.postgres) value:anonymous_statement() { value } / sql_statement()) { value }
        pub rule trailing_statement_trivia() = _ (";" _)*
        #[no_eof]
        pub rule statement_end() -> usize = (statement() / _) (";" / ![_]) end:position!() { end }
        pub rule query() -> Node = value:(
                value:statement() (";" _)* { value }
                / text:$(_ (";" _)*) { Node::new(Kind::EmptyQuery,vec![]).value(u64::from(text.iter().any(|byte| !byte.is_ascii_whitespace() && *byte!=b';'))) }
            ) { value }
    }
}
