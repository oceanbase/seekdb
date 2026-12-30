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

use super::{
    lexer::{scan, Token},
    Expr, ParseError as Error, Path, Result, Step,
};

pub fn parse(input: &str) -> Result<Path> {
    let mut p = Parser {
        rest: input,
        current: Token::End,
        depth: 0,
        filters: 0,
        indexes: 0,
        operators: 0,
        needs_ids: false,
    };
    p.advance()?;
    if p.current == Token::End {
        return Err(Error::Invalid);
    }
    let lax = p.take("lax")? || !p.take("strict")?;
    let expr = p.expression(1)?;
    if p.current != Token::End {
        return Err(p.current.error());
    }
    Ok(Path {
        lax,
        expr,
        needs_ids: p.needs_ids,
    })
}

pub(super) fn precedence(op: &str) -> u8 {
    match op {
        "||" => 1,
        "&&" => 2,
        "==" | "!=" | ">" | "<" | ">=" | "<=" | "starts with" | "like_regex" => 3,
        "+" | "-" => 4,
        "*" | "/" | "%" => 5,
        _ => 6,
    }
}

struct Parser<'a> {
    rest: &'a str,
    current: Token,
    depth: usize,
    filters: usize,
    indexes: usize,
    operators: usize,
    needs_ids: bool,
}

