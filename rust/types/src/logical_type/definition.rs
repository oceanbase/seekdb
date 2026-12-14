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

//! A one-word reference to either a permanent built-in or an Arc allocation.
//! Store the ownership flag on the immutable definition, never in pointer bits.

use super::{LogicalTypeId, LogicalTypeInfo};
use std::{fmt, ptr::NonNull, sync::Arc};

pub(super) struct Definition {
    pub(super) id: LogicalTypeId,
    pub(super) info: LogicalTypeInfo,
    shared: bool,
}

impl Definition {
    pub(super) const fn builtin(id: LogicalTypeId) -> Self {
        Self {
            id,
            info: LogicalTypeInfo::None,
            shared: false,
        }
    }
}

/// The pointer stays valid for the lifetime of this handle. For a shared
/// definition each live handle owns exactly one strong reference.
pub(super) struct TypeRef(NonNull<Definition>);

impl TypeRef {
    pub(super) const fn builtin(definition: &'static Definition) -> Self {
        assert!(!definition.shared);
        Self(NonNull::from_ref(definition))
    }

    pub(super) fn shared(id: LogicalTypeId, info: LogicalTypeInfo) -> Self {
        let definition = Arc::new(Definition {
            id,
            info,
            shared: true,
        });
        Self(NonNull::new(Arc::into_raw(definition).cast_mut()).unwrap())
    }

    #[inline]
    pub(super) const fn get(&self) -> &Definition {
        // SAFETY: only the two constructors above supply pointers. Either the
        // definition is static or this handle keeps its Arc allocation alive.
        unsafe { self.0.as_ref() }
    }
}

impl Clone for TypeRef {
    #[inline]
    fn clone(&self) -> Self {
        if self.get().shared {
            // SAFETY: the source owns a live Arc::into_raw reference.
            unsafe { Arc::increment_strong_count(self.0.as_ptr()) };
        }
        Self(self.0)
    }
}

impl Drop for TypeRef {
    #[inline]
    fn drop(&mut self) {
        if self.get().shared {
            // SAFETY: balance exactly one into_raw or clone. No access follows.
            unsafe { Arc::decrement_strong_count(self.0.as_ptr()) };
        }
    }
}

// SAFETY: TypeRef provides only shared access and the same ownership guarantees
// as an Arc<Definition> or &'static Definition. Check this bound on the payload.
unsafe impl Send for TypeRef where Definition: Send + Sync {}
unsafe impl Sync for TypeRef where Definition: Send + Sync {}

impl PartialEq for TypeRef {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
            || (self.get().id == other.get().id && self.get().info == other.get().info)
    }
}

impl Eq for TypeRef {}

impl fmt::Debug for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let definition = self.get();
        f.debug_struct("Definition")
            .field("id", &definition.id)
            .field("info", &definition.info)
            .finish()
    }
}
