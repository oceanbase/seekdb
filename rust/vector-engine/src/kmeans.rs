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

use crate::trainer::{CenterSet, Random};
use crate::{Error, MemoryBudget, Reservation, Result};

const GATE_DISTANCE_FACTOR: f32 = 4.0;
const EARLY_FINISH_THRESHOLD: f32 = 0.001;
const MAX_ITERATIONS: usize = 25;

pub(crate) trait VectorSource: Sync {
    fn len(&self) -> usize;
    fn dim(&self) -> usize;
    fn vector(&self, index: usize) -> &[f32];
}

pub(crate) struct TrainedCenters {
    pub centers: CenterSet,
    pub memory: Reservation,
}

struct Centers {
    values: Vec<f32>,
    _memory: Reservation,
    dim: usize,
}

impl Centers {
    fn with_capacity(count: usize, dim: usize, budget: &MemoryBudget) -> Result<Self> {
        let elements = count.checked_mul(dim).ok_or(Error::OutOfMemory)?;
        let bytes = u64::try_from(elements)
            .ok()
            .and_then(|elements| elements.checked_mul(size_of::<f32>() as u64))
            .ok_or(Error::OutOfMemory)?;
        let memory = budget.reserve(bytes)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(elements)
            .map_err(|_| Error::OutOfMemory)?;
        Ok(Self {
            values,
            _memory: memory,
            dim,
        })
    }

    fn zeros(count: usize, dim: usize, budget: &MemoryBudget) -> Result<Self> {
        let mut centers = Self::with_capacity(count, dim, budget)?;
        centers.values.resize(count * dim, 0.0);
        Ok(centers)
    }

    fn len(&self) -> usize {
        self.values.len() / self.dim
    }

    fn get(&self, index: usize) -> &[f32] {
        &self.values[index * self.dim..(index + 1) * self.dim]
    }

    fn get_mut(&mut self, index: usize) -> &mut [f32] {
        &mut self.values[index * self.dim..(index + 1) * self.dim]
    }

    fn push(&mut self, vector: &[f32]) {
        debug_assert_eq!(self.dim, vector.len());
        self.values.extend_from_slice(vector);
    }

    fn into_output(self) -> TrainedCenters {
        TrainedCenters {
            centers: CenterSet::new(self.dim, self.values),
            memory: self._memory,
        }
    }
}

fn distance(left: &[f32], right: &[f32]) -> f32 {
    vector_kernels::l2_square_saturating_f32(left, right)
}

pub(crate) fn normalize(vector: &mut [f32]) {
    let norm_square = vector_kernels::l2_norm_square(vector);
    if norm_square > 0.0 && (1.0 - norm_square).abs() > 0.00001 {
        let norm = norm_square.sqrt();
        for value in vector {
            *value /= norm;
        }
    }
}

fn center_distance_index(left: usize, right: usize) -> usize {
    let (high, low) = if left > right {
        (left, right)
    } else {
        (right, left)
    };
    high * (high - 1) / 2 + low
}

