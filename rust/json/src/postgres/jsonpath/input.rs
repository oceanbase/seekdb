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

//! SQL/JSON path expressions are independent of SQL expression precedence.
//! Retain accessors as a sequence so their execution need not recurse.
use super::lexer::{self, Token};
use std::fmt::Write;

#[derive(Debug, PartialEq)]
pub enum InputError {
    Invalid,
    Syntax(String),
    HighSurrogate,
    LowSurrogate,
    Null,
    Range,
    Depth,
    RegexFlag(char),
    ExpandedRegex,
}

type Result<T> = std::result::Result<T, InputError>;

#[derive(Debug)]
pub enum Expr {
    Root,
    Current,
    Last,
    Variable(String),
    String(String),
    Number(String),
    Bool(bool),
    Null,
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Unary(&'static str, Box<Expr>),
    Regex(Box<Expr>, String, String),
    Access(Box<Expr>, Vec<Step>),
}
#[derive(Debug)]
pub enum Step {
    Key(String),
    Members,
    Elements,
    Descend(Option<(u32, u32)>),
    Index(Vec<(Expr, Option<Expr>)>),
    Filter(Expr),
    Method(String, Vec<Expr>),
}

fn priority(op: &str) -> u8 {
    match op {
        "||" => 1,
        "&&" => 2,
        "==" | "!=" | "<" | "<=" | ">" | ">=" | "starts with" | "like_regex" => 3,
        "+" | "-" => 4,
        "*" | "/" | "%" => 5,
        _ => 0,
    }
}

impl Expr {
    fn predicate(&self) -> bool {
        match self {
            Self::Binary(op, ..) => priority(op) <= 3,
            Self::Regex(..) | Self::Unary("!" | "exists" | "is unknown", _) => true,
            _ => false,
        }
    }
    fn format(&self, out: &mut String, parent: u8) {
        let precedence = match self {
            Self::Binary(op, ..) => priority(op),
            Self::Unary("+" | "-", _) => 6,
            Self::Regex(..) => 3,
            _ => 0,
        };
        let bracket = precedence != 0 && precedence <= parent;
        if bracket {
            out.push('(');
        }
        match self {
            Self::Root => out.push('$'),
            Self::Current => out.push('@'),
            Self::Last => out.push_str("last"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Null => out.push_str("null"),
            Self::Number(n) => out.push_str(n),
            Self::Variable(s) => {
                out.push('$');
                quoted(out, s);
            }
            Self::String(s) => quoted(out, s),
            Self::Binary(op, l, r) => {
                l.format(out, precedence);
                out.push(' ');
                out.push_str(op);
                out.push(' ');
                r.format(out, precedence);
            }
            Self::Unary(op, arg) => match *op {
                "!" | "exists" | "is unknown" => {
                    out.push_str(match *op {
                        "!" => "!(",
                        "exists" => "exists (",
                        _ => "(",
                    });
                    arg.format(out, 0);
                    out.push(')');
                    if *op == "is unknown" {
                        out.push_str(" is unknown");
                    }
                }
                _ => {
                    out.push_str(op);
                    arg.format(out, precedence);
                }
            },
            Self::Regex(arg, pattern, flags) => {
                arg.format(out, precedence);
                out.push_str(" like_regex ");
                quoted(out, pattern);
                if !flags.is_empty() {
                    out.push_str(" flag ");
                    quoted(out, flags);
                }
            }
            Self::Access(base, steps) => {
                let numeric = matches!(base.as_ref(), Self::Number(_));
                if numeric {
                    out.push('(');
                }
                base.format(out, 7);
                if numeric {
                    out.push(')');
                }
                for step in steps {
                    step.format(out);
                }
            }
        }
        if bracket {
            out.push(')');
        }
    }
}

fn quoted(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).expect("string serialization"));
}

