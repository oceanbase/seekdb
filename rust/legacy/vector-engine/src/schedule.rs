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

use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

pub const NON_MEMDATA_TASK_CYCLE_MAX: u32 = 90;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum ScheduleStatus {
    #[default]
    Prepare = 0,
    Running = 1,
    Cancel = 3,
    Finish = 4,
}

impl ScheduleStatus {
    pub fn from_raw(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Prepare),
            1 => Some(Self::Running),
            3 => Some(Self::Cancel),
            4 => Some(Self::Finish),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScheduleSnapshot {
    pub non_memdata_task_cycle: u32,
    pub need_memdata_sync: bool,
    pub task_id: i64,
    pub need_check: bool,
    pub all_finished: bool,
    pub status: ScheduleStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemDataTaskState {
    pub tablet_id: u64,
    pub table_id: u64,
    pub task_start_time: i64,
    pub failure_times: i64,
    pub err_code: i64,
    pub status: ScheduleStatus,
}

#[derive(Debug)]
struct MemDataTaskData {
    task_start_time: i64,
    failure_times: i64,
    err_code: i64,
    status: ScheduleStatus,
    scheduling: bool,
}

#[derive(Debug)]
pub struct MemDataTask {
    tablet_id: u64,
    table_id: u64,
    data: Mutex<MemDataTaskData>,
    schedule_wait: Condvar,
}

impl MemDataTask {
    fn new(tablet_id: u64, table_id: u64) -> Self {
        Self {
            tablet_id,
            table_id,
            data: Mutex::new(MemDataTaskData {
                task_start_time: 0,
                failure_times: 0,
                err_code: 0,
                status: ScheduleStatus::Prepare,
                scheduling: false,
            }),
            schedule_wait: Condvar::new(),
        }
    }

    fn lock_for_transition(&self) -> MutexGuard<'_, MemDataTaskData> {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        while data.scheduling {
            data = self
                .schedule_wait
                .wait(data)
                .unwrap_or_else(PoisonError::into_inner);
        }
        data
    }

    fn schedule_decision(data: &MemDataTaskData, schedule_status: ScheduleStatus) -> Option<bool> {
        if data.status == schedule_status {
            Some(false)
        } else if schedule_status != ScheduleStatus::Running {
            None
        } else {
            match data.status {
                ScheduleStatus::Prepare => Some(true),
                ScheduleStatus::Finish | ScheduleStatus::Cancel => Some(false),
                ScheduleStatus::Running => None,
            }
        }
    }

    pub fn snapshot(&self) -> MemDataTaskState {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        MemDataTaskState {
            tablet_id: self.tablet_id,
            table_id: self.table_id,
            task_start_time: data.task_start_time,
            failure_times: data.failure_times,
            err_code: data.err_code,
            status: data.status,
        }
    }

    pub fn should_schedule(&self, schedule_status: ScheduleStatus) -> Option<bool> {
        Self::schedule_decision(&self.lock_for_transition(), schedule_status)
    }

    pub fn mark_scheduled(&self, now: i64, invalid_id: i64) -> bool {
        let mut data = self.lock_for_transition();
        Self::mark_scheduled_locked(&mut data, now, invalid_id)
    }

    fn mark_scheduled_locked(data: &mut MemDataTaskData, now: i64, invalid_id: i64) -> bool {
        if data.status != ScheduleStatus::Prepare {
            return false;
        }
        if data.task_start_time == invalid_id {
            data.task_start_time = now;
        }
        data.status = ScheduleStatus::Running;
        true
    }

    pub fn record_result(&self, err_code: i64) {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .err_code = err_code;
    }

    pub fn finish_stopped(&self) {
        let mut data = self.lock_for_transition();
        data.err_code = 0;
        data.status = ScheduleStatus::Finish;
    }

