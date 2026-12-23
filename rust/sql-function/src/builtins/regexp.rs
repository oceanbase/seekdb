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

//! PostgreSQL regular expression flags, constraints and capture iteration.
use fancy_regex::{Captures, Regex, RegexBuilder};
use sql_error::{Diagnostic, SqlState};

fn invalid(reason: &str) -> Box<Diagnostic> {
    Diagnostic::error(
        SqlState::INVALID_REGULAR_EXPRESSION,
        format!("invalid regular expression: {reason}"),
    ).into()
}

fn complexity() -> Box<Diagnostic> {
    invalid("regular expression is too complex")
}

#[derive(Clone)]
pub(crate) struct Pattern {
    pub(crate) source: String,
    expression: Regex,
    alternatives: Vec<Regex>,
    candidate: Option<regex::Regex>,
    pub(crate) global: bool,
}

// A {1,1} range supplies its own match preference, unlike {1}.
// Pass it to the repetition being captured even though the group
// itself will run exactly once.
fn prefer(body: &mut String, begin: usize, lazy: bool) {
    if let Ok(tree) =
        fancy_regex::Expr::parse_tree(body[begin..].strip_prefix("?:").unwrap_or(&body[begin..]))
    {
        if let fancy_regex::Expr::Repeat { greedy, .. } = tree.expr {
            if lazy && greedy {
                body.push('?');
            }
            if !lazy && !greedy {
                body.pop();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Syntax {
    Advanced,
    Basic,
    Extended,
    Literal,
}

// See PG's parse_re_flags and regc_lex.c:prefixes. Directors and embedded
// options are processed once, before lexing any atoms or constraints.
struct Options {
    syntax: Syntax,
    global: bool,
    insensitive: bool,
    expanded: bool,
    dot_newline: bool,
    multiline: bool,
}

impl Options {
    fn apply(&mut self, flags: &str, embedded: bool) -> Result<(), Box<Diagnostic>> {
        for flag in flags.chars() {
            match flag {
                'g' if !embedded => self.global = true,
                'i' => self.insensitive = true,
                'c' => self.insensitive = false,
                'q' => self.syntax = Syntax::Literal,
                'e' if embedded => self.syntax = Syntax::Extended,
                // External e clears REG_ADVANCED, which includes REG_EXTENDED.
                'b' | 'e' => self.syntax = Syntax::Basic,
                'x' => self.expanded = true,
                't' => self.expanded = false,
                'n' | 'm' | 'p' | 's' | 'w' => {
                    self.dot_newline = matches!(flag, 's' | 'w');
                    self.multiline = matches!(flag, 'n' | 'm' | 'w');
                }
                _ if embedded => return Err(invalid("invalid embedded option")),
                _ => return Err(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid regular expression option: \"{flag}\""),
                ).into()),
            }
        }
        Ok(())
    }

    fn parse<'a>(mut source: &'a str, flags: &str) -> Result<(Self, &'a str), Box<Diagnostic>> {
        let mut opt = Self {
            syntax: Syntax::Advanced, global: false, insensitive: false,
            expanded: false, dot_newline: true, multiline: false,
        };
        opt.apply(flags, false)?;
        if opt.syntax == Syntax::Literal {
            if opt.expanded || !opt.dot_newline || opt.multiline {
                return Err(invalid("invalid argument to regex function"));
            }
        } else if let Some(rest) = source.strip_prefix("***=") {
            opt.syntax = Syntax::Literal;
            source = rest;
        } else if let Some(rest) = source.strip_prefix("***:") {
            opt.syntax = Syntax::Advanced;
            source = rest;
        } else if source.starts_with("***") {
            return Err(invalid("quantifier operand invalid"));
        }
        if opt.syntax == Syntax::Advanced {
            if let Some(rest) = source.strip_prefix("(?").filter(|s| s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)) {
                let (options, body) = rest.split_once(')').ok_or_else(|| invalid("invalid embedded option"))?;
                opt.apply(options, true)?;
                source = body;
            }
        }
        if opt.syntax == Syntax::Literal {
            opt.expanded = false;
            opt.multiline = false;
            opt.dot_newline = true;
        }
        Ok((opt, source))
    }
}

