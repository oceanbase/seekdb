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

//! Ending one session at the request of another.
//!
//! The server owns the socket and the worker thread. A request only marks the
//! session and wakes its worker, which then leaves through its usual exit path.

use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;

/// Belongs to one session, not to its backend PID. A late request therefore
/// cannot reach a session that is given the same PID afterwards.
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
    /// A request is permanent. Running statements see it through the same
    /// probe as a cancellation.
    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    /// Wait for a request. Only the session's own worker may await this.
    pub async fn wait(&self) {
        poll_fn(|context| {
            let mut state = self.state.lock().unwrap();
            if self.requested() {
                return Poll::Ready(());
            }
            state.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Returns false if the session has already exited.
    pub(crate) fn request(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.exited {
            return false;
        }
        self.requested.store(true, Ordering::Release);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    /// Call this once the transaction, locks and temporary objects are gone.
    pub(crate) fn finish(&self) {
        self.state.lock().unwrap().exited = true;
        self.exited.notify_all();
    }

    /// Returns whether the session exited within the timeout.
    pub(crate) fn wait_exit(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap();
        self.exited
            .wait_timeout_while(state, timeout, |state| !state.exited)
            .unwrap()
            .0
            .exited
    }
}
