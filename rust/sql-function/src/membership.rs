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

//! Constant membership keys for hash-compatible SQL equality operators.
use crate::FunctionError;
use sql_types::Oid;
use values::ScalarValue;

/// Original member offsets allow collision checks with the selected SQL
/// equality and retain the original expression for plan display.
#[derive(Debug)]
pub struct HashedMembership {
    pub equality: Oid,
    buckets: std::collections::HashMap<i32, Vec<usize>>,
    null: Option<usize>,
    keys: Box<[ScalarValue]>,
}

impl HashedMembership {
    pub fn int4(
        equality: Oid,
        members: impl ExactSizeIterator<Item = Option<ScalarValue>>,
    ) -> Option<Self> {
        // The binder permits a hash table only for immutable, parameter-
        // and row-independent int4 members. Keep the exact keys we hashed.
        let mut keys = Vec::with_capacity(members.len());
        let mut buckets = std::collections::HashMap::<_, Vec<_>>::new();
        let mut null = None;
        for (i, member) in members.enumerate() {
            let key = member?;
            match key.as_i64().ok()? {
                None => null = Some(i),
                Some(word) => {
                    let hash = sql_types::postgres::hash_int4(i32::try_from(word).ok()?);
                    buckets.entry(hash).or_default().push(i);
                }
            }
            keys.push(key);
        }
        Some(Self {
            equality,
            buckets,
            null,
            keys: keys.into(),
        })
    }

    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + size_of_val(self.keys.as_ref())
            + self.buckets.capacity() * (size_of::<(i32, Vec<usize>)>() + 1)
            + self
                .buckets
                .values()
                .map(|v| v.capacity() * size_of::<usize>())
                .sum::<usize>()
    }

    /// Retain the original keys for collision checks and NULL semantics.
    pub fn candidates(
        &self,
        value: &ScalarValue,
    ) -> Result<impl Iterator<Item = &ScalarValue>, FunctionError> {
        // Non-strict equality can match a NULL subject to any key.
        let probe = match value.as_i64()? {
            Some(word) => {
                let word = i32::try_from(word).map_err(|_| FunctionError::TypeMismatch)?;
                let hash = sql_types::postgres::hash_int4(word);
                Some((self.buckets.get(&hash), self.null))
            }
            None => None,
        };
        let linear = if probe.is_none() {
            0..self.keys.len()
        } else {
            0..0
        };
        let (bucket, null) = probe.unwrap_or_default();
        let candidates = linear
            .chain(bucket.into_iter().flatten().copied())
            .chain(null);

        Ok(candidates.map(|offset| &self.keys[offset]))
    }
}
