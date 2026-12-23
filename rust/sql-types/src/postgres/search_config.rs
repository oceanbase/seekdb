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

//! Built-in text search configurations of the PostgreSQL 19 catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum SearchConfig {
    Simple = 3748,
    English = 13408,
}

impl SearchConfig {
    pub fn by_oid(id: u32) -> Option<Self> {
        match id {
            3748 => Some(Self::Simple),
            13408 => Some(Self::English),
            _ => None,
        }
    }

    pub fn parse_oid(raw: &str) -> Option<u32> {
        let name = raw.trim();
        if name == "-" {
            return Some(0);
        }
        if let Ok(id) = name.parse::<u32>() {
            return Some(id);
        }
        let lower = name.to_ascii_lowercase();
        let name = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
        match name {
            "simple" => Some(Self::Simple as u32),
            "english" => Some(Self::English as u32),
            _ => None,
        }
    }

    pub fn label(id: u32) -> String {
        match Self::by_oid(id) {
            Some(Self::Simple) => "simple".into(),
            Some(Self::English) => "english".into(),
            None if id == 0 => "-".into(),
            None => id.to_string(),
        }
    }
}

/// Dictionaries used by the built-in simple and English configurations.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum SearchDictionary {
    Simple = 3765,
    EnglishStem = 13407,
}

impl SearchDictionary {
    pub fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::EnglishStem => "english_stem",
        }
    }

    pub fn parse_oid(raw: &str) -> Option<u32> {
        let name = raw.trim().to_ascii_lowercase();
        match name.strip_prefix("pg_catalog.").unwrap_or(&name) {
            "-" => Some(0),
            "simple" => Some(Self::Simple as u32),
            "english_stem" => Some(Self::EnglishStem as u32),
            _ => name.parse().ok(),
        }
    }

    pub fn label(id: u32) -> String {
        if id == 0 { return "-".into(); }
        [Self::Simple, Self::EnglishStem].into_iter()
            .find(|d| *d as u32 == id).map_or_else(|| id.to_string(), |d| d.name().into())
    }
}
