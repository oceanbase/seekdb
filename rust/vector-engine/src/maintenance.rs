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

use std::sync::{Arc, Condvar, Mutex, PoisonError};

const OPTIMIZE_RATIO: f64 = 0.2;

#[derive(Default)]
struct MaintenanceState {
    task_in_progress: bool,
    optimization_needed: bool,
}

#[derive(Default)]
struct ReloadState {
    in_progress: bool,
    finished: bool,
}

#[derive(Default)]
struct ReloadExecution {
    state: Mutex<ReloadState>,
    available: Condvar,
}

pub struct AdapterMaintenance {
    state: Mutex<MaintenanceState>,
    reload: Arc<ReloadExecution>,
}

pub struct ReloadGuard {
    execution: Arc<ReloadExecution>,
}

impl AdapterMaintenance {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MaintenanceState::default()),
            reload: Arc::new(ReloadExecution::default()),
        }
    }

    pub fn try_start_task(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.task_in_progress {
            false
        } else {
            state.task_in_progress = true;
            true
        }
    }

    pub fn finish_index_task(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.task_in_progress = false;
        state.optimization_needed = false;
    }

    pub fn finish_embedding_task(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .task_in_progress = false;
    }

    pub fn needs_optimization(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .optimization_needed
    }

    pub fn evaluate_optimization(
        &self,
        snapshot_count: i64,
        incremental_count: i64,
        vbitmap_count: i64,
        deleted_count: i64,
        inserted_count: i64,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.optimization_needed {
            let denominator = snapshot_count + incremental_count + inserted_count;
            if denominator != 0 {
                let bitmap_count = incremental_count.max(vbitmap_count);
                let numerator = deleted_count + inserted_count + bitmap_count;
                state.optimization_needed = numerator as f64 / denominator as f64 > OPTIMIZE_RATIO;
            }
        }
        state.optimization_needed
    }

    pub fn reload_finished(&self) -> bool {
        self.reload
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished
    }

    pub fn mark_reload_finished(&self) {
        self.reload
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished = true;
    }

    pub fn lock_reload(&self) -> ReloadGuard {
        let mut state = self
            .reload
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while state.in_progress {
            state = self
                .reload
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.in_progress = true;
        drop(state);
        ReloadGuard {
            execution: Arc::clone(&self.reload),
        }
    }
}

impl Drop for ReloadGuard {
    fn drop(&mut self) {
        self.execution
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .in_progress = false;
        self.execution.available.notify_one();
    }
}

impl Default for AdapterMaintenance {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::AdapterMaintenance;
    use std::sync::{Arc, Barrier};

    #[test]
    fn task_completion_distinguishes_index_and_embedding_work() {
        let maintenance = AdapterMaintenance::new();
        assert!(maintenance.try_start_task());
        assert!(!maintenance.try_start_task());
        assert!(maintenance.evaluate_optimization(100, 0, 0, 21, 0));

        maintenance.finish_embedding_task();
        assert!(maintenance.needs_optimization());
        assert!(maintenance.try_start_task());

        maintenance.finish_index_task();
        assert!(!maintenance.needs_optimization());
        assert!(maintenance.try_start_task());
    }

    #[test]
    fn optimization_uses_strict_ratio_and_incremental_bitmap_bound() {
        let maintenance = AdapterMaintenance::new();
        assert!(!maintenance.evaluate_optimization(0, 0, 0, 1, 0));
        assert!(!maintenance.evaluate_optimization(100, 0, 0, 20, 0));
        assert!(maintenance.evaluate_optimization(100, 0, 0, 21, 0));
        assert!(maintenance.evaluate_optimization(1_000_000, 0, 0, 0, 0));

        let incremental_bound = AdapterMaintenance::new();
        assert!(incremental_bound.evaluate_optimization(0, 100, 80, 0, 0));
    }

    #[test]
    fn concurrent_task_start_has_one_winner() {
        const THREADS: usize = 16;
        let maintenance = Arc::new(AdapterMaintenance::new());
        let start = Arc::new(Barrier::new(THREADS + 1));
        let finish = Arc::new(Barrier::new(THREADS + 1));
        let workers = (0..THREADS)
            .map(|_| {
                let maintenance = Arc::clone(&maintenance);
                let start = Arc::clone(&start);
                let finish = Arc::clone(&finish);
                std::thread::spawn(move || {
                    start.wait();
                    let acquired = maintenance.try_start_task();
                    finish.wait();
                    acquired
                })
            })
            .collect::<Vec<_>>();

        start.wait();
        finish.wait();
        let acquisitions = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|acquired| *acquired)
            .count();
        assert_eq!(acquisitions, 1);
        maintenance.finish_embedding_task();
        assert!(maintenance.try_start_task());
    }

    #[test]
    fn reload_completion_is_visible_after_the_execution_guard() {
        const THREADS: usize = 16;
        let maintenance = Arc::new(AdapterMaintenance::new());
        let start = Arc::new(Barrier::new(THREADS + 1));
        let workers = (0..THREADS)
            .map(|_| {
                let maintenance = Arc::clone(&maintenance);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    let _reload = maintenance.lock_reload();
                    if maintenance.reload_finished() {
                        false
                    } else {
                        maintenance.mark_reload_finished();
                        true
                    }
                })
            })
            .collect::<Vec<_>>();

        start.wait();
        let first_loads = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|first_load| *first_load)
            .count();
        assert_eq!(first_loads, 1);
        assert!(maintenance.reload_finished());
    }
}
