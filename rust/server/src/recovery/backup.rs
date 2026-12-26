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

//! A component may only use the caller's object sequence and exact cut.
//! File publication happens after the guest returns successfully.
use super::{
    db_error, files, invalid, objects,
    plugins::{failure, Invocation},
    Cut, History, RowDirectory, RowStore,
};
use std::{
    io,
    path::{Path, PathBuf},
};
use wasmtime::component::{Component, HasSelf, Linker, Resource};

wasmtime::component::bindgen!({
    path: "../../extensions/wit",
    world: "backup",
    with: { "oceanbase:recovery/storage.channel": Channel },
    imports: { default: trappable },
});
use oceanbase::recovery::storage;

pub enum Channel {
    Input(files::Reader),
    Output(files::Writer),
}
enum Action {
    Save {
        db: RowStore,
        history: History,
        from: Option<Cut>,
    },
    Restore {
        directory: RowDirectory,
        metadata: Option<kv_api::Store>,
        target: Option<u64>,
    },
    Replay {
        db: RowStore,
        start: Cut,
    },
}
struct Task {
    action: Action,
    paths: Vec<PathBuf>,
    next: usize,
    opened: bool,
    cut: Option<Cut>,
    pending: Option<files::Writer>,
}

type State = Invocation<Task>;
fn forbidden() -> io::Error {
    invalid("invalid backup capability or sequence")
}
impl storage::HostChannel for State {
    fn drop(&mut self, channel: Resource<Channel>) -> wasmtime::Result<()> {
        self.resources.delete(channel)?;
        Ok(())
    }
}
impl storage::Host for State {
    fn create(&mut self) -> wasmtime::Result<Resource<Channel>> {
        let task = self.task()?;
        if !matches!(task.action, Action::Save { .. }) || task.opened {
            return Err(forbidden().into());
        }
        task.opened = true;
        let writer = files::Writer::create(&task.paths[0])?;
        Ok(self.resources.push(Channel::Output(writer))?)
    }
    fn snapshot(&mut self, output: Resource<Channel>) -> wasmtime::Result<()> {
        self.export(output, false)
    }
    fn archive(&mut self, output: Resource<Channel>) -> wasmtime::Result<()> {
        self.export(output, true)
    }
    fn publish(&mut self, output: Resource<Channel>) -> wasmtime::Result<()> {
        let Channel::Output(writer) = self.resources.delete(output)? else {
            return Err(forbidden().into());
        };
        let task = self.task()?;
        if task.cut.is_none() {
            return Err(forbidden().into());
        }
        task.pending = Some(writer);
        task.next = 1;
        Ok(())
    }
    fn open_verified(&mut self, slot: u32) -> wasmtime::Result<Resource<Channel>> {
        let task = self.task()?;
        if matches!(task.action, Action::Save { .. }) || task.opened || slot as usize != task.next {
            return Err(forbidden().into());
        }
        let reader = files::Reader::open(task.paths.get(task.next).ok_or_else(forbidden)?)?;
        task.opened = true;
        Ok(self.resources.push(Channel::Input(reader))?)
    }
    fn install(&mut self, input: Resource<Channel>) -> wasmtime::Result<()> {
        let Channel::Input(mut reader) = self.resources.delete(input)? else {
            return Err(forbidden().into());
        };
        let task = self.task()?;
        let Action::Restore {
            directory,
            metadata,
            ..
        } = &mut task.action
        else {
            return Err(forbidden().into());
        };
        let metadata = metadata.take().ok_or_else(forbidden)?;
        task.cut = Some(objects::receive(&mut reader, None, |r| {
            directory.install_image(metadata, r).map_err(db_error)
        })?);
        task.next += 1;
        task.opened = false;
        Ok(())
    }
    fn apply(&mut self, input: Resource<Channel>, through: Option<u64>) -> wasmtime::Result<()> {
        let Channel::Input(mut reader) = self.resources.delete(input)? else {
            return Err(forbidden().into());
        };
        let task = self.task()?;
        let cut = match &task.action {
            Action::Restore {
                directory, target, ..
            } => {
                let expected = if task.next + 1 == task.paths.len() {
                    *target
                } else {
                    None
                };
                if through != expected {
                    return Err(forbidden().into());
                }
                let start = task.cut.ok_or_else(forbidden)?;
                objects::receive(&mut reader, Some(start), |r| {
                    directory.install_wal(r, through).map_err(db_error)
                })?
            }
            Action::Replay { db, start } if through.is_none() => {
                objects::receive(&mut reader, Some(*start), |r| {
                    db.follow_wal(r).map_err(db_error)
                })?
            }
            _ => return Err(forbidden().into()),
        };
        task.cut = Some(cut);
        task.next += 1;
        task.opened = false;
        Ok(())
    }
}
impl State {
    fn export(&mut self, output: Resource<Channel>, incremental: bool) -> wasmtime::Result<()> {
        let (db, history, from) = {
            let task = self.task()?;
            let Action::Save { db, history, from } = &task.action else {
                return Err(forbidden().into());
            };
            if task.cut.is_some() || incremental != from.is_some() {
                return Err(forbidden().into());
            }
            (db.clone(), *history, *from)
        };
        let Channel::Output(writer) = self.resources.get_mut(&output)? else {
            return Err(forbidden().into());
        };
        let cut = objects::send(&db, history, from, writer)?;
        self.task()?.cut = Some(cut);
        Ok(())
    }
}

