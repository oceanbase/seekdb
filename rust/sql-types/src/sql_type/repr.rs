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

//! One word. The low two bits distinguish an aligned Arc<TypeInfo> (00)
//! from an inline OID. For inline types the high word holds a catalog
//! typmod (01), a string width outside the typmod domain (10), or a LOB
//! capacity (11). These flags describe modifiers only.
//!
//! [modifier:32][collation:13][type OID:17][format:2]
//! Only validated built-ins and the untyped NULL sentinel are inline.
//! Shared definitions keep all 32 bits of each catalog OID.

use super::{LobSize, Oid, TypeInfo};
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::sync::Arc;

const TAG: u64 = 3;
const CATALOG: u64 = 1;
const WIDTH: u64 = 2;
const LOB: u64 = 3;

const OID_SHIFT: u32 = 2;
const COLLATION_SHIFT: u32 = 19;
const DATA_SHIFT: u32 = 32;
const OID_LIMIT: u32 = 1 << (COLLATION_SHIFT - OID_SHIFT);
const COLLATION_LIMIT: u32 = 1 << (DATA_SHIFT - COLLATION_SHIFT);

const _: () = {
    assert!(align_of::<TypeInfo>() >= 4);
    assert!(size_of::<usize>() <= size_of::<u64>());
    assert!(Oid::DEFAULT_COLLATION.0 < COLLATION_LIMIT);
    let mut i = 0;
    while i < crate::postgres::COLLATIONS.len() {
        assert!(crate::postgres::COLLATIONS[i].0.0 < COLLATION_LIMIT);
        i += 1;
    }
    let mut index = 0;
    while index < Oid::BUILTINS.len() {
        assert!(Oid::BUILTINS[index].0 < OID_LIMIT);
        index += 1;
    }
};

#[repr(transparent)]
pub(super) struct Repr(NonZeroU64, PhantomData<Arc<TypeInfo>>);

impl Repr {
    // Charge the shared declaration and both Arc counters once per owner
    // allocation. The definition accounts for its own nested buffers.
    pub(super) const SHARED_BYTES: usize = 2 * size_of::<usize>() + size_of::<TypeInfo>();

    const fn inline(oid: Oid, collation: Oid, tag: u64, modifier: u32) -> Self {
        debug_assert!(oid.0 < OID_LIMIT && collation.0 < COLLATION_LIMIT);
        let bits = ((modifier as u64) << DATA_SHIFT)
            | ((collation.0 as u64) << COLLATION_SHIFT)
            | ((oid.0 as u64) << OID_SHIFT)
            | tag;
        Self(NonZeroU64::new(bits).unwrap(), PhantomData)
    }

    pub(super) const fn catalog(oid: Oid, typmod: i32, collation: Oid) -> Self {
        Self::inline(oid, collation, CATALOG, typmod as u32)
    }

    pub(super) const fn bounded(oid: Oid, collation: Oid, width: u32) -> Self {
        Self::inline(oid, collation, WIDTH, width)
    }

    pub(super) const fn lob(oid: Oid, collation: Oid, size: LobSize) -> Self {
        Self::inline(oid, collation, LOB, size as u32)
    }

    pub(super) fn shared(info: TypeInfo) -> Self {
        // Keep an owning reference alive until Drop. No tag bits are
        // overwritten, so the exposed address round trips on 32/64-bit hosts.
        let ptr = Arc::into_raw(Arc::new(info));
        Self(
            NonZeroU64::new(ptr.expose_provenance() as u64).unwrap(),
            PhantomData,
        )
    }

    #[inline]
    const fn tag(&self) -> u64 {
        self.0.get() & TAG
    }

    #[inline]
    pub(super) const fn inline_oid(&self) -> Option<Oid> {
        if self.tag() == 0 {
            None
        } else {
            Some(Oid((self.0.get() >> OID_SHIFT) as u32 & (OID_LIMIT - 1)))
        }
    }

    const fn modifier(&self) -> u32 {
        (self.0.get() >> DATA_SHIFT) as u32
    }

    pub(super) const fn typmod(&self) -> i32 {
        if self.tag() == CATALOG {
            self.modifier() as i32
        } else {
            -1
        }
    }

    pub(super) const fn width(&self) -> Option<u32> {
        if self.tag() == WIDTH {
            Some(self.modifier())
        } else {
            None
        }
    }

    pub(super) const fn lob_size(&self) -> Option<LobSize> {
        if self.tag() != LOB {
            return None;
        }
        Some(match self.modifier() {
            n if n == LobSize::Tiny as u32 => LobSize::Tiny,
            n if n == LobSize::Normal as u32 => LobSize::Normal,
            n if n == LobSize::Medium as u32 => LobSize::Medium,
            n if n == LobSize::Long as u32 => LobSize::Long,
            _ => unreachable!(),
        })
    }

    pub(super) const fn collation(&self) -> Oid {
        debug_assert!(self.tag() != 0);
        Oid((self.0.get() as u32) >> COLLATION_SHIFT)
    }

    #[inline]
    fn shared_ptr(&self) -> Option<*const TypeInfo> {
        if self.tag() == 0 {
            Some(std::ptr::with_exposed_provenance(self.0.get() as usize))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn definition(&self) -> Option<&TypeInfo> {
        // SAFETY: Only shared() produces a tag of zero. Its live Arc owns
        // this immutable TypeInfo for at least the lifetime of &self.
        self.shared_ptr().map(|ptr| unsafe { &*ptr })
    }
}

impl Clone for Repr {
    #[inline]
    fn clone(&self) -> Self {
        if let Some(ptr) = self.shared_ptr() {
            // SAFETY: self still owns one strong count from Arc::into_raw.
            unsafe { Arc::increment_strong_count(ptr) };
        }
        Self(self.0, PhantomData)
    }
}

impl Drop for Repr {
    #[inline]
    fn drop(&mut self) {
        if let Some(ptr) = self.shared_ptr() {
            // SAFETY: Each shared handle owns exactly one strong count from
            // shared() or clone(). No other operation consumes that count.
            unsafe { Arc::decrement_strong_count(ptr) };
        }
    }
}

impl PartialEq for Repr {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
            || matches!((self.definition(), other.definition()), (Some(a), Some(b)) if a == b)
    }
}

impl Eq for Repr {}

impl Hash for Repr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.definition() {
            Some(info) => info.hash(state),
            None => self.0.hash(state),
        }
    }
}