fn translate(pattern: &str, syntax: Syntax, unicode: bool) -> Result<String, Box<Diagnostic>> {
    if syntax == Syntax::Literal {
        return Ok(regex::escape(pattern));
    }
    let word = if unicode { r"[\p{Alphabetic}\p{Nd}_]" } else { "[[:word:]]" };
    let mut out = String::with_capacity(pattern.len());
    let mut input = pattern.chars().peekable();
    let mut class = false;
    let mut lookaround = false;
    let mut stack = Vec::new();
    let mut nullable = 0usize;
    while let Some(c) = input.next() {
        let c = if syntax == Syntax::Basic && !class {
            match c {
                '(' | ')' | '{' | '}' | '+' | '?' | '|' => {
                    out.push('\\');
                    out.push(c);
                    continue;
                }
                '\\' if matches!(input.peek(), Some('(' | ')' | '{' | '}')) => input.next().unwrap(),
                _ => c,
            }
        } else {
            c
        };
        match c {
            '\\' => {
                let Some(next) = input.next() else {
                    return Err(invalid("invalid escape \\ sequence"));
                };
                match next {
                    '1'..='9' if syntax == Syntax::Basic && !class => {
                        out.push('\\');
                        out.push(next);
                    }
                    _ if syntax != Syntax::Advanced => {
                        out.push_str(&regex::escape(next.encode_utf8(&mut [0; 4])));
                    }
                    'm' if !class => out.push_str(&format!("(?<!{word})(?={word})")),
                    'M' if !class => out.push_str(&format!("(?<={word})(?!{word})")),
                    'y' if !class => out.push_str(&format!("(?:(?<!{word})(?={word})|(?<={word})(?!{word}))")),
                    'Y' if !class => out.push_str(&format!("(?:(?<!{word})(?!{word})|(?<={word})(?={word}))")),
                    'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                        let set = match next {
                            'd' | 'D' if unicode => r"\p{Nd}",
                            's' | 'S' if unicode => r"\p{White_Space}",
                            'd' | 'D' => "[:digit:]",
                            's' | 'S' => "[:space:]",
                            _ => &word[1..word.len()-1],
                        };
                        out.push('[');
                        if next.is_uppercase() { out.push('^'); }
                        out.push_str(set);
                        out.push(']');
                    }
                    'b' => out.push_str(r"\x08"),
                    'B' => out.push_str(r"\\"),
                    'Z' if !class => out.push_str(r"\z"),
                    '1'..='9' if lookaround && !class => {
                        return Err(invalid("invalid backreference number"))
                    }
                    'x' => {
                        let mut code = 0u32;
                        let mut any = false;
                        while let Some(digit) = input.peek().and_then(|c| c.to_digit(16)) {
                            input.next();
                            any = true;
                            code = code
                                .checked_mul(16)
                                .and_then(|v| v.checked_add(digit))
                                .ok_or_else(|| invalid("invalid escape \\ sequence"))?;
                        }
                        if !any || code > 0x7fff_fffe {
                            return Err(invalid("invalid escape \\ sequence"));
                        }
                        if char::from_u32(code).is_some() {
                            out.push_str(&format!(r"\x{{{code:X}}}"));
                        } else {
                            // PG's chr domain extends beyond Unicode. Such a
                            // literal cannot occur in a UTF-8 string.
                            out.push_str(r"[\x00&&\x01]");
                        }
                    }
                    _ => {
                        out.push('\\');
                        out.push(next);
                    }
                }
                continue;
            }
            '[' if class && input.peek() == Some(&':') => {
                input.next();
                let name: String = input.by_ref().take_while(|&ch| ch != ':').collect();
                if input.next() != Some(']') { return Err(invalid("brackets [] not balanced")); }
                match name.as_str() {
                    "alpha" if unicode => out.push_str(r"\p{Alphabetic}"),
                    "alnum" if unicode => out.push_str(r"\p{Alphabetic}\p{Nd}"),
                    "word" if unicode => out.push_str(r"\p{Alphabetic}\p{Nd}_"),
                    "digit" if unicode => out.push_str(r"\p{Nd}"),
                    "lower" if unicode => out.push_str(r"\p{Lowercase}"),
                    "upper" if unicode => out.push_str(r"\p{Uppercase}"),
                    "space" if unicode => out.push_str(r"\p{White_Space}"),
                    _ => out.push_str(&format!("[:{name}:]")),
                }
                continue;
            }
            '[' => class = true,
            ']' => class = false,
            '(' if !class => {
                if stack.len() >= 250 {
                    return Err(complexity());
                }
                stack.push((lookaround, out.len() + 1));
                if input.peek() == Some(&'?') {
                    let mut syntax = input.clone().skip(1);
                    lookaround |= match syntax.next() {
                        Some('=' | '!') => true,
                        Some('<') => matches!(syntax.next(), Some('=' | '!')),
                        _ => false,
                    };
                } else if lookaround {
                    out.push_str("(?:");
                    continue;
                }
            }
            ')' if !class => {
                let (outer, begin) = stack
                    .pop()
                    .ok_or_else(|| invalid("parentheses () not balanced"))?;
                lookaround = outer;
                if input.peek() == Some(&'{') && input.clone().take(5).eq("{1,1}".chars()) {
                    let lazy = input.clone().nth(5) == Some('?');
                    if matches!(&out[begin..], "" | "?:") {
                        // Empty segments occur at both ends of SQL patterns.
                        // They already consume exactly zero characters.
                        input.nth(4 + usize::from(lazy));
                    } else {
                        prefer(&mut out, begin, lazy);
                    }
                }
            }
            '{' if !class && input.peek().is_some_and(char::is_ascii_digit) => {
                let bounds = input
                    .clone()
                    .take(20)
                    .take_while(|c| *c != '}')
                    .collect::<String>();
                if input.clone().nth(bounds.len()) == Some('}') {
                    let (lo, hi) = bounds.split_once(',').unwrap_or((&bounds, &bounds));
                    if let Ok(lo) = lo.parse::<u64>() {
                        if lo > 255 || hi.parse::<u64>().is_ok_and(|hi| hi < lo || hi > 255) {
                            return Err(invalid("invalid repetition count(s)"));
                        }
                    }
                }
            }
            '*' | '?' if !class => {
                // Bound the number of possible transitions across adjacent
                // optional atoms before constructing an automaton.
                nullable += 1;
                if nullable.saturating_mul(nullable) > 4_000_000 {
                    return Err(complexity());
                }
            }
            _ if !class && !matches!(input.peek(), Some('*' | '?')) => nullable = 0,
            _ => {}
        }
        out.push(c);
    }
    if class {
        return Err(invalid("brackets [] not balanced"));
    }
    if !stack.is_empty() {
        return Err(invalid("parentheses () not balanced"));
    }
    Ok(out)
}

