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

use super::*;

impl Engine {
    pub fn wait_for_index_writers(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        relation: NonZeroU64,
    ) -> Result<()> {
        self.wait_for_holders(tx, relation, ObjectLockMode::Share, Some(tablet))
    }

    /// A failed expression may have been rolled back. Only the owners of
    /// those projections must decide before the builder rechecks their rows.
    pub fn wait_for_failed_projections(&self, tx: &Transaction, writers: BTreeSet<TxId>) -> Result<()> {
        let start = Instant::now();
        for holder in writers {
            self.wait_for_holder(tx, start, holder, |state| {
                state.transactions.get(&holder).is_some_and(|entry| entry.outcome() == Outcome::Active)
            })?;
        }
        Ok(())
    }

    /// The caller must first admit the source mutation in the same statement.
    pub fn write_index_projection(
        &self,
        tx: &Transaction,
        statement: &Statement,
        tablet: TabletId,
        mutation: Mutation<'_>,
        base: Option<InsertBase<'_>>,
    ) -> Result<()> {
        if base.is_some_and(|b| b.rows.len() != 1 || mutation.data().value().is_none()) {
            return Err(Error::InvalidBatch);
        }
        self.apply_batch(
            tx,
            tablet.into(),
            &[mutation],
            statement,
            WriteMode::IndexProjection(base),
            None,
            None,
        )
        .map(|_| ())
    }

    /// Never queue a Share request behind a writer. A queued request would
    /// also stop later RowExclusive requests, even for unrelated keys.
    pub fn reserve_index_publication(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        revision: NonZeroU64,
    ) -> Result<()> {
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&revision.get().to_be_bytes());
        payload[8..].copy_from_slice(&tablet.0.to_le_bytes());
        let effect = StorageEffect {
            kind: log::EffectKind::WriteSchema,
            payload: &payload[..],
        };
        // Fence new stale admissions without queueing a table lock. At
        // registration the builder waits out prior writers before taking
        // its snapshot. At validation they already maintain this index.
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        self.stage_effect_with_writers(&mut state, tx.id, effect, true)
    }
}
