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

//! Resolve a transaction overlay against a read iterator's pinned SSTables.

use transaction::{PhysicalRowVersion, RowSource, VisibleVersion};

const OWN_PENDING_VERSION: u64 = i64::MAX as u64;

#[derive(Clone, Copy)]
pub struct DeltaBase {
    /// The oldest resident mutation contributing columns to the patch.
    /// Zero is an own-write sequence without a committed version.
    pub version: u64,
    pub sequence: u64,
}

impl DeltaBase {
    fn follows(self, candidate: MinorRow) -> bool {
        let precedes_sequence = candidate.sequence != 0 && candidate.sequence < self.sequence;
        if self.version == 0 {
            candidate.version != OWN_PENDING_VERSION || precedes_sequence
        } else {
            candidate.version < self.version
                || (candidate.version == self.version && precedes_sequence)
        }
    }
}

#[derive(Clone, Copy)]
pub struct Overlay {
    pub version: VisibleVersion,
    pub delta: Option<DeltaBase>,
}

impl Overlay {
    pub(crate) fn valid(self) -> bool {
        self.delta.is_none_or(|base| {
            base.sequence > 0
                && match self.version {
                    VisibleVersion::OwnWrite => true,
                    VisibleVersion::Committed { version } => {
                        base.version > 0 && base.version <= version
                    }
                }
        })
    }
}

pub enum TableKind {
    Major { snapshot: i64, physical_upper: i64 },
    Minor,
    Other,
}

pub struct RowTable {
    pub kind: TableKind,
    pub committed_upper: i64,
    pub transaction_upper: i64,
    pub has_pending: bool,
}

pub struct PinnedRead {
    pub major_snapshot: u64,
    pub major_physical_upper: u64,
    pub publication: Option<(u64, u64)>,
    pub coverage_eligible: bool,
    pub filters_truncated_rows: bool,
    pub has_pending: bool,
}