// When the alternatives share a capture layout, try every branch at
// its leftmost position and use the longest result on ties.
fn branches(pattern: &str) -> Vec<String> {
    if !pattern.contains('|') {
        return Vec::new();
    }
    let mut class = false;
    let mut escape = false;
    let mut depth = 0;
    let mut start = 0;
    let mut parts = vec![];
    for (offset, c) in pattern.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match c {
            '\\' => escape = true,
            '[' => class = true,
            ']' => class = false,
            '(' if !class => depth += 1,
            ')' if !class => depth -= 1,
            '|' if !class && depth == 0 => {
                parts.push(pattern[start..offset].to_owned());
                start = offset + 1;
            }
            _ => {}
        }
    }
    if start != 0 {
        parts.push(pattern[start..].to_owned());
    }
    parts
}

// PostgreSQL searches for candidate ranges before checking backrefs.
// For an empty referenced group the candidate consumes zero characters.
// A rejected candidate advances one character and stops at end-of-input.
fn empty_candidates(pattern: &str) -> Option<String> {
    if !pattern.contains("()") {
        return None;
    }
    let mut chars = pattern.chars().peekable();
    let mut groups = vec![false];
    let mut out = String::new();
    let mut changed = false;
    while let Some(c) = chars.next() {
        match c {
            '[' => return None,
            '(' if chars.peek() != Some(&'?') => groups.push(chars.peek() == Some(&')')),
            '\\' => {
                let next = chars.next()?;
                if let Some(d @ 1..=9) = next.to_digit(10) {
                    if !*groups.get(d as usize)? || chars.peek().is_some_and(char::is_ascii_digit) {
                        return None;
                    }
                    changed = true;
                    out.push_str("(?:)");
                } else {
                    out.push(c);
                    out.push(next);
                }
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    changed.then_some(out)
}

impl Pattern {
    pub(crate) fn compile(source: &str, flags: &str, collation: Option<sql_types::Oid>) -> Result<Self, Box<Diagnostic>> {
        let (options, body) = Options::parse(source, flags)?;
        let Options { syntax, global, insensitive, expanded, dot_newline, multiline } = options;
        let pattern = translate(body, syntax, collation == Some(sql_types::Oid::UNICODE_FAST_COLLATION))?;
        let build = |p: &str| {
            RegexBuilder::new(p)
                .case_insensitive(insensitive)
                .dot_matches_new_line(dot_newline)
                .multi_line(multiline)
                .ignore_whitespace(expanded)
                .backtrack_limit(1_000_000)
                .build()
                .map_err(|error| match error {
                    fancy_regex::Error::ParseError(_, fancy_regex::ParseError::InvalidBackref) =>
                        invalid("invalid backreference number"),
                    fancy_regex::Error::CompileError(cause)
                        if matches!(*cause, fancy_regex::CompileError::InvalidBackref(_)) =>
                        invalid("invalid backreference number"),
                    _ => invalid("invalid regular expression"),
                })
        };
        let expression = build(&pattern)?;
        // A single enclosing capture retains the same group numbers in
        // every branch. Do not split across repetitions or nested captures.
        let alternatives = if expanded || !pattern.contains('|') || pattern.contains("(?") {
            Vec::new()
        } else if expression.captures_len() == 1 {
            branches(&pattern).iter().map(|p| build(p)).collect::<Result<_, _>>()?
        } else if expression.captures_len() == 2 {
            let group = pattern.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
            group.map(branches).unwrap_or_default().iter()
                .map(|p| build(&format!("({p})"))).collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let candidate = empty_candidates(&pattern).and_then(|p| {
            regex::RegexBuilder::new(&p)
                .case_insensitive(insensitive)
                .dot_matches_new_line(dot_newline)
                .multi_line(multiline)
                .ignore_whitespace(expanded)
                .build()
                .ok()
        });
        Ok(Self {
            source: source.into(),
            expression,
            global,
            alternatives,
            candidate,
        })
    }

    pub(crate) fn is_match(&self, input: &str) -> Result<bool, Diagnostic> {
        if self.candidate.is_some() {
            return Ok(self.captures(input, 0)?.is_some());
        }
        self.expression.is_match(input).map_err(|_| *complexity())
    }

    pub(crate) fn captures<'a>(
        &self,
        input: &'a str,
        start: usize,
    ) -> Result<Option<Captures<'a, str>>, Diagnostic> {
        let mut result = self
            .expression
            .captures_from_pos(input, start)
            .map_err(|_| *complexity())?;
        let Some(mut best) = result.as_ref().and_then(|c| c.get(0)) else {
            return Ok(None);
        };
        if best.start() == input.len() && start < input.len() {
            if let Some(search) = &self.candidate {
                let mut pos = start;
                while let Some(end) = search.shortest_match_at(input, pos) {
                    let Some(next) = input[end..].chars().next() else {
                        break;
                    };
                    pos = end + next.len_utf8();
                    if pos == input.len() {
                        return Ok(None);
                    }
                }
            }
        }
        for branch in &self.alternatives {
            if let Some(captures) = branch
                .captures_from_pos(input, start)
                .map_err(|_| *complexity())?
            {
                let hit = captures.get(0).unwrap();
                if hit.start() == best.start() && hit.end() > best.end() {
                    best = hit;
                    result = Some(captures);
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn visit(
        &self,
        input: &str,
        first: usize,
        occurrence: usize,
        mut consume: impl FnMut(Captures<'_, str>),
    ) -> Result<(), Diagnostic> {
        // SQL positions count characters. Keep the complete string for
        // left anchors and lookbehind even with a non-default start.
        let Some(mut start) = input
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(input.len()))
            .nth(first - 1)
        else {
            return Ok(());
        };
        let mut index = 0;
        while let Some(captures) = self.captures(input, start)? {
            let whole = captures.get(0).unwrap();
            let empty = whole.start() == whole.end();
            start = whole.end();
            index += 1;
            if occurrence == 0 || occurrence == index {
                consume(captures);
            }
            if occurrence == index {
                break;
            }
            if empty {
                let Some(c) = input[start..].chars().next() else {
                    break;
                };
                start += c.len_utf8();
            }
        }
        Ok(())
    }
}

pub fn regexp_matches(
    input: &str,
    pattern: &str,
    flags: &str,
    set: bool,
    collation: Option<sql_types::Oid>,
) -> Result<Vec<Vec<Option<String>>>, Diagnostic> {
    let re = Pattern::compile(pattern, flags, collation).map_err(|e| *e)?;
    if re.global && !set {
        let mut report = Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            "regexp_match() does not support the \"global\" option",
        );
        report.hint = Some("Use the regexp_matches function instead.".into());
        return Err(report);
    }
    let mut results = Vec::new();
    re.visit(input, 1, usize::from(!re.global), |group| {
        let first = usize::from(group.len() > 1);
        results.push(
            (first..group.len())
                .map(|i| group.get(i).map(|v| v.as_str().to_owned()))
                .collect(),
        );
    })?;
    Ok(results)
}

/// A case-sensitive regexp with a leading absolute anchor can constrain
/// a byte-sorted name index. Stop at the first variable-width component.
pub fn regexp_prefix(pattern: &str) -> Option<(String, bool)> {
    use fancy_regex::{Assertion, Expr};
    fn append(node: &Expr, prefix: &mut String) -> bool {
        match node {
            Expr::Empty => true,
            Expr::Literal { val, casei: false } if prefix.len() + val.len() <= 64 => {
                prefix.push_str(val);
                true
            }
            Expr::Group(child) => append(child, prefix),
            Expr::Concat(parts) => parts.iter().all(|part| append(part, prefix)),
            Expr::Repeat { child, lo, hi, .. } => {
                for _ in 0..(*lo).min(64) {
                    let before = prefix.len();
                    if !append(child, prefix) || before == prefix.len() {
                        return false;
                    }
                }
                lo == hi && *lo <= 64
            }
            _ => false,
        }
    }
    let (options, body) = Options::parse(pattern, "").ok()?;
    if options.insensitive || options.expanded || options.multiline { return None; }
    let tree = Expr::parse_tree(&translate(body, options.syntax, false).ok()?).ok()?;
    let Expr::Concat(parts) = &tree.expr else {
        return None;
    };
    let [Expr::Assertion(Assertion::StartText), rest @ ..] = parts.as_slice() else {
        return None;
    };
    let mut prefix = String::new();
    let mut exact = false;
    for (i, part) in rest.iter().enumerate() {
        if matches!(part, Expr::Assertion(Assertion::EndText)) {
            exact = i + 1 == rest.len();
            break;
        }
        if !append(part, &mut prefix) {
            break;
        }
    }
    (!prefix.is_empty() && !prefix.contains(char::from(0))).then_some((prefix, exact))
}

use crate::{FunctionCall, FunctionError};
use values::ScalarValue;

fn report(error: Diagnostic) -> FunctionError {
    FunctionError::Function(Box::new(error))
}

fn number(
    call: &FunctionCall<'_>,
    index: usize,
    name: &str,
    default: i32,
    range: impl std::ops::RangeBounds<i32>,
) -> Result<usize, FunctionError> {
    let n = if index >= call.arguments().len() {
        default
    } else {
        call.int4(index)?
    };
    if !range.contains(&n) {
        return Err(report(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{name}\": {n}"),
        )));
    }
    Ok(n as usize)
}

fn flags(call: &FunctionCall<'_>, index: usize) -> Result<String, FunctionError> {
    if call.arguments().len() <= index {
        Ok(String::new())
    } else {
        Ok(call.text(index)?.into_owned())
    }
}

fn compile(source: &str, flags: &str, name: &str, collation: Option<sql_types::Oid>) -> Result<Pattern, Box<Diagnostic>> {
    let pattern = Pattern::compile(source, flags, collation)?;
    if pattern.global {
        return Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{name}() does not support the \"global\" option"),
        ).into());
    }
    Ok(pattern)
}

