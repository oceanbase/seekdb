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

//! Visible database and table grants for one principal at a catalog version.

use crate::revision::{Revision, StoredValue};
use std::cmp::Reverse;
use std::collections::BTreeMap;

pub struct Grant {
    pub database: Vec<u8>,
    /// Empty for a database-level grant. Otherwise an exact table name.
    pub table: Vec<u8>,
    pub privileges: u8,
}

pub fn visible(
    upper: i64,
    revisions: impl IntoIterator<Item = (Grant, i64, bool)>,
) -> Option<Vec<Grant>> {
    let mut current = BTreeMap::new();
    for (grant, version, deleted) in revisions {
        if grant.database.is_empty() || version <= 0 {
            return None;
        }
        if version > upper {
            continue;
        }
        current
            .entry((grant.database, grant.table))
            .or_insert_with(Revision::default)
            .observe(version, || {
                if deleted {
                    StoredValue::Deleted
                } else {
                    StoredValue::Value(grant.privileges)
                }
            });
    }
    let mut visible = Vec::new();
    for ((database, table), revision) in current {
        match revision.value()? {
            StoredValue::Value(privileges) => visible.push(Grant {
                database,
                table,
                privileges,
            }),
            StoredValue::Deleted => {}
            StoredValue::Invalid => return None,
        }
    }
    Some(visible)
}

pub fn for_object(grants: &[Grant], database: &[u8], table: Option<&[u8]>) -> u8 {
    // A full cold catalog uses binary ascending names for equally specific patterns.
    let selected = grants
        .iter()
        .filter(|g| g.table.is_empty())
        .filter_map(|g| {
            let priority = database_match_priority(database, &g.database)?;
            Some((priority, g))
        })
        .max_by_key(|(priority, grant)| (*priority, Reverse(grant.database.as_slice())));
    let exact = grants
        .iter()
        .filter(|g| {
            !g.table.is_empty()
                && g.database == database
                && table.is_none_or(|name| g.table == name)
        })
        .fold(0, |mask, g| mask | g.privileges);
    selected.map_or(0, |(_, grant)| grant.privileges) | exact
}

fn database_match_priority(database: &[u8], pattern: &[u8]) -> Option<usize> {
    if !pattern
        .iter()
        .any(|byte| matches!(byte, b'%' | b'_' | b'\\'))
    {
        return (database == pattern).then_some(128);
    }
    let mut matches = vec![false; database.len() + 1];
    matches[0] = true;
    let mut priority = 128;
    let mut pattern = pattern.iter().copied().enumerate();
    while let Some((index, byte)) = pattern.next() {
        if matches!(byte, b'%' | b'_') {
            priority = priority.min((index + 1).min(127));
        }
        if byte == b'%' {
            for i in 1..matches.len() {
                matches[i] |= matches[i - 1];
            }
        } else {
            let character = match byte {
                b'_' => None,
                b'\\' => Some(pattern.next().map_or(byte, |(_, next)| next)),
                _ => Some(byte),
            };
            for i in (1..matches.len()).rev() {
                matches[i] =
                    matches[i - 1] && character.is_none_or(|value| value == database[i - 1]);
            }
            matches[0] = false;
        }
    }
    matches[database.len()].then_some(priority)
}
