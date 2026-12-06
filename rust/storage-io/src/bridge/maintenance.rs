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

use std::sync::{mpsc, Mutex};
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
}

// The physical memstore starts one worker per process. It stops the producer
// and joins this worker before stopping the log stream or its dependencies.
static RUNNING: Mutex<Option<Worker>> = Mutex::new(None);
static LIFECYCLE: Mutex<()> = Mutex::new(());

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
    *state = Some(Worker { sender, thread });
    true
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
    let worker = RUNNING.lock().unwrap().take();
    if let Some(Worker { sender, thread }) = worker {
        drop(sender);
        thread.join().is_ok()
    } else {
        true
    }
}
