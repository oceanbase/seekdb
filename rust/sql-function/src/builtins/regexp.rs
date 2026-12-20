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

fn invalid(reason: &str) -> Diagnostic {
    Diagnostic::error(
        SqlState::INVALID_REGULAR_EXPRESSION,
        format!("invalid regular expression: {reason}"),
    )
}

fn complexity() -> Diagnostic {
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
    if let Ok(tree) = fancy_regex::Expr::parse_tree(&body[begin..]) {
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

fn translate(pattern: &str) -> Result<String, Diagnostic> {
    let mut out = String::with_capacity(pattern.len());
    let mut input = pattern.chars().peekable();
    let mut class = false;
    let mut lookaround = false;
    let mut stack = Vec::new();
    let mut nullable = 0usize;
    while let Some(c) = input.next() {
        match c {
            '\\' => {
                let Some(next) = input.next() else {
                    return Err(invalid("invalid escape \\ sequence"));
                };
                match next {
                    'm' if !class => out.push_str(r"(?<!\w)(?=\w)"),
                    'M' if !class => out.push_str(r"(?<=\w)(?!\w)"),
                    'y' if !class => out.push_str(r"\b"),
                    'Y' if !class => out.push_str(r"\B"),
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
                    prefer(&mut out, begin, input.clone().nth(5) == Some('?'));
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
    pub(crate) fn compile(source: &str, flags: &str) -> Result<Self, Diagnostic> {
        let mut global = false;
        let mut literal = false;
        let mut insensitive = false;
        let mut dot_newline = true;
        let mut multiline = false;
        let mut expanded = false;
        for flag in flags.chars() {
            match flag {
                'g' => global = true,
                'i' => insensitive = true,
                'c' => insensitive = false,
                'q' => literal = true,
                'x' => expanded = true,
                't' => expanded = false,
                'n' | 'm' | 'p' | 's' | 'w' => {
                    dot_newline = matches!(flag, 's' | 'w');
                    multiline = matches!(flag, 'n' | 'm' | 'w');
                }
                _ => {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid regular expression option: \"{flag}\""),
                    ))
                }
            }
        }
        let pattern = if literal {
            regex::escape(source)
        } else {
            translate(source)?
        };
        let build = |p: &str| {
            RegexBuilder::new(p)
                .case_insensitive(insensitive)
                .dot_matches_new_line(dot_newline)
                .multi_line(multiline)
                .ignore_whitespace(expanded && !literal)
                .backtrack_limit(1_000_000)
                .build()
                .map_err(|_| invalid("invalid regular expression"))
        };
        let expression = build(&pattern)?;
        let alternatives = if expression.captures_len() == 1 && !expanded && !pattern.contains("(?")
        {
            branches(&pattern)
                .iter()
                .map(|p| build(p))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let candidate = empty_candidates(&pattern).and_then(|p| {
            regex::RegexBuilder::new(&p)
                .case_insensitive(insensitive)
                .dot_matches_new_line(dot_newline)
                .multi_line(multiline)
                .ignore_whitespace(expanded && !literal)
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
        self.expression.is_match(input).map_err(|_| complexity())
    }

    pub(crate) fn captures<'a>(
        &self,
        input: &'a str,
        start: usize,
    ) -> Result<Option<Captures<'a, str>>, Diagnostic> {
        let mut result = self
            .expression
            .captures_from_pos(input, start)
            .map_err(|_| complexity())?;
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
                .map_err(|_| complexity())?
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
        mut consume: impl FnMut(Captures<'_, str>),
    ) -> Result<(), Diagnostic> {
        let mut start = 0;
        while let Some(captures) = self.captures(input, start)? {
            let whole = captures.get(0).unwrap();
            let empty = whole.start() == whole.end();
            start = whole.end();
            consume(captures);
            if !self.global {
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
) -> Result<Vec<Vec<Option<String>>>, Diagnostic> {
    let re = Pattern::compile(pattern, flags)?;
    if re.global && !set {
        let mut report = Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            "regexp_match() does not support the \"global\" option",
        );
        report.hint = Some("Use the regexp_matches function instead.".into());
        return Err(report);
    }
    let mut results = Vec::new();
    re.visit(input, |group| {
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
    let tree = Expr::parse_tree(&translate(pattern).ok()?).ok()?;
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