pub(crate) fn regexp_like(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let pattern = compile(&call.text(1)?, &flags(call, 2)?, "regexp_like", call.input_collation()).map_err(FunctionError::Function)?;
    Ok(ScalarValue::boolean(
        pattern.is_match(&call.text(0)?).map_err(report)?,
    ))
}

pub(crate) fn regexp_count(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let start = number(call, 2, "start", 1, 1..)?;
    let pattern = compile(&call.text(1)?, &flags(call, 3)?, "regexp_count", call.input_collation()).map_err(FunctionError::Function)?;
    let mut count = 0;
    pattern
        .visit(&call.text(0)?, start, 0, |_| count += 1)
        .map_err(report)?;
    Ok(ScalarValue::bigint(count))
}

pub(crate) fn regexp_search(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let position = call.return_type().oid() == sql_types::Oid::INT4;
    let start = number(call, 2, "start", 1, 1..)?;
    let occurrence = number(call, 3, "n", 1, 1..)?;
    let end = position && number(call, 4, "endoption", 0, 0..=1)? == 1;
    let option = 4 + usize::from(position);
    let group = number(call, option + 1, "subexpr", 0, 0..)?;
    let name = if position {
        "regexp_instr"
    } else {
        "regexp_substr"
    };
    let pattern = compile(&call.text(1)?, &flags(call, option)?, name, call.input_collation()).map_err(FunctionError::Function)?;
    let input = call.text(0)?;
    let mut matched = None;
    pattern
        .visit(&input, start, occurrence, |c| {
            matched = c.get(group).map(|m| m.range())
        })
        .map_err(report)?;
    match matched {
        Some(range) if position => {
            let byte = if end { range.end } else { range.start };
            Ok(ScalarValue::bigint(
                input[..byte].chars().count() as i64 + 1,
            ))
        }
        Some(range) => call.text_result(&input[range]),
        None if position => Ok(ScalarValue::bigint(0)),
        None => Ok(ScalarValue::NULL),
    }
}

