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

use super::super::compile::Query;
use super::{Bindings, Execution, Scope};
use sql_spi::{Plan, Purpose};
use std::borrow::Cow;

pub(super) struct Prepared<'q, 'a> {
    pub source: Cow<'q, [u8]>,
    pub plan: Box<dyn Plan + 'a>,
}

impl<'a> Execution<'a> {
    pub(super) fn prepare_cursor_query<'q>(
        &mut self,
        query: &'q Query,
        scope: Scope,
        positioned: bool,
    ) -> error::Result<Prepared<'q, 'a>> {
        let (source, bindings) = match query {
            Query::Static(sql) => (
                Cow::Borrowed(sql.as_slice()),
                Bindings::Locals(&self.frame, scope),
            ),
            Query::Dynamic { query, using } => {
                let (sql, args) = self.dynamic_query(query, using, scope)?;
                (Cow::Owned(sql.into_bytes()), Bindings::Using(args))
            }
        };
        let plan = bindings.bind(self.host, |bind| {
            self.host
                .prepare(&source, bind, Purpose::Cursor { positioned })
        })?;
        Ok(Prepared { source, plan })
    }
}
