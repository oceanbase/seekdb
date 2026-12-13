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

use crate::kmeans::{self, TrainedCenters, VectorSource};
use crate::{CancellationToken, Error, MemoryBudget, Reservation, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Mutex,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Distance {
    L2,
    InnerProduct,
    Cosine,
}

#[derive(Clone, Copy, Debug)]
pub struct CenterConfig {
    pub dim: usize,
    pub lists: usize,
    pub samples_per_list: usize,
    pub distance: Distance,
}

#[derive(Clone, Copy, Debug)]
pub struct PqConfig {
    pub dim: usize,
    pub subspaces: usize,
    pub nbits: u32,
    pub samples_per_list: usize,
    pub max_threads: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum TrainingSpec {
    Flat(CenterConfig),
    Sq8(CenterConfig),
    Pq(PqConfig),
}

#[derive(Clone, Debug)]
pub struct CenterSet {
    dim: usize,
    values: Vec<f32>,
}

impl CenterSet {
    pub(crate) fn new(dim: usize, values: Vec<f32>) -> Self {
        Self { dim, values }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.values.len() / self.dim
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&[f32]> {
        (index < self.len()).then(|| &self.values[index * self.dim..(index + 1) * self.dim])
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }
}

#[derive(Debug)]
pub struct Sq8Metadata {
    minimum: Vec<f32>,
    maximum: Vec<f32>,
    step: Vec<f32>,
    _memory: Vec<Reservation>,
}

impl Sq8Metadata {
    pub fn minimum(&self) -> &[f32] {
        &self.minimum
    }
    pub fn maximum(&self) -> &[f32] {
        &self.maximum
    }
    pub fn step(&self) -> &[f32] {
        &self.step
    }
}

#[derive(Debug)]
enum OutputKind {
    Centers,
    Sq8(Sq8Metadata),
    Pq,
}

#[derive(Debug)]
pub struct TrainingOutput {
    kind: OutputKind,
    centers: Vec<CenterSet>,
    _memory: Vec<Reservation>,
}

impl TrainingOutput {
    pub fn center_sets(&self) -> &[CenterSet] {
        &self.centers
    }

    pub fn sq8_metadata(&self) -> Option<&Sq8Metadata> {
        match &self.kind {
            OutputKind::Sq8(metadata) => Some(metadata),
            _ => None,
        }
    }

    pub fn is_pq(&self) -> bool {
        matches!(self.kind, OutputKind::Pq)
    }
}

pub(crate) struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D049BB133111EB);
        value ^ (value >> 31)
    }

    pub fn index(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next() % upper as u64) as usize
    }
}

struct SampleStore {
    dim: usize,
    capacity: usize,
    vectors: Vec<Vec<f32>>,
    _memory: Vec<Reservation>,
    total_seen: usize,
    random: Random,
}

impl SampleStore {
    fn new(dim: usize, capacity: usize, seed: u64) -> Self {
        Self {
            dim,
            capacity,
            vectors: Vec::new(),
            _memory: Vec::new(),
            total_seen: 0,
            random: Random::new(seed),
        }
    }

    fn append(&mut self, vector: &[f32], budget: &MemoryBudget) -> Result<()> {
        if self.vectors.len() < self.capacity {
            let bytes = u64::try_from(vector.len())
                .ok()
                .and_then(|length| length.checked_mul(size_of::<f32>() as u64))
                .ok_or(Error::OutOfMemory)?;
            let memory = budget.reserve(bytes)?;
            let mut stored = Vec::new();
            stored
                .try_reserve_exact(vector.len())
                .map_err(|_| Error::OutOfMemory)?;
            stored.extend_from_slice(vector);
            self.vectors.push(stored);
            self._memory.push(memory);
        } else {
            let selected = self.random.index(self.total_seen);
            if selected < self.vectors.len() {
                self.vectors[selected].copy_from_slice(vector);
            }
        }
        self.total_seen += 1;
        Ok(())
    }
}

impl VectorSource for SampleStore {
    fn len(&self) -> usize {
        self.vectors.len()
    }
    fn dim(&self) -> usize {
        self.dim
    }
    fn vector(&self, index: usize) -> &[f32] {
        &self.vectors[index]
    }
}

struct PqSamples<'a> {
    samples: &'a SampleStore,
    subspace: usize,
    sub_dim: usize,
}

impl VectorSource for PqSamples<'_> {
    fn len(&self) -> usize {
        self.samples.vectors.len()
    }
    fn dim(&self) -> usize {
        self.sub_dim
    }

    fn vector(&self, index: usize) -> &[f32] {
        let start = self.subspace * self.sub_dim;
        &self.samples.vectors[index][start..start + self.sub_dim]
    }
}

