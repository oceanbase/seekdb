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

use super::{Motion, Portals, Row, SelectColumn};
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
        emit: &mut impl FnMut(&[SelectColumn], Vec<Row>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let portals = &self.portals;
        match command {
            CursorCommand::Close(name) => {
                if let Some(name) = name {
                    portals.close(name, false)?;
                } else {
                    portals.rollback(0);
                }
                Ok(Reply::Command("CLOSE CURSOR", None))
            }
            CursorCommand::Fetch {
                name,
                motion,
                is_move,
            } => {
                let id = portals.id(name)?;
                let probe = self.cancellation_probe();
                let control = self.read_control(&probe);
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
                    let access = self.read_access()?;
                    let (step, count) = match motion {
                        Motion::Traverse(n) if n != 0 => {
                            (Motion::Traverse(n.signum()), n.unsigned_abs())
                        }
                        _ => (motion, 1),
                    };
                    let mut fetched = 0;
                    while fetched < count {
                        control.check()?;
                        if rows.resume(
                            self,
                            self.active.as_ref(),
                            Some(&mut checks),
                            run,
                            step,
                            false,
                        )? == 0
                        {
                            break;
                        }
                        let row = rows.current().ok_or_else(sql_error::invalid_row)?;
                        emit(&rows.columns, vec![row[..rows.columns.len()].to_vec()], ObjectNames::new(Some(crate::session::Labels::Live(self, &access))))?;
                        fetched += 1;
                    }
                    emit(&rows.columns, Vec::new(), ObjectNames::new(None))?;
                    Ok(Reply::Command("FETCH", Some(fetched)))
                })?;
                self.publish_read(settings.into_inner(), control)?;
                self.deferred.append(checks);
                Ok(reply)
            }
        }
    }
}
