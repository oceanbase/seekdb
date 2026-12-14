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

//! Time zone facts stored in the system catalog.

use crate::{read_transaction, CatalogTable, Error, ReadStatement, Result};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

static REFRESH_REQUESTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn request_refresh() {
    REFRESH_REQUESTED.store(true, Ordering::Release);
}

/// Coalesce log-stream activation notices. A notice arriving during a refresh
/// remains pending for the next iteration.
pub fn take_refresh_request() -> bool {
    REFRESH_REQUESTED.swap(false, Ordering::AcqRel)
}

/// Absent during bootstrap. Invalid persisted versions must stop the refresh.
fn version_at(reader: &ReadStatement<'_>) -> Result<Option<i64>> {
    reader.get(
        CatalogTable::SystemStatistics,
        b"current_timezone_version",
        &["value"],
        |row| {
            let bytes = row.bytes(0)?.ok_or(Error::Unexpected)?;
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or(Error::Unexpected)
        },
    )
}

/// A transition before it is installed in the process time zone cache.
pub struct Transition<'a> {
    pub zone: usize,
    pub name: &'a [u8],
    pub at: Option<i64>,
    pub kind: i32,
    pub offset: i32,
    pub is_dst: bool,
    pub abbreviation: &'a [u8],
}

struct Rule {
    kind: i64,
    offset: i32,
    is_dst: bool,
    abbreviation: Vec<u8>,
}

#[derive(Default)]
struct Catalog {
    names: Vec<(i64, Vec<u8>)>,
    rules: BTreeMap<i64, Vec<Rule>>,
    times: BTreeMap<(i64, i64), Vec<i64>>,
}

impl Catalog {
    fn read(statement: &ReadStatement<'_>) -> Result<Self> {
        let mut catalog = Self::default();
        statement.scan(
            CatalogTable::TimeZoneNames,
            &["time_zone_id", "name"],
            |row| {
                catalog.names.push((
                    row.integer(0)?.ok_or(Error::NullValue)?,
                    row.bytes(1)?.ok_or(Error::NullValue)?.to_vec(),
                ));
                Ok(())
            },
        )?;
        statement.scan(
            CatalogTable::TimeZoneTypes,
            &[
                "time_zone_id",
                "transition_type_id",
                "offset",
                "is_dst",
                "abbreviation",
            ],
            |row| {
                let zone = row.integer(0)?.ok_or(Error::NullValue)?;
                catalog.rules.entry(zone).or_default().push(Rule {
                    kind: row.integer(1)?.ok_or(Error::NullValue)?,
                    offset: row.integer(2)?.ok_or(Error::NullValue)? as i32,
                    is_dst: row.integer(3)?.ok_or(Error::NullValue)? != 0,
                    abbreviation: row.bytes(4)?.ok_or(Error::NullValue)?.to_vec(),
                });
                Ok(())
            },
        )?;
        statement.scan(
            CatalogTable::TimeZoneTransitions,
            &["time_zone_id", "transition_type_id", "transition_time"],
            |row| {
                let zone = row.integer(0)?.ok_or(Error::NullValue)?;
                let kind = row.integer(1)?.ok_or(Error::NullValue)?;
                let at = row.integer(2)?.ok_or(Error::NullValue)?;
                catalog.times.entry((zone, kind)).or_default().push(at);
                Ok(())
            },
        )?;
        Ok(catalog)
    }

    fn visit(mut self, mut publish: impl FnMut(Transition<'_>) -> Result<()>) -> Result<()> {
        // Equal source IDs retain the name primary key's collation order.
        // IDs are assigned before names with no matching type are discarded.
        self.names.sort_by_key(|(zone, _)| *zone);
        let mut first = 1;
        for names in self.names.chunk_by(|left, right| left.0 == right.0) {
            let zone = names[0].0;
            if let Some(rules) = self.rules.get(&zone) {
                let mut rows = Vec::new();
                let mut default: Option<&Rule> = None;
                for rule in rules {
                    if let Some(times) = self.times.get(&(zone, rule.kind)) {
                        rows.extend(times.iter().map(|&at| (Some(at), rule)));
                    } else if default.is_none_or(|previous| rule.kind < previous.kind) {
                        default = Some(rule);
                    }
                }
                if let Some(default) = default {
                    rows.push((None, default));
                }
                rows.sort_unstable_by_key(|&(at, _)| at);
                for (index, (_, name)) in names.iter().enumerate() {
                    for &(at, rule) in &rows {
                        publish(Transition {
                            zone: first + index,
                            name,
                            at,
                            kind: rule.kind as i32,
                            offset: rule.offset,
                            is_dst: rule.is_dst,
                            abbreviation: &rule.abbreviation,
                        })?;
                    }
                }
            }
            first += names.len();
        }
        Ok(())
    }
}

/// Look up the version and all newer rules at a single committed snapshot.
/// Write the process cache only after the engine read has finished successfully.
pub fn visit_newer(loaded: i64, publish: impl FnMut(Transition<'_>) -> Result<()>) -> Result<i64> {
    let (version, catalog) = read_transaction(|reader| {
        let version = version_at(reader)?.unwrap_or(-1);
        let catalog = if version > loaded {
            Some(Catalog::read(reader)?)
        } else {
            None
        };
        Ok((version, catalog))
    })?;
    if let Some(catalog) = catalog {
        catalog.visit(publish)?;
    }
    Ok(version)
}
