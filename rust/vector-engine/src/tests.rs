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

use crate::{
    CacheConfig, CacheKind, CancellationToken, CenterConfig, Distance, Error, IndexConfig,
    IndexType, IvfCentroidCache, MemoryBudget, PqConfig, RefineType, ResourceManager,
    SearchOptions, SparseBatch, SparseSearchOptions, Trainer, TrainingOutput, TrainingSpec,
    VsagIndex,
};
use std::collections::HashMap;

#[derive(Default)]
struct FakeHost {
    open_indexes: HashMap<u64, VsagIndex>,
    checkpoints: HashMap<u64, Vec<u8>>,
}

impl FakeHost {
    fn open(&mut self, key: u64, config: IndexConfig) {
        let index = VsagIndex::new(config, 0).unwrap();
        assert!(self.open_indexes.insert(key, index).is_none());
    }

    fn build(&mut self, key: u64, vectors: &[f32], ids: &[i64]) {
        self.open_indexes
            .get_mut(&key)
            .unwrap()
            .build(vectors, ids, &[])
            .unwrap();
    }

    fn write(&mut self, key: u64, vectors: &[f32], ids: &[i64]) {
        self.open_indexes
            .get_mut(&key)
            .unwrap()
            .add(vectors, ids, &[])
            .unwrap();
    }

    fn search(&mut self, key: u64, query: &[f32]) -> Vec<i64> {
        self.open_indexes
            .get_mut(&key)
            .unwrap()
            .search(
                query,
                SearchOptions {
                    topk: 3,
                    ef_search: 32,
                    filter: None,
                    use_extra_info_filter: false,
                    need_extra_info: false,
                    result_allocator: 0,
                },
            )
            .unwrap()
            .ids
            .to_vec()
    }

    fn checkpoint(&mut self, key: u64) {
        let bytes = self.open_indexes.get(&key).unwrap().serialize().unwrap();
        self.checkpoints.insert(key, bytes);
    }

    fn shutdown(&mut self) {
        self.open_indexes.clear();
    }

    fn recover(&mut self, key: u64, config: IndexConfig) {
        let bytes = self.checkpoints.get(&key).unwrap().clone();
        let mut index = VsagIndex::new(config, 0).unwrap();
        index.deserialize(&bytes).unwrap();
        assert!(self.open_indexes.insert(key, index).is_none());
    }

    fn remove(&mut self, key: u64) {
        assert!(self.open_indexes.remove(&key).is_some());
        assert!(self.checkpoints.remove(&key).is_some());
    }
}

fn center_config(distance: Distance) -> CenterConfig {
    CenterConfig {
        dim: 2,
        lists: 2,
        samples_per_list: 2,
        distance,
    }
}

fn train_vectors(spec: TrainingSpec, vectors: &[[f32; 2]]) -> TrainingOutput {
    let mut trainer = Trainer::new(spec, 7, MemoryBudget::default()).unwrap();
    for vector in vectors {
        trainer.append(vector).unwrap();
    }
    trainer.train().unwrap()
}

#[test]
fn hnsw_serialization_round_trip_preserves_the_native_index() {
    let config = IndexConfig {
        index_type: IndexType::Hnsw,
        dtype: "float32".to_string(),
        metric: "l2".to_string(),
        dim: 2,
        max_degree: 16,
        ef_construction: 100,
        ef_search: 32,
        extra_info_size: 0,
        refine_type: RefineType::Fp32,
        bq_bits_query: 32,
        bq_use_fht: false,
        use_reorder: false,
        doc_prune_ratio: 0.0,
        window_size: 0,
    };
    let mut index = VsagIndex::new(config.clone(), 0).unwrap();
    index.build(&[0.0, 0.0, 10.0, 10.0], &[7, 11], &[]).unwrap();

    let bytes = index.serialize().unwrap();
    assert!(!bytes.is_empty());
    let mut restored = VsagIndex::new(config, 0).unwrap();
    restored.deserialize(&bytes).unwrap();

    assert!(restored.is_built());
    assert_eq!(restored.element_count(), 2);
    assert_eq!(restored.vid_bound().unwrap(), (7, 11));
    let distances = restored.calculate_distances(&[0.0, 0.0], &[7, 11]).unwrap();
    assert_eq!(distances.len(), 2);
    assert!(distances[0].abs() < 1e-6);
    assert!((distances[1] - 200.0).abs() < 1e-6);

    let persisted = restored.serialize().unwrap();
    assert!(restored.deserialize(&bytes[..bytes.len() / 2]).is_err());
    assert_eq!(restored.element_count(), 2);
    assert_eq!(restored.serialize().unwrap(), persisted);
}

