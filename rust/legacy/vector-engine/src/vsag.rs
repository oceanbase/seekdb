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

use crate::bridge::ffi;
use std::fmt;

const SPARSE_DIMENSION_LIMIT: u32 = 500_000;
const SINDI_CANDIDATE_FACTOR: i64 = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum IndexType {
    Hnsw = 0,
    HnswSq = 1,
    HnswBq = 5,
    Hgraph = 6,
    Sindi = 8,
}

impl IndexType {
    fn backend_name(self) -> &'static str {
        match self {
            Self::Hnsw => "hnsw",
            Self::HnswSq | Self::HnswBq | Self::Hgraph => "hgraph",
            Self::Sindi => "sindi",
        }
    }

    fn is_sparse(self) -> bool {
        self == Self::Sindi
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefineType {
    Fp32,
    Sq8,
}

#[derive(Clone, Debug)]
pub struct IndexConfig {
    pub index_type: IndexType,
    pub dtype: String,
    pub metric: String,
    pub dim: usize,
    pub max_degree: u32,
    pub ef_construction: u32,
    pub ef_search: u32,
    pub extra_info_size: usize,
    pub refine_type: RefineType,
    pub bq_bits_query: u32,
    pub bq_use_fht: bool,
    pub use_reorder: bool,
    pub doc_prune_ratio: f32,
    pub window_size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VsagErrorKind {
    InvalidArgument,
    NotSupported,
    IndexEmpty,
    OutOfMemory,
    Backend,
}

#[derive(Clone, Debug)]
pub struct VsagError {
    kind: VsagErrorKind,
    message: String,
}

impl VsagError {
    pub fn kind(&self) -> VsagErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: VsagErrorKind::InvalidArgument,
            message: message.into(),
        }
    }

    fn not_supported(message: impl Into<String>) -> Self {
        Self {
            kind: VsagErrorKind::NotSupported,
            message: message.into(),
        }
    }

    fn from_backend(status: ffi::VsagStatus, backend: &ffi::VsagBackend) -> Self {
        let kind = match status.code {
            ffi::VsagCode::InvalidArgument => VsagErrorKind::InvalidArgument,
            ffi::VsagCode::NotSupported => VsagErrorKind::NotSupported,
            ffi::VsagCode::IndexEmpty => VsagErrorKind::IndexEmpty,
            ffi::VsagCode::OutOfMemory => VsagErrorKind::OutOfMemory,
            _ => VsagErrorKind::Backend,
        };
        Self {
            kind,
            message: backend.error_message().to_string(),
        }
    }
}

impl fmt::Display for VsagError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for VsagError {}

pub type VsagResult<T> = std::result::Result<T, VsagError>;

