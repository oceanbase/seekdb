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

use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;

/// A request to close one session. Sessions share a process, so a backend ID
/// never addresses an operating system process.
#[derive(Default)]
pub struct Termination {
    requested: AtomicBool,
    state: Mutex<State>,
    exited: Condvar,
}

#[derive(Default)]
struct State {
    waker: Option<Waker>,
    exited: bool,
}

impl Termination {
    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    /// Resolve once termination is requested. The connection task waits here
    /// while it waits for client input.
    pub async fn wait(&self) {
        poll_fn(|cx| {
            // request() sets the flag under this lock, so no wakeup is lost.
            let mut state = self.state.lock().unwrap();
            if self.requested() {
                return Poll::Ready(());
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Return false once the session has exited. Its backend ID may already
    /// belong to another session.
    pub(crate) fn request(&self) -> bool {
        let waker = {
            let mut state = self.state.lock().unwrap();
            if state.exited {
                return false;
            }
            self.requested.store(true, Ordering::Release);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    pub(crate) fn mark_exited(&self) {
        self.state.lock().unwrap().exited = true;
        self.exited.notify_all();
    }

    pub(crate) fn wait_exit(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap();
        let (state, _) = self.exited.wait_timeout_while(state, timeout, |state| !state.exited).unwrap();
        state.exited
    }
}
