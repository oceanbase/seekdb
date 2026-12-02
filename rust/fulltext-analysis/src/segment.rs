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

use std::ops::Range;

use crate::{Character, config::AnalyzerKind};

#[expect(
    clippy::large_enum_variant,
    reason = "Keep the fixed ngram window inline to avoid a heap allocation per document"
)]
pub(super) enum Segmenter {
    Space {
        min: usize,
        max: usize,
        count: usize,
        word: Range<usize>,
    },
    English(Option<Range<usize>>),
    Ngram {
        min: usize,
        max: usize,
        head: usize,
        count: usize,
        window: [(usize, usize); 16],
    },
}

impl Segmenter {
    pub(super) fn new(kind: AnalyzerKind) -> Self {
        match kind {
            AnalyzerKind::Space { min, max } => Self::Space {
                min,
                max,
                count: 0,
                word: 0..0,
            },
            AnalyzerKind::English { .. } => Self::English(None),
            AnalyzerKind::Ngram { min, max } => Self::Ngram {
                min,
                max,
                head: 0,
                count: 0,
                window: [(0, 0); 16],
            },
            AnalyzerKind::Ik { .. } => unreachable!("IK uses separate arbitration"),
        }
    }

    pub(super) fn push<E>(
        &mut self,
        unit: Character,
        base: usize,
        emit: &mut impl FnMut(Range<usize>) -> Result<(), E>,
    ) -> Result<bool, E> {
        match self {
            Self::Space { count, word, .. } if unit.word => {
                if *count == 0 {
                    word.start = base + unit.start;
                }
                *count += 1;
                word.end = base + unit.end;
            }
            Self::Space { .. } => self.finish(emit)?,
            _ if !unit.valid => return Ok(false),
            Self::English(word) if !unit.english_delimiter => {
                if let Some(first) = unit.first_alnum {
                    let last = unit.last_alnum.unwrap_or(first);
                    word.get_or_insert(base + first..base + first).end = base + last + 1;
                }
            }
            Self::English(_) => self.finish(emit)?,
            Self::Ngram {
                count,
                head,
                max,
                min,
                window,
            } if unit.word => {
                window[(*head + *count) % window.len()] = (base + unit.start, base + unit.end);
                *count += 1;
                if *count == *max {
                    emit_ngrams(window, *head, *min, *count, emit)?;
                    *head = (*head + 1) % window.len();
                    *count -= 1;
                }
            }
            Self::Ngram { .. } => self.finish(emit)?,
        }
        Ok(true)
    }

    pub(super) fn finish<E>(
        &mut self,
        emit: &mut impl FnMut(Range<usize>) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Space {
                min,
                max,
                count,
                word,
            } => {
                if (*min..=*max).contains(count) {
                    emit(word.clone())?;
                }
                *count = 0;
            }
            Self::English(word) => {
                if let Some(span) = word.take() {
                    emit(span)?;
                }
            }
            Self::Ngram {
                min,
                head,
                count,
                window,
                ..
            } => {
                while *count >= *min {
                    emit_ngrams(window, *head, *min, *count, emit)?;
                    *head = (*head + 1) % window.len();
                    *count -= 1;
                }
                *count = 0;
            }
        }
        Ok(())
    }
}

fn emit_ngrams<E>(
    window: &[(usize, usize); 16],
    head: usize,
    min: usize,
    count: usize,
    emit: &mut impl FnMut(Range<usize>) -> Result<(), E>,
) -> Result<(), E> {
    let start = window[head].0;
    for len in min..=count {
        emit(start..window[(head + len - 1) % window.len()].1)?;
    }
    Ok(())
}
