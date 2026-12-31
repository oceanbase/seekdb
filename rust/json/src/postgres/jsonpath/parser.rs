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

//! PostgreSQL JSONPath grammar. Build the execution AST directly.
use super::{lexer, Expr, ParseError as Error, Path, Result, Step};
use peg::RuleResult;
use std::cell::Cell;

#[derive(Default, Clone, Copy)]
struct Scope {
    depth: usize,
    filter: bool,
    index: bool,
}

impl Scope {
    fn nested(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }
}

#[derive(Default)]
struct State {
    error: Cell<Option<Error>>,
    operators: Cell<usize>,
    needs_ids: Cell<bool>,
    left_is_predicate: Cell<bool>,
    rhs_depth: Cell<usize>,
    furthest: Cell<usize>,
}

impl State {
    // Keep the first PostgreSQL diagnostic across grammar alternatives.
    fn report(&self, error: Error) {
        self.error.set(self.error.take().or(Some(error)));
    }

    fn scan<T>(
        &self,
        input: &str,
        pos: usize,
        read: impl FnOnce(&mut &str) -> Result<T>,
    ) -> RuleResult<T> {
        let mut rest = &input[pos..];
        match read(&mut rest) {
            Ok(value) => RuleResult::Matched(input.len() - rest.len(), value),
            Err(e) => {
                self.report(e);
                RuleResult::Failed
            }
        }
    }

    fn operator(&self, op: &'static str) -> std::result::Result<(), &'static str> {
        let count = self.operators.get();
        if count >= 256 {
            self.report(Error::Depth);
            return Err("operator limit");
        }
        self.operators.set(count + 1);
        if self.left_is_predicate.get() != matches!(op, "&&" | "||") {
            self.report(operator_error(op));
            return Err("operand");
        }
        // precedence! recurses on the right operand without entering a
        // new Scope. Include those frames in the expression depth limit.
        if op != "like_regex" {
            self.rhs_depth.set(self.rhs_depth.get() + 1);
        }
        Ok(())
    }

    fn binary(&self, op: &'static str, left: Expr, right: Expr) -> Expr {
        self.rhs_depth.set(self.rhs_depth.get() - 1);
        let logical = matches!(op, "&&" | "||");
        let invalid_prefix = op == "starts with"
            && !matches!(&right, Expr::Variable(_))
            && !matches!(&right, Expr::Literal(s) if s.starts_with('"'));
        if right.predicate() != logical || invalid_prefix {
            self.report(operator_error(op));
        }
        Expr::Binary(op, Box::new(left), Box::new(right))
    }

    fn regex(&self, arg: Expr, pattern: String, flags: &str) -> Expr {
        if let Some(c) = flags.chars().find(|c| !"ismxq".contains(*c)) {
            self.report(Error::Flag(c.to_string()));
        }
        if flags.contains('x') && !flags.contains('q') {
            self.report(Error::Expanded);
        }
        let flags = "ismxq".chars().filter(|c| flags.contains(*c)).collect();
        Expr::Regex(Box::new(arg), pattern, flags)
    }
}

fn operator_error(op: &str) -> Error {
    Error::Syntax(if op == "starts with" { "starts" } else { op }.into())
}

fn unary(op: &'static str, arg: Expr) -> Expr {
    if let Expr::Literal(n) = &arg {
        if n.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
            let unsigned = n.trim_start_matches('-');
            let minus = (op == "-") != n.starts_with('-')
                && unsigned.bytes().any(|b| matches!(b, b'1'..=b'9'));
            return Expr::Literal(if minus {
                format!("-{unsigned}")
            } else {
                unsigned.to_owned()
            });
        }
    }
    Expr::Unary(op, Box::new(arg))
}

