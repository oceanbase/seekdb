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

//! A prepared statement can own one generic read. The source, compile
//! options, input contract and binding scope must still match. A cached
//! plan never contains argument values or execution state.

use super::{PreparedMetadata, ReadScope};
use crate::{rows::Access, session::ReadPlan, CompileSettings, QuerySource};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct GenericRead(Mutex<Option<Arc<Template>>>);

struct Template {
    source: Box<[u8]>,
    options: CompileSettings,
    scope: ReadScope,
    plan: Arc<ReadPlan>,
    _charge: executor::Reservation,
}

impl PreparedMetadata {
    fn accepts_inputs(&self, plan: &ReadPlan) -> bool {
        self.parameters
            .iter()
            .enumerate()
            .all(|(i, ty)| ty.as_ref() == plan.parameter_type(i))
    }

    pub(in crate::session) fn reopen_read(
        &self,
        access: &Access<'_>,
        query: QuerySource<'_>,
    ) -> error::Result<Option<Arc<ReadPlan>>> {
        // Acquire a reference only. No catalog or lock operation runs
        // under the prepared statement's synchronization primitive.
        let cached = self.usage.read.0.lock().unwrap().clone();
        let Some(entry) = cached else { return Ok(None) };
        if entry.source.as_ref() != query.source
            || entry.options != query.settings
            || !self.accepts_inputs(&entry.plan)
            || !entry.scope.reopen(access)?
        {
            let mut slot = self.usage.read.0.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                *slot = None;
            }
            return Ok(None);
        }
        self.validate_result(entry.plan.columns())?;
        Ok(Some(entry.plan.clone()))
    }

    pub(in crate::session) fn save_read(
        &self,
        access: &Access<'_>,
        query: QuerySource<'_>,
        plan: &Arc<ReadPlan>,
    ) -> error::Result<()> {
        if !self.accepts_inputs(plan) {
            return Ok(());
        }
        let Some((binding, bytes)) = plan.generic_read() else {
            return Ok(());
        };
        let Some(scope) = ReadScope::capture(access, binding)? else {
            return Ok(());
        };
        let bytes = bytes + size_of::<Template>() + query.source.len();
        let mut charge = access.memory.reserve();
        if charge.grow(bytes).is_err() {
            return Ok(());
        }
        let entry = Arc::new(Template {
            source: query.source.into(),
            options: query.settings,
            scope,
            plan: plan.clone(),
            _charge: charge,
        });
        *self.usage.read.0.lock().unwrap() = Some(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::session::tests::{query, Instance};
    use crate::Session;
    use std::sync::Arc;
    use values::ScalarValue;
    use variables::instance::Config;

    #[test]
    fn generic_protocol_reads_rebind_source_data_and_relation_identity() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
        let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
        let create = "CREATE TABLE vals (k int PRIMARY KEY, a int, b int)";
        query(&mut session, create).unwrap();
        query(&mut session, "INSERT INTO vals VALUES (1,3,5),(2,7,NULL)").unwrap();
        query(&mut session, "SET plan_cache_mode=force_generic_plan").unwrap();
        let sql = b"SELECT a+b FROM vals WHERE a>$1 ORDER BY k";
        let meta = session.describe_prepared(sql, &[]).unwrap().unwrap();
        let read = |session: &mut Session, source: &[u8], key| {
            let mut result = Vec::new();
            session
                .query(source, Some((&meta, &[key])), false, |_, rows, _| {
                    result.extend(rows.into_iter().map(|row| row[0].as_i64().unwrap()));
                    Ok(())
                })
                .unwrap();
            result
        };
        let int = ScalarValue::integer;
        assert_eq!(read(&mut session, sql, int(0)), [Some(8), None]);
        assert_eq!(read(&mut session, sql, int(3)), [None]);
        assert!(read(&mut session, sql, ScalarValue::NULL).is_empty());
        query(&mut session, "UPDATE vals SET b=10 WHERE k=1").unwrap();
        assert_eq!(read(&mut session, sql, int(0)), [Some(13), None]);
        let different = b"SELECT b-a FROM vals WHERE a>$1 ORDER BY k";
        assert_eq!(read(&mut session, different, int(0)), [Some(7), None]);
        query(&mut session, "DROP TABLE vals").unwrap();
        query(&mut session, create).unwrap();
        query(&mut session, "INSERT INTO vals VALUES (1,7,9)").unwrap();
        assert_eq!(read(&mut session, different, int(0)), [Some(2)]);
        assert_eq!(read(&mut session, sql, int(1)), [Some(16)]);
    }
}
