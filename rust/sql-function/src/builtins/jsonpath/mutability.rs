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

//! Equivalent of jspIsMutableWalker. A datetime value may be timezone
//! independent until it is compared with a value with a different offset policy.
use super::{parse, Expr, Oid, Step};

#[derive(Clone, Copy, PartialEq)]
enum Time {
    Other,
    Zoned,
    Local,
    Unknown,
}

pub fn path_is_mutable(path: &str, vars: &[(&str, Oid)]) -> bool {
    let Ok(path) = parse(path, &mut |_, _| {}) else {
        return true;
    };
    inspect(&path.expr, Time::Other, path.lax, vars).is_none()
}

// None means the expression can depend on the session. Track the type
// of @ inside a filter independently from the enclosing path's result.
fn inspect(expr: &Expr, current: Time, lax: bool, vars: &[(&str, Oid)]) -> Option<Time> {
    use Time::*;
    let visit = |expr: &Expr| inspect(expr, current, lax, vars);
    Some(match expr {
        Expr::Variable(name) => match vars.iter().find(|(n, _)| *n == name).map(|(_, ty)| *ty) {
            Some(Oid::DATE | Oid::TIME | Oid::TIMESTAMP) => Local,
            Some(Oid::TIME_WITH_TIME_ZONE | Oid::TIMESTAMPTZ) => Zoned,
            _ => Other,
        },
        Expr::Current => current,
        Expr::Unary(_, v) | Expr::Regex(v, ..) => {
            visit(v)?;
            Other
        }
        Expr::Binary(op, a, b) => {
            let (a, b) = (visit(a)?, visit(b)?);
            if matches!(*op, "==" | "!=" | "<" | ">" | "<=" | ">=")
                && a != Other
                && b != Other
                && (a == Unknown || b == Unknown || a != b)
            {
                return None;
            }
            Other
        }
        Expr::Access(base, steps) => {
            let mut status = visit(base)?;
            for step in steps {
                status = match step {
                    Step::Filter(predicate) => {
                        inspect(predicate, status, lax, vars)?;
                        status
                    }
                    Step::Index(ranges) => {
                        for (lo, hi) in ranges {
                            visit(lo)?;
                            if let Some(hi) = hi {
                                visit(hi)?;
                            }
                        }
                        if lax {
                            status
                        } else {
                            Other
                        }
                    }
                    Step::Elements if lax => status,
                    Step::Descend(None | Some((0, _))) => status,
                    Step::Method(name, args) => match name.as_str() {
                        "date" | "time" | "time_tz" | "timestamp" | "timestamp_tz" => return None,
                        "datetime" => match &args[..] {
                            [] => Unknown,
                            [Expr::String(template)] => {
                                let mut quoted = false;
                                let mut zone = false;
                                for (i, c) in template.char_indices() {
                                    if c == '"' {
                                        quoted = !quoted;
                                    }
                                    if !quoted
                                        && template[i..].get(..2).is_some_and(|s| {
                                            s.eq_ignore_ascii_case("TZ")
                                                || s.eq_ignore_ascii_case("OF")
                                        })
                                    {
                                        zone = true;
                                        break;
                                    }
                                }
                                if zone {
                                    Zoned
                                } else {
                                    Local
                                }
                            }
                            _ => Other,
                        },
                        _ => Other,
                    },
                    _ => Other,
                }
            }
            status
        }
        _ => Other,
    })
}

#[test]
fn dates_in_filters_and_subscripts() {
    let local = &[("v", Oid::DATE)];
    assert!(path_is_mutable("$.datetime() ? (@ == $v)", local));
    assert!(!path_is_mutable(
        r#"$.datetime("YYYY-MM-DD") ? (@ == $v)"#,
        local
    ));
    assert!(path_is_mutable(
        r#"$[0 to $.a ? (@.datetime("HH:MI TZH") == $v)]"#,
        local
    ));
    assert!(!path_is_mutable("$.datetime() == 1", local));
    assert!(path_is_mutable("$.date()", &[]));
}
