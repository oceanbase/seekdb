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

use super::{Portals, ScalarValue, SelectColumn};
use crate::session::{ObjectNames, Reply, Session};
use parser::CursorCommand;

impl Portals {
    pub(in crate::session) fn columns(&self, name: &str) -> error::Result<Vec<SelectColumn>> {
        self.with_rows(name, self.id(name)?, |rows| Ok(rows.columns.clone()))
    }
}

impl Session {
    pub(in crate::session) fn run_cursor(
        &mut self,
        command: CursorCommand<'_>,
        emit: &mut impl FnMut(&[SelectColumn], Option<&[ScalarValue]>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let portals = &self.portals;
        match command {
            CursorCommand::Close(name) => {
                self.close_cursor(name.unwrap_or_default())?;
                Ok(Reply::Command("CLOSE CURSOR", None))
            }
            CursorCommand::Fetch {
                name,
                motion,
                is_move,
            } => {
                let id = portals.id(name)?;
                let probe = self.cancellation_probe();
                let active_workers = self.instance.active_workers.clone();
                let control = self.read_control(&probe, &active_workers);
                let settings = crate::session::functions::AttemptSettings::default();
                let run = crate::session::spi::Run { control, settings: &settings };
                let mut checks = crate::rows::DeferredChecks::default();
                let reply = portals.with_rows(name, id, |rows| {
                    if is_move {
                        let n = rows.resume(
                            self,
                            self.active.as_ref(),
                            Some(&mut checks),
                            run,
                            motion,
                            true,
                        )?;
                        return Ok(Reply::Command("MOVE", Some(n)));
                    }
                    let mut access = self.read_access()?;
                    access.statement_settings = Some(&settings);
                    let fetched = rows.command(
                        self,
                        self.active.as_ref(),
                        Some(&mut checks),
                        run,
                        motion,
                        false,
                        Some(&mut |columns, row| {
                            emit(columns, Some(&row), ObjectNames::new(Some(crate::session::Labels::Live(&access))))
                        }),
                    )?;
                    emit(&rows.columns, None, ObjectNames::new(None))?;
                    Ok(Reply::Command("FETCH", Some(fetched)))
                })?;
                self.publish_read(settings.into_inner(), control)?;
                self.deferred.append(checks);
                Ok(reply)
            }
        }
    }
}
