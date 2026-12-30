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

//! PL/pgSQL owns the block grammar and AST. SQL expressions and statements
//! are consumed by the ordinary SQL grammar at their original byte offsets.
mod ast;
pub(super) use ast::*;
use parser::{
    fragment::{Context, Expression, ExpressionMode, Identifier, Statement, StringLiteral},
    Span, SqlMode, StackBounds,
};
pub(super) struct RecordBody {
    pub schema: Option<String>,
    pub ty: String,
    pub fields: Vec<(String, Span)>,
}
const RAISE_OPTION: &str = "unrecognized RAISE statement option";
const CURSOR_FROM: &str = "expected FROM or IN";
const RAISE_ASSIGNMENT: &str = r#"syntax error, expected "=""#;

fn context(bounds: StackBounds) -> Context {
    Context::new(
        SqlMode {
            plpgsql: true,
            no_backslash_escapes: true,
            ..SqlMode::default()
        },
        bounds,
    )
}

fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}

pub(super) fn simple_type_name(spelling: &str, name: &str) -> bool {
    parser::postgres_object_name(spelling).is_some_and(|(_, ident)| ident == name)
}

pub(super) fn parse(source: &[u8]) -> Result<Block, sql_error::LocatedDiagnostic> {
    use sql_error::{Diagnostic, SqlState};
    anonymous_block(source, stack_bounds()).map_err(|failure| {
        let offset = failure.diagnostic.span.start;
        if failure.kind == parser::ParseErrorKind::StackLimit {
            return Diagnostic::error(SqlState::STATEMENT_TOO_COMPLEX, failure.message)
                .at_offset(offset);
        }
        let error = failure.diagnostic;
        let span = error.span;
        let message = if span.start == source.len() {
            "syntax error at end of input".into()
        } else {
            let token = String::from_utf8_lossy(&source[span.start..span.end]);
            format!(r#"{} at or near "{token}""#, error.detail)
        };
        Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(span.start)
    })
}

fn anonymous_block(source: &[u8], bounds: StackBounds) -> Result<Block, parser::ParseFailure> {
    let ctx = context(bounds);
    body::anonymous_block(source, &ctx).map_err(|error| {
        let detail = error
            .expected
            .tokens()
            .find(|token| matches!(*token, RAISE_OPTION | RAISE_ASSIGNMENT | CURSOR_FROM))
            .unwrap_or("syntax error");
        let mut failure = ctx.failure(source, error);
        failure.diagnostic.detail = detail.into();
        failure
    })
}

pub(super) enum NoticeValue {
    Setting(String),
    Row(BlockName),
}

pub(super) fn notice_value(source: &[u8]) -> Option<NoticeValue> {
    body::notice_value(source, &context(stack_bounds())).ok()
}

pub(super) fn record_body(source: &[u8]) -> Option<RecordBody> {
    body::record_body(source, &context(stack_bounds())).ok()
}

peg::parser! {
    grammar body(ctx: &Context) for [u8] {
        rule _() = #{|input, pos| ctx.space(input, pos)}
        rule ident() -> Identifier = #{|input, pos| ctx.ident(input, pos)}
        rule qualified_ident() -> Identifier = #{|input, pos| ctx.qualified_ident(input, pos)}
        rule type_alias() -> String = #{|input, pos| ctx.type_alias(input, pos)}
        rule type_size() -> Span = #{|input, pos| ctx.type_size(input, pos)}
        rule parameter() -> String = #{|input, pos| ctx.parameter(input, pos)}
        rule string() -> StringLiteral = #{|input, pos| ctx.string(input, pos)}
        rule expression(mode: ExpressionMode) -> Expression = #{|input, pos| ctx.expression(input, pos, mode)}
        rule query() = #{|input, pos| ctx.query(input, pos)}
        rule syntax_text(value: rule<&'input [u8]>) -> &'input str
            = bytes:value() {? std::str::from_utf8(bytes).map_err(|_| "UTF-8 syntax text") }
        rule cont() = [b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'\x80'..=b'\xff']
        rule keyword(word: &'static str) -> ()
            = quiet!{#{|input: &[u8], pos| {
                if input.get(pos..pos+word.len()).is_some_and(|text| text.eq_ignore_ascii_case(word.as_bytes())) {
                    peg::RuleResult::Matched(pos+word.len(), ())
                } else { peg::RuleResult::Failed }
            }} !cont() !("." cont())} / expected!(word)
        rule kw(word: &'static str) -> () = keyword(word) _
        rule enabled(value: bool) = quiet!{ {? if value { Ok(()) } else { Err("SQL mode") } } }
        rule block_depth(level: usize) = offset:position!() {? ctx.check_depth(level, 64, offset) }
        rule block_expr() -> BlockExpr
            = start:position!() value:expression(ExpressionMode::Scalar) end:position!() { BlockExpr::new(start, end, value) }
        rule block_predicate() -> BlockExpr
            = start:position!() value:expression(ExpressionMode::WithSource) end:position!() { BlockExpr::new(start, end, value) }
        rule block_name() -> BlockName
            = &"$" p:parameter() { BlockName { label:None, name:p } }
            / label:(name:qualified_ident() "." _ { name.text })? name:ident() { BlockName { label, name:name.text } }
        rule block_type() -> (Option<String>, String)
            = s:ident() "." _ ty:qualified_ident() { (Some(s.text), ty.text) }
            / ty:type_alias() { (None, ty) }
        rule cursor_scroll() -> bool
            = kw("no") kw("scroll") { false } / kw("scroll") { true }
        rule cursor_parameter() -> CursorParameter
            = offset:position!() name:ident() ty:block_type() {
                CursorParameter { offset, name:name.text, schema:ty.0, ty:ty.1 }
            }
        rule block_decl_path() -> Vec<String>
            = names:((&"$" p:parameter() { p }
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
                    / ty:type_alias() { (None, ty) })
              rowtype:("%" _ kw("rowtype"))? {
                BlockVariableType::Named { schema:target.0, name:target.1, rowtype:rowtype.is_some() }
            }
        rule block_type_modifier() -> BlockTypeModifier
            = open:position!() "(" _ sign:(offset:position!() ("+" / "-") _ { offset })?
              start:position!() size:type_size()? comma:position!() more:("," _ (("+" / "-") _)? type_size())* ")" _ {
                let end = size.map_or(start, |n| n.end);
                BlockTypeModifier { open, sign, size:Span { start, end }, comma:(!more.is_empty()).then_some(comma) }
            }
        rule block_declaration_kind() -> BlockDeclarationKind
            = scroll:cursor_scroll()? kw("cursor")
              parameters:("(" _ args:(cursor_parameter() ++ ("," _)) ")" _ { args })?
              (kw("for") / kw("is")) query:$(query()) {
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
                    constant:constant.is_some(), not_null, ty, type_span:Span { start, end }, modifier,
                    array_dims:bounds.len().max(usize::from(array.is_some())), default,
                })
            }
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
                RaiseSource::Format { format:message.bytes, arguments }
            }
            / kw("sqlstate") code:string() {
                RaiseSource::SqlState {
                    code:code.bytes,
                    span:code.span,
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
        rule block_label() -> String
            = "<<" _ name:qualified_ident() ">>" _ { name.text }
        rule block_label_ref() -> (usize,String)
            = name:qualified_ident() { (name.start,name.text) }
        rule cursor_variable() -> CursorRef
            = start:position!() name:block_name() end:position!() {
                CursorRef { span:Span {start,end}, name }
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
                / query:$(query()) { CursorSource::Static(query.trim_ascii_end().to_vec()) }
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
        rule block_targets() -> Vec<(Span, BlockName)>
            = targets:((start:position!() name:block_name() end:position!()
              { (Span {start,end}, name) }) ++ ("," _)) { targets }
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
            / reverse:(offset:position!() kw("reverse") { offset })? query:$(query()) {
                BlockForSource::Static { reverse, query:query.trim_ascii_end().to_vec() }
            }
            / open:bound_cursor() { BlockForSource::Cursor(Box::new(open)) }
        rule loop_control() -> BlockLoopKind
            = kw("while") condition:block_predicate() { BlockLoopKind::While(condition) }
            / kw("for") targets:block_targets() kw("in") source:for_source() {
                BlockLoopKind::For { targets, source }
            }
            / kw("foreach") targets:((start:position!() name:block_name() end:position!()
                { (Span {start,end}, name) }) ++ ("," _))
              slice:(kw("slice") n:syntax_text(<$([b'0'..=b'9']+)>) _ {?
                n.parse::<i32>().map(|n| n as usize).map_err(|_| "slice dimension")
              })? kw("in") kw("array") array:block_expr() {
                BlockLoopKind::Foreach { targets, slice:slice.unwrap_or(0), array }
            }
            / &kw("loop") { BlockLoopKind::Loop }
        rule block_assignment_expr(mode: ExpressionMode) -> BlockAssignmentExpr
            = start:position!() value:expression(mode) end:position!() {
                BlockAssignmentExpr {
                    unknown_literal:value.unknown_literal,
                    subquery:value.subquery,
                    expr:BlockExpr::new(start,end,value),
                }
            }
        rule case_conditions(simple: bool) -> Vec<BlockExpr>
            = enabled(simple) values:(block_expr() ++ ("," _)) { values }
            / enabled(!simple) condition:block_predicate() { vec![condition] }
        rule block_statements(level: usize) -> Vec<BlockStatement>
            = items:(offset:position!() action:block_action(level) end:position!() ";" _ { BlockStatement { offset, end, action } })* { items }
        rule block_action(level: usize) -> BlockAction
            = name:quiet!{ target:block_name() &("[" / ":=" / "=") { target } }
              subscripts:("[" _ key:block_assignment_expr(ExpressionMode::Scalar) "]" _ { key })*
              (":=" / "=") _ value:block_assignment_expr(ExpressionMode::WithSource) {
                BlockAction::Assign { name, subscripts, value }
            }
            / cursor:cursor_action() { BlockAction::Cursor(Box::new(cursor)) }
            / block:statement_block(level) { BlockAction::Block(block) }
            / kw("if") block_depth(level)
              branches:((condition:block_predicate() kw("then") body:block_statements(level+1)
                        { (condition, body) }) ++ (kw("elsif") / kw("elseif")))
              other:(kw("else") body:block_statements(level+1) { body })?
              kw("end") kw("if") {
                BlockAction::If { branches, else_body:other.unwrap_or_default() }
            }
            / kw("case") block_depth(level)
              operand:(!kw("when") value:block_predicate() { value })?
              branches:(kw("when") conditions:case_conditions(operand.is_some()) kw("then")
                        body:block_statements(level+1) { (conditions, body) })+
              else_body:(kw("else") body:block_statements(level+1) { body })?
              kw("end") kw("case") {
                BlockAction::Case { operand, branches, else_body }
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
            / commit:(kw("commit") { true } / kw("rollback") { false })
              chain:(kw("and") no:kw("no")? kw("chain") { no.is_none() })? &";" {
                BlockAction::Transaction { commit, chain: chain.unwrap_or(false) }
            }
            / kw("perform") action:embedded(Form::Perform) { action }
            / kw("return") kw("next") value:block_predicate()? { BlockAction::ReturnNext(value) }
            / kw("return") kw("query") kw("execute") query:block_expr() using:block_using()? {
                BlockAction::ReturnQueryExecute { query, using:using.unwrap_or_default() }
            }
            / kw("return") kw("query") action:embedded(Form::ReturnQuery) { action }
            / kw("return") value:block_predicate()? { BlockAction::Return(value) }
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
            / kw("null") { BlockAction::Null }
            / !kw("end") !kw("else") !kw("elsif") !kw("elseif") !kw("exception") !kw("when") action:embedded(Form::Statement) { action }
        rule embedded(form: Form) -> BlockAction
            = #{|input, pos| embedded_sql(ctx, input, pos, form)}
        #[no_eof]
        pub rule destination() -> (BlockInto,usize)
            = into:block_into() end:position!() { (into,end) }
        rule block_condition() -> BlockCondition
            = kw("sqlstate") offset:position!() value:string() {
                BlockCondition { offset, value:String::from_utf8_lossy(&value.bytes).into_owned(), code:true }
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
        pub rule notice_value() -> NoticeValue
            = kw("select") kw("current_setting") "(" _ key:string() ")" _ {?
                String::from_utf8(key.bytes).map(NoticeValue::Setting).map_err(|_| "setting name")
            }
            / kw("select") kw("row_to_json") "(" _ input:block_name() ")" _ { NoticeValue::Row(input) }

        pub rule record_body() -> RecordBody
            = _ kw("declare") var:ident() schema:(s:ident() "." _ { s.text })? ty:qualified_ident() ";" _
              kw("begin") assignments:(name:ident() "." _ field:ident() (":=" / "=") _ start:position!() expression(ExpressionMode::Scalar) end:position!() ";" _ {
                  (name.text,field.text,Span { start, end })
              })+ kw("return") result:ident() ";" _ kw("end") (";" _)? {?
                if var.text != result.text || assignments.iter().any(|(n,_,_)| n != &var.text) {
                    return Err("record variable");
                }
                let fields = assignments.into_iter().map(|(_,f,v)| (f,v)).collect();
                Ok(RecordBody {schema,ty:ty.text,fields})
            }

    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Statement,
    Perform,
    ReturnQuery,
}

// Only PL owns the INTO target list. Never split a quoted token or treat
// INSERT INTO, MERGE INTO or a nested SELECT as an assignment.
fn embedded_sql(
    ctx: &Context,
    input: &[u8],
    pos: usize,
    form: Form,
) -> peg::RuleResult<BlockAction> {
    use peg::RuleResult::{Failed, Matched};
    let text = &input[pos..];
    let mut nesting = 0usize;
    let mut previous: &[u8] = &[];
    let mut clause = None;
    let mut from = false;
    for (span, token) in ctx.tokens(text) {
        if previous.is_empty() {
            from = token.eq_ignore_ascii_case(b"from");
        }
        match token {
            b"(" | b"[" => nesting += 1,
            b")" | b"]" => nesting = nesting.saturating_sub(1),
            b";" => {
                let mut source = text[..span.start].to_vec();
                let mut target = None;
                if let Some(start) = clause {
                    let Ok((into, len)) = body::destination(&source[start..], ctx) else {
                        return Failed;
                    };
                    // Preserve byte offsets for SQL diagnostics after the removed clause.
                    source[start..start + len].fill(b' ');
                    target = Some(into);
                }
                let origin = match form {
                    Form::Perform => {
                        let prefix = if from {
                            b"SELECT 1 ".as_slice()
                        } else {
                            b"SELECT "
                        };
                        source = [prefix, &source].concat();
                        pos.saturating_sub(prefix.len())
                    }
                    _ => pos,
                };
                let Some(kind) = ctx.statement(&source, origin) else {
                    return Failed;
                };
                let action = match (form, kind, target) {
                    (Form::Perform, Statement::Query, _) => BlockAction::Perform(source),
                    (Form::ReturnQuery, Statement::Query, _) => {
                        BlockAction::ReturnQuery(source.trim_ascii_end().to_vec())
                    }
                    (Form::Statement, Statement::Query, None)
                    | (Form::Statement, Statement::Command, Some(_)) => return Failed,
                    (Form::Statement, _, into) => {
                        if into.is_some() {
                            source.truncate(source.trim_ascii_end().len());
                        }
                        BlockAction::Sql { source, into }
                    }
                    _ => return Failed,
                };
                return Matched(pos + span.start, action);
            }
            _ if form == Form::Statement
                && nesting == 0
                && token.eq_ignore_ascii_case(b"into")
                && !previous.eq_ignore_ascii_case(b"insert")
                && !previous.eq_ignore_ascii_case(b"merge") =>
            {
                if clause.replace(span.start).is_some() {
                    return Failed;
                }
            }
            _ => {}
        }
        previous = token;
    }
    Failed
}