impl Step {
    pub fn format(&self, out: &mut String) {
        match self {
            Self::Key(key) => {
                out.push('.');
                quoted(out, key);
            }
            Self::Members => out.push_str(".*"),
            Self::Elements => out.push_str("[*]"),
            Self::Descend(depth) => {
                out.push_str(".**");
                if let Some((min, max)) = depth {
                    let bound = |n: u32| {
                        if n == u32::MAX {
                            "last".to_owned()
                        } else {
                            n.to_string()
                        }
                    };
                    out.push('{');
                    out.push_str(&bound(*min));
                    if max != min {
                        out.push_str(" to ");
                        out.push_str(&bound(*max));
                    }
                    out.push('}');
                }
            }
            Self::Index(items) => {
                out.push('[');
                for (i, (lo, hi)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    lo.format(out, 0);
                    if let Some(hi) = hi {
                        out.push_str(" to ");
                        hi.format(out, 0);
                    }
                }
                out.push(']');
            }
            Self::Filter(expr) => {
                out.push_str("?(");
                expr.format(out, 0);
                out.push(')');
            }
            Self::Method(name, args) => {
                let _ = write!(out, ".{name}(");
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    arg.format(out, 0);
                }
                out.push(')');
            }
        }
    }
}

struct Parser<'a> {
    rest: &'a str,
    token: Token,
    depth: usize,
    indexes: u32,
    filters: u32,
    uses_keyvalue: bool,
    regex: &'a mut dyn FnMut(&str, &str),
}