pub(super) struct Program(BackupPre<State>);
impl Program {
    pub fn new(component: &Component) -> io::Result<Self> {
        let mut linker = Linker::new(component.engine());
        Backup::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state).map_err(failure)?;
        linker
            .define_unknown_imports_as_traps(component)
            .map_err(failure)?;
        let pre = linker.instantiate_pre(component).map_err(failure)?;
        Ok(Self(BackupPre::new(pre).map_err(failure)?))
    }
    fn run(
        &self,
        action: Action,
        paths: Vec<PathBuf>,
        invoke: impl FnOnce(&Backup, &mut wasmtime::Store<State>) -> wasmtime::Result<()>,
    ) -> io::Result<Cut> {
        let mut store = State::store(self.0.engine())?;
        let guest = self.0.instantiate(&mut store).map_err(failure)?;
        let count = paths.len();
        store.data_mut().grant(Task {
            action,
            paths,
            next: 0,
            opened: false,
            cut: None,
            pending: None,
        });
        invoke(&guest, &mut store).map_err(failure)?;
        let task = store.data_mut().task()?;
        if task.next != count {
            return Err(forbidden());
        }
        if let Some(writer) = task.pending.take() {
            writer.publish()?
        }
        task.cut.ok_or_else(forbidden)
    }
    pub fn save(
        &self,
        db: &RowStore,
        history: History,
        from: Option<Cut>,
        path: &Path,
    ) -> io::Result<Cut> {
        self.run(
            Action::Save {
                db: db.clone(),
                history,
                from,
            },
            vec![path.into()],
            |guest, store| guest.call_save(store, from.is_some()),
        )
    }
    pub fn restore(
        &self,
        directory: RowDirectory,
        metadata: kv_api::Store,
        base: &Path,
        archives: &[PathBuf],
        target: Option<u64>,
    ) -> io::Result<Cut> {
        let count = archives.len().try_into().map_err(db_error)?;
        let mut paths = vec![base.into()];
        paths.extend_from_slice(archives);
        self.run(
            Action::Restore {
                directory,
                metadata: Some(metadata),
                target,
            },
            paths,
            |guest, store| guest.call_restore(store, count, target),
        )
    }
    pub fn replay(&self, db: &RowStore, start: Cut, path: &Path) -> io::Result<Cut> {
        self.run(
            Action::Replay {
                db: db.clone(),
                start,
            },
            vec![path.into()],
            |guest, store| guest.call_replay(store),
        )
    }
}