peg::parser! {
    grammar syntax(state: &State) for str {
        rule comment()
            = "/*" (!"*/" [_])* ("*/" / { state.report(Error::Syntax("/*".into())); })
        rule _() = quiet!{([c if c.is_whitespace()] / comment())*} pos:position!() {
            state.furthest.set(pos.max(state.furthest.get()));
        }

        rule kw(word: &'static str)
            = #{|input: &str, pos| match lexer::keyword(&input[pos..], word) {
                Some(n) => RuleResult::Matched(pos + n, ()),
                None => RuleResult::Failed,
            }} _

        rule word() -> String
            = &[c if !lexer::delimiter(c)]
              s:#{|input, pos| state.scan(input, pos, |s| lexer::string(s, false))} _ { s }
        rule quoted() -> String
            = "\"" s:#{|input, pos| state.scan(input, pos, |s| lexer::string(s, true))} _ { s }
        rule number() -> String
            = &(['0'..='9'] / "." ['0'..='9'])
              n:#{|input, pos| state.scan(input, pos, lexer::number)} _ { n }
        rule integer() -> String
            = n:number() {?
                if n.contains('.') {
                    state.report(Error::Syntax(n));
                    Err("integer")
                } else { Ok(n) }
            }
        rule signed() -> String
            = sign:$(['+' | '-']?) _ n:integer() {
                if sign == "-" && n != "0" { format!("-{n}") } else { n }
            }

        rule level() -> u32
            = kw("last") { u32::MAX }
            / n:integer() { n.parse().unwrap_or_else(|_| { state.report(Error::Range); 0 }) }
        rule bounds() -> (u32, u32)
            = "{" _ a:level() b:(kw("to") v:level() { v })? "}" _ { (a, b.unwrap_or(a)) }

        rule when(test: bool) = {? test.then_some(()).ok_or("operand") }
        rule method_name(name: &str) -> &'static str
            = &"(" {?
                const NAMES: &[&str] = &[
                    "type", "size", "abs", "floor", "ceiling", "double", "integer", "bigint",
                    "boolean", "number", "decimal", "string", "keyvalue", "lower", "upper",
                    "initcap", "replace", "split_part", "ltrim", "rtrim", "btrim", "datetime",
                    "date", "time", "time_tz", "timestamp", "timestamp_tz",
                ];
                NAMES.iter().copied().find(|s| name.eq_ignore_ascii_case(s)).ok_or("method")
            }
        rule args(name: &'static str) -> Vec<String>
            = when((name == "replace")) a:quoted() "," _ b:quoted() { vec![a, b] }
            / when((name == "split_part")) a:quoted() "," _ b:signed() { vec![a, b] }
            / when(matches!(name, "ltrim" | "btrim" | "rtrim" | "datetime"))
              a:quoted() { vec![a] }
            / when((name == "decimal"))
              a:signed() b:("," _ v:signed() { v })? { std::iter::once(a).chain(b).collect() }
            / when(matches!(name, "time" | "time_tz" | "timestamp" | "timestamp_tz"))
              a:integer() { vec![a] }
            / when((!matches!(name, "replace" | "split_part"))) { vec![] }
        rule method(key: &str) -> Step
            = name:method_name(key) "(" _ a:args(name) ")" _ {
                if name == "keyvalue" { state.needs_ids.set(true); }
                Step::Method(name, a)
            }

        rule member() -> Step
            = "**" _ range:bounds()? {
                let (first, last) = range.unwrap_or((0, u32::MAX));
                Step::Descend(first, last)
            }
            / "*" _ { Step::Fields }
            / key:quoted() { Step::Field(key) }
            / !['0'..='9'] key:word() call:method(&key)? { call.unwrap_or(Step::Field(key)) }

        rule subscript(ctx: Scope) -> (Expr, Option<Expr>)
            = a:value(ctx) b:(kw("to") e:value(ctx) { e })? { (a, b) }
        rule step(ctx: Scope) -> Step
            = "." !['0'..='9'] _ member:member() { member }
            / "[" _ "*" _ "]" _ { Step::Elements }
            / "[" _ ranges:(subscript(Scope { index: true, ..ctx.nested() }) ++ ("," _))
              "]" _ { Step::Index(ranges) }
            / "?" _ "(" _ e:expression(Scope { filter: true, ..ctx.nested() }, true)
              when(e.predicate()) ")" _ { Step::Filter(e) }

        rule primary(ctx: Scope) -> Expr
            // The variable name has to be adjacent to '$'.
            = "$" v:(quoted() / word())? _ { v.map_or(Expr::Root, Expr::Variable) }
            / "@" _ {
                if !ctx.filter { state.report(Error::Current); }
                Expr::Current
            }
            / n:number() { Expr::Literal(n) }
            / s:quoted() { Expr::Literal(serde_json::to_string(&s).expect("JSON string")) }
            / "(" _ e:expression(ctx.nested(), true) ")" _
              test:(when(e.predicate()) kw("is") kw("unknown"))? {
                if test.is_some() { Expr::Unary("is unknown", Box::new(e)) } else { e }
            }
            / kw("exists") "(" _ a:value(ctx.nested()) ")" _ { Expr::Unary("exists", Box::new(a)) }
            / kw("last") {
                if !ctx.index { state.report(Error::Last); }
                Expr::Last
            }
            / !kw("exists") s:word() {
                if !matches!(s.as_str(), "true" | "false" | "null") {
                    state.report(Error::Syntax(String::new()));
                }
                Expr::Literal(s)
            }

        rule depth(ctx: Scope) = {?
            if ctx.depth + state.rhs_depth.get() < 64 {
                Ok(())
            } else {
                state.report(Error::Depth);
                Err("depth")
            }
        }
        rule atom(ctx: Scope) -> Expr
            = depth(ctx) base:primary(ctx) steps:step(ctx)*<0,1025> {
                if steps.len() > 1024 { state.report(Error::Depth); }
                if steps.is_empty() { base } else { Expr::Chain(Box::new(base), steps) }
            }
            / depth(ctx) op:("+" { "+" } / "-" { "-" } / "!" { "!" }) _ e:atom(ctx.nested())
              when((op != "!" || e.predicate())) { unary(op, e) }

        rule operator(op: &'static str) = {? state.operator(op) }
        rule compare() -> &'static str
            = "==" { "==" } / ("!=" / "<>") { "!=" } / ">=" { ">=" } / "<=" { "<=" }
            / ">" { ">" } / "<" { "<" } / kw("starts") kw("with") { "starts with" }
        rule expression(ctx: Scope, predicates: bool) -> Expr = precedence! {
            // Validate the left operand before parsing the right one. Otherwise
            // a later error (e.g. "1 && last") can mask the offending operator.
            _start:position!() e:@ _end:position!() {
                state.left_is_predicate.set(Expr::predicate(&e));
                e
            }
            --
            l:(@) "||" when(predicates) operator("||") _ r:@ { state.binary("||", l, r) }
            --
            l:(@) "&&" when(predicates) operator("&&") _ r:@ { state.binary("&&", l, r) }
            --
            l:(@) op:compare() when(predicates) operator(op) _ r:@ { state.binary(op, l, r) }
            l:(@) when(predicates) kw("like_regex") operator("like_regex")
              p:quoted() f:(kw("flag") s:quoted() { s })? {
                state.regex(l, p, f.as_deref().unwrap_or(""))
            }
            --
            l:(@) op:("+" { "+" } / "-" { "-" }) operator(op) _ r:@ { state.binary(op, l, r) }
            --
            l:(@) op:("*" { "*" } / "/" { "/" } / "%" { "%" }) operator(op) _ r:@ {
                state.binary(op, l, r)
            }
            --
            a:atom(ctx) { a }
        }

        // EXISTS and subscripts accept arithmetic, never predicates, even in
        // parentheses. GIN relies on this distinction for required equalities.
        rule value(ctx: Scope) -> Expr
            = e:expression(ctx, false) when((!e.predicate())) { e }

        // Require EOF explicitly. Return the furthest token on failure instead
        // of reparsing to collect PEG expectations that SQL never displays.
        #[no_eof]
        pub rule path() -> Option<Path>
            = _ path:entry() { path }

        rule entry() -> Option<Path>
            = ![_] { state.report(Error::Invalid); None }
            / mode:(kw("strict") { false } / kw("lax") { true })?
              e:expression(Scope::default(), true) ![_] {
                Some(Path { lax: mode.unwrap_or(true), expr: e, needs_ids: state.needs_ids.get() })
            }
            / { None }
    }
}

pub fn parse(input: &str) -> Result<Path> {
    let state = State::default();
    let path = syntax::path(input, &state).ok().flatten();
    // A lexical error takes precedence over the scope of @ and LAST.
    // A lone Unicode surrogate, for example, has its own SQLSTATE.
    let token_error = || lexer::syntax(&input[state.furthest.get()..]);
    match state.error.take() {
        None => path.ok_or_else(token_error),
        Some(scope @ (Error::Current | Error::Last)) if path.is_none() => {
            Err(match token_error() {
                Error::Syntax(_) => scope,
                lexical => lexical,
            })
        }
        Some(error) => Err(error),
    }
}