impl Parser<'_> {
    fn advance(&mut self) -> Result<Token> {
        Ok(std::mem::replace(&mut self.current, scan(&mut self.rest)?))
    }
    fn take(&mut self, wanted: &str) -> Result<bool> {
        let matched = match &self.current {
            Token::Name(name) => name.eq_ignore_ascii_case(wanted),
            Token::Symbol(sym) => *sym == wanted,
            _ => false,
        };
        if matched {
            self.advance()?;
        }
        Ok(matched)
    }
    fn expect(&mut self, wanted: &str) -> Result<()> {
        if self.take(wanted)? {
            Ok(())
        } else {
            Err(self.current.error())
        }
    }
    fn text(&mut self) -> Result<String> {
        match self.advance()? {
            Token::Quoted(s) => Ok(s),
            t => Err(t.error()),
        }
    }
    fn integer(&mut self, signed: bool) -> Result<String> {
        let negative = signed && self.take("-")?;
        if signed && !negative {
            self.take("+")?;
        }
        match self.advance()? {
            Token::Number(n) if !n.contains('.') => Ok(if negative && n != "0" {
                format!("-{n}")
            } else {
                n
            }),
            t => Err(t.error()),
        }
    }
    fn level(&mut self) -> Result<u32> {
        if self.take("last")? {
            return Ok(u32::MAX);
        }
        self.integer(false)?.parse().map_err(|_| Error::Range)
    }
    fn method(&mut self, key: &str) -> Result<Step> {
        const NAMES: &[&str] = &[
            "type",
            "size",
            "abs",
            "floor",
            "ceiling",
            "double",
            "integer",
            "bigint",
            "boolean",
            "number",
            "decimal",
            "string",
            "keyvalue",
            "lower",
            "upper",
            "initcap",
            "replace",
            "split_part",
            "ltrim",
            "rtrim",
            "btrim",
            "datetime",
            "date",
            "time",
            "time_tz",
            "timestamp",
            "timestamp_tz",
        ];
        let name = NAMES
            .iter()
            .copied()
            .find(|s| key.eq_ignore_ascii_case(s))
            .ok_or_else(|| Error::Syntax("(".into()))?;
        let mut args = Vec::new();
        let supplied = self.current != Token::Symbol(")");
        match name {
            "replace" | "split_part" => {
                args.push(self.text()?);
                self.expect(",")?;
                args.push(if name == "replace" {
                    self.text()?
                } else {
                    self.integer(true)?
                });
            }
            "ltrim" | "btrim" | "rtrim" | "datetime" if supplied => args.push(self.text()?),
            "decimal" if supplied => {
                args.push(self.integer(true)?);
                if self.take(",")? {
                    args.push(self.integer(true)?)
                }
            }
            "time" | "time_tz" | "timestamp" | "timestamp_tz" if supplied => {
                args.push(self.integer(false)?)
            }
            "keyvalue" => self.needs_ids = true,
            _ => {}
        }
        self.expect(")")?;
        Ok(Step::Method(name, args))
    }

    fn step(&mut self) -> Result<Option<Step>> {
        let step = if self.take(".")? {
            if self.take("*")? {
                Step::Fields
            } else if self.take("**")? {
                if self.take("{")? {
                    let first = self.level()?;
                    let last = if self.take("to")? {
                        self.level()?
                    } else {
                        first
                    };
                    self.expect("}")?;
                    Step::Descend(first, last)
                } else {
                    Step::Descend(0, u32::MAX)
                }
            } else {
                match self.advance()? {
                    Token::Name(k) if self.take("(")? => self.method(&k)?,
                    Token::Name(k) | Token::Quoted(k) => Step::Field(k),
                    t => return Err(t.error()),
                }
            }
        } else if self.take("[")? {
            if self.take("*")? {
                self.expect("]")?;
                Step::Elements
            } else {
                let mut indexes = Vec::new();
                self.indexes += 1;
                loop {
                    let from = self.value_expression()?;
                    let to = if self.take("to")? {
                        Some(self.value_expression()?)
                    } else {
                        None
                    };
                    indexes.push((from, to));
                    if !self.take(",")? {
                        break;
                    }
                }
                self.indexes -= 1;
                self.expect("]")?;
                Step::Index(indexes)
            }
        } else if self.take("?")? {
            self.expect("(")?;
            self.filters += 1;
            let test = self.expression(1)?;
            if !test.predicate() {
                return Err(self.current.error());
            }
            self.filters -= 1;
            self.expect(")")?;
            Step::Filter(test)
        } else {
            return Ok(None);
        };
        Ok(Some(step))
    }
    fn atom(&mut self) -> Result<Expr> {
        let value = match self.advance()? {
            Token::Symbol("$") => Expr::Root,
            Token::Variable(s) => Expr::Variable(s),
            Token::Symbol("@") if self.filters != 0 => Expr::Current,
            Token::Symbol("@") => return Err(Error::Current),
            Token::Name(n) if n.eq_ignore_ascii_case("last") => {
                if self.indexes == 0 {
                    return Err(Error::Last);
                }
                Expr::Last
            }
            Token::Name(n) if n.eq_ignore_ascii_case("exists") => {
                self.expect("(")?;
                let arg = self.value_expression()?;
                self.expect(")")?;
                Expr::Unary("exists", Box::new(arg))
            }
            Token::Symbol("(") => {
                let e = self.expression(1)?;
                self.expect(")")?;
                if e.predicate() && self.take("is")? {
                    self.expect("unknown")?;
                    Expr::Unary("is unknown", Box::new(e))
                } else {
                    e
                }
            }
            Token::Symbol(op @ ("+" | "-" | "!")) => {
                let arg = self.expression(6)?;
                if op == "!" && !arg.predicate() {
                    return Err(self.current.error());
                }
                if let Expr::Literal(n) = &arg {
                    if n.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
                        let unsigned = n.trim_start_matches('-');
                        let minus = (op == "-") != n.starts_with('-')
                            && unsigned.bytes().any(|b| matches!(b, b'1'..=b'9'));
                        return Ok(Expr::Literal(if minus {
                            format!("-{unsigned}")
                        } else {
                            unsigned.to_string()
                        }));
                    }
                }
                return Ok(Expr::Unary(op, Box::new(arg)));
            }
            Token::Quoted(s) => Expr::Literal(serde_json::to_string(&s).expect("JSON string")),
            Token::Number(n) => Expr::Literal(n),
            Token::Name(n) if matches!(n.as_str(), "true" | "false" | "null") => Expr::Literal(n),
            Token::Name(_) => return Err(Error::Syntax(String::new())),
            t => return Err(t.error()),
        };
        let mut steps = Vec::new();
        while let Some(step) = self.step()? {
            steps.push(step);
            if steps.len() > 1024 {
                return Err(Error::Depth);
            }
        }
        Ok(if steps.is_empty() {
            value
        } else {
            Expr::Chain(Box::new(value), steps)
        })
    }

    // EXISTS and subscripts accept arithmetic expressions. Predicates
    // return a boolean item even for false, so accepting them here would
    // also make an equality unsafe as a required GIN search condition.
    fn value_expression(&mut self) -> Result<Expr> {
        let value = self.expression(precedence("+"))?;
        if value.predicate() {
            return Err(self.current.error());
        }
        Ok(value)
    }

    fn expression(&mut self, min: u8) -> Result<Expr> {
        self.depth += 1;
        if self.depth > 64 {
            return Err(Error::Depth);
        }
        let mut left = self.atom()?;
        loop {
            let op = match &self.current {
                Token::Symbol(
                    op @ ("+" | "-" | "*" | "/" | "%" | "==" | "!=" | "<" | ">" | "<=" | ">="
                    | "&&" | "||"),
                ) => *op,
                Token::Symbol("<>") => "!=",
                Token::Name(s) if s.eq_ignore_ascii_case("starts") => "starts with",
                Token::Name(s) if s.eq_ignore_ascii_case("like_regex") => "like_regex",
                _ => break,
            };
            let rank = precedence(op);
            if rank < min {
                break;
            }
            self.operators += 1;
            if self.operators > 256 {
                return Err(Error::Depth);
            }
            let token = self.advance()?;
            if (rank <= 2) != left.predicate() {
                return Err(token.error());
            }
            if op == "like_regex" {
                let pattern = self.text()?;
                let raw = if self.take("flag")? {
                    self.text()?
                } else {
                    String::new()
                };
                if let Some(c) = raw.chars().find(|c| !"ismxq".contains(*c)) {
                    return Err(Error::Flag(c.to_string()));
                }
                let flags: String = "ismxq".chars().filter(|c| raw.contains(*c)).collect();
                if flags.contains('x') && !flags.contains('q') {
                    return Err(Error::Expanded);
                }
                left = Expr::Regex(Box::new(left), pattern, flags);
                continue;
            }
            if op == "starts with" {
                self.expect("with")?;
            }
            let right = self.expression(rank + 1)?;
            if op == "starts with"
                && !matches!(&right, Expr::Variable(_))
                && !matches!(&right, Expr::Literal(s) if s.starts_with('"'))
            {
                return Err(token.error());
            }
            if (rank <= 2) != right.predicate() {
                return Err(token.error());
            }
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        self.depth -= 1;
        Ok(left)
    }
}