#[derive(Clone, Copy, Debug)]
pub struct SearchResult<'a> {
    pub distances: &'a [f32],
    pub ids: &'a [i64],
    pub extra_info: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct SearchFilter {
    pub callback: usize,
    pub reverse: bool,
    pub valid_ratio: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct SearchOptions {
    pub topk: i64,
    pub ef_search: i64,
    pub filter: Option<SearchFilter>,
    pub use_extra_info_filter: bool,
    pub need_extra_info: bool,
    pub result_allocator: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct SparseBatch<'a> {
    pub lens: &'a [u32],
    pub dims: &'a [u32],
    pub vals: &'a [f32],
    pub ids: &'a [i64],
    pub extra_info: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct SparseSearchOptions {
    pub topk: i64,
    pub query_prune_ratio: f32,
    pub n_candidate: i64,
    pub filter: Option<SearchFilter>,
    pub need_extra_info: bool,
}

pub struct VsagIndex {
    config: IndexConfig,
    allocator: usize,
    backend: cxx::UniquePtr<ffi::VsagBackend>,
    built: bool,
}

impl VsagIndex {
    pub fn new(config: IndexConfig, allocator: usize) -> VsagResult<Self> {
        validate_config(&config)?;
        let parameters = create_parameters(&config)?;
        let mut status = ffi::VsagStatus {
            code: ffi::VsagCode::Backend,
        };
        let backend = ffi::new_vsag_backend(
            config.index_type.backend_name(),
            &parameters,
            allocator,
            &mut status,
        );
        if status.code != ffi::VsagCode::Ok || backend.is_null() {
            return if backend.is_null() {
                Err(VsagError {
                    kind: VsagErrorKind::OutOfMemory,
                    message: "failed to allocate VSAG backend".to_string(),
                })
            } else {
                Err(VsagError::from_backend(status, backend.as_ref().unwrap()))
            };
        }
        Ok(Self {
            config,
            allocator,
            backend,
            built: false,
        })
    }

    pub fn config(&self) -> &IndexConfig {
        &self.config
    }

    pub fn is_built(&self) -> bool {
        self.built
    }

    pub fn build(&mut self, vectors: &[f32], ids: &[i64], extra_info: &[u8]) -> VsagResult<()> {
        self.ensure_dense()?;
        self.check_batch(vectors, ids, extra_info)?;
        let dim = self.config.dim;
        let result = self
            .backend_mut()
            .build_dense(dim, vectors, ids, extra_info);
        self.backend_result(result)?;
        self.built = true;
        Ok(())
    }

    pub fn add(&mut self, vectors: &[f32], ids: &[i64], extra_info: &[u8]) -> VsagResult<()> {
        self.ensure_dense()?;
        self.check_batch(vectors, ids, extra_info)?;
        let dim = self.config.dim;
        let result = self.backend_mut().add_dense(dim, vectors, ids, extra_info);
        self.backend_result(result)?;
        self.built = true;
        Ok(())
    }

    pub fn build_sparse(&mut self, batch: SparseBatch<'_>) -> VsagResult<()> {
        self.ensure_sparse()?;
        self.check_sparse_batch(batch, false)?;
        let result = self.backend_mut().build_sparse(
            batch.lens,
            batch.dims,
            batch.vals,
            batch.ids,
            batch.extra_info,
        );
        self.backend_result(result)?;
        self.built = true;
        Ok(())
    }

    pub fn add_sparse(&mut self, batch: SparseBatch<'_>) -> VsagResult<()> {
        self.ensure_sparse()?;
        self.check_sparse_batch(batch, true)?;
        let result = self.backend_mut().add_sparse(
            batch.lens,
            batch.dims,
            batch.vals,
            batch.ids,
            batch.extra_info,
        );
        self.backend_result(result)?;
        self.built = true;
        Ok(())
    }

    pub fn element_count(&self) -> i64 {
        self.backend_ref().element_count()
    }

    pub fn estimate_memory(&self, rows: u64, is_build: bool) -> u64 {
        let mut size = if self.config.index_type == IndexType::Sindi {
            let base = rows
                .saturating_mul(2 * size_of::<i64>() as u64)
                .saturating_add(rows.saturating_mul(100 * 2 * size_of::<f32>() as u64));
            if self.config.use_reorder {
                base.saturating_mul(2)
            } else {
                base
            }
        } else {
            self.backend_ref().estimate_memory(rows)
        };
        if self.config.index_type == IndexType::HnswBq && is_build {
            let refined_size = if self.config.refine_type == RefineType::Sq8 {
                size_of::<u8>() as u64
            } else {
                size_of::<f32>() as u64
            };
            size = size.saturating_add(
                rows.saturating_mul(self.config.dim as u64)
                    .saturating_mul(refined_size),
            );
        }
        size
    }

    pub fn search(
        &mut self,
        query: &[f32],
        options: SearchOptions,
    ) -> VsagResult<SearchResult<'_>> {
        self.search_inner(query, options, 0, false, false)?;
        self.search_result(options.need_extra_info)
    }

    pub fn search_iterative(
        &mut self,
        query: &[f32],
        options: SearchOptions,
        iterator: usize,
        last_search: bool,
    ) -> VsagResult<(SearchResult<'_>, usize)> {
        let result_iterator = self.search_inner(query, options, iterator, true, last_search)?;
        Ok((
            self.search_result(options.need_extra_info)?,
            result_iterator,
        ))
    }

    pub fn search_sparse(
        &mut self,
        len: u32,
        dims: &[u32],
        vals: &[f32],
        options: SparseSearchOptions,
    ) -> VsagResult<SearchResult<'_>> {
        self.ensure_sparse()?;
        if options.topk < 0
            || options.n_candidate < 0
            || dims.len() != len as usize
            || vals.len() != len as usize
        {
            return Err(VsagError::invalid("invalid sparse search arguments"));
        }
        if len == 0 {
            let result = self.backend_mut().clear_search_result();
            self.backend_result(result)?;
            return self.search_result(options.need_extra_info);
        }
        let minimum_topk = options.n_candidate / SINDI_CANDIDATE_FACTOR
            + i64::from(options.n_candidate % SINDI_CANDIDATE_FACTOR != 0);
        let topk = options.topk.max(minimum_topk);
        let parameters = format!(
            "{{\"sindi\":{{\"query_prune_ratio\":{},\"n_candidate\":{}}}}}",
            options.query_prune_ratio, options.n_candidate
        );
        let (filter, reverse_filter, valid_ratio) = filter_values(options.filter);
        let result = self.backend_mut().search_sparse(
            len,
            dims,
            vals,
            topk,
            &parameters,
            filter,
            reverse_filter,
            valid_ratio,
            options.need_extra_info,
        );
        self.backend_result(result)?;
        self.search_result(options.need_extra_info)
    }

    pub fn calculate_distances(&mut self, query: &[f32], ids: &[i64]) -> VsagResult<&[f32]> {
        self.ensure_dense()?;
        if query.len() != self.config.dim {
            return Err(VsagError::invalid("distance query dimension mismatch"));
        }
        let result = self.backend_mut().calculate_distances(query, ids);
        self.backend_result(result)?;
        self.check_distance_result(ids.len())
    }

    pub fn calculate_sparse_distances(
        &mut self,
        len: u32,
        dims: &[u32],
        vals: &[f32],
        ids: &[i64],
    ) -> VsagResult<&[f32]> {
        self.ensure_sparse()?;
        if dims.len() != len as usize || vals.len() != len as usize {
            return Err(VsagError::invalid("invalid sparse distance query"));
        }
        let result = self
            .backend_mut()
            .calculate_sparse_distances(len, dims, vals, ids.len());
        self.backend_result(result)?;
        self.check_distance_result(ids.len())
    }

    pub fn calculated_distances(&self) -> &[f32] {
        self.backend_ref().calculated_distances()
    }

    pub fn result_distances(&self) -> &[f32] {
        self.backend_ref().search_distances()
    }

    pub fn result_ids(&self) -> &[i64] {
        self.backend_ref().search_ids()
    }

    pub fn result_extra_info(&self) -> &[u8] {
        self.search_result(false)
            .map_or(&[], |result| result.extra_info)
    }

    pub fn result_size(&self) -> i64 {
        self.backend_ref().search_size()
    }

    pub fn extra_info_by_ids(&self, ids: &[i64], output: &mut [u8]) -> VsagResult<()> {
        let expected = ids
            .len()
            .checked_mul(self.config.extra_info_size)
            .ok_or_else(|| VsagError::invalid("extra-info output size overflow"))?;
        if output.len() != expected {
            return Err(VsagError::invalid("extra-info output size mismatch"));
        }
        self.backend_ref()
            .get_extra_info(ids, output)
            .to_native(self.backend_ref())
    }

    pub fn vid_bound(&self) -> VsagResult<(i64, i64)> {
        if self.config.index_type.is_sparse() {
            return Ok((0, 0));
        }
        let mut minimum = 0;
        let mut maximum = 0;
        let result = self.backend_ref().vid_bound(&mut minimum, &mut maximum);
        result.to_native(self.backend_ref())?;
        Ok((minimum, maximum))
    }

    pub fn set_immutable(&mut self) -> VsagResult<()> {
        if self.config.index_type.is_sparse() {
            return Ok(());
        }
        let result = self.backend_mut().set_immutable();
        self.backend_result(result)
    }

    pub fn serialize(&self) -> VsagResult<Vec<u8>> {
        self.backend_ref()
            .serialize_to_bytes()
            .to_native(self.backend_ref())?;
        Ok(self.backend_ref().serialized_bytes().to_vec())
    }

    pub fn deserialize(&mut self, bytes: &[u8]) -> VsagResult<()> {
        let mut replacement = Self::new(self.config.clone(), self.allocator)?;
        let result = replacement.backend_mut().deserialize_from_bytes(bytes);
        replacement.backend_result(result)?;
        replacement.built = true;
        *self = replacement;
        Ok(())
    }

    pub(crate) fn serialize_stream(
        &self,
        stream: std::pin::Pin<&mut ffi::VsagStream>,
    ) -> VsagResult<()> {
        self.backend_ref()
            .serialize(stream)
            .to_native(self.backend_ref())
    }

    pub(crate) fn deserialize_stream(
        &mut self,
        stream: std::pin::Pin<&mut ffi::VsagStream>,
    ) -> VsagResult<()> {
        let mut replacement = Self::new(self.config.clone(), self.allocator)?;
        let result = replacement.backend_mut().deserialize(stream);
        replacement.backend_result(result)?;
        replacement.built = true;
        *self = replacement;
        Ok(())
    }

    fn ensure_dense(&self) -> VsagResult<()> {
        if self.config.index_type.is_sparse() {
            Err(VsagError::invalid("dense operation on sparse index"))
        } else {
            Ok(())
        }
    }

    fn ensure_sparse(&self) -> VsagResult<()> {
        if self.config.index_type.is_sparse() {
            Ok(())
        } else {
            Err(VsagError::invalid("sparse operation on dense index"))
        }
    }

    fn check_batch(&self, vectors: &[f32], ids: &[i64], extra_info: &[u8]) -> VsagResult<()> {
        let expected_vectors = ids
            .len()
            .checked_mul(self.config.dim)
            .ok_or_else(|| VsagError::invalid("dense batch size overflow"))?;
        if vectors.len() != expected_vectors {
            return Err(VsagError::invalid("dense batch dimension mismatch"));
        }
        self.check_extra_info(ids.len(), extra_info)
    }

    fn check_sparse_batch(&self, batch: SparseBatch<'_>, enforce_limit: bool) -> VsagResult<()> {
        if batch.lens.len() != batch.ids.len() {
            return Err(VsagError::invalid("sparse batch row mismatch"));
        }
        let nonzeros = batch
            .lens
            .iter()
            .try_fold(0usize, |total, len| total.checked_add(*len as usize));
        if nonzeros != Some(batch.dims.len()) || batch.dims.len() != batch.vals.len() {
            return Err(VsagError::invalid("sparse batch nonzero mismatch"));
        }
        if enforce_limit && batch.dims.iter().any(|dim| *dim > SPARSE_DIMENSION_LIMIT) {
            return Err(VsagError::not_supported(
                "sparse vector dimension greater than 500000",
            ));
        }
        self.check_extra_info(batch.ids.len(), batch.extra_info)
    }

    fn check_extra_info(&self, rows: usize, extra_info: &[u8]) -> VsagResult<()> {
        let expected = rows
            .checked_mul(self.config.extra_info_size)
            .ok_or_else(|| VsagError::invalid("extra-info batch size overflow"))?;
        if extra_info.len() == expected {
            Ok(())
        } else {
            Err(VsagError::invalid("extra-info batch size mismatch"))
        }
    }

    fn search_inner(
        &mut self,
        query: &[f32],
        options: SearchOptions,
        iterator: usize,
        iterative: bool,
        last_search: bool,
    ) -> VsagResult<usize> {
        self.ensure_dense()?;
        if query.len() != self.config.dim || options.topk < 0 {
            return Err(VsagError::invalid("invalid dense search arguments"));
        }
        let mut limited_topk = options.topk;
        let mut limited_ef_search = options.ef_search;
        if options.ef_search > 1000 {
            let count = self.element_count();
            if count != 0 {
                limited_topk = limited_topk.min(count);
            }
            limited_ef_search = limited_ef_search.min((10 * limited_topk).max(1000));
        }
        let parameters = if self.config.index_type == IndexType::Hnsw {
            format!("{{\"hnsw\":{{\"ef_search\":{limited_ef_search},\"skip_ratio\":0.7}}}}")
        } else {
            format!(
                concat!(
                    "{{\"hgraph\":{{\"ef_search\":{},\"skip_ratio\":0.7,",
                    "\"use_extra_info_filter\":{}}}}}"
                ),
                limited_ef_search, options.use_extra_info_filter
            )
        };
        let (filter, reverse_filter, valid_ratio) = filter_values(options.filter);
        let mut result_iterator = iterator;
        let result = self.backend_mut().search_dense(
            query,
            limited_topk,
            &parameters,
            filter,
            reverse_filter,
            valid_ratio,
            options.need_extra_info,
            options.result_allocator,
            iterator,
            &mut result_iterator,
            iterative,
            last_search,
        );
        self.backend_result(result)?;
        Ok(result_iterator)
    }

    fn search_result(&self, need_extra_info: bool) -> VsagResult<SearchResult<'_>> {
        let count = self.backend_ref().search_size().max(0) as usize;
        let extra_bytes = count
            .checked_mul(self.config.extra_info_size)
            .ok_or_else(|| VsagError::invalid("extra-info result size overflow"))?;
        let result = SearchResult {
            distances: self.backend_ref().search_distances(),
            ids: self.backend_ref().search_ids(),
            extra_info: self.backend_ref().search_extra_info(extra_bytes),
        };
        if result.distances.len() != count
            || result.ids.len() != count
            || (need_extra_info && result.extra_info.len() != extra_bytes)
        {
            Err(VsagError::invalid("VSAG returned an invalid search result"))
        } else {
            Ok(result)
        }
    }

    fn check_distance_result(&self, expected: usize) -> VsagResult<&[f32]> {
        let distances = self.backend_ref().calculated_distances();
        if distances.len() == expected {
            Ok(distances)
        } else {
            Err(VsagError::invalid(
                "VSAG returned an invalid distance result",
            ))
        }
    }

    fn backend_ref(&self) -> &ffi::VsagBackend {
        self.backend.as_ref().unwrap()
    }

    fn backend_mut(&mut self) -> std::pin::Pin<&mut ffi::VsagBackend> {
        self.backend.as_mut().unwrap()
    }

    fn backend_result(&self, result: ffi::VsagStatus) -> VsagResult<()> {
        result.to_native(self.backend_ref())
    }
}