pub(crate) fn regexp_match(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let groups = regexp_matches(&call.text(0)?, &call.text(1)?, &flags(call, 2)?, false, call.input_collation()).map_err(report)?;
    match groups.into_iter().next() {
        Some(parts) => call.text_result(&sql_types::postgres::Array::vector(1, parts).to_string()),
        None => Ok(ScalarValue::NULL),
    }
}

pub(crate) fn regexp_replace(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let flags = flags(call, 3)?;
    let re = Pattern::compile(&call.text(1)?, &flags, call.input_collation()).map_err(|mut error| {
        if flags.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            error.hint = Some("If you meant to use regexp_replace() with a start parameter, cast the fourth argument to integer explicitly.".into());
        }
        FunctionError::Function(error)
    })?;
    let input = call.value(0)?;
    if input.is_native_text() {
        let raw = input.as_bytes()?.ok_or(FunctionError::InvalidProgram)?;
        return super::extended::replace_native_text(raw, &re, &call.text(2)?).map_err(report);
    }
    let result = super::extended::replace_matches(&call.text(0)?, &re, &call.text(2)?, 1, usize::from(!re.global)).map_err(report)?;
    call.text_result(&result)
}

pub(crate) fn replace_at(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let start = number(call, 3, "start", 1, 1..)?;
    let occurrence = number(call, 4, "n", 1, 0..)?;
    let re = Pattern::compile(&call.text(1)?, &flags(call, 5)?, call.input_collation()).map_err(FunctionError::Function)?;
    let result =
        super::extended::replace_matches(&call.text(0)?, &re, &call.text(2)?, start, occurrence)
            .map_err(report)?;
    call.text_result(&result)
}

