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

    /// The caller must first admit the source mutation in the same statement.
    pub fn write_index_projection(
        &self,
        tx: &Transaction,
        statement: &Statement,
        tablet: TabletId,
        mutation: Mutation<'_>,
    ) -> Result<()> {
        self.apply_batch(
            tx,
            tablet.into(),
            &[mutation],
            statement,
            WriteMode::IndexProjection,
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
        relation: NonZeroU64,
        revision: NonZeroU64,
        validate: bool,
    ) -> Result<()> {
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&revision.get().to_be_bytes());
        payload[8..].copy_from_slice(&tablet.0.to_le_bytes());
        let effect = StorageEffect {
            kind: log::EffectKind::WriteSchema,
            payload: &payload[..],
        };
        if !validate {
            // All remaining writers maintain the index. They may commit on
            // either side of publication. Fence only new stale admissions.
            self.reader.check_owner(&tx.owner)?;
            let _operation = self.lock_active_operation(tx)?;
            let mut state = self.reader.state.write().unwrap();
            return self.stage_effect_with_writers(&mut state, tx.id, effect, true);
        }
        let start = Instant::now();
        let object = LockObject {
            kind: ObjectLockKind::Table,
            id: relation,
        };
        while let Some(watch) = self.watch_row_blocker(tx, |state| {
            state.running()?;
            for (&owner, locks) in &state.live.transient_object_locks {
                if owner != tx.id
                    && locks
                        .iter()
                        .any(|&(held, mode)| held == object && !ObjectLockMode::Share.compatible(mode))
                {
                    return Ok(Some(owner));
                }
            }
            for (&owner, entry) in state.transactions.active_entries() {
                if owner != tx.id
                    && entry
                        .workspace()
                        .writer
                        .lock()
                        .unwrap()
                        .tablets
                        .contains_key(&tablet)
                {
                    return Ok(Some(owner));
                }
            }
            if let Some(owner) = state
                .live
                .row_locks
                .get(&tablet)
                .into_iter()
                .flat_map(|locks| locks.values())
                .flat_map(RowOwners::holders)
                .find(|&id| id != tx.id)
            {
                return Ok(Some(owner));
            }
            // No gap between the last holder check and the schema fence.
            Self::acquire_transient_locks(state, tx.id, &[(object, ObjectLockMode::Share)], None)?;
            self.stage_effect(state, tx.id, effect)?;
            Ok(None)
        })? {
            let (timeout, expired) = tx.wait_limit(start);
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() || !tx.wait_interruptible(remaining, |duration| watch.wait(duration))? {
                return Err(expired);
            }
        }
        Ok(())
    }
}