impl Parser<'_> {
    fn bump(&mut self) -> Result<Token> {
        Ok(std::mem::replace(
            &mut self.token,
            lexer::next(&mut self.rest)?,
        ))
    }

    fn take(&mut self, s: &str) -> Result<bool> {
        let yes = match &self.token {
            Token::Symbol(x) => *x == s,
            Token::Word(x) => x.eq_ignore_ascii_case(s),
            _ => false,
        };
        if yes {
            self.bump()?;
        }
        Ok(yes)
    }

    fn expect(&mut self, s: &str) -> Result<()> {
        if !self.take(s)? {
            return Err(self.token.unexpected());
        }
        Ok(())
    }

    fn string(&mut self) -> Result<String> {
        match self.bump()? {
            Token::String(s) => Ok(s),
            t => Err(t.unexpected()),
        }
    }

    fn integer(&mut self) -> Result<u32> {
        match self.bump()? {
            Token::Number(s) => s.parse().map_err(|_| Token::Number(s).unexpected()),
            t => Err(t.unexpected()),
        }
    }

    fn bound(&mut self) -> Result<u32> {
        if self.take("last")? {
            Ok(u32::MAX)
        } else {
            self.integer()
        }
    }

    // The grammar accepts an integer token of arbitrary precision. The
    // method checks the target domain (precision, scale, field) at execution.
    fn argument_integer(&mut self, signed: bool) -> Result<Expr> {
        let negative = signed && self.take("-")?;
        if signed && !negative {
            self.take("+")?;
        }
        match self.bump()? {
            Token::Number(n) if n.bytes().all(|c| c.is_ascii_digit()) => {
                Ok(Expr::Number(if negative && n != "0" {
                    format!("-{n}")
                } else {
                    n
                }))
            }
            t => Err(t.unexpected()),
        }
    }

    fn method(&mut self, name: String) -> Result<Step> {
        let mut args = Vec::new();
        let empty = self.token == Token::Symbol(")");
        match name.as_str() {
            "replace" | "split_part" => {
                args.push(Expr::String(self.string()?));
                self.expect(",")?;
                args.push(if name == "replace" {
                    Expr::String(self.string()?)
                } else {
                    self.argument_integer(true)?
                });
            }
            "datetime" | "ltrim" | "rtrim" | "btrim" => {
                if !empty {
                    args.push(Expr::String(self.string()?));
                }
            }
            "time" | "time_tz" | "timestamp" | "timestamp_tz" | "decimal" => {
                if !empty {
                    args.push(self.argument_integer(name == "decimal")?);
                    if name == "decimal" && self.take(",")? {
                        args.push(self.argument_integer(true)?);
                    }
                }
            }
            "type" | "size" | "abs" | "floor" | "ceiling" | "double" | "boolean" | "string"
            | "integer" | "bigint" | "number" | "date" | "lower" | "upper"
            | "initcap" => {}
            "keyvalue" => self.uses_keyvalue = true,
            _ => return Err(Token::Symbol("(").unexpected()),
        }
        self.expect(")")?;
        Ok(Step::Method(name, args))
    }

    fn accessor(&mut self) -> Result<Option<Step>> {
        Ok(Some(if self.take(".")? {
            if self.take("*")? {
                Step::Members
            } else if self.take("**")? {
                let depth = if self.take("{")? {
                    let min = self.bound()?;
                    let max = if self.take("to")? { self.bound()? } else { min };
                    self.expect("}")?;
                    Some((min, max))
                } else {
                    None
                };
                Step::Descend(depth)
            } else {
                match self.bump()? {
                    Token::String(key) => Step::Key(key),
                    Token::Word(key) => {
                        if self.take("(")? {
                            self.method(key.to_ascii_lowercase())?
                        } else {
                            Step::Key(key)
                        }
                    }
                    t => return Err(t.unexpected()),
                }
            }
        } else if self.take("[")? {
            if self.take("*")? {
                self.expect("]")?;
                Step::Elements
            } else {
                self.indexes += 1;
                let mut items = Vec::new();
                loop {
                    let lo = self.expr(1)?;
                    let hi = if self.take("to")? {
                        Some(self.expr(1)?)
                    } else {
                        None
                    };
                    items.push((lo, hi));
                    if !self.take(",")? {
                        break;
                    }
                }
                self.indexes -= 1;
                self.expect("]")?;
                Step::Index(items)
            }
        } else if self.take("?")? {
            self.expect("(")?;
            self.filters += 1;
            let expr = self.expr(1)?;
            self.filters -= 1;
            if !expr.predicate() {
                return Err(self.token.unexpected());
            }
            self.expect(")")?;
            Step::Filter(expr)
        } else {
            return Ok(None);
        }))
    }

    fn atom(&mut self) -> Result<Expr> {
        // An unquoted word ends at the separator consumed by the PG scanner.
        let delimiter = self.rest.chars().next().filter(char::is_ascii_whitespace);
        let mut base = match self.bump()? {
            Token::Symbol("$") => Expr::Root,
            Token::Symbol("@") if self.filters == 0 => {
                return Err(InputError::Syntax(
                    "@ is not allowed in root expressions".into(),
                ))
            }
            Token::Symbol("@") => Expr::Current,
            Token::String(s) => Expr::String(s),
            Token::Number(n) => Expr::Number(n),
            Token::Variable(s) => Expr::Variable(s),
            Token::Word(w) if w == "null" => Expr::Null,
            Token::Word(w) if w == "true" || w == "false" => Expr::Bool(w == "true"),
            Token::Word(w) if w.eq_ignore_ascii_case("last") => {
                if self.indexes == 0 {
                    return Err(InputError::Syntax(
                        "LAST is allowed only in array subscripts".into(),
                    ));
                }
                Expr::Last
            }
            Token::Word(w) if w.eq_ignore_ascii_case("exists") => {
                self.expect("(")?;
                let arg = self.expr(1)?;
                self.expect(")")?;
                Expr::Unary("exists", Box::new(arg))
            }
            Token::Symbol("(") => {
                let arg = self.expr(1)?;
                self.expect(")")?;
                arg
            }
            Token::Symbol(op @ ("+" | "-" | "!")) => {
                let arg = self.expr(6)?;
                if let Expr::Number(mut n) = arg {
                    if op == "!" {
                        return Err(self.token.unexpected());
                    }
                    if op == "-" {
                        if n.starts_with('-') {
                            n.remove(0);
                        } else if n.bytes().any(|c| matches!(c, b'1'..=b'9')) {
                            n.insert(0, '-');
                        }
                    }
                    Expr::Number(n)
                } else {
                    Expr::Unary(op, Box::new(arg))
                }
            }
            word @ Token::Word(_) => {
                let Some(separator) = delimiter else { return Err(word.unexpected()) };
                return Err(InputError::Syntax(format!(
                    r#"syntax error at or near "{separator}" of jsonpath input"#
                )));
            }
            t => return Err(t.unexpected()),
        };
        let mut steps = Vec::new();
        while let Some(s) = self.accessor()? {
            steps.push(s);
        }
        if !steps.is_empty() {
            base = Expr::Access(Box::new(base), steps);
        }
        if self.take("is")? {
            self.expect("unknown")?;
            base = Expr::Unary("is unknown", Box::new(base));
        }
        Ok(base)
    }

    fn expr(&mut self, min: u8) -> Result<Expr> {
        if self.depth >= 96 {
            return Err(InputError::Depth);
        }
        self.depth += 1;
        let mut left = self.atom()?;
        let mut chain = 0;
        loop {
            let op = match &self.token {
                Token::Symbol("<>") => "!=",
                Token::Symbol(s) => *s,
                Token::Word(s) if s.eq_ignore_ascii_case("starts") => "starts with",
                Token::Word(s) if s.eq_ignore_ascii_case("like_regex") => "like_regex",
                _ => break,
            };
            let p = priority(op);
            if p < min {
                break;
            }
            chain += 1;
            if chain > 96 {
                return Err(InputError::Depth);
            }
            self.bump()?;
            if op == "like_regex" {
                let pattern = self.string()?;
                let flags = if self.take("flag")? {
                    self.string()?
                } else {
                    String::new()
                };
                for c in flags.chars() {
                    if !"ismxq".contains(c) {
                        return Err(InputError::RegexFlag(c));
                    }
                }
                if flags.contains('x') && !flags.contains('q') {
                    return Err(InputError::ExpandedRegex);
                }
                let flags = "ismxq"
                    .chars()
                    .filter(|c| flags.contains(*c))
                    .collect::<String>();
                (self.regex)(&pattern, &flags);
                left = Expr::Regex(Box::new(left), pattern, flags);
            } else {
                if op == "starts with" {
                    self.expect("with")?;
                }
                let rhs = self.expr(p + 1)?;
                if (p <= 2 && (!left.predicate() || !rhs.predicate()))
                    || (p == 3 && left.predicate())
                {
                    return Err(self.token.unexpected());
                }
                left = Expr::Binary(op, Box::new(left), Box::new(rhs));
            }
        }
        self.depth -= 1;
        Ok(left)
    }
}

