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

//! Request-scoped capabilities for a pinned source, sink or scheduler.
//! Only the protocol header crosses Wasm memory.
use super::{
    db_error, invalid,
    live::pause,
    objects,
    plugins::{failure, Invocation},
    Cut, History, RowDirectory, RowStore,
};
use rpc_transport::{Client, Input, Reply};
use std::{
    io,
    sync::{atomic::AtomicBool, Arc},
};
use wasmtime::component::{Component, HasSelf, Linker, Resource};

wasmtime::component::bindgen!({
    path: "../../extensions/wit",
    world: "replication",
    with: { "oceanbase:recovery/network.channel": rpc_transport::Input },
    imports: { default: trappable },
});
use oceanbase::recovery::network;

pub(super) enum Destination {
    Seed(RowDirectory, kv_api::Store),
    Follow(RowStore, Cut),
}

enum Task {
    Source {
        db: RowStore,
        history: History,
        reply: Option<Reply>,
    },
    Pull {
        client: Option<Client>,
        dest: Option<Destination>,
        requested: bool,
        cut: Option<Cut>,
    },
    Schedule {
        db: RowStore,
        stop: Arc<AtomicBool>,
        waited: Option<bool>,
        checkpointed: Option<bool>,
    },
}
type State = Invocation<Task>;

fn denied() -> io::Error {
    invalid("invalid replication capability or sequence")
}
impl network::HostChannel for State {
    fn drop(&mut self, input: Resource<Input>) -> wasmtime::Result<()> {
        self.resources.delete(input)?;
        Ok(())
    }
}
impl network::Host for State {
    fn fetch(&mut self, header: Vec<u8>) -> wasmtime::Result<Resource<Input>> {
        let Task::Pull {
            client: Some(client),
            requested,
            ..
        } = self.task()?
        else {
            return Err(denied().into());
        };
        if std::mem::replace(requested, true) {
            return Err(denied().into());
        }
        let input = client.fetch(header)?;
        Ok(self.resources.push(input)?)
    }
    fn install(&mut self, input: Resource<Input>) -> wasmtime::Result<()> {
        let mut input = self.resources.delete(input)?;
        let Task::Pull { dest, cut, .. } = self.task()? else {
            return Err(denied().into());
        };
        let Some(Destination::Seed(dir, metadata)) = dest.take() else {
            return Err(denied().into());
        };
        *cut = Some(objects::receive(&mut input, None, |reader| {
            dir.install_image(metadata, reader).map_err(db_error)
        })?);
        Ok(())
    }
    fn apply(&mut self, input: Resource<Input>) -> wasmtime::Result<()> {
        let mut input = self.resources.delete(input)?;
        let Task::Pull { dest, cut, .. } = self.task()? else {
            return Err(denied().into());
        };
        let Some(Destination::Follow(db, start)) = dest.take() else {
            return Err(denied().into());
        };
        *cut = Some(objects::receive(&mut input, Some(start), |reader| {
            db.follow_wal(reader).map_err(db_error)
        })?);
        Ok(())
    }
    fn send_image(&mut self) -> wasmtime::Result<()> {
        self.respond(None)
    }
    fn send_wal(&mut self, token: Vec<u8>) -> wasmtime::Result<()> {
        let from: Cut = serde_json::from_slice(&token)?;
        self.respond(Some(from))
    }
    fn checkpoint(&mut self) -> wasmtime::Result<()> {
        let Task::Schedule {
            db,
            checkpointed,
            waited: None,
            ..
        } = self.task()?
        else {
            return Err(denied().into());
        };
        if checkpointed.is_some() {
            return Err(denied().into());
        }
        let result = db.checkpoint();
        *checkpointed = Some(result.is_ok());
        if let Err(error) = result {
            tracing::warn!(?error, "follower checkpoint deferred");
        }
        Ok(())
    }
    fn wait(&mut self, ms: u64) -> wasmtime::Result<bool> {
        let Task::Schedule { stop, waited, .. } = self.task()? else {
            return Err(denied().into());
        };
        if waited.is_some() || !(100..=60_000).contains(&ms) {
            return Err(denied().into());
        }
        let stopped = pause(stop, ms);
        *waited = Some(stopped);
        Ok(stopped)
    }
}
impl State {
    fn respond(&mut self, from: Option<Cut>) -> wasmtime::Result<()> {
        let Task::Source { db, history, reply } = self.task()? else {
            return Err(denied().into());
        };
        let mut reply = reply.take().ok_or_else(denied)?;
        objects::send(db, *history, from, &mut reply)?;
        Ok(())
    }
}

pub(super) struct Program(ReplicationPre<State>);
impl Program {
    pub fn new(component: &Component) -> io::Result<Self> {
        let mut linker = Linker::new(component.engine());
        Replication::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state).map_err(failure)?;
        linker
            .define_unknown_imports_as_traps(component)
            .map_err(failure)?;
        let pre = linker.instantiate_pre(component).map_err(failure)?;
        Ok(Self(ReplicationPre::new(pre).map_err(failure)?))
    }
    fn start(&self, task: Task) -> io::Result<(wasmtime::Store<State>, Replication)> {
        let mut store = State::store(self.0.engine())?;
        let guest = self.0.instantiate(&mut store).map_err(failure)?;
        store.data_mut().grant(task);
        Ok((store, guest))
    }

    pub fn serve(
        &self,
        db: &RowStore,
        history: History,
        request: &[u8],
        reply: Reply,
    ) -> io::Result<()> {
        let (mut store, guest) = self.start(Task::Source {
            db: db.clone(),
            history,
            reply: Some(reply),
        })?;
        if !guest.call_serve(&mut store, request).map_err(failure)?
            || !matches!(store.data_mut().task()?, Task::Source { reply: None, .. })
        {
            return Err(invalid("incompatible replication protocol"));
        }
        Ok(())
    }

    pub fn pull(&self, client: Client, dest: Destination) -> io::Result<(Client, Cut)> {
        let cursor = match &dest {
            Destination::Seed(..) => None,
            Destination::Follow(_, start) => Some(serde_json::to_vec(start)?),
        };
        let (mut store, guest) = self.start(Task::Pull {
            client: Some(client),
            dest: Some(dest),
            requested: false,
            cut: None,
        })?;
        guest
            .call_pull(&mut store, cursor.as_deref())
            .map_err(failure)?;
        let Task::Pull {
            client,
            cut: Some(cut),
            ..
        } = store.data_mut().task()?
        else {
            return Err(denied());
        };
        Ok((client.take().ok_or_else(denied)?, *cut))
    }

    pub fn schedule(
        &self,
        db: &RowStore,
        stop: &Arc<AtomicBool>,
        interval: u64,
        failures: u32,
        pending: u64,
        age: u64,
    ) -> io::Result<(bool, bool)> {
        let (mut store, guest) = self.start(Task::Schedule {
            db: db.clone(),
            stop: stop.clone(),
            waited: None,
            checkpointed: None,
        })?;
        let stopped = guest
            .call_schedule(&mut store, interval, failures, pending, age)
            .map_err(failure)?;
        let Task::Schedule {
            waited: Some(actual),
            checkpointed,
            ..
        } = store.data_mut().task()?
        else {
            return Err(denied());
        };
        if *actual != stopped {
            return Err(denied());
        }
        Ok((stopped, *checkpointed == Some(true)))
    }
}
