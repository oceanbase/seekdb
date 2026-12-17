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

//! A committed pending link removes a partition from new routing maps.
//! Keep the child locked only for the final membership and index changes.
use super::*;
use catalog_storage::ObjectLockMode::{AccessExclusive, ShareUpdateExclusive};

impl CatalogEdit<'_> {
    pub(super) fn check_no_detach(&self, parent: &Class) -> Result<(), Error> {
        let read = self.writer().read;
        for link in read.children::<Inheritance>(Oid(2187), parent.oid)? {
            if link.inhdetachpending != 0 {
                let pending = read.require::<Class>(link.inhrelid)?;
                return Err(Error::DetachConflict(format!(
                    r#"partition "{}" already pending detach in partitioned table "{}""#,
                    pending.relname, parent.relname,
                )));
            }
        }
        Ok(())
    }

    pub(super) fn detach_link(&self, parent: &Class, child: &Class) -> Result<Inheritance, Error> {
        self.writer()
            .read
            .get::<Inheritance>(Inheritance::key(child.oid, 1))?
            .filter(|edge| child.relispartition != 0 && edge.inhparent == parent.oid)
            .ok_or_else(|| {
                Error::PartitionMembership(format!(
                    r#"relation "{}" is not a partition of relation "{}""#,
                    child.relname, parent.relname,
                ))
            })
    }

    pub fn begin_detach(
        &self,
        parent: TableName<'_>,
        child: TableName<'_>,
    ) -> Result<(Oid, Oid), Error> {
        let parent = self.lock_class(parent, "p", ShareUpdateExclusive)?;
        let w = self.writer();
        if w.read.require::<Partitioned>(parent.oid)?.partdefid != Oid::INVALID {
            return Err(Error::DetachConflict(
                "cannot detach partitions concurrently when a default partition exists".into(),
            ));
        }
        self.check_no_detach(&parent)?;
        let child = self.lock_definition(child, &["r", "p"], ShareUpdateExclusive)?;
        let link = self.detach_link(&parent, &child)?;
        // The concurrent path publishes a pending detach in a separate
        // transaction, before the final parent layout can be rechecked.
        if !self.membership_foreign_keys(parent.oid, false)?.is_empty() {
            return Err(Error::UnsupportedConstraint);
        }
        let pending = Inheritance {
            inhdetachpending: 1,
            ..link.clone()
        };
        w.change(Some(&link), Some(&pending))?;
        // Advance the parent descriptor without unlinking dependencies.
        let next = Class {
            _revision: parent._revision.checked_add(1).ok_or(Error::IdExhausted)?,
            ..parent.clone()
        };
        w.change(Some(&parent), Some(&next))?;
        Ok((parent.oid, child.oid))
    }

    pub fn finish_detach(&self, parent: Oid, child: Oid) -> Result<LockedTree, Error> {
        let read = self.writer().read;
        let parent = read.require::<Class>(parent)?;
        self.require_owner(&parent)?;
        let parent = self.lock_resolved(parent, ShareUpdateExclusive, None)?;
        let child = read.require::<Class>(child)?;
        self.require_owner(&child)?;
        if self.detach_link(&parent, &child)?.inhdetachpending == 0 {
            return Err(Error::NoPendingDetach(child.relname));
        }
        // Old scans still hold AccessShare on this subtree. New scans
        // skip the pending link and need no lock on the departing child.
        let child = self.lock_resolved(child, AccessExclusive, None)?;
        let mut tree = self.lock_descendants(child, AccessExclusive)?;
        self.stage_membership(&self.open_parent(parent)?, &mut tree, None, true)?;
        Ok(tree)
    }
}