pub fn regexp_split(
    input: &str,
    pattern: &str,
    flags: &str,
    table: bool,
    collation: Option<sql_types::Oid>,
) -> Result<Vec<String>, Diagnostic> {
    let name = if table {
        "regexp_split_to_table"
    } else {
        "regexp_split_to_array"
    };
    let re = compile(pattern, flags, name, collation).map_err(|e| *e)?;
    let mut parts = Vec::new();
    let mut end = 0;
    re.visit(input, 1, 0, |captures| {
        let delimiter = captures.get(0).unwrap();
        // Ignore zero-width delimiters at the edges or immediately after
        // the preceding delimiter. Non-empty delimiters keep empty fields.
        if delimiter.start() == delimiter.end()
            && (delimiter.start() == end || delimiter.start() == input.len())
        {
            return;
        }
        parts.push(input[end..delimiter.start()].to_owned());
        end = delimiter.end();
    })?;
    parts.push(input[end..].to_owned());
    Ok(parts)
}

pub(crate) fn split_array(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let parts =
        regexp_split(&call.text(0)?, &call.text(1)?, &flags(call, 2)?, false, call.input_collation()).map_err(report)?;
    let array = sql_types::postgres::Array::vector(1, parts.into_iter().map(Some).collect());
    call.text_result(&array.to_string())
}

