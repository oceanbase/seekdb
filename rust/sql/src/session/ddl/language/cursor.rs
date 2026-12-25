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
use sql_spi::{Column, Cursors, Row};

impl Cursors for Invocation<'_, '_> {
    fn available(&self, name: &str) -> error::Result<()> {
        self.session.portals.available(name)
    }
    fn id(&self, name: &str) -> error::Result<u64> {
        self.session.portals.id(name)
    }
    fn generate(&self) -> String {
        self.session.portals.generate()
    }
    fn close(&self, name: &str, automatic: bool) -> error::Result<()> {
        self.session.portals.close(name, automatic)
    }
    fn fetch(
        &self,
        name: &str,
        id: u64,
        motion: parser::CursorMotion,
        receive: Option<&mut dyn FnMut(&[Column], Option<Row>, u64) -> error::Result<()>>,
    ) -> error::Result<u64> {
        self.invalidate_expressions();
        self.session.portals.with_rows(name, id, |rows| {
            let n = rows.resume(
                self.session,
                Some(self.ddl.storage().transaction()),
                self.pending.borrow_mut().as_deref_mut(),
                self.run,
                motion,
                receive.is_none(),
            )?;
            if let Some(receive) = receive {
                let (columns, values) = rows.row();
                receive(&statement::columns(columns)?, values, n)?;
            }
            Ok(n)
        })
    }
}