#[derive(Clone, Copy)]
pub struct ReadHistory {
    pub major_snapshot: u64,
    pub major_upper: u64,
    pub physical_upper: u64,
    pub certified: Option<(u64, u64)>,
    pub probe_eligible: bool,
    pub simple_base: bool,
    pub filters_truncated_rows: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeChoice {
    Physical,
    Overlay,
    ProbeMinor,
    Invalid,
    Unsupported,
}

#[derive(Clone, Copy)]
pub struct MinorRow {
    /// Zero indicates that no visible minor row was found.
    pub version: u64,
    pub sequence: u64,
    pub deleted: bool,
    pub resolved_pending: bool,
}

pub enum Probe {
    NoPhysicalKey,
    Unread,
    Observed(MinorRow),
}

impl PinnedRead {
    pub fn history(self, tables: impl IntoIterator<Item = RowTable>) -> Option<ReadHistory> {
        let major_upper = if self.coverage_eligible {
            self.major_physical_upper
        } else {
            self.major_snapshot
        };
        let mut declared = self.major_snapshot;
        let mut physical = major_upper;
        let mut regular = true;
        let mut certified = self
            .publication
            .filter(|&(_, through)| self.coverage_eligible && major_upper <= through);
        for table in tables {
            let snapshot = match table.kind {
                TableKind::Major { snapshot, .. } => snapshot,
                _ => 0,
            };
            let nominal = table
                .committed_upper
                .max(table.transaction_upper)
                .max(snapshot);
            let declared_upper = u64::try_from(nominal).ok()?;
            let bound = match table.kind {
                TableKind::Major { physical_upper, .. } if self.coverage_eligible => {
                    u64::try_from(physical_upper).ok()?
                }
                _ => declared_upper,
            };
            declared = declared.max(declared_upper);
            physical = physical.max(bound);
            certified = certified.filter(|&(_, through)| {
                !matches!(table.kind, TableKind::Other) && !table.has_pending && bound <= through
            });
            regular &= matches!(table.kind, TableKind::Minor)
                || (matches!(table.kind, TableKind::Major { .. })
                    && declared_upper <= self.major_snapshot);
        }
        Some(ReadHistory {
            major_snapshot: self.major_snapshot,
            major_upper,
            physical_upper: if regular { physical } else { declared },
            certified,
            probe_eligible: regular && self.coverage_eligible && !self.filters_truncated_rows,
            simple_base: regular && !self.has_pending,
            filters_truncated_rows: self.filters_truncated_rows,
        })
    }
}

impl ReadHistory {
    pub fn resolve(self, overlay: Overlay, probe: Probe) -> MergeChoice {
        use MergeChoice::{Invalid, Overlay as UseOverlay, Physical, ProbeMinor, Unsupported};
        if !overlay.valid() {
            return Invalid;
        }
        let own = matches!(overlay.version, VisibleVersion::OwnWrite);
        if own && overlay.delta.is_none() {
            return UseOverlay;
        }
        let committed = match overlay.version {
            VisibleVersion::Committed { version } => version,
            VisibleVersion::OwnWrite => 0,
        };
        if !own
            && self.filters_truncated_rows
            && self
                .certified
                .is_some_and(|(from, through)| from < committed && committed <= through)
        {
            return Physical;
        }

        let can_probe = self.probe_eligible && (own || committed > self.major_snapshot);
        let covered_before = self.certified.map_or(self.physical_upper, |(from, _)| from);
        let source = match overlay
            .version
            .select_row_source(PhysicalRowVersion::AtMost(covered_before))
        {
            Ok(source) => source,
            Err(_) if can_probe => match probe {
                Probe::Unread => return ProbeMinor,
                Probe::NoPhysicalKey => {
                    match overlay
                        .version
                        .select_row_source(PhysicalRowVersion::AtMost(self.major_upper))
                    {
                        Ok(source) => source,
                        Err(_) => return Unsupported,
                    }
                }
                Probe::Observed(row) => {
                    if row.resolved_pending && row.version == committed {
                        RowSource::Transaction
                    } else {
                        let version = if row.version == 0 {
                            PhysicalRowVersion::AtMost(self.major_upper)
                        } else {
                            PhysicalRowVersion::Exact(row.version)
                        };
                        match overlay.version.select_row_source(version) {
                            Ok(RowSource::Transaction) => RowSource::Transaction,
                            Ok(RowSource::Physical) if row.deleted || row.resolved_pending => {
                                RowSource::Physical
                            }
                            _ => return Unsupported,
                        }
                    }
                }
            },
            Err(_) => return Unsupported,
        };
        if source == RowSource::Physical {
            return Physical;
        }
        let Some(base) = overlay.delta else {
            return UseOverlay;
        };
        if self.simple_base && (base.version == 0 || self.physical_upper < base.version) {
            return UseOverlay;
        }
        if !can_probe || (base.version > 0 && self.major_upper >= base.version) {
            return Unsupported;
        }
        match probe {
            Probe::Unread => ProbeMinor,
            Probe::Observed(row) if base.follows(row) => UseOverlay,
            Probe::Observed(_) | Probe::NoPhysicalKey => Unsupported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> ReadHistory {
        ReadHistory {
            major_snapshot: 50,
            major_upper: 40,
            physical_upper: 100,
            certified: None,
            probe_eligible: true,
            simple_base: false,
            filters_truncated_rows: false,
        }
    }

    fn point(version: VisibleVersion, base: Option<(u64, u64)>) -> Overlay {
        Overlay {
            version,
            delta: base.map(|(version, sequence)| DeltaBase { version, sequence }),
        }
    }

    fn observed(version: u64, sequence: u64, deleted: bool, resolved_pending: bool) -> Probe {
        Probe::Observed(MinorRow {
            version,
            sequence,
            deleted,
            resolved_pending,
        })
    }

    #[test]
    fn committed_delta_can_extend_an_earlier_pending_image_at_the_same_commit() {
        let patch = point(VisibleVersion::Committed { version: 90 }, Some((90, 8)));
        let history = history();
        assert_eq!(
            history.resolve(patch, Probe::Unread),
            MergeChoice::ProbeMinor
        );
        assert_eq!(
            history.resolve(patch, observed(90, 7, false, true)),
            MergeChoice::Overlay
        );
        assert_eq!(
            history.resolve(patch, observed(90, 8, false, true)),
            MergeChoice::Unsupported
        );
        assert_eq!(
            history.resolve(patch, observed(89, 0, false, false)),
            MergeChoice::Overlay
        );
        assert_eq!(
            history.resolve(patch, observed(90, 7, false, false)),
            MergeChoice::Unsupported
        );
    }

    #[test]
    fn own_delta_cannot_inherit_a_newer_statement_in_the_same_transaction() {
        let patch = point(VisibleVersion::OwnWrite, Some((0, 8)));
        let history = history();
        assert_eq!(
            history.resolve(patch, Probe::Unread),
            MergeChoice::ProbeMinor
        );
        assert_eq!(
            history.resolve(patch, observed(OWN_PENDING_VERSION, 7, false, true)),
            MergeChoice::Overlay
        );
        assert_eq!(
            history.resolve(patch, observed(OWN_PENDING_VERSION, 9, false, true)),
            MergeChoice::Unsupported
        );
        assert_eq!(
            history.resolve(patch, observed(90, 0, false, false)),
            MergeChoice::Overlay
        );
        assert_eq!(
            history.resolve(patch, Probe::NoPhysicalKey),
            MergeChoice::Unsupported
        );
    }

    #[test]
    fn a_newer_physical_row_needs_a_complete_image_or_tombstone() {
        let change = point(VisibleVersion::Committed { version: 80 }, None);
        let history = history();
        assert_eq!(
            history.resolve(change, Probe::NoPhysicalKey),
            MergeChoice::Overlay
        );
        assert_eq!(
            history.resolve(change, observed(90, 0, false, false)),
            MergeChoice::Unsupported
        );
        assert_eq!(
            history.resolve(change, observed(90, 0, true, false)),
            MergeChoice::Physical
        );
        assert_eq!(
            history.resolve(change, observed(90, 0, false, true)),
            MergeChoice::Physical
        );
    }

    #[test]
    fn covered_truncate_reads_use_the_physical_filter_and_major_uses_its_write_bound() {
        let change = point(VisibleVersion::Committed { version: 25 }, None);
        let read = PinnedRead {
            major_snapshot: 50,
            major_physical_upper: 20,
            publication: Some((10, 40)),
            coverage_eligible: true,
            filters_truncated_rows: true,
            has_pending: false,
        };
        let history = read
            .history([RowTable {
                kind: TableKind::Major {
                    snapshot: 50,
                    physical_upper: 20,
                },
                committed_upper: 20,
                transaction_upper: 20,
                has_pending: false,
            }])
            .unwrap();
        assert_eq!(history.physical_upper, 20);
        assert_eq!(
            history.resolve(change, Probe::Unread),
            MergeChoice::Physical
        );
        assert_eq!(
            history.resolve(point(VisibleVersion::OwnWrite, Some((0, 0))), Probe::Unread),
            MergeChoice::Invalid
        );
    }
}
