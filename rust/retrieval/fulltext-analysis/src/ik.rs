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

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::dictionary::{self, Trie};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Letter,
    Number,
    Chinese,
    OtherCjk,
    Delimiter,
}

#[derive(Clone, Copy)]
struct Symbol {
    value: char,
    kind: Kind,
    start: usize,
}

impl Symbol {
    fn new(value: char, start: usize) -> Self {
        let kind = match value {
            'a'..='z' | 'A'..='Z' | 'Ａ'..='Ｚ' | 'ａ'..='ｚ' => Kind::Letter,
            '0'..='9' | '０'..='９' => Kind::Number,
            '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{3400}'..='\u{4dbf}' => {
                Kind::Chinese
            }
            '\u{ff00}'..='\u{ffef}'
            | '\u{ac00}'..='\u{d7af}'
            | '\u{1100}'..='\u{11ff}'
            | '\u{3130}'..='\u{318f}'
            | '\u{3040}'..='\u{309f}'
            | '\u{30a0}'..='\u{30ff}'
            | '\u{31f0}'..='\u{31ff}' => Kind::OtherCjk,
            _ => Kind::Delimiter,
        };
        Self { value, kind, start }
    }

    fn connector(self) -> char {
        let code = self.value as u32;
        if (0xff01..0xff5f).contains(&code) {
            char::from_u32(code - 0xfee0).unwrap()
        } else {
            self.value
        }
    }