#[test]
fn native_fake_host_drives_the_complete_index_lifecycle() {
    let config = IndexConfig {
        index_type: IndexType::Hnsw,
        dtype: "float32".to_string(),
        metric: "l2".to_string(),
        dim: 2,
        max_degree: 16,
        ef_construction: 100,
        ef_search: 32,
        extra_info_size: 0,
        refine_type: RefineType::Fp32,
        bq_bits_query: 32,
        bq_use_fht: false,
        use_reorder: false,
        doc_prune_ratio: 0.0,
        window_size: 0,
    };
    let mut host = FakeHost::default();
    host.open(7, config.clone());
    host.build(7, &[0.0, 0.0, 10.0, 10.0], &[7, 11]);
    host.write(7, &[0.0, 1.0], &[12]);
    assert_eq!(host.search(7, &[0.0, 0.0]), &[7, 12, 11]);

    host.checkpoint(7);
    host.shutdown();
    assert!(host.open_indexes.is_empty());
    host.recover(7, config);
    assert_eq!(host.search(7, &[0.0, 0.0]), &[7, 12, 11]);

    host.remove(7);
    assert!(host.open_indexes.is_empty());
    assert!(host.checkpoints.is_empty());
}

#[test]
fn sindi_supports_empty_and_regular_sparse_queries() {
    let config = IndexConfig {
        index_type: IndexType::Sindi,
        dtype: "sparse".to_string(),
        metric: "ip".to_string(),
        dim: 0,
        max_degree: 0,
        ef_construction: 0,
        ef_search: 0,
        extra_info_size: 0,
        refine_type: RefineType::Fp32,
        bq_bits_query: 32,
        bq_use_fht: false,
        use_reorder: false,
        doc_prune_ratio: 0.0,
        window_size: 10_000,
    };
    let mut index = VsagIndex::new(config, 0).unwrap();
    index
        .build_sparse(SparseBatch {
            lens: &[3, 3],
            dims: &[1, 2, 3, 2, 3, 4],
            vals: &[0.1, 0.2, 0.3, 0.2, 0.3, 0.4],
            ids: &[1, 2],
            extra_info: &[],
        })
        .unwrap();
    let options = SparseSearchOptions {
        topk: 2,
        query_prune_ratio: 0.0,
        n_candidate: 10,
        filter: None,
        need_extra_info: false,
    };
    assert!(
        index
            .search_sparse(0, &[], &[], options)
            .unwrap()
            .ids
            .is_empty()
    );
    let result = index
        .search_sparse(2, &[3, 4], &[1.0, 1.0], options)
        .unwrap();
    assert_eq!(result.ids, &[2, 1]);
}

#[test]
fn flat_training_separates_visible_clusters() {
    let output = train_vectors(
        TrainingSpec::Flat(center_config(Distance::L2)),
        &[[0.0, 0.0], [0.2, 0.0], [10.0, 10.0], [10.2, 10.0]],
    );
    let centers = &output.center_sets()[0];
    assert_eq!(centers.len(), 2);
    let first = centers.get(0).unwrap();
    let second = centers.get(1).unwrap();
    let clustered = (first[0] < 1.0 && second[0] > 9.0) || (second[0] < 1.0 && first[0] > 9.0);
    assert!(clustered, "unexpected centers: {:?}", centers.values());
}

#[test]
fn cosine_training_returns_unit_centers() {
    let output = train_vectors(
        TrainingSpec::Flat(center_config(Distance::Cosine)),
        &[[3.0, 0.0], [6.0, 0.0], [0.0, 4.0], [0.0, 8.0]],
    );
    for center in output.center_sets()[0].values().chunks_exact(2) {
        let norm = (center[0] * center[0] + center[1] * center[1]).sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-5,
            "center was not normalized: {center:?}"
        );
    }
}

#[test]
fn inner_product_quick_centers_are_normalized() {
    let output = train_vectors(
        TrainingSpec::Flat(center_config(Distance::InnerProduct)),
        &[[3.0, 0.0], [0.0, 4.0]],
    );
    for center in output.center_sets()[0].values().chunks_exact(2) {
        let norm = (center[0] * center[0] + center[1] * center[1]).sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-5,
            "center was not normalized: {center:?}"
        );
    }
}

