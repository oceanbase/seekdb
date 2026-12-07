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

use std::sync::{mpsc, Mutex, RwLock};
use std::thread;

use super::ffi::{self, FreezeSubmission, MemstoreFreezeKind};

const QUEUE_CAPACITY: usize = 8;

enum FreezeRequest {
    Memstore {
        kind: MemstoreFreezeKind,
        proposed_scn: i64,
    },
    Local {
        generation: u64,
        log_stream: bool,
    },
}

struct Worker {
    sender: mpsc::SyncSender<FreezeRequest>,
    thread: thread::JoinHandle<()>,
    compaction_open: bool,
}

// The physical memstore starts one worker per process. It stops the producer
// and joins this worker before stopping the log stream or its dependencies.
static RUNNING: Mutex<Option<Worker>> = Mutex::new(None);
static LIFECYCLE: Mutex<()> = Mutex::new(());
// A synchronous compaction request can queue more physical work. Keep its
// drain guard independent of the queue so the worker can finish that work.
static COMPACTION_REQUESTS: RwLock<()> = RwLock::new(());

pub(super) fn start_memstore_maintenance() -> bool {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let mut state = RUNNING.lock().unwrap();
    if state.is_some() {
        return true;
    }
    let (sender, receiver) = mpsc::sync_channel::<FreezeRequest>(QUEUE_CAPACITY);
    let Ok(thread) = thread::Builder::new()
        .name("storage-freeze".into())
        .spawn(move || {
            for request in receiver {
                match request {
                    FreezeRequest::Memstore { kind, proposed_scn } => {
                        ffi::run_memstore_freeze(kind, proposed_scn);
                    }
                    FreezeRequest::Local {
                        generation,
                        log_stream,
                    } => {
                        ffi::run_local_freeze(generation, log_stream);
                    }
                }
            }
        })
    else {
        return false;
    };
    *state = Some(Worker { sender, thread, compaction_open: true });
    true
}

pub(super) fn request_compaction_freeze() -> i32 {
    const CANCELED: i32 = -4072; // OB_CANCELED
    let _request = COMPACTION_REQUESTS.read().unwrap();
    let open = RUNNING.lock().unwrap().as_ref().is_some_and(|worker| worker.compaction_open);
    if open { ffi::freeze_compaction_memstores() } else { CANCELED }
}

pub(super) fn quiesce_compaction_freezes() {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    drain_compaction_freezes();
}

// Call with LIFECYCLE held to keep startup from reopening admission.
fn drain_compaction_freezes() {
    if let Some(worker) = RUNNING.lock().unwrap().as_mut() {
        worker.compaction_open = false;
    }
    drop(COMPACTION_REQUESTS.write().unwrap());
}

pub(super) fn submit_memstore_freeze(
    kind: MemstoreFreezeKind,
    proposed_scn: i64,
) -> FreezeSubmission {
    enqueue(FreezeRequest::Memstore { kind, proposed_scn })
}

pub(super) fn submit_local_freeze(generation: u64, log_stream: bool) -> FreezeSubmission {
    enqueue(FreezeRequest::Local {
        generation,
        log_stream,
    })
}

fn enqueue(request: FreezeRequest) -> FreezeSubmission {
    let state = RUNNING.lock().unwrap();
    let Some(worker) = state.as_ref() else {
        return FreezeSubmission::Offline;
    };
    match worker.sender.try_send(request) {
        Ok(()) => FreezeSubmission::Accepted,
        Err(mpsc::TrySendError::Full(_)) => FreezeSubmission::Busy,
        Err(mpsc::TrySendError::Disconnected(_)) => FreezeSubmission::Offline,
    }
}

pub(super) fn stop_memstore_maintenance() -> bool {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    drain_compaction_freezes();
    let worker = RUNNING.lock().unwrap().take();
    if let Some(Worker { sender, thread, .. }) = worker {
        drop(sender);
        thread.join().is_ok()
    } else {
        true
    }
}