    fn chinese_number(self) -> bool {
        "一二两三四五六七八九十零壹贰叁肆伍陆柒捌玖拾百千万亿佰仟萬億兆卅廿".contains(self.value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TokenKind {
    Arabic,
    ChineseNumber,
    Count,
    Word,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    start: usize,
    end: usize,
    characters: usize,
    kind: TokenKind,
}

impl Token {
    fn new(start: usize, end: usize, kind: TokenKind) -> Self {
        Self {
            start,
            end,
            characters: end - start,
            kind,
        }
    }

    fn overlaps(self, later: Self) -> bool {
        later.start < self.end
    }
}

// Equal spans keep the first candidate. Generation emits letter candidates,
// quantifiers, then dictionary matches for each character.
type Candidates = BTreeMap<(usize, Reverse<usize>), Token>;

fn insert(candidates: &mut Candidates, token: Token) {
    candidates
        .entry((token.start, Reverse(token.end)))
        .or_insert(token);
}

#[derive(Default)]
struct LetterRuns {
    letter: Option<usize>,
    mixed: Option<usize>,
    number: Option<Token>,
    trailing_connectors: usize,
}

impl LetterRuns {
    fn push(&mut self, i: usize, symbol: Symbol, last: bool, out: &mut Candidates) {
        let letter = symbol.kind == Kind::Letter;
        let number = symbol.kind == Kind::Number;
        let mix_character = letter || number;
        if letter {
            self.letter.get_or_insert(i);
        }
        if (!letter || last)
            && let Some(start) = self.letter.take()
        {
            insert(
                out,
                Token::new(start, i + usize::from(letter), TokenKind::Word),
            );
        }

        let numeric_connector = matches!(symbol.connector(), ',' | '.');
        if number {
            let token = self
                .number
                .get_or_insert(Token::new(i, i, TokenKind::Arabic));
            token.end = i + 1;
            token.characters += self.trailing_connectors + 1;
            self.trailing_connectors = 0;
        } else if symbol.kind == Kind::Delimiter && numeric_connector {
            self.trailing_connectors += usize::from(self.number.is_some());
        }
        if (last || (!number && (symbol.kind != Kind::Delimiter || !numeric_connector)))
            && let Some(mut token) = self.number.take()
        {
            if !numeric_connector {
                token.characters += self.trailing_connectors;
            }
            self.trailing_connectors = 0;
            insert(out, token);
        }

        let mix_connector = symbol.kind == Kind::Delimiter
            && matches!(symbol.connector(), '#' | '&' | '+' | '-' | '.' | '@' | '_');
        if mix_character {
            self.mixed.get_or_insert(i);
        }
        if (last || (!mix_character && !mix_connector))
            && let Some(start) = self.mixed.take()
        {
            let end = i + usize::from(mix_character || mix_connector);
            insert(out, Token::new(start, end, TokenKind::Word));
        }
    }
}

#[derive(Default)]
struct Hits(Vec<(usize, u32)>);

impl Hits {
    fn advance(
        &mut self,
        trie: &Trie,
        symbol: Symbol,
        i: usize,
        kind: TokenKind,
        out: &mut Candidates,
    ) {
        self.0.retain_mut(|(start, head)| {
            let Some(node) = trie.advance(*head, symbol.value) else {
                return false;
            };
            *head = node;
            if trie.is_word(node) {
                insert(out, Token::new(*start, i + 1, kind));
            }
            true
        });
        if let Some(node) = trie.advance(Trie::ROOT, symbol.value) {
            self.0.push((i, node));
            if trie.is_word(node) {
                insert(out, Token::new(i, i + 1, kind));
            }
        } else if kind == TokenKind::Count {
            self.0.clear();
        }
    }
}

fn candidates<E>(
    symbols: &[Symbol], mut reserve: impl FnMut(usize) -> Result<(), E>,
) -> Result<Candidates, E> {
    // Include tree entries, token chains, and the work vectors for overlap resolution.
    const CANDIDATE_BYTES: usize = 3 * size_of::<(usize, Reverse<usize>, Token)>()
        + 6 * size_of::<Token>() + 2 * size_of::<usize>();
    let mut charged = 0;
    let mut charge = |count| {
        reserve((count - charged) * CANDIDATE_BYTES)?;
        charged = count;
        Ok(())
    };
    let dictionaries = dictionary::built_in();
    let mut candidates = BTreeMap::new();
    let mut letters = LetterRuns::default();
    let mut numeral = None;
    let mut counts = Hits::default();
    let mut words = Hits::default();
    for (i, &symbol) in symbols.iter().enumerate() {
        if i % 1024 == 0 {
            charge(candidates.len())?;
        }
        let last = i + 1 == symbols.len();
        letters.push(i, symbol, last, &mut candidates);
        let chinese_number = symbol.chinese_number();
        if chinese_number {
            numeral.get_or_insert(i);
        }
        if (!chinese_number || last)
            && let Some(start) = numeral.take()
        {
            insert(
                &mut candidates,
                Token::new(
                    start,
                    i + usize::from(chinese_number),
                    TokenKind::ChineseNumber,
                ),
            );
        }
        let preceding_number = candidates.last_key_value().is_some_and(|(_, token)| {
            matches!(token.kind, TokenKind::Arabic | TokenKind::ChineseNumber) && token.end == i
        });
        if numeral.is_some() || !counts.0.is_empty() || preceding_number {
            if symbol.kind == Kind::Chinese {
                counts.advance(
                    &dictionaries.quantifiers,
                    symbol,
                    i,
                    TokenKind::Count,
                    &mut candidates,
                );
            } else {
                counts.0.clear();
            }
        }

        if symbol.kind == Kind::Delimiter {
            words.0.clear();
        } else {
            words.advance(
                &dictionaries.main,
                symbol,
                i,
                TokenKind::Word,
                &mut candidates,
            );
        }
    }
    charge(candidates.len())?;
    Ok(candidates)
}

fn ranking(tokens: &[Token], offsets: &[usize]) -> (usize, Reverse<usize>, usize, usize, i64, i64) {
    let start = offsets[tokens[0].start];
    let end = offsets[tokens[tokens.len() - 1].end];
    let mut covered = 0;
    let mut product = 1i64;
    let mut position = 0i64;
    for (i, token) in tokens.iter().enumerate() {
        covered += offsets[token.end] - offsets[token.start];
        product = product.wrapping_mul(token.characters as i64);
        position = position.wrapping_add(((i + 1) * token.characters) as i64);
    }
    (
        covered,
        Reverse(tokens.len()),
        end - start,
        end,
        product,
        position,
    )
}

fn alternatives(options: &[Token], offsets: &[usize]) -> Vec<Token> {
    let mut selection: Vec<Token> = Vec::new();
    let mut conflicts = Vec::new();
    for (i, &token) in options.iter().enumerate() {
        if selection.last().is_some_and(|last| last.overlaps(token)) {
            conflicts.push(i);
        } else {
            selection.push(token);
        }
    }
    let mut best = selection.clone();
    let mut best_score = ranking(&best, offsets);
    for index in conflicts.into_iter().rev() {
        let token = options[index];
        while selection.last().is_some_and(|last| last.overlaps(token)) {
            selection.pop();
        }
        for &token in &options[index..] {
            if selection.last().is_none_or(|last| !last.overlaps(token)) {
                selection.push(token);
            }
        }
        let score = ranking(&selection, offsets);
        if score > best_score {
            best.clone_from(&selection);
            best_score = score;
        }
    }
    best
}

fn chains(candidates: Candidates, offsets: &[usize], smart: bool) -> BTreeMap<usize, Vec<Token>> {
    let mut result = BTreeMap::new();
    let mut existing = Vec::new();
    let mut end = 0;
    let mut save = |chain: Vec<Token>| {
        let chosen = if smart && chain.len() > 1 {
            alternatives(&chain, offsets)
        } else {
            chain
        };
        result.insert(chosen[0].start, chosen);
    };
    for (_, token) in candidates {
        if token.start >= end && !existing.is_empty() {
            save(std::mem::take(&mut existing));
        }
        end = end.max(token.end);
        existing.push(token);
    }
    if !existing.is_empty() {
        save(existing);
    }
    result
}

fn single(symbol: Symbol, kind: Kind, i: usize, output: &mut Vec<Token>) {
    if kind == Kind::Chinese
        || (kind == Kind::OtherCjk && !(0xff01..0xff5f).contains(&(symbol.value as u32)))
    {
        output.push(Token::new(i, i + 1, TokenKind::Word));
    }
}

fn resolve(symbols: &[Symbol], mut chains: BTreeMap<usize, Vec<Token>>) -> Vec<Token> {
    let mut i = 0;
    let mut output = Vec::new();
    while i < symbols.len() {
        let kind = symbols[i].kind;
        if let Some(chain) = chains.remove(&i) {
            for token in chain {
                while i < token.start {
                    single(symbols[i], kind, i, &mut output);
                    i += 1;
                }
                output.push(token);
                i = token.end;
            }
        } else {
            single(symbols[i], kind, i, &mut output);
            i += 1;
        }
    }
    output
}

pub(super) enum Step {
    Workspace(usize),
    Token(Range<usize>),
}

pub(super) fn segment<E>(
    input: &str,
    smart: bool,
    mut emit: impl FnMut(Step) -> Result<(), E>,
) -> Result<(), E> {
    let characters = input.chars().count();
    // Include symbols, offsets, and the output vector's fallback single-character tokens.
    let per_character = size_of::<Symbol>() + size_of::<usize>() + 2 * size_of::<Token>();
    emit(Step::Workspace(characters.saturating_mul(per_character)
        .saturating_add(size_of::<usize>())))?;
    let mut symbols = Vec::with_capacity(characters);
    symbols.extend(input.char_indices().map(|(i, c)| Symbol::new(c, i)));
    let mut offsets = Vec::with_capacity(characters + 1);
    offsets.extend(symbols.iter().map(|symbol| symbol.start));
    offsets.push(input.len());
    let candidates = candidates(&symbols, |bytes| emit(Step::Workspace(bytes)))?;
    let chains = chains(candidates, &offsets, smart);
    let mut words = resolve(&symbols, chains).into_iter().peekable();
    while let Some(mut token) = words.next() {
        if smart {
            if token.kind == TokenKind::Arabic
                && words.peek().is_some_and(|next| {
                    token.end == next.start
                        && matches!(next.kind, TokenKind::ChineseNumber | TokenKind::Count)
                })
            {
                token.end = words.next().unwrap().end;
            }
            if words
                .peek()
                .is_some_and(|next| token.end == next.start && next.kind == TokenKind::Count)
            {
                token.end = words.next().unwrap().end;
            }
        }
        emit(Step::Token(offsets[token.start]..offsets[token.end]))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze(input: &str, smart: bool) -> Vec<&str> {
        let mut spans = Vec::new();
        segment(input, smart, |step| {
            if let Step::Token(span) = step {
                spans.push(span);
            }
            Ok::<_, ()>(())
        })
        .unwrap();
        spans.into_iter().map(|span| &input[span]).collect()
    }

    #[test]
    fn smart_resolves_overlaps_and_compounds_numbers() {
        assert_eq!(
            analyze("中华人民共和国人民大会堂", true),
            ["中华人民共和国", "人民大会堂"]
        );
        assert_eq!(
            analyze(
                "OceanBase是一款非常稳定数据库，在110个星球上都非常著名，这简直难以置信",
                true
            ),
            [
                "OceanBase",
                "是",
                "一款",
                "非常",
                "稳定",
                "数据库",
                "在",
                "110个",
                "星球",
                "上",
                "都",
                "非常",
                "著名",
                "这简直",
                "难以置信"
            ]
        );
    }

    #[test]
    fn mixed_languages_preserve_ik_mode_semantics() {
        assert_eq!(
            analyze("1.5公斤中华人民共和国 はな 你好嗎", true),
            ["1.5公斤", "中华人民共和国", "は", "な", "你好", "嗎"],
        );
        let mut words = analyze("abc-12公斤中华人民共和国 はな 你好嗎", false);
        let mut expected = [
            "公斤",
            "共和国",
            "な",
            "中",
            "人民共和国",
            "中华人民",
            "12",
            "abc-12",
            "嗎",
            "共和",
            "国",
            "斤",
            "中华",
            "abc",
            "中华人民共和国",
            "は",
            "你好",
            "华人",
            "人民",
        ];
        words.sort_unstable();
        expected.sort_unstable();
        assert_eq!(words, expected);
    }

    #[test]
    fn long_documents_emit_each_term_once() {
        let input = "中华人民共和国 ".repeat(200);
        let words = analyze(&input, true);
        assert_eq!(words, vec!["中华人民共和国"; 200]);
    }

    #[test]
    fn max_word_keeps_overlapping_dictionary_terms() {
        let mut words = analyze("中华人民共和国人民大会堂", false);
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), 14, "{words:?}");
        assert!(words.contains(&"中华"));
        assert!(words.contains(&"人民大会堂"));
        assert!(words.contains(&"中华人民共和国"));
    }
}
