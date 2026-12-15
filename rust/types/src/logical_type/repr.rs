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

//! One word per declaration. The low two bits select the representation.
//!
//! 00  One strong Arc reference, with the complete address unchanged.
//! 01  An unmodified builtin. The catalog default is implicit.
//! 10  A builtin with a typmod or an explicit collation.
//! 11  A native declaration with no exact catalog equivalent.
//!
//! Inline fields, from high bits to low bits:
//! `[typmod or native data:32][collation:10][builtin OID or native tag:20][tag:2]`.
//! Only the closed set of builtins uses these OID fields. Extension OIDs
//! and their modifiers stay at full width in shared definitions.
//! The word never appears in a persisted query or a protocol message.

use super::{Builtin, Declaration, Oid};
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::sync::Arc;

// Only native declarations require a private tag. Catalog declarations
// already carry their OID and shared ones carry their complete definition.
macro_rules! native_tags {
    ($($tag:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(super) enum Native { $($tag,)+ }
        impl Native {
            const ALL: &[Self] = &[$(Self::$tag,)+];
        }
    };
}
native_tags! {
    Null, I8, I24, U8, U16, U24, U32, U64, Bit,
    F32, F64, UnsignedF32, UnsignedF64, Date, DateTime, Time, Timestamp, Year,
    Char, Varchar, Binary, Varbinary, TinyText, Text, MediumText, LongText,
    TinyBlob, Blob, MediumBlob, LongBlob, Json, Geometry,
}

const TAG: u64 = 3;
const BUILTIN: u64 = 1;
const MODIFIED: u64 = 2;
const NATIVE: u64 = 3;

const OID_SHIFT: u32 = 2;
const COLLATION_SHIFT: u32 = 22;
const DATA_SHIFT: u32 = 32;
const OID_LIMIT: u32 = 1 << (COLLATION_SHIFT - OID_SHIFT);
const COLLATION_LIMIT: u32 = 1 << (DATA_SHIFT - COLLATION_SHIFT);

const _: () = {
    assert!(align_of::<Declaration>() >= 4);
    assert!(size_of::<usize>() <= size_of::<u64>());
    assert!(Native::ALL.len() <= OID_LIMIT as usize);
    assert!(Oid::DEFAULT_COLLATION.0 < COLLATION_LIMIT);
    assert!(Oid::C_COLLATION.0 < COLLATION_LIMIT);
    let mut index = 0;
    while index < Builtin::ALL.len() {
        assert!(Builtin::ALL[index].oid().0 < OID_LIMIT);
        index += 1;
    }
};

#[repr(transparent)]
pub(super) struct Repr(NonZeroU64, PhantomData<Arc<Declaration>>);

impl Repr {
    // Charge the shared declaration and both Arc counters once per owner
    // allocation. The definition accounts for its own nested buffers.
    pub(super) const SHARED_BYTES: usize = 2 * size_of::<usize>() + size_of::<Declaration>();

    pub(super) const fn builtin(builtin: Builtin) -> Self {
        let head = (builtin.oid().0 as u64) << OID_SHIFT;
        Self(NonZeroU64::new(head | BUILTIN).unwrap(), PhantomData)
    }

    /// Call after catalog validation. Canonicalize so equality and hashing of
    /// inline types can use the entire word, independent of construction path.
    pub(super) fn catalog(builtin: Builtin, typmod: i32, collation: Oid) -> Self {
        if typmod == -1 && collation == builtin.default_collation() {
            return Self::builtin(builtin);
        }
        assert!(collation.0 < COLLATION_LIMIT);
        let bits = ((typmod as u32 as u64) << DATA_SHIFT)
            | ((collation.0 as u64) << COLLATION_SHIFT)
            | ((builtin.oid().0 as u64) << OID_SHIFT);
        Self(NonZeroU64::new(bits | MODIFIED).unwrap(), PhantomData)
    }

    pub(super) const fn native(tag: Native, data: u32) -> Self {
        let bits = ((data as u64) << DATA_SHIFT) | ((tag as u64) << OID_SHIFT);
        Self(NonZeroU64::new(bits | NATIVE).unwrap(), PhantomData)
    }

    pub(super) fn shared(declaration: Declaration) -> Self {
        // Keep an owning reference alive until Drop. No tag bits are
        // overwritten, so the exposed address round trips on 32/64-bit hosts.
        let ptr = Arc::into_raw(Arc::new(declaration));
        Self(
            NonZeroU64::new(ptr.expose_provenance() as u64).unwrap(),
            PhantomData,
        )
    }

    #[inline]
    const fn tag(&self) -> u64 {
        self.0.get() & TAG
    }

    pub(super) const fn is_native(&self) -> bool {
        self.tag() == NATIVE
    }

    pub(super) const fn is_modified(&self) -> bool {
        self.tag() == MODIFIED
    }

    pub(super) const fn native_tag(&self) -> Option<Native> {
        if !self.is_native() {
            return None;
        }
        Some(Native::ALL[((self.0.get() as u32 >> OID_SHIFT) & (OID_LIMIT - 1)) as usize])
    }

    pub(super) const fn builtin_oid(&self) -> Option<Oid> {
        match self.tag() {
            BUILTIN | MODIFIED => Some(Oid((self.0.get() >> OID_SHIFT) as u32 & (OID_LIMIT - 1))),
            _ => None,
        }
    }

    pub(super) const fn data(&self) -> u32 {
        (self.0.get() >> DATA_SHIFT) as u32
    }

    pub(super) const fn typmod(&self) -> i32 {
        if self.is_modified() {
            self.data() as i32
        } else {
            -1
        }
    }

    pub(super) const fn modified_collation(&self) -> Oid {
        debug_assert!(self.is_modified());
        Oid((self.0.get() as u32) >> COLLATION_SHIFT)
    }

    #[inline]
    fn shared_ptr(&self) -> Option<*const Declaration> {
        if self.tag() == 0 {
            Some(std::ptr::with_exposed_provenance(self.0.get() as usize))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn definition(&self) -> Option<&Declaration> {
        // SAFETY: Only shared() produces a tag of zero. Its live Arc owns
        // this immutable Declaration for at least the lifetime of &self.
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