trait BackendStatusExt {
    fn to_native(self, backend: &ffi::VsagBackend) -> VsagResult<()>;
}

impl BackendStatusExt for ffi::VsagStatus {
    fn to_native(self, backend: &ffi::VsagBackend) -> VsagResult<()> {
        if self.code == ffi::VsagCode::Ok {
            Ok(())
        } else {
            Err(VsagError::from_backend(self, backend))
        }
    }
}

fn filter_values(filter: Option<SearchFilter>) -> (usize, bool, f32) {
    filter.map_or((0, false, 1.0), |value| {
        (value.callback, value.reverse, value.valid_ratio)
    })
}

fn validate_config(config: &IndexConfig) -> VsagResult<()> {
    if config.dtype.is_empty() || config.metric.is_empty() {
        return Err(VsagError::invalid("missing VSAG data type or metric"));
    }
    if config.index_type != IndexType::Sindi
        && (config.dim == 0
            || config.max_degree == 0
            || config.ef_construction == 0
            || config.ef_search == 0)
    {
        return Err(VsagError::invalid("invalid dense VSAG configuration"));
    }
    if config.index_type == IndexType::Sindi
        && (!config.doc_prune_ratio.is_finite() || config.window_size == 0)
    {
        return Err(VsagError::invalid("invalid SINDI configuration"));
    }
    Ok(())
}