pub struct ParsedPath {
    pub lax: bool,
    pub expr: Expr,
    /// Only keyvalue() observes object positions in the binary JSON document.
    pub uses_keyvalue: bool,
}

pub fn parse<'a>(source: &'a str, regex: &'a mut dyn FnMut(&str, &str)) -> Result<ParsedPath> {
    let mut p = Parser {
        rest: source,
        token: Token::End,
        depth: 0,
        indexes: 0,
        filters: 0,
        uses_keyvalue: false,
        regex,
    };
    p.bump()?;
    if p.token == Token::End {
        return Err(InputError::Invalid);
    }
    let lax = p.take("lax")? || !p.take("strict")?;
    let expression = p.expr(1)?;
    if p.token != Token::End {
        return Err(p.token.unexpected());
    }
    Ok(ParsedPath { lax, expr: expression, uses_keyvalue: p.uses_keyvalue })
}

pub fn normalize_checked(source: &str, mut regex: impl FnMut(&str, &str)) -> Result<String> {
    let ParsedPath { lax, expr, .. } = parse(source, &mut regex)?;
    let mut output = if lax { String::new() } else { "strict ".into() };
    expr.format(&mut output, 7);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyvalue_metadata_comes_from_methods_not_literals() {
        let uses_ids = |s| parse(s, &mut |_, _| {}).unwrap().uses_keyvalue;
        assert!(uses_ids("$.a ? (exists(@.keyvalue().key))"));
        assert!(!uses_ids(r#"$.".keyvalue(""#));
    }

    #[test]
    fn normalize_and_reparse() {
        for (raw, expected) in [
            (
                r#"strict $.a[0 to last]?(@.b>=0x1f)"#,
                r#"strict $."a"[0 to last]?(@."b" >= 31)"#,
            ),
            (r#"lax $."\uD83D\uDE80""#, r#"$."🚀""#),
            (r#"1+2*3"#, "(1 + 2 * 3)"),
        ] {
            let rendered = normalize_checked(raw, |_, _| {}).unwrap();
            assert_eq!(rendered, expected);
            assert_eq!(normalize_checked(&rendered, |_, _| {}).unwrap(), expected);
        }
    }

    #[test]
    fn invalid_operands_and_escapes_are_not_silently_accepted() {
        for raw in ["@", "last", "100__000", "1a", "00"] {
            assert!(matches!(
                normalize_checked(raw, |_, _| {}),
                Err(InputError::Syntax(_))
            ));
        }
        assert_eq!(
            normalize_checked(r#""\u0000""#, |_, _| {}),
            Err(InputError::Null)
        );
        assert_eq!(
            normalize_checked(r#"$ ? (@ like_regex "a" flag "z")"#, |_, _| {}),
            Err(InputError::RegexFlag('z'))
        );
    }
}
