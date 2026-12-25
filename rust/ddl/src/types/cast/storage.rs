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

use crate::{Ddl, DropBehavior};
use catalog::Oid;
use sql_types::postgres::routines::Coercion;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_cast(
        &self,
        source: Oid,
        target: Oid,
        function: Oid,
        context: Coercion,
        method: sql_types::postgres::routines::CastMethod,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_cast(source, target, function, context, method)?))
    }

    pub(crate) fn drop_cast(&self, oid: Oid, behavior: DropBehavior) -> error::Result<()> {
        self.execute(|catalog| {
            let target = catalog.cast_for_drop(oid)?;
            self.delete_objects(&catalog, &[target], behavior, &mut [])
        })
    }
}