fn create_parameters(config: &IndexConfig) -> VsagResult<String> {
    let mut parameters = if config.index_type == IndexType::Sindi {
        format!(
            "{{\"dtype\":\"{}\",\"metric_type\":\"{}\",\"dim\":1024",
            config.dtype, config.metric
        )
    } else {
        format!(
            "{{\"dim\":{},\"dtype\":\"{}\",\"metric_type\":\"{}\"",
            config.dim, config.dtype, config.metric
        )
    };
    if config.extra_info_size > 0 {
        parameters.push_str(&format!(",\"extra_info_size\":{}", config.extra_info_size));
    }
    match config.index_type {
        IndexType::Hnsw => {
            parameters.push_str(&format!(
                concat!(
                    ",\"use_old_serial_format\":true,\"hnsw\":{{",
                    "\"ef_construction\":{},\"ef_search\":{},\"max_degree\":{}}}}}"
                ),
                config.ef_construction, config.ef_search, config.max_degree
            ));
        }
        IndexType::HnswSq | IndexType::HnswBq | IndexType::Hgraph => {
            let quantization = match config.index_type {
                IndexType::HnswSq => "sq8",
                IndexType::HnswBq => "rabitq",
                _ => "fp32",
            };
            let max_degree = config
                .max_degree
                .checked_mul(2)
                .ok_or_else(|| VsagError::invalid("VSAG max degree overflow"))?;
            parameters.push_str(&format!(
                concat!(
                    ",\"use_old_serial_format\":true,\"index_param\":{{",
                    "\"ef_construction\":{},\"max_degree\":{},",
                    "\"base_quantization_type\":\"{}\",\"build_thread_count\":0"
                ),
                config.ef_construction, max_degree, quantization
            ));
            if config.index_type == IndexType::HnswBq {
                let refine = match config.refine_type {
                    RefineType::Fp32 => "fp32",
                    RefineType::Sq8 => "sq8",
                };
                parameters.push_str(&format!(
                    concat!(
                        ",\"use_reorder\":true,\"ignore_reorder\":true,",
                        "\"precise_quantization_type\":\"{}\",",
                        "\"precise_io_type\":\"block_memory_io\",",
                        "\"rabitq_bits_per_dim_query\":{},\"rabitq_use_fht\":{}"
                    ),
                    refine, config.bq_bits_query, config.bq_use_fht
                ));
            }
            parameters.push_str("}}");
        }
        IndexType::Sindi => {
            parameters.push_str(&format!(
                concat!(
                    ",\"index_param\":{{\"use_reorder\":{},",
                    "\"doc_prune_ratio\":{},\"window_size\":{},",
                    "\"deserialize_without_footer\":true,",
                    "\"deserialize_without_buffer\":true}}}}"
                ),
                config.use_reorder, config.doc_prune_ratio, config.window_size
            ));
        }
    }
    Ok(parameters)
}