#[test]
fn sq8_training_reports_observed_quantization_range() {
    let output = train_vectors(
        TrainingSpec::Sq8(center_config(Distance::L2)),
        &[[-2.0, 4.0], [2.0, 10.0]],
    );
    let metadata = output.sq8_metadata().unwrap();
    assert_eq!(metadata.minimum(), &[-2.0, 4.0]);
    assert_eq!(metadata.maximum(), &[2.0, 10.0]);
    assert!((metadata.step()[0] - 4.0 / 255.0).abs() < f32::EPSILON);
    assert!((metadata.step()[1] - 6.0 / 255.0).abs() < f32::EPSILON);
}

fn train_pq(max_threads: usize) -> TrainingOutput {
    let config = PqConfig {
        dim: 4,
        subspaces: 2,
        nbits: 1,
        samples_per_list: 2,
        max_threads,
    };
    let mut trainer = Trainer::new(TrainingSpec::Pq(config), 11, MemoryBudget::default()).unwrap();
    for index in 0..8 {
        let value = index as f32;
        trainer
            .append(&[value, value + 1.0, 20.0 - value, 21.0 - value])
            .unwrap();
    }
    trainer.train().unwrap()
}

#[test]
fn pq_training_is_shaped_and_independent_of_worker_count() {
    let serial = train_pq(1);
    let parallel = train_pq(2);
    assert!(serial.is_pq());
    assert_eq!(serial.center_sets().len(), 2);
    for center_set in serial.center_sets() {
        assert_eq!(center_set.dim(), 2);
        assert_eq!(center_set.len(), 2);
    }
    for (serial, parallel) in serial.center_sets().iter().zip(parallel.center_sets()) {
        assert_eq!(serial.values(), parallel.values());
    }
}

#[test]
fn sampling_caps_retained_vectors_and_counts_every_input() {
    let budget = MemoryBudget::default();
    let mut trainer = Trainer::new(
        TrainingSpec::Flat(center_config(Distance::L2)),
        3,
        budget.clone(),
    )
    .unwrap();
    for index in 0..20 {
        trainer.append(&[index as f32, 0.0]).unwrap();
    }
    assert_eq!(trainer.sample_count(), 4);
    assert_eq!(trainer.total_seen(), 20);
    assert!(budget.used() > 0);
    drop(trainer);
    assert_eq!(budget.used(), 0);
}

#[test]
fn failed_training_releases_all_memory_reservations() {
    let budget = MemoryBudget::new(Some(8));
    let config = CenterConfig {
        dim: 1,
        lists: 2,
        samples_per_list: 1,
        distance: Distance::L2,
    };
    let mut trainer = Trainer::new(TrainingSpec::Flat(config), 5, budget.clone()).unwrap();
    trainer.append(&[1.0]).unwrap();
    trainer.append(&[2.0]).unwrap();
    assert!(matches!(trainer.train(), Err(Error::OutOfMemory)));
    assert_eq!(budget.used(), 0);
}

#[test]
fn centroid_cache_publishes_values_only_after_completion() {
    let budget = MemoryBudget::default();
    let mut cache = IvfCentroidCache::new(
        CacheConfig {
            kind: CacheKind::Centroid,
            lists: 2,
            dim: 2,
            subspaces: 0,
            nbits: 0,
        },
        64,
        budget.clone(),
    )
    .unwrap();
    assert!(matches!(cache.centroid(0), Err(Error::InvalidState(_))));
    cache.write(0, &[1.0, 2.0]).unwrap();
    cache.write(1, &[3.0, 4.0]).unwrap();
    cache.set_center_prefix(17);
    cache.set_completed();
    assert_eq!(cache.centroid(1).unwrap(), &[3.0, 4.0]);
    assert_eq!(cache.values(), &[1.0, 2.0, 3.0, 4.0]);
    assert!(cache.is_full());
    assert_eq!(cache.center_prefix(), 17);
    cache.reuse();
    assert_eq!(cache.count(), 0);
    assert_eq!(cache.center_prefix(), 0);
    assert_eq!(cache.values(), &[0.0; 4]);
    assert_eq!(budget.used(), cache.memory_used());
    drop(cache);
    assert_eq!(budget.used(), 0);
}

