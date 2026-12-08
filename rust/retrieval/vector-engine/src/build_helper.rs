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

use crate::runtime::{HostLease, RegistryError};
use crate::{
    CancellationToken, CenterConfig, Distance, Error, PqConfig, ResourceManager, Result,
    Sq8Metadata, Sq8Trainer, Trainer, TrainingOutput, TrainingSpec,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

pub(crate) struct BuildHelperRegistry {
    entries: RwLock<HashMap<(u64, u64), Arc<HostLease>>>,
}

impl BuildHelperRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn insert(
        &self,
        tablet_id: u64,
        context_id: u64,
        helper: Arc<HostLease>,
        overwrite: bool,
    ) -> std::result::Result<(), RegistryError> {
        let previous = {
            let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if !overwrite && entries.contains_key(&(tablet_id, context_id)) {
                return Err(RegistryError::AlreadyExists);
            }
            entries.insert((tablet_id, context_id), helper)
        };
        drop(previous);
        Ok(())
    }

    pub(crate) fn get(&self, tablet_id: u64, context_id: u64) -> Option<Arc<HostLease>> {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(tablet_id, context_id))
            .cloned()
    }

    pub(crate) fn remove(&self, tablet_id: u64, context_id: u64) -> Option<Arc<HostLease>> {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(tablet_id, context_id))
    }

    pub(crate) fn drain(&self) -> Vec<Arc<HostLease>> {
        std::mem::take(&mut *self.entries.write().unwrap_or_else(PoisonError::into_inner))
            .into_values()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildHelperKind {
    Flat,
    Sq8,
    Pq,
}

#[derive(Clone, Copy, Debug)]
pub struct BuildHelperConfig {
    pub kind: BuildHelperKind,
    pub resource_group: u64,
    pub lists: usize,
    pub samples_per_list: usize,
    pub distance: Distance,
    pub subspaces: usize,
    pub nbits: u32,
    pub max_threads: usize,
    pub memory_limit: u64,
    pub parallel_memory_required: u64,
    pub seed: u64,
}

struct TrainingSession {
    config: BuildHelperConfig,
    dim: usize,
    cancellation: CancellationToken,
    trainer: Option<Trainer>,
    sq8: Option<Sq8Trainer>,
    output: Option<TrainingOutput>,
    metadata: Option<Sq8Metadata>,
}

impl TrainingSession {
    fn new(config: BuildHelperConfig, dim: usize) -> Result<Self> {
        if dim == 0 || config.max_threads == 0 {
            return Err(Error::InvalidConfiguration(
                "dimension, samples per list and thread limit must be positive",
            ));
        }
        let cancellation = CancellationToken::default();
        crate::training_registry::register(config.resource_group, &cancellation);
        let budget = ResourceManager::global().budget(
            config.resource_group,
            (config.memory_limit != 0).then_some(config.memory_limit),
        );
        let result = match config.kind {
            BuildHelperKind::Flat => Trainer::with_cancellation(
                TrainingSpec::Flat(CenterConfig {
                    dim,
                    lists: config.lists,
                    samples_per_list: config.samples_per_list,
                    distance: config.distance,
                }),
                config.seed,
                budget,
                cancellation.clone(),
            )
            .map(|trainer| (Some(trainer), None)),
            BuildHelperKind::Sq8 => {
                Sq8Trainer::new(dim, budget).map(|trainer| (None, Some(trainer)))
            }
            BuildHelperKind::Pq => Trainer::with_cancellation(
                TrainingSpec::Pq(PqConfig {
                    dim,
                    subspaces: config.subspaces,
                    nbits: config.nbits,
                    samples_per_list: config.samples_per_list,
                    max_threads: config.max_threads,
                }),
                config.seed,
                budget,
                cancellation.clone(),
            )
            .map(|trainer| (Some(trainer), None)),
        };
        match result {
            Ok((trainer, sq8)) => Ok(Self {
                config,
                dim,
                cancellation,
                trainer,
                sq8,
                output: None,
                metadata: None,
            }),
            Err(error) => {
                crate::training_registry::unregister(config.resource_group, &cancellation);
                Err(error)
            }
        }
    }

    fn append(&mut self, vector: &[f32]) -> Result<()> {
        if let Some(trainer) = &mut self.trainer {
            trainer.append(vector)
        } else if let Some(sq8) = &mut self.sq8 {
            sq8.append(vector)
        } else {
            Err(Error::InvalidState("training has already been built"))
        }
    }

    fn build(&mut self, thread_limit: usize) -> Result<()> {
        if let Some(trainer) = self.trainer.take() {
            trainer
                .train_with_thread_limit(thread_limit)
                .map(|output| self.output = Some(output))
        } else if let Some(sq8) = self.sq8.take() {
            sq8.train().map(|metadata| self.metadata = Some(metadata))
        } else {
            Err(Error::InvalidState("training has already been built"))
        }
    }

    fn is_empty(&self) -> bool {
        self.trainer.as_ref().map_or_else(
            || self.sq8.as_ref().is_none_or(Sq8Trainer::is_empty),
            |trainer| trainer.sample_count() == 0,
        )
    }

    fn center_set(&self, set_index: usize) -> Option<&crate::CenterSet> {
        self.output.as_ref()?.center_sets().get(set_index)
    }

    fn center_count(&self) -> usize {
        self.center_set(0).map_or(0, crate::CenterSet::len)
    }

    fn total_center_count(&self) -> usize {
        self.output
            .as_ref()
            .map_or(0, |output| output.center_sets().len() * self.center_count())
    }

    fn center_dim(&self) -> usize {
        self.center_set(0).map_or(0, crate::CenterSet::dim)
    }

    fn center(&self, index: usize) -> Result<&[f32]> {
        let per_set = self.center_count();
        if per_set == 0 || index >= self.total_center_count() {
            return Err(Error::IndexOutOfBounds);
        }
        let (set_index, center_index) = if self.config.kind == BuildHelperKind::Pq {
            (index / per_set, index % per_set)
        } else {
            (0, index)
        };
        self.center_set(set_index)
            .and_then(|centers| centers.get(center_index))
            .ok_or(Error::IndexOutOfBounds)
    }

    fn sq8_metadata(&self, row: usize) -> Result<&[f32]> {
        let metadata = self
            .metadata
            .as_ref()
            .or_else(|| self.output.as_ref().and_then(TrainingOutput::sq8_metadata))
            .ok_or(Error::InvalidState("SQ8 metadata is not built"))?;
        match row {
            0 => Ok(metadata.minimum()),
            1 => Ok(metadata.maximum()),
            2 => Ok(metadata.step()),
            _ => Err(Error::IndexOutOfBounds),
        }
    }
}

impl Drop for TrainingSession {
    fn drop(&mut self) {
        crate::training_registry::unregister(self.config.resource_group, &self.cancellation);
    }
}

enum Initialization {
    New,
    Ready,
    Failed(Error),
}

#[derive(Default)]
struct HelperState {
    config: Option<BuildHelperConfig>,
    initialization: Option<Initialization>,
}

pub struct VectorBuildHelper {
    state: Mutex<HelperState>,
    session: OnceLock<TrainingSession>,
}

impl VectorBuildHelper {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(HelperState::default()),
            session: OnceLock::new(),
        }
    }

    pub fn configure(&self, config: BuildHelperConfig) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.config.is_some()
            || !matches!(state.initialization, None | Some(Initialization::New))
        {
            return Err(Error::InvalidState("build helper is already configured"));
        }
        state.config = Some(config);
        state.initialization = Some(Initialization::New);
        Ok(())
    }

    pub fn initialize(&self, dim: usize) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &state.initialization {
            Some(Initialization::Ready) => return Ok(()),
            Some(Initialization::Failed(error)) => return Err(error.clone()),
            Some(Initialization::New) => {}
            None => {
                let error = Error::InvalidState("build helper is not configured");
                state.initialization = Some(Initialization::Failed(error.clone()));
                return Err(error);
            }
        }
        let config = state
            .config
            .ok_or(Error::InvalidState("build helper is not configured"))?;
        match TrainingSession::new(config, dim) {
            Ok(session) => {
                self.session
                    .set(session)
                    .map_err(|_| Error::InvalidState("build helper session already exists"))?;
                state.initialization = Some(Initialization::Ready);
                Ok(())
            }
            Err(error) => {
                state.initialization = Some(Initialization::Failed(error.clone()));
                Err(error)
            }
        }
    }

    pub fn initialized(&self) -> bool {
        matches!(
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .initialization,
            Some(Initialization::Ready)
        )
    }

    fn session(&self) -> Result<&TrainingSession> {
        self.session
            .get()
            .ok_or(Error::InvalidState("build helper is not initialized"))
    }

    fn session_mut(&mut self) -> Result<&mut TrainingSession> {
        self.session
            .get_mut()
            .ok_or(Error::InvalidState("build helper is not initialized"))
    }

    pub fn append(&mut self, vector: &[f32]) -> Result<()> {
        self.session_mut()?.append(vector)
    }

    pub fn select_thread_limit(&self, free_memory: u64) -> usize {
        self.session().map_or(1, |session| {
            if session.config.kind == BuildHelperKind::Pq
                && free_memory > session.config.parallel_memory_required
            {
                session.config.max_threads
            } else {
                1
            }
        })
    }

    pub fn build(&mut self, thread_limit: usize) -> Result<()> {
        self.session_mut()?.build(thread_limit)
    }

    pub fn cancel(&self) {
        if let Ok(session) = self.session() {
            session.cancellation.cancel();
        }
    }

    pub fn task_count(&self) -> usize {
        self.session().map_or(0, |session| {
            if session.config.kind == BuildHelperKind::Pq {
                session.config.subspaces
            } else {
                1
            }
        })
    }

    pub fn dim(&self) -> usize {
        self.session().map_or(0, |session| session.dim)
    }

    pub fn is_empty(&self) -> bool {
        match self.session() {
            Ok(session) => session.is_empty(),
            Err(_) => true,
        }
    }

    pub fn center_count(&self) -> usize {
        self.session().map_or(0, TrainingSession::center_count)
    }

    pub fn total_center_count(&self) -> usize {
        self.session()
            .map_or(0, TrainingSession::total_center_count)
    }

    pub fn center_dim(&self) -> usize {
        self.session().map_or(0, TrainingSession::center_dim)
    }

    pub fn center(&self, index: usize) -> Result<&[f32]> {
        self.session()?.center(index)
    }

    pub fn sq8_metadata(&self, row: usize) -> Result<&[f32]> {
        self.session()?.sq8_metadata(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn config(kind: BuildHelperKind) -> BuildHelperConfig {
        BuildHelperConfig {
            kind,
            resource_group: 0,
            lists: 1,
            samples_per_list: 1,
            distance: Distance::L2,
            subspaces: 1,
            nbits: 1,
            max_threads: 2,
            memory_limit: 0,
            parallel_memory_required: 10,
            seed: 7,
        }
    }

    #[test]
    fn initialization_is_idempotent_and_failures_are_sticky() {
        let helper = VectorBuildHelper::new();
        helper.configure(config(BuildHelperKind::Flat)).unwrap();
        assert!(helper.initialize(0).is_err());
        assert!(helper.initialize(2).is_err());
        assert!(!helper.initialized());

        let ready = VectorBuildHelper::new();
        ready.configure(config(BuildHelperKind::Flat)).unwrap();
        ready.initialize(2).unwrap();
        ready.initialize(2).unwrap();
        assert!(ready.initialized());
    }

    #[test]
    fn concurrent_initialization_creates_one_session() {
        let helper = Arc::new(VectorBuildHelper::new());
        helper.configure(config(BuildHelperKind::Flat)).unwrap();
        let mut workers = Vec::new();
        for _ in 0..8 {
            let helper = Arc::clone(&helper);
            workers.push(std::thread::spawn(move || helper.initialize(2)));
        }
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        assert_eq!(helper.dim(), 2);
    }

    #[test]
    fn native_helper_owns_training_results_and_parallel_policy() {
        let mut flat = VectorBuildHelper::new();
        flat.configure(config(BuildHelperKind::Flat)).unwrap();
        flat.initialize(2).unwrap();
        flat.append(&[0.0, 0.0]).unwrap();
        assert!(!flat.is_empty());
        flat.build(1).unwrap();
        assert_eq!(flat.total_center_count(), 1);
        assert_eq!(flat.center(0).unwrap(), &[0.0, 0.0]);

        let pq = VectorBuildHelper::new();
        let mut pq_config = config(BuildHelperKind::Pq);
        pq_config.nbits = 1;
        pq.configure(pq_config).unwrap();
        pq.initialize(2).unwrap();
        assert_eq!(pq.select_thread_limit(10), 1);
        assert_eq!(pq.select_thread_limit(11), 2);
        assert_eq!(pq.task_count(), 1);

        let mut pq = VectorBuildHelper::new();
        pq.configure(pq_config).unwrap();
        pq.initialize(2).unwrap();
        for vector in [[0.0, 0.0], [1.0, 1.0], [10.0, 10.0], [11.0, 11.0]] {
            pq.append(&vector).unwrap();
        }
        pq.build(2).unwrap();
        assert_eq!(pq.total_center_count(), 2);
        assert_eq!(pq.center_dim(), 2);
        assert_eq!(pq.center(0).unwrap().len(), 2);
        assert!(pq.center(2).is_err());

        let mut sq8 = VectorBuildHelper::new();
        sq8.configure(config(BuildHelperKind::Sq8)).unwrap();
        sq8.initialize(2).unwrap();
        sq8.append(&[-1.0, 2.0]).unwrap();
        sq8.append(&[3.0, 4.0]).unwrap();
        sq8.build(1).unwrap();
        assert_eq!(sq8.sq8_metadata(0).unwrap(), &[-1.0, 2.0]);
        assert_eq!(sq8.sq8_metadata(1).unwrap(), &[3.0, 4.0]);
        assert_eq!(sq8.sq8_metadata(2).unwrap().len(), 2);
    }

    #[test]
    fn registry_rejects_conflicts_and_releases_after_the_final_lease() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        fn release(_: usize) {
            RELEASES.fetch_add(1, Ordering::SeqCst);
        }
        let registry = BuildHelperRegistry::new();
        RELEASES.store(0, Ordering::SeqCst);
        let lease = Arc::new(HostLease::new(7, release));
        registry.insert(1, 2, Arc::clone(&lease), false).unwrap();
        assert!(registry.insert(1, 2, lease, false).is_err());
        let first = registry.get(1, 2).unwrap();
        let removed = registry.remove(1, 2).unwrap();
        drop(removed);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 0);
        drop(first);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 1);
    }
}