pub(crate) fn train<S, F>(
    source: &S,
    lists: usize,
    normalize_centers: bool,
    seed: u64,
    budget: &MemoryBudget,
    is_cancelled: &F,
) -> Result<TrainedCenters>
where
    S: VectorSource,
    F: Fn() -> bool + Sync,
{
    if source.len() == 0 {
        return Err(Error::EmptySamples);
    }
    if is_cancelled() {
        return Err(Error::Cancelled);
    }
    let dim = source.dim();
    let mut random = Random::new(seed);
    if lists >= source.len() {
        let mut centers = Centers::with_capacity(source.len(), dim, budget)?;
        for index in 0..source.len() {
            centers.push(source.vector(index));
            if normalize_centers {
                normalize(centers.get_mut(centers.len() - 1));
            }
        }
        return Ok(centers.into_output());
    }

    let mut centers = Centers::with_capacity(lists, dim, budget)?;
    centers.push(source.vector(random.index(source.len())));
    let weights_bytes = u64::try_from(source.len())
        .ok()
        .and_then(|count| count.checked_mul(size_of::<f32>() as u64))
        .ok_or(Error::OutOfMemory)?;
    let _weights_memory = budget.reserve(weights_bytes)?;
    let mut weights = Vec::new();
    weights
        .try_reserve_exact(source.len())
        .map_err(|_| Error::OutOfMemory)?;
    weights.resize(source.len(), f32::MAX);

    while centers.len() < lists {
        if is_cancelled() {
            return Err(Error::Cancelled);
        }
        let current = centers.get(centers.len() - 1);
        let mut sum = 0.0_f32;
        for (index, weight) in weights.iter_mut().enumerate() {
            let candidate_distance = distance(source.vector(index), current);
            let candidate_distance = candidate_distance * candidate_distance;
            if candidate_distance < *weight {
                *weight = candidate_distance;
            }
            sum += *weight;
        }
        let mut random_weight = (random.index(100) as f32 + 1.0) / 100.0 * sum;
        let mut selected = source.len() - 1;
        for (index, weight) in weights.iter().enumerate() {
            random_weight -= *weight;
            if random_weight <= 0.0 {
                selected = index;
                break;
            }
        }
        centers.push(source.vector(selected));
    }

    let pair_count = lists
        .checked_mul(lists.saturating_sub(1))
        .and_then(|count| count.checked_div(2))
        .ok_or(Error::OutOfMemory)?;
    let mut center_distances = Centers::with_capacity(pair_count, 1, budget)?;
    center_distances.values.resize(pair_count, 0.0);
    let counts_bytes = u64::try_from(lists)
        .ok()
        .and_then(|count| count.checked_mul(size_of::<u32>() as u64))
        .ok_or(Error::OutOfMemory)?;
    let _counts_memory = budget.reserve(counts_bytes)?;
    let mut counts = Vec::new();
    counts
        .try_reserve_exact(lists)
        .map_err(|_| Error::OutOfMemory)?;
    counts.resize(lists, 0_u32);
    let mut next = Centers::zeros(lists, dim, budget)?;
    let mut previous_objective = 0.0_f32;

    for iteration in 0..MAX_ITERATIONS {
        if is_cancelled() {
            return Err(Error::Cancelled);
        }
        counts.fill(0);
        next.values.fill(0.0);
        for left in 0..lists {
            for right in left + 1..lists {
                let index = center_distance_index(left, right);
                center_distances.values[index] = distance(centers.get(left), centers.get(right));
            }
        }

        let mut objective = 0.0_f32;
        for sample_index in 0..source.len() {
            if is_cancelled() {
                return Err(Error::Cancelled);
            }
            let sample = source.vector(sample_index);
            let mut nearest = 0;
            let mut minimum = distance(sample, centers.get(0));
            let mut gate = minimum * GATE_DISTANCE_FACTOR;
            for candidate in 1..lists {
                let separation = center_distances.values[center_distance_index(nearest, candidate)];
                if separation < gate {
                    let half = dim / 2;
                    let first_half = distance(&sample[..half], &centers.get(candidate)[..half]);
                    if first_half < minimum {
                        let second_half =
                            distance(&sample[half..], &centers.get(candidate)[half..]);
                        let full = first_half + second_half;
                        if full < minimum {
                            minimum = full;
                            gate = minimum * GATE_DISTANCE_FACTOR;
                            nearest = candidate;
                        }
                    }
                }
            }
            objective += minimum;
            for (destination, value) in next.get_mut(nearest).iter_mut().zip(sample) {
                *destination += *value;
            }
            counts[nearest] += 1;
        }
        objective /= source.len() as f32;

        for (center_index, count) in counts.iter().enumerate() {
            if *count > 0 {
                for value in next.get_mut(center_index) {
                    *value /= *count as f32;
                }
            } else {
                let replacement = source.vector(random.index(source.len()));
                next.get_mut(center_index).copy_from_slice(replacement);
            }
            if normalize_centers {
                normalize(next.get_mut(center_index));
            }
        }

        let difference = if iteration == 0 {
            f32::MAX
        } else {
            (previous_objective - objective).abs() / previous_objective
        };
        previous_objective = objective;
        if iteration > 0 && difference <= EARLY_FINISH_THRESHOLD {
            break;
        }
        std::mem::swap(&mut centers, &mut next);
    }
    Ok(centers.into_output())
}
