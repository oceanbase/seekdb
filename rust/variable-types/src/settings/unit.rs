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

/// Storage units determine both accepted input and the text sent to clients.
#[derive(Clone, Copy)]
pub(super) enum Unit {
    Plain,
    Bytes,
    Kilobytes,
    Blocks,
    Milliseconds,
}

// Largest first so SHOW chooses the largest exact unit.
const SIZES: &[(&str, u64)] = &[("TB", 1 << 30), ("GB", 1 << 20), ("MB", 1 << 10), ("kB", 1)];
const TIMES: &[(&str, u64)] = &[
    ("d", 86_400_000),
    ("h", 3_600_000),
    ("min", 60_000),
    ("s", 1000),
    ("ms", 1),
];

impl Unit {
    pub(super) fn label(self) -> Option<&'static str> {
        match self {
            Self::Plain | Self::Bytes => None,
            Self::Kilobytes => Some("kB"),
            Self::Blocks => Some("8kB"),
            Self::Milliseconds => Some("ms"),
        }
    }

    pub(super) fn show(self, value: u64) -> String {
        let (amount, scales) = match self {
            Self::Kilobytes if value != 0 => (value, SIZES),
            Self::Blocks if value != 0 => (value * 8, SIZES),
            Self::Milliseconds if value != 0 => (value, TIMES),
            _ => return value.to_string(),
        };
        for &(suffix, scale) in scales {
            if amount.is_multiple_of(scale) {
                return format!("{}{suffix}", amount / scale);
            }
        }
        unreachable!("each scale table includes the base unit")
    }

    pub(super) fn parse(self, text: &str) -> Option<u64> {
        let (text, scales, base) = match self {
            Self::Plain => return text.parse().ok(),
            Self::Bytes => return parse_capacity(text),
            Self::Milliseconds => (text.trim(), TIMES, 1.0),
            Self::Kilobytes | Self::Blocks => {
                let text = text.trim();
                let base = if matches!(self, Self::Blocks) {
                    8.0
                } else {
                    1.0
                };
                (text.strip_prefix('+').unwrap_or(text), SIZES, base)
            }
        };
        let end = text
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(text.len());
        let amount = text[..end].parse::<f64>().ok()?;
        let scale = match text[end..].trim() {
            "" => base,
            "us" if matches!(self, Self::Milliseconds) => 0.001,
            "B" if matches!(self, Self::Blocks | Self::Kilobytes) => 1.0 / 1024.0,
            // PostgreSQL spells its units exactly so: kB, MB, GB, TB, B.
            suffix => scales.iter().find(|(name, _)| *name == suffix)?.1 as f64,
        };
        let value = (amount * scale / base).round_ties_even();
        (value < u64::MAX as f64).then_some(value as u64)
    }
}

const CAPACITY_UNITS: &[(&str, u64)] = &[
    ("", 1),
    ("b", 1),
    ("byte", 1),
    ("k", 1 << 10),
    ("kb", 1 << 10),
    ("m", 1 << 20),
    ("mb", 1 << 20),
    ("g", 1 << 30),
    ("gb", 1 << 30),
    ("t", 1 << 40),
    ("tb", 1 << 40),
    ("p", 1 << 50),
    ("pb", 1 << 50),
];

fn parse_capacity(text: &str) -> Option<u64> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(end);
    let amount = digits.parse::<u64>().ok()?;
    let (_, multiplier) = CAPACITY_UNITS
        .iter()
        .find(|(unit, _)| unit.eq_ignore_ascii_case(suffix))?;
    amount.checked_mul(*multiplier)
}