/// Convert SQL pattern syntax to a whole-string PostgreSQL ARE. An
/// escape-double-quote marks the boundaries of the substring to return.
fn similar_pattern(pattern: &str, escape: &str) -> Result<String, FunctionError> {
    let mut escapes = escape.chars();
    let escape = escapes.next();
    if escapes.next().is_some() {
        let mut error =
            Diagnostic::error(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid escape string");
        error.hint = Some("Escape string must be empty or one character.".into());
        return Err(report(error));
    }
    let mut out = String::from("^(?:");
    let mut escaped = false;
    let mut separators = 0;
    let mut brackets = 0;
    let mut position = 0;
    for c in pattern.chars() {
        if escaped {
            if c == '"' && brackets == 0 {
                match separators {
                    0 => out.push_str("){1,1}?("),
                    1 => out.push_str("){1,1}(?:"),
                    _ => return Err(report(Diagnostic::error(SqlState::INVALID_USE_OF_ESCAPE_CHARACTER,
                        "SQL regular expression may not contain more than two escape-double-quote separators"))),
                }
                separators += 1;
            } else {
                out.push('\\');
                out.push(c);
                position = 3;
            }
            escaped = false;
        } else if Some(c) == escape {
            escaped = true;
        } else if brackets > 0 {
            // A leading ] is literal, including after negation. Nested
            // POSIX classes must not terminate the enclosing bracket.
            match c {
                ']' if position > 2 => brackets -= 1,
                '[' => {
                    brackets += 1;
                    position = 3;
                }
                '^' => position += 1,
                _ => position = 3,
            }
            if c == '\\' {
                out.push('\\');
            }
            out.push(c);
        } else {
            match c {
                '[' => {
                    brackets = 1;
                    position = 1;
                    out.push(c);
                }
                '%' => out.push_str(".*"),
                '_' => out.push('.'),
                '(' => out.push_str("(?:"),
                '.' | '^' | '$' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
    }
    out.push_str(")$");
    Ok(out)
}

pub(crate) fn similar_to_escape(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let escape = if call.arguments().len() == 1 {
        "\\".into()
    } else {
        call.text(1)?
    };
    call.text_result(&similar_pattern(&call.text(0)?, &escape)?)
}

pub(crate) fn similar_substring(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let mut result = similar_extract(call);
    if let Err(FunctionError::Function(error)) = &mut result {
        error.context = Some(r#"SQL function "substring" statement 1"#.into());
    }
    result
}

fn similar_extract(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let source = similar_pattern(&call.text(1)?, &call.text(2)?)?;
    let re = Pattern::compile(&source, "", call.input_collation()).map_err(FunctionError::Function)?;
    let input = call.text(0)?;
    let found = re
        .captures(&input, 0)
        .map_err(report)?
        .and_then(|c| c.get(usize::from(c.len() > 1)));
    found.map_or(Ok(ScalarValue::NULL), |m| call.text_result(m.as_str()))
}
