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

//! Parse tsquery input with PostgreSQL's NOT, phrase, AND and OR precedence.
//! Keep the operands for highlighting, which visits all query terms even
//! when a single JSON string does not satisfy the whole expression.
use super::{failure, Error, SqlState};
use std::iter::Peekable;
use std::str::Chars;

pub(super) struct Operand {
    pub word: String,
    pub prefix: bool,
}

#[derive(Default)]
pub(super) struct Query {
    pub text: String,
    pub terms: Vec<Operand>,
}

struct Parser<'a> {
    input: Peekable<Chars<'a>>,
    terms: Vec<Operand>,
    missing_operand: bool,
}

impl Query {
    pub fn parse(raw: &str) -> Result<Self, Error> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        let mut parser = Parser {
            input: raw.chars().peekable(),
            terms: Vec::new(),
            missing_operand: false,
        };
        if let Some((text, _)) = parser.expression(1, 0) {
            if parser.next().is_none() {
                return Ok(Self {
                    text,
                    terms: parser.terms,
                });
            }
        }
        let reason = if parser.missing_operand {
            "no operand"
        } else {
            "syntax error"
        };
        Err(failure(
            SqlState::SYNTAX_ERROR,
            format!(r#"{reason} in tsquery: "{raw}""#),
        ))
    }
}

fn grouped(text: String, required: bool) -> String {
    if required {
        format!("( {text} )")
    } else {
        text
    }
}

impl Parser<'_> {
    fn next(&mut self) -> Option<char> {
        while self.input.next_if(|c| c.is_whitespace()).is_some() {}
        self.input.peek().copied()
    }

    fn expression(&mut self, min: u8, depth: u16) -> Option<(String, u8)> {
        if depth > 128 {
            return None;
        }
        let Some(next) = self.next() else {
            self.missing_operand = true;
            return None;
        };
        let (mut text, mut prec) = match next {
            '!' => {
                self.input.next();
                let (arg, level) = self.expression(4, depth + 1)?;
                (format!("!{}", grouped(arg, level < 4)), 4)
            }
            '(' => {
                self.input.next();
                let expr = self.expression(1, depth + 1)?;
                self.next()?;
                self.input.next_if_eq(&')')?;
                expr
            }
            _ => (self.operand()?, 5),
        };
        loop {
            let level = match self.next() {
                Some('|') => 1,
                Some('&') => 2,
                Some('<') => 3,
                _ => break,
            };
            if level < min {
                break;
            }
            let mut op = self.input.next()?.to_string();
            if level == 3 {
                let distance = if self.input.next_if_eq(&'-').is_some() {
                    1
                } else {
                    let mut digits = String::new();
                    while let Some(ch) = self.input.next_if(char::is_ascii_digit) {
                        digits.push(ch);
                    }
                    digits.parse::<u16>().ok()?
                };
                if distance > 16384 {
                    return None;
                }
                self.input.next_if_eq(&'>')?;
                op = if distance == 1 {
                    "<->".into()
                } else {
                    format!("<{distance}>")
                };
            }
            let (rhs, right) = self.expression(level + 1, depth + 1)?;
            text = grouped(text, prec < level);
            text.push(' ');
            text.push_str(&op);
            text.push(' ');
            text.push_str(&grouped(
                rhs,
                right < level || (level == 3 && right == level),
            ));
            prec = level;
        }
        Some((text, prec))
    }

    fn operand(&mut self) -> Option<String> {
        let quoted = self.input.next_if_eq(&'\'').is_some();
        let mut word = String::new();
        while let Some(&c) = self.input.peek() {
            if !quoted && (c.is_whitespace() || "!&|():<".contains(c)) {
                break;
            }
            self.input.next();
            match c {
                '\\' => word.push(self.input.next()?),
                '\'' if quoted && self.input.next_if_eq(&'\'').is_none() => {
                    return self.finish(word)
                }
                _ => word.push(c),
            }
        }
        if quoted {
            return None;
        }
        self.finish(word)
    }

    fn finish(&mut self, word: String) -> Option<String> {
        if word.is_empty() || word.len() > 2047 {
            return None;
        }
        let mut suffix = String::new();
        if self.input.next_if_eq(&':').is_some() {
            let mut flags = [false; 5];
            while let Some(i) = self
                .input
                .peek()
                .and_then(|c| "*ABCD".find(c.to_ascii_uppercase()))
            {
                flags[i] = true;
                self.input.next();
            }
            for (i, ch) in "*ABCD".chars().enumerate() {
                if flags[i] {
                    suffix.push(ch);
                }
            }
        }
        let mut text = format!("'{}'", word.replace('\\', "\\\\").replace('\'', "''"));
        if !suffix.is_empty() {
            text.push(':');
            text.push_str(&suffix);
        }
        self.terms.push(Operand {
            word,
            prefix: suffix.contains('*'),
        });
        Some(text)
    }
}
