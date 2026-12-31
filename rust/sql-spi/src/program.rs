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

use super::{Call, Definition};
use sql_types::Oid;
use std::any::Any;
use std::sync::Arc;

pub type Program = dyn Any + Send + Sync;

/// The host manages statement and session ownership. The language validates
/// dependencies when crossing statements and reports the immutable size.
pub trait ProgramCache {
    fn lookup(
        &self, oid: Oid, def: &Definition<'_>,
        validate: &mut dyn FnMut(&Program) -> error::Result<bool>,
    ) -> error::Result<Option<Arc<Program>>>;

    fn insert(&self, oid: Oid, def: &Definition<'_>, program: Arc<Program>, bytes: usize);
}

impl Call<'_> {
    pub fn cached_program<T: Any + Send + Sync>(
        &self, mut validate: impl FnMut(&T) -> error::Result<bool>,
    ) -> error::Result<Option<Arc<T>>> {
        let program = self.programs.lookup(self.oid, &self.definition, &mut |p| {
            p.downcast_ref::<T>().map_or(Ok(false), &mut validate)
        })?;
        Ok(program.and_then(|p| p.downcast().ok()))
    }

    pub fn remember_program<T: Any + Send + Sync>(&self, program: &Arc<T>, bytes: usize) {
        self.programs.insert(self.oid, &self.definition, program.clone(), bytes);
    }
}
