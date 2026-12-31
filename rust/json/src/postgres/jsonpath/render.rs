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

use super::{Expr, Path, Step};
use std::fmt::{self, Write};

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

fn quote(s: &str) -> String {
    serde_json::to_string(s).expect("JSON string")
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.lax {
            f.write_str("strict ")?;
        }
        self.expr.write(f, 7)
    }
}

impl Expr {
    fn write(&self, f: &mut fmt::Formatter<'_>, parent: u8) -> fmt::Result {
        let own = match self {
            Self::Binary(op, ..) => precedence(op),
            Self::Regex(..) => 3,
            _ => 7,
        };
        let wrap = own < parent;
        if wrap {
            f.write_char('(')?
        }
        match self {
            Self::Root => f.write_char('$')?,
            Self::Current => f.write_char('@')?,
            Self::Last => f.write_str("last")?,
            Self::Variable(s) => write!(f, "${}", quote(s))?,
            Self::Literal(s) => f.write_str(s)?,
            Self::Chain(base, steps) => {
                let parens = matches!(&**base,Self::Literal(n) if n.starts_with(|c:char|c.is_ascii_digit()||c=='-'))
                    || matches!(&**base, Self::Unary(..));
                if parens {
                    f.write_char('(')?
                }
                base.write(f, 7)?;
                if parens {
                    f.write_char(')')?
                }
                for step in steps {
                    step.write(f)?
                }
            }
            Self::Unary(op, arg) => {
                if *op != "is unknown" {
                    f.write_str(op)?
                }
                if *op == "exists" {
                    f.write_char(' ')?
                }
                let parens = matches!(*op, "exists" | "!" | "is unknown")
                    || matches!(**arg, Self::Unary(..) | Self::Binary(..));
                if parens {
                    f.write_char('(')?
                }
                arg.write(f, 0)?;
                if parens {
                    f.write_char(')')?
                }
                if *op == "is unknown" {
                    f.write_str(" is unknown")?
                }
            }
            Self::Binary(op, a, b) => {
                a.write(f, own)?;
                write!(f, " {op} ")?;
                b.write(f, own + 1)?;
            }
            Self::Regex(arg, pattern, flags) => {
                arg.write(f, own)?;
                write!(f, " like_regex {}", quote(pattern))?;
                if !flags.is_empty() {
                    write!(f, " flag {}", quote(flags))?
                }
            }
        }
        if wrap {
            f.write_char(')')?
        }
        Ok(())
    }
}
impl Step {
    fn write(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(s) => write!(f, ".{}", quote(s)),
            Self::Fields => f.write_str(".*"),
            Self::Elements => f.write_str("[*]"),
            Self::Descend(from, to) => {
                f.write_str(".**")?;
                let level = |n: u32| {
                    if n == u32::MAX {
                        "last".into()
                    } else {
                        n.to_string()
                    }
                };
                if (*from, *to) != (0, u32::MAX) {
                    write!(f, "{{{}", level(*from))?;
                    if from != to {
                        write!(f, " to {}", level(*to))?;
                    }
                    f.write_char('}')?;
                }
                Ok(())
            }
            Self::Filter(test) => {
                f.write_str("?(")?;
                test.write(f, 0)?;
                f.write_char(')')
            }
            Self::Method(name, args) => {
                write!(f, ".{name}(")?;
                for (i, arg) in args.iter().enumerate() {
                    if i != 0 {
                        f.write_char(',')?
                    }
                    if matches!(*name, "datetime" | "replace" | "ltrim" | "rtrim" | "btrim")
                        || (*name == "split_part" && i == 0)
                    {
                        f.write_str(&quote(arg))?
                    } else {
                        f.write_str(arg)?
                    }
                }
                f.write_char(')')
            }
            Self::Index(indexes) => {
                f.write_char('[')?;
                for (i, (from, to)) in indexes.iter().enumerate() {
                    if i != 0 {
                        f.write_char(',')?
                    }
                    from.write(f, 0)?;
                    if let Some(to) = to {
                        f.write_str(" to ")?;
                        to.write(f, 0)?
                    }
                }
                f.write_char(']')
            }
        }
    }
}