struct Sq8Builder {
    minimum: Vec<f32>,
    maximum: Vec<f32>,
    _memory: Vec<Reservation>,
}

impl Sq8Builder {
    fn new(dim: usize, budget: &MemoryBudget) -> Result<Self> {
        let bytes = u64::try_from(dim)
            .ok()
            .and_then(|length| length.checked_mul(size_of::<f32>() as u64))
            .ok_or(Error::OutOfMemory)?;
        let minimum_memory = budget.reserve(bytes)?;
        let mut minimum = Vec::new();
        minimum
            .try_reserve_exact(dim)
            .map_err(|_| Error::OutOfMemory)?;
        minimum.resize(dim, f32::MAX);
        let maximum_memory = budget.reserve(bytes)?;
        let mut maximum = Vec::new();
        maximum
            .try_reserve_exact(dim)
            .map_err(|_| Error::OutOfMemory)?;
        maximum.resize(dim, f32::MIN_POSITIVE);
        Ok(Self {
            minimum,
            maximum,
            _memory: vec![minimum_memory, maximum_memory],
        })
    }

    fn update(&mut self, vector: &[f32]) {
        for index in 0..vector.len() {
            self.minimum[index] = self.minimum[index].min(vector[index]);
            self.maximum[index] = self.maximum[index].max(vector[index]);
        }
    }

    fn finish(self, budget: &MemoryBudget) -> Result<Sq8Metadata> {
        let bytes = u64::try_from(self.minimum.len())
            .ok()
            .and_then(|length| length.checked_mul(size_of::<f32>() as u64))
            .ok_or(Error::OutOfMemory)?;
        let step_memory = budget.reserve(bytes)?;
        let step = self
            .minimum
            .iter()
            .zip(&self.maximum)
            .map(|(minimum, maximum)| (maximum - minimum) / 255.0)
            .collect();
        let mut memory = self._memory;
        memory.push(step_memory);
        Ok(Sq8Metadata {
            minimum: self.minimum,
            maximum: self.maximum,
            step,
            _memory: memory,
        })
    }
}

pub struct Sq8Trainer {
    dim: usize,
    budget: MemoryBudget,
    builder: Sq8Builder,
    total_seen: usize,
}

impl Sq8Trainer {
    pub fn new(dim: usize, budget: MemoryBudget) -> Result<Self> {
        if dim == 0 {
            return Err(Error::InvalidConfiguration("dimension must be positive"));
        }
        let builder = Sq8Builder::new(dim, &budget)?;
        Ok(Self {
            dim,
            budget,
            builder,
            total_seen: 0,
        })
    }

    pub fn append(&mut self, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(Error::DimensionMismatch {
                expected: self.dim,
                actual: vector.len(),
            });
        }
        self.builder.update(vector);
        self.total_seen += 1;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.total_seen == 0
    }

    pub fn train(self) -> Result<Sq8Metadata> {
        self.builder.finish(&self.budget)
    }
}

pub struct Trainer {
    spec: TrainingSpec,
    seed: u64,
    budget: MemoryBudget,
    cancellation: CancellationToken,
    samples: SampleStore,
    sq8: Option<Sq8Builder>,
}

impl Trainer {
    pub fn new(spec: TrainingSpec, seed: u64, budget: MemoryBudget) -> Result<Self> {
        Self::with_cancellation(spec, seed, budget, CancellationToken::default())
    }

    pub fn with_cancellation(
        spec: TrainingSpec,
        seed: u64,
        budget: MemoryBudget,
        cancellation: CancellationToken,
    ) -> Result<Self> {
        let (dim, lists, samples_per_list) = match spec {
            TrainingSpec::Flat(config) | TrainingSpec::Sq8(config) => {
                validate_center_config(config)?;
                (config.dim, config.lists, config.samples_per_list)
            }
            TrainingSpec::Pq(config) => {
                validate_pq_config(config)?;
                (config.dim, 1_usize << config.nbits, config.samples_per_list)
            }
        };
        let capacity = lists
            .checked_mul(samples_per_list)
            .ok_or(Error::InvalidConfiguration("sample count overflow"))?;
        let sq8 = match spec {
            TrainingSpec::Sq8(_) => Some(Sq8Builder::new(dim, &budget)?),
            _ => None,
        };
        Ok(Self {
            spec,
            seed,
            budget: budget.clone(),
            cancellation,
            samples: SampleStore::new(dim, capacity, seed),
            sq8,
        })
    }

