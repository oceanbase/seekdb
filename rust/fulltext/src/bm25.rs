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

//! Relevance scoring over corpus statistics and individual postings.

const K1: f64 = 1.2;
const B: f64 = 0.75;
const MIN_IDF: f64 = 0.25;

pub const DEFAULT_AVERAGE_LENGTH: f64 = 10.0;

#[derive(Clone, Copy, Debug)]
pub enum DocumentCount {
    Exact(u64),
    Estimated(u64),
}

impl DocumentCount {
    pub const fn value(self) -> u64 {
        match self {
            Self::Exact(value) | Self::Estimated(value) => value,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum AverageLength {
    Estimated(f64),
    Default,
}

impl AverageLength {
    pub fn value(self) -> f64 {
        match self {
            Self::Estimated(value) => value.max(DEFAULT_AVERAGE_LENGTH),
            Self::Default => DEFAULT_AVERAGE_LENGTH,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CorpusStats {
    pub document_count: DocumentCount,
    pub average_length: AverageLength,
}

impl CorpusStats {
    pub fn term(self, document_frequency: DocumentCount) -> TermScorer {
        TermScorer {
            weight: query_weight(
                document_frequency.value() as f64,
                self.document_count.value() as f64,
            ),
            average_length: self.average_length.value(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TermScorer {
    weight: f64,
    average_length: f64,
}

impl TermScorer {
    pub fn score(self, frequency: u64, document_length: u64) -> f64 {
        score_with_weight(
            self.weight,
            frequency as f64,
            document_length as f64,
            self.average_length,
        )
    }

    /// The stored pair maximizes the reference contribution at average
    /// length one. At average A >= 1, replace the length term
    /// (1-b)+b*dl/A by its lower bound ((1-b)+b*dl)/A.
    pub fn block_upper_bound(self, reference_frequency: u64, reference_length: u64) -> f64 {
        if reference_frequency == 0 {
            return self.weight;
        }
        let frequency = reference_frequency as f64;
        let reference_norm = (1.0 - B + B * reference_length as f64) / self.average_length;
        let bound = self.weight * (frequency / (frequency + K1 * reference_norm));
        // The original pair was selected with binary64 arithmetic. Round
        // conservatively for both that selection and this recalculation.
        (bound + self.weight * (16.0 * f64::EPSILON)).min(self.weight)
    }

    /// Upper bound for any document, regardless of frequency or length.
    pub fn max_score(self) -> f64 {
        self.weight
    }
}

pub(crate) fn query_weight(df: f64, document_count: f64) -> f64 {
    let other_documents = (document_count - df).max(0.0);
    let idf = libm::log((other_documents + 0.5) / (df + 0.5));
    idf.max(MIN_IDF) * (1.0 + K1)
}

pub(crate) fn document_weight(tf: f64, normalized_length: f64) -> f64 {
    tf / (tf + K1 * (1.0 - B + B * normalized_length))
}

pub(crate) fn score_with_weight(
    weight: f64,
    frequency: f64,
    document_length: f64,
    average_length: f64,
) -> f64 {
    weight * document_weight(frequency, document_length / average_length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequent_terms_use_the_same_floor_when_the_corpus_estimate_underflows() {
        let stats = CorpusStats {
            document_count: DocumentCount::Estimated(2),
            average_length: AverageLength::Default,
        };
        let scorer = stats.term(DocumentCount::Exact(4));
        assert_eq!(scorer.max_score(), 0.55);
        assert_eq!(scorer.score(1, 10), 0.25);
        assert_eq!(scorer.score(0, 10), 0.0);
    }

    #[test]
    fn reference_pair_safely_bounds_a_different_query_time_winner() {
        let scorer = CorpusStats {
            document_count: DocumentCount::Exact(100),
            average_length: AverageLength::Estimated(100.0),
        }
        .term(DocumentCount::Exact(2));
        // At average length one, (1, 1) beats (10, 20). At the
        // execution average, the longer document contributes more.
        assert!(document_weight(1.0, 1.0) > document_weight(10.0, 20.0));
        assert!(scorer.score(1, 1) < scorer.score(10, 20));
        assert!(scorer.block_upper_bound(1, 1) >= scorer.score(10, 20));
    }

    #[test]
    fn score_uses_corpus_rarity_frequency_and_length() {
        let stats = CorpusStats {
            document_count: DocumentCount::Exact(100),
            average_length: AverageLength::Estimated(20.0),
        };
        let rare = stats.term(DocumentCount::Exact(2));
        let common = stats.term(DocumentCount::Exact(50));
        assert!((rare.score(1, 20) - 3.673765816303888).abs() < 1e-12);
        assert!(rare.score(1, 20) > common.score(1, 20));
        assert!(rare.score(3, 20) > rare.score(1, 20));
        assert!(rare.score(1, 10) > rare.score(1, 20));
        assert!(rare.max_score() >= rare.score(1_000_000, 1));
    }
}
