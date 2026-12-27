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

//! Checkpoint wire contracts shared by full images and incremental records.

use super::{
    count, put_number, Decoder, Error, FrozenState, RecordSection, Result, RowData,
    OBJECT_LOCK_SIZE,
};
use std::ops::Range;

// Formats are cumulative in declaration order. Keep the byte tags literal:
// slots 15 and 16 were never valid inputs to this reader.
macro_rules! formats {
    ($($name:ident => $tag:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
        pub(super) enum Format { $($name),+ }

        impl Format {
            pub(super) fn magic(self) -> &'static [u8; 8] {
                match self { $(Self::$name => $tag,)+ }
            }

            pub(super) fn read(reader: &mut Decoder<'_>) -> Result<Self> {
                match reader.take(8)? {
                    $($tag => Ok(Self::$name),)+
                    _ => Err(Error::InvalidCheckpoint),
                }
            }
        }
    };
}

formats! {
    Base => b"TXNCKPT1",
    DiscardedVersions => b"TXNCKPT2",
    RetiredTablets => b"TXNCKPT3",
    CatalogVersion => b"TXNCKPT4",
    WriteSchema => b"TXNCKPT5",
    HeldSnapshots => b"TXNCKPT6",
    WriteReservations => b"TXNCKPT7",
    ObjectLocks => b"TXNCKPT8",
    HistoryFloor => b"TXNCKPT9",
    PhysicalDependencies => b"TXNCKP10",
    RowPresence => b"TXNCKP11",
    RowDeltas => b"TXNCKP12",
    LiveTablets => b"TXNCKP13",
    CheckpointReadFloor => b"TXNCKP14",
    Native => b"TXNCKP17",
}

impl Format {
    /// Full images use the oldest format capable of representing the frozen state.
    pub(super) fn for_image(state: &FrozenState) -> Self {
        if state.checkpoint_read_floor.is_some() {
            Self::CheckpointReadFloor
        } else if !state.live_tablets.is_empty() {
            Self::LiveTablets
        } else if state
            .rows
            .iter()
            .any(|row| matches!(row.data, RowData::Delta(_)))
        {
            Self::RowDeltas
        } else if state.rows.iter().any(|row| row.was_present.is_some()) {
            Self::RowPresence
        } else if !state.physical_dependencies.is_empty() {
            Self::PhysicalDependencies
        } else if state.retained_history_floor.is_some() {
            Self::HistoryFloor
        } else if !state.held_object_locks.is_empty() {
            Self::ObjectLocks
        } else if !state.held_write_reservations.is_empty() {
            Self::WriteReservations
        } else if !state.held_snapshots.is_empty() {
            Self::HeldSnapshots
        } else if !state.write_schema_versions.is_empty() {
            Self::WriteSchema
        } else if state.catalog_version != 0 {
            Self::CatalogVersion
        } else if !state.retired_tablets.is_empty() {
            Self::RetiredTablets
        } else if !state.discarded_versions.is_empty() {
            Self::DiscardedVersions
        } else {
            Self::Base
        }
    }
}

/// Only transaction entries can exceed their minimum width (undo intervals).
pub(super) struct SectionLayout {
    first: Format,
    pub(super) minimum_bytes: usize,
}

impl RecordSection {
    pub(super) fn layout(self) -> SectionLayout {
        let (first, minimum_bytes) = match self {
            Self::Transaction => (Format::Base, 41),
            Self::DiscardedVersion => (Format::DiscardedVersions, 16),
            Self::RetiredTablet => (Format::RetiredTablets, 16),
            Self::WriteSchema => (Format::WriteSchema, 16),
            Self::Snapshot => (Format::HeldSnapshots, 16),
            Self::WriteReservation => (Format::WriteReservations, 16),
            Self::ObjectLock => (Format::ObjectLocks, OBJECT_LOCK_SIZE + 24),
            Self::PhysicalDependency => (Format::PhysicalDependencies, 32),
            Self::LiveTablet => (Format::LiveTablets, 8),
        };
        SectionLayout {
            first,
            minimum_bytes,
        }
    }

    pub(super) fn read_count(self, reader: &mut Decoder<'_>, format: Format) -> Result<u64> {
        let SectionLayout {
            first,
            minimum_bytes,
        } = self.layout();
        if format < first {
            return Ok(0);
        }
        let entries = count(reader, minimum_bytes)?;
        // A newly added section had to justify the format upgrade. Later
        // images can leave it empty, as can the base and live tablet sections.
        if entries == 0 && format == first && !matches!(self, Self::Transaction | Self::LiveTablet)
        {
            return Err(Error::InvalidCheckpoint);
        }
        Ok(entries)
    }
}

/// The incremental writer needs both count offsets and exact record spans.
/// Full images use the same framing with a no-op observer.
pub(super) struct Sections<F> {
    pub(super) format: Format,
    pub(super) record: F,
}

impl<F: FnMut(RecordSection, Range<usize>, &[u8])> Sections<F> {
    pub(super) fn write<T>(
        &mut self,
        image: &mut Vec<u8>,
        section: RecordSection,
        entries: impl IntoIterator<Item = T, IntoIter: ExactSizeIterator>,
        mut encode: impl FnMut(&mut Vec<u8>, T),
    ) {
        if self.format < section.layout().first {
            return;
        }
        let entries = entries.into_iter();
        (self.record)(section, image.len()..image.len(), image);
        put_number(image, entries.len() as u64);
        for entry in entries {
            let start = image.len();
            encode(image, entry);
            (self.record)(section, start..image.len(), image);
        }
    }
}
