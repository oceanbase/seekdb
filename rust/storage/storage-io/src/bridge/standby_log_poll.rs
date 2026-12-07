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

use super::ffi::{run_standby_log_round, IStandbyLogRound};
use std::ptr::NonNull;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Default)]
pub struct StandbyLogPoll {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Running(Worker),
    Stopped(bool),
}

struct Worker {
    stop: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn stop(&mut self) -> bool {
        drop(self.stop.take());
        self.thread.take().is_none_or(|thread| thread.join().is_ok())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LogImporter(NonNull<IStandbyLogRound>);

// SAFETY: The owning storage runtime keeps the importer alive until the Rust
// worker joins. The importer serializes physical rounds and promotion.
unsafe impl Send for LogImporter {}

impl LogImporter {
    fn poll(&self) {
        // SAFETY: This pointer borrows the live, initialized service. It is
        // retained from worker start until stop joins this thread.
        unsafe { run_standby_log_round(self.0.as_ptr()) };
    }
}

impl StandbyLogPoll {
    pub fn clone_handle(&self) -> Box<Self> {
        Box::new(self.clone())
    }

    /// # Safety
    /// Pass the initialized importer for this instance. Stop the poller and
    /// join the worker before destroying the importer or closing its engine.
    pub unsafe fn start(&self, importer: *mut IStandbyLogRound) -> bool {
        let Some(importer) = NonNull::new(importer).map(LogImporter) else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        match *state {
            State::Running(_) => return true,
            State::Stopped(_) => return false,
            State::Idle => {}
        }

        let (stop, receiver) = mpsc::sync_channel::<()>(0);
        let Ok(thread) = thread::Builder::new()
            .name("standby-log".into())
            .spawn(move || {
                let mut delay = Duration::ZERO;
                while let Err(mpsc::RecvTimeoutError::Timeout) = receiver.recv_timeout(delay) {
                    importer.poll();
                    delay = POLL_INTERVAL;
                }
            })
        else {
            return false;
        };

        *state = State::Running(Worker {
            stop: Some(stop),
            thread: Some(thread),
        });
        true
    }

    pub fn stop(&self) -> bool {
        // The worker never takes this lock. Hold it through join so every
        // concurrent shutdown caller observes the same completed stop.
        let mut state = self.state.lock().unwrap();
        let joined = match &mut *state {
            State::Idle => true,
            State::Running(worker) => worker.stop(),
            State::Stopped(joined) => return *joined,
        };
        *state = State::Stopped(joined);
        joined
    }
}