#[test]
fn pq_cache_uses_subspace_addresses_and_checked_dimensions() {
    let budget = MemoryBudget::default();
    let mut cache = IvfCentroidCache::new(
        CacheConfig {
            kind: CacheKind::PqCentroid,
            lists: 1,
            dim: 4,
            subspaces: 2,
            nbits: 1,
        },
        0,
        budget,
    )
    .unwrap();
    assert_eq!(cache.capacity(), 4);
    assert_eq!(cache.vector_dim(), 2);
    assert_eq!(cache.lists(), 2);
    cache.write(3, &[8.0, 9.0]).unwrap();
    cache.set_completed();
    assert_eq!(cache.centroid(3).unwrap(), &[8.0, 9.0]);
    assert!(matches!(
        cache.write(4, &[1.0, 2.0]),
        Err(Error::IndexOutOfBounds)
    ));
    assert!(matches!(
        cache.write(0, &[1.0]),
        Err(Error::DimensionMismatch {
            expected: 2,
            actual: 1
        })
    ));
}

#[test]
fn cache_reservation_is_atomic_with_allocation() {
    let budget = MemoryBudget::new(Some(15));
    let result = IvfCentroidCache::new(
        CacheConfig {
            kind: CacheKind::Centroid,
            lists: 2,
            dim: 2,
            subspaces: 0,
            nbits: 0,
        },
        0,
        budget.clone(),
    );
    assert!(matches!(result, Err(Error::OutOfMemory)));
    assert_eq!(budget.used(), 0);
}

#[test]
fn sq8_metadata_owns_its_memory_reservation() {
    let budget = MemoryBudget::default();
    let mut trainer = crate::Sq8Trainer::new(2, budget.clone()).unwrap();
    trainer.append(&[-1.0, 2.0]).unwrap();
    let metadata = trainer.train().unwrap();
    assert!(budget.used() > 0);
    assert_eq!(metadata.step(), &[1.0 / 255.0, 0.0]);
    drop(metadata);
    assert_eq!(budget.used(), 0);
}

#[test]
fn pre_cancelled_training_does_not_start() {
    let cancellation = CancellationToken::default();
    cancellation.cancel();
    let config = CenterConfig {
        dim: 1,
        lists: 1,
        samples_per_list: 1,
        distance: Distance::L2,
    };
    let mut trainer = Trainer::with_cancellation(
        TrainingSpec::Flat(config),
        5,
        MemoryBudget::default(),
        cancellation,
    )
    .unwrap();
    trainer.append(&[1.0]).unwrap();
    assert!(matches!(trainer.train(), Err(Error::Cancelled)));
}

#[test]
fn completed_training_is_detached_from_group_cancellation() {
    let completed = CancellationToken::default();
    let running = CancellationToken::default();
    crate::training_registry::register(41, &completed);
    crate::training_registry::register(41, &running);

    crate::training_registry::unregister(41, &completed);
    crate::training_registry::cancel(41);

    assert!(!completed.is_cancelled());
    assert!(running.is_cancelled());
}

#[test]
fn resource_group_shares_one_limit_across_native_users() {
    let manager = ResourceManager::new();
    let first = manager.reserve(7, Some(16), 12).unwrap();
    assert!(matches!(
        manager.reserve(7, Some(16), 5),
        Err(Error::OutOfMemory)
    ));
    assert!(manager.reserve(8, Some(16), 5).is_ok());
    assert_eq!(manager.used(7), 12);
    drop(first);
    let _retained = manager.reserve(7, Some(16), 16).unwrap();
    assert_eq!(manager.used(7), 16);
}

#[test]
fn resource_group_limit_can_be_reduced_and_recovers_after_release() {
    let manager = ResourceManager::new();
    let reservation = manager.reserve(9, Some(16), 12).unwrap();
    assert!(matches!(
        manager.reserve(9, Some(8), 1),
        Err(Error::OutOfMemory)
    ));
    drop(reservation);
    let _retained = manager.reserve(9, Some(8), 8).unwrap();
    assert_eq!(manager.used(9), 8);
}

#[test]
fn idle_resource_groups_are_reclaimed_without_detaching_live_budgets() {
    let manager = ResourceManager::new();
    let reservation = manager.reserve(10, Some(16), 12).unwrap();
    drop(reservation);
    assert_eq!(manager.prune_unused(), 1);

    let retained = manager.budget(11, Some(16));
    assert_eq!(manager.prune_unused(), 0);
    assert_eq!(manager.used(11), 0);
    drop(retained);
    assert_eq!(manager.prune_unused(), 1);

    manager.charge(12, Some(16), 12).unwrap();
    assert!(manager.release(12, 12));
    assert_eq!(manager.prune_unused(), 0);
}