    pub fn complete(&self, retryable: bool, partition_changed: bool, memory_failure: bool) -> bool {
        let mut data = self.lock_for_transition();
        match data.status {
            ScheduleStatus::Cancel | ScheduleStatus::Finish => true,
            ScheduleStatus::Running if data.err_code == 0 => {
                data.status = ScheduleStatus::Finish;
                true
            }
            ScheduleStatus::Running if retryable => {
                data.status = ScheduleStatus::Prepare;
                true
            }
            ScheduleStatus::Running if partition_changed || memory_failure => {
                data.status = ScheduleStatus::Cancel;
                true
            }
            ScheduleStatus::Running => {
                data.failure_times += 1;
                data.status = if data.failure_times >= 3 {
                    ScheduleStatus::Cancel
                } else {
                    ScheduleStatus::Prepare
                };
                true
            }
            ScheduleStatus::Prepare => {
                data.status = ScheduleStatus::Cancel;
                false
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemDataTaskLease {
    inner: Arc<MemDataTask>,
}

impl MemDataTaskLease {
    pub fn new(tablet_id: u64, table_id: u64) -> Self {
        Self {
            inner: Arc::new(MemDataTask::new(tablet_id, table_id)),
        }
    }

    pub fn task(&self) -> &MemDataTask {
        &self.inner
    }

    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn begin_schedule(&self, schedule_status: ScheduleStatus) -> MemDataTaskScheduleDecision {
        let mut data = self.inner.lock_for_transition();
        match MemDataTask::schedule_decision(&data, schedule_status) {
            Some(true) => {
                data.scheduling = true;
                MemDataTaskScheduleDecision::Start(MemDataTaskScheduleGuard {
                    task: self.clone(),
                    active: true,
                })
            }
            Some(false) => MemDataTaskScheduleDecision::Skip,
            None => MemDataTaskScheduleDecision::Unexpected,
        }
    }
}

#[derive(Debug)]
pub enum MemDataTaskScheduleDecision {
    Unexpected,
    Skip,
    Start(MemDataTaskScheduleGuard),
}

#[derive(Debug)]
pub struct MemDataTaskScheduleGuard {
    task: MemDataTaskLease,
    active: bool,
}

impl MemDataTaskScheduleGuard {
    pub fn mark_scheduled(&mut self, now: i64, invalid_id: i64) -> bool {
        let mut data = self
            .task
            .inner
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let marked = MemDataTask::mark_scheduled_locked(&mut data, now, invalid_id);
        data.scheduling = false;
        self.active = false;
        self.task.inner.schedule_wait.notify_all();
        marked
    }
}

impl Drop for MemDataTaskScheduleGuard {
    fn drop(&mut self) {
        if self.active {
            let mut data = self
                .task
                .inner
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            data.scheduling = false;
            self.task.inner.schedule_wait.notify_all();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MemDataTaskSnapshot {
    tasks: Vec<MemDataTaskLease>,
}

impl MemDataTaskSnapshot {
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<MemDataTaskLease> {
        self.tasks.get(index).cloned()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemDataTaskCounts {
    pub processing_finished: bool,
    pub total_count: u32,
    pub finished_count: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemDataSyncDecision {
    pub need_sync: bool,
    pub all_finished: bool,
}

#[derive(Debug)]
struct MemDataRegistryData {
    processing_first: bool,
    maps: [HashMap<u64, MemDataTaskLease>; 2],
}

#[derive(Debug)]
pub struct MemDataTaskRegistry {
    data: Mutex<MemDataRegistryData>,
}

impl Default for MemDataTaskRegistry {
    fn default() -> Self {
        Self {
            data: Mutex::new(MemDataRegistryData {
                processing_first: true,
                maps: [HashMap::new(), HashMap::new()],
            }),
        }
    }
}

impl MemDataTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(data: &mut MemDataRegistryData, index: usize, task: MemDataTaskLease) -> bool {
        let tablet_id = task.task().tablet_id;
        match data.maps[index].entry(tablet_id) {
            Entry::Vacant(entry) => {
                entry.insert(task);
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub fn add_waiting(&self, tablet_id: u64, table_id: u64) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = usize::from(data.processing_first);
        Self::insert(
            &mut data,
            waiting,
            MemDataTaskLease::new(tablet_id, table_id),
        )
    }

    pub fn add_processing(&self, tablet_id: u64, table_id: u64) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let processing = usize::from(!data.processing_first);
        Self::insert(
            &mut data,
            processing,
            MemDataTaskLease::new(tablet_id, table_id),
        )
    }

    pub fn processing_snapshot(&self) -> MemDataTaskSnapshot {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let processing = usize::from(!data.processing_first);
        MemDataTaskSnapshot {
            tasks: data.maps[processing].values().cloned().collect(),
        }
    }

    pub fn processing_counts(&self) -> MemDataTaskCounts {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let processing = usize::from(!data.processing_first);
        let tasks = &data.maps[processing];
        let finished_count = tasks
            .values()
            .filter(|task| {
                matches!(
                    task.task().snapshot().status,
                    ScheduleStatus::Finish | ScheduleStatus::Cancel
                )
            })
            .count() as u32;
        let total_count = tasks.len() as u32;
        MemDataTaskCounts {
            processing_finished: finished_count > 0 && finished_count == total_count,
            total_count,
            finished_count,
        }
    }

    pub fn check_and_switch(&self, all_finished: bool) -> MemDataSyncDecision {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        let processing = usize::from(!data.processing_first);
        let waiting = usize::from(data.processing_first);
        let mut decision = MemDataSyncDecision {
            need_sync: false,
            all_finished,
        };
        if !data.maps[processing].is_empty() {
            if all_finished {
                data.maps[processing].clear();
                decision.all_finished = false;
            } else {
                decision.need_sync = true;
            }
        }
        if !decision.need_sync && !data.maps[waiting].is_empty() {
            decision.need_sync = true;
            data.processing_first = !data.processing_first;
        }
        decision
    }
}

#[derive(Debug)]
pub struct MemDataTaskExecutionGuard {
    task: MemDataTaskLease,
    completed: bool,
}

impl MemDataTaskExecutionGuard {
    pub fn new(task: MemDataTaskLease) -> Self {
        Self {
            task,
            completed: false,
        }
    }

    pub fn task(&self) -> &MemDataTaskLease {
        &self.task
    }

    pub fn finish_stopped(&mut self) {
        self.task.task().finish_stopped();
        self.completed = true;
    }

    pub fn complete(
        &mut self,
        retryable: bool,
        partition_changed: bool,
        memory_failure: bool,
    ) -> bool {
        let valid = self
            .task
            .task()
            .complete(retryable, partition_changed, memory_failure);
        self.completed = true;
        valid
    }
}

impl Drop for MemDataTaskExecutionGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut data = self
                .task
                .inner
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if data.status == ScheduleStatus::Running {
                data.status = ScheduleStatus::Cancel;
            }
        }
    }
}

#[derive(Default)]
struct ScheduleData {
    non_memdata_task_cycle: u32,
    need_memdata_sync: bool,
    task_id: i64,
    need_check: bool,
    all_finished: bool,
    status: ScheduleStatus,
}

#[derive(Default)]
pub struct ScheduleState {
    data: Mutex<ScheduleData>,
}

impl ScheduleState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn restart(&self, expected: ScheduleStatus) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if data.status == expected {
            return false;
        }
        data.need_check = false;
        data.all_finished = false;
        data.status = ScheduleStatus::Finish;
        data.task_id += 1;
        data.need_check = true;
        data.status = expected;
        true
    }

    pub fn record_sync_check(&self, sync_received: bool) -> bool {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if sync_received {
            data.non_memdata_task_cycle = 0;
            data.need_memdata_sync = true;
            false
        } else {
            data.non_memdata_task_cycle += 1;
            if data.non_memdata_task_cycle > NON_MEMDATA_TASK_CYCLE_MAX {
                data.non_memdata_task_cycle = 0;
                true
            } else {
                false
            }
        }
    }

    pub fn mark_processing_finished(&self) {
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        data.all_finished = true;
        data.need_memdata_sync = false;
    }

    pub fn all_finished(&self) -> bool {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .all_finished
    }

    pub fn set_all_finished(&self, value: bool) {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .all_finished = value;
    }

    pub fn need_memdata_sync(&self) -> bool {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .need_memdata_sync
    }

    pub fn status(&self) -> ScheduleStatus {
        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
    }

    pub fn snapshot(&self) -> ScheduleSnapshot {
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        ScheduleSnapshot {
            non_memdata_task_cycle: data.non_memdata_task_cycle,
            need_memdata_sync: data.need_memdata_sync,
            task_id: data.task_id,
            need_check: data.need_check,
            all_finished: data.all_finished,
            status: data.status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MemDataTaskExecutionGuard, MemDataTaskLease, MemDataTaskRegistry,
        MemDataTaskScheduleDecision, ScheduleState, ScheduleStatus, NON_MEMDATA_TASK_CYCLE_MAX,
    };
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn restart_advances_the_generation_and_reuses_completion_state() {
        let schedule = ScheduleState::new();
        assert_eq!(schedule.status(), ScheduleStatus::Prepare);
        assert!(schedule.restart(ScheduleStatus::Running));
        assert!(!schedule.restart(ScheduleStatus::Running));
        assert_eq!(schedule.snapshot().task_id, 1);
        assert!(schedule.snapshot().need_check);

        schedule.set_all_finished(true);
        assert!(schedule.restart(ScheduleStatus::Cancel));
        let snapshot = schedule.snapshot();
        assert_eq!(snapshot.task_id, 2);
        assert_eq!(snapshot.status, ScheduleStatus::Cancel);
        assert!(!snapshot.all_finished);
        assert!(snapshot.need_check);
    }

    #[test]
    fn sync_cycle_and_processing_completion_keep_their_invariants() {
        let schedule = ScheduleState::new();
        for _ in 0..NON_MEMDATA_TASK_CYCLE_MAX {
            assert!(!schedule.record_sync_check(false));
        }
        assert!(schedule.record_sync_check(false));
        assert_eq!(schedule.snapshot().non_memdata_task_cycle, 0);
        assert!(!schedule.need_memdata_sync());

        assert!(!schedule.record_sync_check(true));
        assert!(schedule.need_memdata_sync());
        schedule.mark_processing_finished();
        assert!(schedule.all_finished());
        assert!(!schedule.need_memdata_sync());
    }

    #[test]
    fn memdata_task_uses_atomic_schedule_and_completion_transitions() {
        let task = MemDataTaskLease::new(7, 11);
        assert_eq!(
            task.task().should_schedule(ScheduleStatus::Running),
            Some(true)
        );
        assert!(task.task().mark_scheduled(100, -1));
        assert!(!task.task().mark_scheduled(101, -1));
        assert_eq!(
            task.task().should_schedule(ScheduleStatus::Running),
            Some(false)
        );

        task.task().record_result(-5000);
        assert!(task.task().complete(false, false, false));
        assert_eq!(task.task().snapshot().status, ScheduleStatus::Prepare);
        assert!(task.task().mark_scheduled(102, -1));
        task.task().record_result(-4000);
        assert!(task.task().complete(true, false, false));
        assert_eq!(task.task().snapshot().failure_times, 1);
        assert!(task.task().mark_scheduled(103, -1));
        task.task().record_result(0);
        assert!(task.task().complete(false, false, false));
        assert_eq!(task.task().snapshot().status, ScheduleStatus::Finish);
    }

    #[test]
    fn execution_guard_prevents_stale_schedule_and_cancels_abandoned_execution() {
        let task = MemDataTaskLease::new(7, 11);
        assert!(task.task().mark_scheduled(100, -1));
        task.task().finish_stopped();
        assert!(!task.task().mark_scheduled(101, -1));
        assert_eq!(task.task().snapshot().status, ScheduleStatus::Finish);

        let retry = MemDataTaskLease::new(8, 12);
        assert!(retry.task().mark_scheduled(100, -1));
        drop(MemDataTaskExecutionGuard::new(retry.clone()));
        assert_eq!(retry.task().snapshot().status, ScheduleStatus::Cancel);
    }

    #[test]
    fn ping_pong_registry_preserves_snapshot_leases_across_reuse() {
        let registry = MemDataTaskRegistry::new();
        assert!(registry.add_waiting(1, 10));
        assert!(!registry.add_waiting(1, 11));
        assert!(registry.add_waiting(2, 20));

        let decision = registry.check_and_switch(false);
        assert!(decision.need_sync);
        let snapshot = registry.processing_snapshot();
        assert_eq!(snapshot.len(), 2);
        let retained = snapshot.get(0).unwrap();
        let retained_state = retained.task().snapshot();
        let counts = registry.processing_counts();
        assert_eq!(counts.total_count, 2);
        assert_eq!(counts.finished_count, 0);

        for index in 0..snapshot.len() {
            snapshot.get(index).unwrap().task().finish_stopped();
        }
        assert!(registry.processing_counts().processing_finished);
        assert!(registry.check_and_switch(true).need_sync == false);
        assert_eq!(registry.processing_counts().total_count, 0);
        assert_eq!(
            retained.task().snapshot().tablet_id,
            retained_state.tablet_id
        );
        assert_eq!(retained.task().snapshot().table_id, retained_state.table_id);
        assert_eq!(retained.task().snapshot().status, ScheduleStatus::Finish);

        assert!(registry.add_processing(3, 30));
        assert!(!registry.add_processing(3, 31));
        assert_eq!(registry.processing_snapshot().len(), 1);
    }

    #[test]
    fn schedule_guard_serializes_completion_and_competing_schedulers() {
        let task = MemDataTaskLease::new(7, 11);
        let mut schedule = match task.begin_schedule(ScheduleStatus::Running) {
            MemDataTaskScheduleDecision::Start(schedule) => schedule,
            _ => panic!("prepared task should start scheduling"),
        };

        let (completion_started_sender, completion_started_receiver) = mpsc::channel();
        let (completion_finished_sender, completion_finished_receiver) = mpsc::channel();
        let completion_task = task.clone();
        let completion = thread::spawn(move || {
            completion_started_sender.send(()).unwrap();
            completion_task.task().finish_stopped();
            completion_finished_sender.send(()).unwrap();
        });
        completion_started_receiver.recv().unwrap();

        let (competitor_started_sender, competitor_started_receiver) = mpsc::channel();
        let (competitor_finished_sender, competitor_finished_receiver) = mpsc::channel();
        let competitor_task = task.clone();
        let competitor = thread::spawn(move || {
            competitor_started_sender.send(()).unwrap();
            let skipped = matches!(
                competitor_task.begin_schedule(ScheduleStatus::Running),
                MemDataTaskScheduleDecision::Skip
            );
            competitor_finished_sender.send(skipped).unwrap();
        });
        competitor_started_receiver.recv().unwrap();

        thread::sleep(Duration::from_millis(20));
        assert!(completion_finished_receiver.try_recv().is_err());
        assert!(competitor_finished_receiver.try_recv().is_err());
        assert!(schedule.mark_scheduled(100, -1));
        completion_finished_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(competitor_finished_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap());
        completion.join().unwrap();
        competitor.join().unwrap();
        assert_eq!(task.task().snapshot().status, ScheduleStatus::Finish);
    }

    #[test]
    fn dropped_schedule_guard_allows_dag_creation_retry() {
        let task = MemDataTaskLease::new(7, 11);
        let schedule = match task.begin_schedule(ScheduleStatus::Running) {
            MemDataTaskScheduleDecision::Start(schedule) => schedule,
            _ => panic!("prepared task should start scheduling"),
        };
        drop(schedule);

        let mut retry = match task.begin_schedule(ScheduleStatus::Running) {
            MemDataTaskScheduleDecision::Start(schedule) => schedule,
            _ => panic!("aborted scheduling should remain retryable"),
        };
        assert!(retry.mark_scheduled(100, -1));
        assert_eq!(task.task().snapshot().status, ScheduleStatus::Running);
    }
}
