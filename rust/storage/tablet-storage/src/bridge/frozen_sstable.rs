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

//! Plan physical MVCC rows and predecessor reads for one bounded frozen export page.

use std::collections::BTreeMap;
use transaction::{Error, FrozenRowVersion, FrozenTabletData, FrozenTabletRow, Result};

pub enum RowAction {
    Insert,
    Update,
    Delete,
    DeleteWithoutCount,
}

pub struct PlannedRow<'a> {
    pub key: &'a [u8],
    pub payload: &'a [u8],
    pub shadow: &'a [u8],
    pub physical_version: i64,
    pub physical_sequence: i64,
    pub transaction: i64,
    pub action: RowAction,
    pub first: bool,
    pub last: bool,
    pub sparse: bool,
    pub emit_shadow: bool,
    pub needs_predecessor: bool,
    pub shadow_needs_predecessor: bool,
}

pub struct PagePlan<'a> {
    pub rows: Vec<PlannedRow<'a>>,
    pub predecessors: BTreeMap<u64, Vec<usize>>,
}

impl<'a> PagePlan<'a> {
    pub fn prepare(
        rows: &'a [FrozenTabletRow],
        previous_key: Option<&[u8]>,
        next_key: Option<&[u8]>,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<Self> {
        let mut plan = Self {
            rows: Vec::with_capacity(rows.len()),
            predecessors: BTreeMap::new(),
        };
        let mut first = rows
            .first()
            .is_some_and(|row| previous_key != Some(row.key.as_ref()));
        for (index, row) in rows.iter().enumerate() {
            let key = row.key.as_ref();
            let following = rows
                .get(index + 1)
                .map(|next| next.key.as_ref())
                .or(next_key);
            let last = following != Some(key);
            let pending = matches!(row.version, FrozenRowVersion::Pending { .. });
            let sparse = matches!(row.data, FrozenTabletData::Sparse(_));
            let needs_predecessor = matches!(row.data, FrozenTabletData::Delta(_));
            let shadow_needs_predecessor = matches!(row.shadow, Some(FrozenTabletData::Delta(_)));
            let payload = row.data.payload();
            let shadow = row
                .shadow
                .as_ref()
                .map_or(&[][..], FrozenTabletData::payload);
            if key.is_empty()
                || payload.is_empty()
                || (pending && (sparse || needs_predecessor))
                || (row.shadow.is_some() && (!sparse || !first || shadow.is_empty()))
                || (sparse && (last || (first && row.shadow.is_none())))
            {
                return Err(Error::InvalidBatch);
            }
            let (physical_version, physical_sequence, transaction) = match row.version {
                FrozenRowVersion::Committed { version }
                    if lower_exclusive < version && version <= through =>
                {
                    if needs_predecessor || shadow_needs_predecessor {
                        plan.predecessors.entry(version).or_default().push(index);
                    }
                    (
                        -i64::try_from(version).map_err(|_| Error::InvalidBatch)?,
                        0,
                        0,
                    )
                }
                FrozenRowVersion::Pending {
                    transaction,
                    sequence,
                } if transaction.0 > 0 && sequence > 0 => (
                    -i64::MAX,
                    -i64::try_from(sequence).map_err(|_| Error::InvalidBatch)?,
                    i64::try_from(transaction.0).map_err(|_| Error::InvalidBatch)?,
                ),
                _ => return Err(Error::InvalidBatch),
            };
            let action = match (&row.data, row.logical_row_delta) {
                (FrozenTabletData::Delete(_), Some(0)) => RowAction::DeleteWithoutCount,
                (FrozenTabletData::Delete(_), _) => RowAction::Delete,
                (_, Some(1)) => RowAction::Insert,
                _ => RowAction::Update,
            };
            plan.rows.push(PlannedRow {
                key,
                payload,
                shadow,
                physical_version,
                physical_sequence,
                transaction,
                action,
                first,
                last,
                sparse,
                emit_shadow: first && !last && !pending,
                needs_predecessor,
                shadow_needs_predecessor,
            });
            first = last;
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn committed(key: &[u8], version: u64, data: FrozenTabletData) -> FrozenTabletRow {
        FrozenTabletRow {
            key: Arc::from(key),
            data,
            shadow: None,
            version: FrozenRowVersion::Committed { version },
            logical_row_delta: None,
        }
    }

    #[test]
    fn sparse_chain_marks_first_shadow_and_last_across_page_boundaries() {
        let mut newest = committed(
            b"k",
            30,
            FrozenTabletData::Sparse(Arc::from(b"sparse".as_slice())),
        );
        newest.shadow = Some(FrozenTabletData::Delta(Arc::from(b"shadow".as_slice())));
        let oldest = committed(
            b"k",
            21,
            FrozenTabletData::Value(Arc::from(b"full".as_slice())),
        );

        let first =
            PagePlan::prepare(std::slice::from_ref(&newest), None, Some(b"k"), 20, 35).unwrap();
        assert!(first.rows[0].first && first.rows[0].emit_shadow);
        assert!(!first.rows[0].last);
        assert_eq!(first.predecessors[&30], [0]);

        let last = PagePlan::prepare(
            std::slice::from_ref(&oldest),
            Some(b"k"),
            Some(b"next"),
            20,
            35,
        )
        .unwrap();
        assert!(last.rows[0].last);
        assert!(!last.rows[0].first && !last.rows[0].emit_shadow);
        assert!(last.predecessors.is_empty());

        assert!(PagePlan::prepare(&[newest], None, Some(b"next"), 20, 35).is_err());
    }

    #[test]
    fn predecessor_reads_batch_distinct_keys_at_the_same_snapshot() {
        let delta = || FrozenTabletData::Delta(Arc::from(b"patch".as_slice()));
        let rows = [
            committed(b"a", 41, delta()),
            committed(b"b", 39, delta()),
            committed(b"c", 41, delta()),
        ];
        let plan = PagePlan::prepare(&rows, None, None, 10, 45).unwrap();
        assert_eq!(
            plan.predecessors.into_iter().collect::<Vec<_>>(),
            [(39, vec![1]), (41, vec![0, 2])]
        );
        assert!(plan
            .rows
            .iter()
            .all(|row| row.first && row.last && row.needs_predecessor));
    }

    #[test]
    fn pending_rows_keep_statement_identity_and_do_not_emit_shadows() {
        let mut newest = committed(
            b"k",
            0,
            FrozenTabletData::Delete(Arc::from(b"row key".as_slice())),
        );
        newest.version = FrozenRowVersion::Pending {
            transaction: transaction::TxId(17),
            sequence: 23,
        };
        let plan =
            PagePlan::prepare(std::slice::from_ref(&newest), None, Some(b"k"), 20, 35).unwrap();
        assert_eq!(plan.rows[0].physical_version, -i64::MAX);
        assert_eq!(plan.rows[0].physical_sequence, -23);
        assert_eq!(plan.rows[0].transaction, 17);
        assert!(matches!(plan.rows[0].action, RowAction::Delete));
        assert!(plan.rows[0].first && !plan.rows[0].last && !plan.rows[0].emit_shadow);
        assert!(plan.predecessors.is_empty());
    }
}