    pub fn append(&mut self, vector: &[f32]) -> Result<()> {
        if vector.len() != self.samples.dim {
            return Err(Error::DimensionMismatch {
                expected: self.samples.dim,
                actual: vector.len(),
            });
        }
        self.samples.append(vector, &self.budget)?;
        if let Some(sq8) = &mut self.sq8 {
            sq8.update(vector);
        }
        Ok(())
    }

    pub fn sample_count(&self) -> usize {
        self.samples.vectors.len()
    }
    pub fn total_seen(&self) -> usize {
        self.samples.total_seen
    }

    pub fn train(self) -> Result<TrainingOutput> {
        let max_threads = match self.spec {
            TrainingSpec::Pq(config) => config.max_threads,
            _ => 1,
        };
        self.train_with_thread_limit(max_threads)
    }

    pub fn train_with_thread_limit(mut self, max_threads: usize) -> Result<TrainingOutput> {
        if max_threads == 0 {
            return Err(Error::InvalidConfiguration("thread limit must be positive"));
        }
        if self.samples.vectors.is_empty() {
            return Err(Error::EmptySamples);
        }
        match self.spec {
            TrainingSpec::Flat(config) | TrainingSpec::Sq8(config) => {
                if config.distance == Distance::Cosine {
                    for vector in &mut self.samples.vectors {
                        kmeans::normalize(vector);
                    }
                }
                let trained = kmeans::train(
                    &self.samples,
                    config.lists,
                    config.distance != Distance::L2,
                    self.seed,
                    &self.budget,
                    &|| self.cancellation.is_cancelled(),
                )?;
                let (kind, memory) = match self.sq8 {
                    Some(sq8) => {
                        let metadata = sq8.finish(&self.budget)?;
                        (OutputKind::Sq8(metadata), vec![trained.memory])
                    }
                    None => (OutputKind::Centers, vec![trained.memory]),
                };
                Ok(TrainingOutput {
                    kind,
                    centers: vec![trained.centers],
                    _memory: memory,
                })
            }
            TrainingSpec::Pq(config) => self.train_pq(config, max_threads.min(config.max_threads)),
        }
    }

    fn train_pq(self, config: PqConfig, max_threads: usize) -> Result<TrainingOutput> {
        let lists = 1_usize << config.nbits;
        let sub_dim = config.dim / config.subspaces;
        let workers = max_threads.clamp(1, config.subspaces);
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let results = Mutex::new(
            std::iter::repeat_with(|| None)
                .take(config.subspaces)
                .collect::<Vec<Option<TrainedCenters>>>(),
        );
        let errors = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    if stop.load(Ordering::Acquire) || self.cancellation.is_cancelled() {
                        break;
                    }
                    let subspace = next.fetch_add(1, Ordering::AcqRel);
                    if subspace >= config.subspaces {
                        break;
                    }
                    let source = PqSamples {
                        samples: &self.samples,
                        subspace,
                        sub_dim,
                    };
                    let seed = self.seed ^ (subspace as u64 + 1).wrapping_mul(0x9E3779B97F4A7C15);
                    let result = kmeans::train(&source, lists, false, seed, &self.budget, &|| {
                        stop.load(Ordering::Acquire) || self.cancellation.is_cancelled()
                    });
                    match result {
                        Ok(trained) => results.lock().unwrap()[subspace] = Some(trained),
                        Err(error) => {
                            stop.store(true, Ordering::Release);
                            errors.lock().unwrap().push(error);
                            break;
                        }
                    }
                });
            }
        });
        if self.cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if let Some(error) = errors.into_inner().unwrap().into_iter().next() {
            return Err(error);
        }
        let mut centers = Vec::with_capacity(config.subspaces);
        let mut memory = Vec::with_capacity(config.subspaces);
        for trained in results.into_inner().unwrap() {
            let trained = trained.ok_or(Error::Cancelled)?;
            centers.push(trained.centers);
            memory.push(trained.memory);
        }
        Ok(TrainingOutput {
            kind: OutputKind::Pq,
            centers,
            _memory: memory,
        })
    }
}

fn validate_center_config(config: CenterConfig) -> Result<()> {
    if config.dim == 0 || config.lists == 0 || config.samples_per_list == 0 {
        return Err(Error::InvalidConfiguration(
            "dimension, lists, and samples per list must be positive",
        ));
    }
    Ok(())
}

fn validate_pq_config(config: PqConfig) -> Result<()> {
    if config.dim == 0
        || config.subspaces == 0
        || !config.dim.is_multiple_of(config.subspaces)
        || config.nbits == 0
        || config.nbits > 24
        || config.samples_per_list == 0
        || config.max_threads == 0
    {
        return Err(Error::InvalidConfiguration(
            "invalid PQ training parameters",
        ));
    }
    Ok(())
}
