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

use super::program::{Access, Node, Op, Program};
use crate::postgres::{escape::append_quoted, Error};
type Result<T> = std::result::Result<T, Error>;

fn precedence(op: &str) -> u8 {
    match op {
        "||" => 1,
        "&&" => 2,
        "==" | "!=" | ">" | "<" | ">=" | "<=" | "starts with" | "like_regex" => 3,
        "+" | "-" => 4,
        "*" | "/" | "%" => 5,
        _ => 6,
    }
}

impl Program<'_> {
    pub fn text(self) -> Result<String> {
        let mut out = String::new();
        if !self.lax {
            out.push_str("strict ");
        }
        self.expr.write(&mut out, 7, 0)?;
        Ok(out)
    }
}

impl Node<'_> {
    fn write(self, f: &mut String, parent: u8, depth: usize) -> Result<()> {
        if depth > 384 {
            return Err(Error::Depth);
        }
        let expr = self.read()?;
        let own = match &expr {
            Op::Binary(op, ..) => precedence(op),
            Op::Regex(..) => 3,
            _ => 7,
        };
        let wrap = own < parent;
        if wrap {
            f.push('(');
        }
        match expr {
            Op::Root => f.push('$'),
            Op::Current => f.push('@'),
            Op::Last => f.push_str("last"),
            Op::Variable(s) => {
                f.push('$');
                append_quoted(s, f);
            }
            Op::Literal(s) => f.push_str(s),
            Op::Chain(base, mut steps) => {
                let parens = match base.read()? {
                    Op::Literal(n) => n.starts_with(|c: char| c.is_ascii_digit() || c == '-'),
                    Op::Unary(..) => true,
                    _ => false,
                };
                if parens {
                    f.push('(');
                }
                base.write(f, 7, depth + 1)?;
                if parens {
                    f.push(')');
                }
                while let Some((step, tail)) = steps.split_first()? {
                    step.write(f, depth + 1)?;
                    steps = tail;
                }
            }
            Op::Unary(op, arg) => {
                if op != "is unknown" {
                    f.push_str(op);
                }
                if op == "exists" {
                    f.push(' ');
                }
                let parens = matches!(op, "exists" | "!" | "is unknown")
                    || matches!(arg.read()?, Op::Unary(..) | Op::Binary(..));
                if parens {
                    f.push('(');
                }
                arg.write(f, 0, depth + 1)?;
                if parens {
                    f.push(')');
                }
                if op == "is unknown" {
                    f.push_str(" is unknown");
                }
            }
            Op::Binary(op, a, b) => {
                a.write(f, own, depth + 1)?;
                f.push(' ');
                f.push_str(op);
                f.push(' ');
                b.write(f, own + 1, depth + 1)?;
            }
            Op::Regex(arg, pattern, flags) => {
                arg.write(f, own, depth + 1)?;
                f.push_str(" like_regex ");
                append_quoted(pattern, f);
                if !flags.is_empty() {
                    f.push_str(" flag ");
                    append_quoted(flags, f);
                }
            }
        }
        if wrap {
            f.push(')');
        }
        Ok(())
    }
}

impl Access<'_> {
    fn write(self, f: &mut String, depth: usize) -> Result<()> {
        match self {
            Self::Field(s) => {
                f.push('.');
                append_quoted(s, f);
            }
            Self::Fields => f.push_str(".*"),
            Self::Elements => f.push_str("[*]"),
            Self::Descend(from, to) => {
                f.push_str(".**");
                let level = |n: u32| {
                    if n == u32::MAX {
                        "last".into()
                    } else {
                        n.to_string()
                    }
                };
                if (from, to) != (0, u32::MAX) {
                    f.push('{');
                    f.push_str(&level(from));
                    if from != to {
                        f.push_str(" to ");
                        f.push_str(&level(to));
                    }
                    f.push('}');
                }
            }
            Self::Filter(test) => {
                f.push_str("?(");
                test.write(f, 0, depth)?;
                f.push(')');
            }
            Self::Method(name, args) => {
                f.push('.');
                f.push_str(name);
                f.push('(');
                for (i, arg) in args.as_slice().iter().enumerate() {
                    if i != 0 {
                        f.push(',');
                    }
                    if matches!(name, "datetime" | "replace" | "ltrim" | "rtrim" | "btrim")
                        || (name == "split_part" && i == 0)
                    {
                        append_quoted(arg, f);
                    } else {
                        f.push_str(arg);
                    }
                }
                f.push(')');
            }
            Self::Index(indexes) => {
                f.push('[');
                for (i, pair) in indexes.enumerate() {
                    let (from, to) = pair?;
                    if i != 0 {
                        f.push(',');
                    }
                    from.write(f, 0, depth)?;
                    if let Some(to) = to {
                        f.push_str(" to ");
                        to.write(f, 0, depth)?;
                    }
                }
                f.push(']');
            }
        }
        Ok(())
    }
}
