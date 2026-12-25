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
use error::Result;
use sql_types::query::{CursorMotion, NameConflict};

fn bound<T: DeserializeOwned>(
    bind: Bind<'_>,
    request: impl FnOnce(Binding) -> Request,
) -> Result<T> {
    let params = match bind {
        Bind::Positional(values) => return rpc(request(Binding::Positional(values.into()))),
        Bind::Named(params) => params,
    };
    let mode = match params.conflict() {
        NameConflict::Error(detail) => Conflict::Error(detail.into()),
        NameConflict::PreferColumn => Conflict::Column,
        NameConflict::PreferParameter => Conflict::Parameter,
    };
    exchange(request(Binding::Named(mode)), |call| {
        Ok(match call {
            Callback::Fields(n) => reply(Ok(params.record_fields(&n))),
            Callback::Resolve(p) => reply(Ok(
                params.resolve(&p.iter().map(String::as_str).collect::<Vec<_>>())
            )),
            Callback::Value(id) => reply(params.value(id)),
            Callback::Name(id) => reply(params.name(id)),
            Callback::CurrentOf(n) => reply(params.current_of(&n)),
            _ => return Err(sql_error::invalid_row()),
        })
    })
}
struct Prepared {
    id: u32,
    columns: Vec<Column>,
    parameterized: bool,
    constant: bool,
    parameters: Option<Vec<usize>>,
}
impl Statements for Session {
    fn prepare(&self, sql: &[u8], bind: Bind<'_>, purpose: Purpose) -> Result<Box<dyn Plan + '_>> {
        let (id, columns, parameterized, constant, parameters) =
            if matches!(purpose, Purpose::Expression) {
                bound(bind, |b| Request::PrepareExpression(sql.into(), b))?
            } else {
                let (id, columns, parameterized, constant) =
                    bound(bind, |b| Request::Prepare(sql.into(), b, purpose))?;
                (id, columns, parameterized, constant, None)
            };
        Ok(Box::new(Prepared {
            id,
            columns,
            parameterized,
            constant,
            parameters,
        }))
    }
    fn execute(&self, sql: &[u8], bind: Bind<'_>, demand: Demand, names: bool) -> Result<Executed> {
        bound(bind, |b| Request::Execute(sql.into(), b, demand, names))
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        if self.id != 0 {
            required::<()>(Request::Release(self.id))
        }
    }
}
impl Plan for Prepared {
    fn remote_handle(&self) -> Option<u32> {
        Some(self.id)
    }
    fn columns(&self) -> &[Column] {
        &self.columns
    }
    fn parameterized(&self) -> bool {
        self.parameterized
    }
    fn constant(&self) -> bool {
        self.constant
    }
    fn expression_parameters(&self) -> Option<&[usize]> {
        self.parameters.as_deref()
    }
    fn try_evaluate(&self, values: &[ScalarValue]) -> Result<Option<ScalarValue>> {
        rpc(Request::Evaluate(self.id, values.into()))
    }
    fn read(&self, demand: Demand) -> Result<Output> {
        rpc(Request::Read(self.id, demand))
    }
    fn stream(&self, mode: StreamMode, receive: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()> {
        exchange(Request::Stream(self.id, mode), |call| {
            let Callback::Rows(rows) = call else {
                return Err(sql_error::invalid_row());
            };
            Ok(reply(rows.receive(&mut *receive)))
        })
    }
    fn open(
        mut self: Box<Self>,
        name: &str,
        source: &[u8],
        scroll: Option<bool>,
        pinned: bool,
    ) -> Result<u64> {
        rpc(Request::Open(
            std::mem::take(&mut self.id),
            name.into(),
            source.into(),
            scroll,
            pinned,
        ))
    }
}
impl Cursors for Session {
    fn available(&self, name: &str) -> Result<()> {
        rpc(Request::Available(name.into()))
    }
    fn generate(&self) -> String {
        required(Request::Generate)
    }
    fn id(&self, name: &str) -> Result<u64> {
        rpc(Request::Id(name.into()))
    }
    fn close(&self, name: &str, automatic: bool) -> Result<()> {
        rpc(Request::Close(name.into(), automatic))
    }
    fn fetch(
        &self,
        name: &str,
        id: u64,
        motion: CursorMotion,
        mut receive: Option<&mut dyn FnMut(&[Column], Option<Row>, u64) -> Result<()>>,
    ) -> Result<u64> {
        exchange(
            Request::Fetch(name.into(), id, motion, receive.is_some()),
            |call| {
                let Callback::Fetch(columns, row, n) = call else {
                    return Err(sql_error::invalid_row());
                };
                Ok(reply(receive
                    .as_mut()
                    .ok_or_else(sql_error::invalid_row)?(
                    &columns, row, n
                )))
            },
        )
    }
}
