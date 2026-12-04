/*
 * Copyright (c) 2025 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#define USING_LOG_PREFIX LIB

#include "ob_vector_util.h"
#include "lib/string/ob_string.h"
#include "rust/vector_engine.h"

#include <limits>
#include <new>
#include <utility>

namespace oceanbase {
namespace common {
namespace obvectorutil {
namespace {

class NativeVsagIndex {
public:
  explicit NativeVsagIndex(rust::Box<vector_engine::VsagIndexHandle> index)
      : index_(std::move(index)) {}

  rust::Box<vector_engine::VsagIndexHandle> index_;
};

class NativeFilter final : public vector_engine::VsagFilterCallback {
public:
  explicit NativeFilter(obvsag::FilterInterface *filter) : filter_(filter) {}

  bool test_id(std::int64_t id) override { return filter_->test(id); }
  bool test_extra_info(const char *data) override { return filter_->test(data); }

private:
  obvsag::FilterInterface *filter_ = nullptr;
};

class NativeLogger final : public vector_engine::VsagLoggerCallback {
public:
  void set_level(std::int32_t level) override { logger_->SetLevel(level); }
  void trace(const std::string &message) override { logger_->Trace(message); }
  void debug(const std::string &message) override { logger_->Debug(message); }
  void info(const std::string &message) override { logger_->Info(message); }
  void warn(const std::string &message) override { logger_->Warn(message); }
  void error(const std::string &message) override { logger_->Error(message); }
  void critical(const std::string &message) override { logger_->Critical(message); }

  ObVsagLogger *logger_ = nullptr;
};

struct DenseBatch {
  rust::Slice<const float> vectors;
  rust::Slice<const std::int64_t> ids;
  rust::Slice<const std::uint8_t> extra_info;
};

struct SparseBatch {
  rust::Slice<const std::uint32_t> lens;
  rust::Slice<const std::uint32_t> dims;
  rust::Slice<const float> vals;
  rust::Slice<const std::int64_t> ids;
  rust::Slice<const std::uint8_t> extra_info;
};

NativeVsagIndex *native_index(obvsag::VectorIndexPtr index_handler)
{
  return static_cast<NativeVsagIndex *>(index_handler);
}

int status_to_ob(vector_engine::VsagCode code)
{
  switch (code) {
    case vector_engine::VsagCode::Ok:
      return OB_SUCCESS;
    case vector_engine::VsagCode::InvalidArgument:
      return OB_INVALID_ARGUMENT;
    case vector_engine::VsagCode::NotSupported:
      return OB_NOT_SUPPORTED;
    case vector_engine::VsagCode::IndexEmpty:
      return OB_OP_NOT_ALLOW;
    case vector_engine::VsagCode::OutOfMemory:
      return OB_ALLOCATE_MEMORY_FAILED;
    default:
      return OB_ERR_VSAG_RETURN_ERROR;
  }
}

int native_status(NativeVsagIndex &index, vector_engine::VsagStatus status)
{
  const int ret = status_to_ob(status.code);
  if (ret != OB_SUCCESS) {
    const std::string message(index.index_->last_error().c_str());
    LOG_WARN("[OBVSAG] Rust VSAG operation failed", K(ret), "vsag_error", message.c_str());
  }
  return ret;
}

bool bridge_index_type(obvsag::IndexType type, vector_engine::VsagIndexType &bridged)
{
  switch (type) {
    case obvsag::HNSW_TYPE:
      bridged = vector_engine::VsagIndexType::Hnsw;
      return true;
    case obvsag::HNSW_SQ_TYPE:
      bridged = vector_engine::VsagIndexType::HnswSq;
      return true;
    case obvsag::HNSW_BQ_TYPE:
      bridged = vector_engine::VsagIndexType::HnswBq;
      return true;
    case obvsag::HGRAPH_TYPE:
      bridged = vector_engine::VsagIndexType::Hgraph;
      return true;
    case obvsag::IPIVF_TYPE:
      bridged = vector_engine::VsagIndexType::Sindi;
      return true;
    default:
      return false;
  }
}

int create_native_index(obvsag::VectorIndexPtr &index_handler,
                        const CreateIndexParam &param, std::string &err_msg)
{
  err_msg.clear();
  vector_engine::VsagIndexType index_type;
  if (param.dtype_ == nullptr || param.metric_ == nullptr || param.extra_info_size_ < 0
      || !bridge_index_type(param.index_type_, index_type)
      || param.is_sparse_ != (param.index_type_ == obvsag::IPIVF_TYPE)) {
    return OB_INVALID_ARGUMENT;
  }
  if (!param.is_sparse_
      && (param.dim_ <= 0 || param.max_degree_ <= 0 || param.ef_construction_ <= 0
          || param.ef_search_ <= 0)) {
    return OB_INVALID_ARGUMENT;
  }
  if (param.is_sparse_ && param.window_size_ < 0) {
    return OB_INVALID_ARGUMENT;
  }
  const auto refine_type = param.refine_type_ == obvsag::SQ8
      ? vector_engine::VsagRefineType::Sq8
      : vector_engine::VsagRefineType::Fp32;
  vector_engine::VsagIndexConfig config{
      index_type, rust::String(param.dtype_), rust::String(param.metric_),
      static_cast<std::size_t>(param.dim_),
      static_cast<std::uint32_t>(param.max_degree_),
      static_cast<std::uint32_t>(param.ef_construction_),
      static_cast<std::uint32_t>(param.ef_search_),
      static_cast<std::size_t>(param.extra_info_size_), refine_type,
      static_cast<std::uint32_t>(param.bq_bits_query_), param.bq_use_fht_,
      param.use_reorder_, param.doc_prune_ratio_,
      static_cast<std::uint32_t>(param.window_size_)};
  vector_engine::VsagStatus status{vector_engine::VsagCode::Backend};
  auto handle = vector_engine::new_vsag_index(
      config, reinterpret_cast<std::uintptr_t>(param.allocator_), status);
  if (status.code != vector_engine::VsagCode::Ok) {
    err_msg = handle->last_error().c_str();
    return status_to_ob(status.code);
  }
  auto *native = new (std::nothrow) NativeVsagIndex(std::move(handle));
  if (native == nullptr) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  index_handler = static_cast<obvsag::VectorIndexPtr>(native);
  return OB_SUCCESS;
}

rust::Slice<const float> float_slice(const float *data, std::size_t size)
{
  return size == 0 ? rust::Slice<const float>() : rust::Slice<const float>(data, size);
}

rust::Slice<const std::uint32_t> dim_slice(const std::uint32_t *data, std::size_t size)
{
  return size == 0 ? rust::Slice<const std::uint32_t>()
                   : rust::Slice<const std::uint32_t>(data, size);
}

rust::Slice<const std::int64_t> id_slice(const std::int64_t *data, std::size_t size)
{
  return size == 0 ? rust::Slice<const std::int64_t>()
                   : rust::Slice<const std::int64_t>(data, size);
}

rust::Slice<std::uint8_t> byte_slice(std::uint8_t *data, std::size_t size)
{
  return size == 0 ? rust::Slice<std::uint8_t>() : rust::Slice<std::uint8_t>(data, size);
}

rust::Slice<const std::uint8_t> byte_slice(const char *data, std::size_t size)
{
  return size == 0 ? rust::Slice<const std::uint8_t>()
                   : rust::Slice<const std::uint8_t>(
                         reinterpret_cast<const std::uint8_t *>(data), size);
}

bool multiply_size(std::size_t left, std::size_t right, std::size_t &result)
{
  if (left != 0 && right > std::numeric_limits<std::size_t>::max() / left) {
    return false;
  }
  result = left * right;
  return true;
}

int dense_batch(NativeVsagIndex &native, float *vectors, std::int64_t *ids,
                int dim, int size, char *extra_info, DenseBatch &batch)
{
  if (vectors == nullptr || ids == nullptr || dim < 0 || size < 0) {
    return OB_INVALID_ARGUMENT;
  }
  std::size_t vector_size = 0;
  std::size_t extra_size = 0;
  if (!multiply_size(static_cast<std::size_t>(size), static_cast<std::size_t>(dim), vector_size)
      || !multiply_size(static_cast<std::size_t>(size), native.index_->extra_info_size(), extra_size)) {
    return OB_INVALID_ARGUMENT;
  }
  batch.vectors = float_slice(vectors, vector_size);
  batch.ids = id_slice(ids, size);
  batch.extra_info = byte_slice(extra_info, extra_size);
  return OB_SUCCESS;
}

int sparse_batch(NativeVsagIndex &native, std::uint32_t *lens, std::uint32_t *dims,
                 float *vals, std::int64_t *ids, int size, char *extra_info,
                 SparseBatch &batch)
{
  if (lens == nullptr || dims == nullptr || vals == nullptr || ids == nullptr || size < 0) {
    return OB_INVALID_ARGUMENT;
  }
  std::size_t nonzero_count = 0;
  for (int row = 0; row < size; ++row) {
    if (lens[row] > std::numeric_limits<std::size_t>::max() - nonzero_count) {
      return OB_INVALID_ARGUMENT;
    }
    nonzero_count += lens[row];
  }
  std::size_t extra_size = 0;
  if (!multiply_size(static_cast<std::size_t>(size), native.index_->extra_info_size(), extra_size)) {
    return OB_INVALID_ARGUMENT;
  }
  batch.lens = dim_slice(lens, size);
  batch.dims = dim_slice(dims, nonzero_count);
  batch.vals = float_slice(vals, nonzero_count);
  batch.ids = id_slice(ids, size);
  batch.extra_info = byte_slice(extra_info, extra_size);
  return OB_SUCCESS;
}

void copy_search_result(NativeVsagIndex &native, const float *&distances,
                        const std::int64_t *&ids, const char *&extra_info,
                        std::int64_t &result_size, bool need_extra_info)
{
  const auto result_distances = native.index_->result_distances();
  const auto result_ids = native.index_->result_ids();
  result_size = native.index_->result_size();
  distances = result_distances.empty() ? nullptr : result_distances.data();
  ids = result_ids.empty() ? nullptr : result_ids.data();
  if (need_extra_info) {
    const auto result_extra_info = native.index_->result_extra_info();
    extra_info = result_extra_info.empty()
        ? nullptr : reinterpret_cast<const char *>(result_extra_info.data());
  }
}

} // namespace

void ObVsagLogger::SetLevel(int32_t log_level)
{
  UNUSED(log_level);
}

void ObVsagLogger::Trace(const std::string& msg)
{
  ObString log = ObString(msg.size(), msg.c_str());
  UNUSED(log);
}

void ObVsagLogger::Debug(const std::string& msg)
{
  ObString log = ObString(msg.size(), msg.c_str());
  UNUSED(log);
}

void ObVsagLogger::Info(const std::string& msg)
{
  ObString log = ObString(msg.size(), msg.c_str());
  UNUSED(log);
}

void ObVsagLogger::Warn(const std::string& msg)
{
  ObString log = ObString(msg.size(), msg.c_str());
  LOG_WARN_RET(OB_ERR_VSAG_RETURN_ERROR, "[Vsag]", K(log));
}

void ObVsagLogger::Error(const std::string& msg)
{
  ObString log = ObString(msg.size(), msg.c_str());
  LOG_ERROR_RET(OB_ERR_VSAG_RETURN_ERROR, "[Vsag]", K(log));
}

void ObVsagLogger::Critical(const std::string& msg)
{
  Error(msg);
}

int init_vasg_logger(void* logger)
{
  static NativeLogger native_logger;
  native_logger.logger_ = static_cast<ObVsagLogger *>(logger);
  if (logger == nullptr
      || !vector_engine::initialize_vsag(
          reinterpret_cast<std::uintptr_t>(&native_logger), OB_LOGGER.get_log_level())) {
    return -4016;
  }
  return 0;
}

bool check_vsag_init()
{
  return vector_engine::initialize_vsag(0, 0);
}

int create_index(obvsag::VectorIndexPtr& index_handler, int index_type,
                 const char* dtype, const char* metric, int dim,
                 int max_degree, int ef_construction, int ef_search,
                 void* allocator, int extra_info_size,
                 int16_t refine_type, int16_t bq_bits_query, bool bq_use_fht)
{
  if (!check_vsag_init()) {
    return OB_ERR_VSAG_RETURN_ERROR;
  }
  CreateIndexParam param;
  param.index_type_ = static_cast<obvsag::IndexType>(index_type);
  param.dtype_ = dtype;
  param.metric_ = metric;
  param.dim_ = dim;
  param.max_degree_ = max_degree;
  param.ef_construction_ = ef_construction;
  param.ef_search_ = ef_search;
  param.allocator_ = allocator;
  param.extra_info_size_ = extra_info_size;
  param.refine_type_ = refine_type;
  param.bq_bits_query_ = bq_bits_query;
  param.bq_use_fht_ = bq_use_fht;
  std::string err_msg;
  return create_native_index(index_handler, param, err_msg);
}

int validate_create_index(const CreateIndexParam &param, std::string &err_msg)
{
  if (!check_vsag_init()) {
    return OB_ERR_VSAG_RETURN_ERROR;
  }
  obvsag::VectorIndexPtr index_handler = nullptr;
  const int ret = create_native_index(index_handler, param, err_msg);
  if (index_handler != nullptr) {
    delete native_index(index_handler);
  }
  return ret;
}

int create_index(obvsag::VectorIndexPtr &index_handler, int index_type,
                 const char *dtype, const char *metric, bool use_reorder,
                 float doc_prune_ratio, int window_size, void *allocator,
                 int extra_info_size)
{
  if (!check_vsag_init()) {
    return OB_ERR_VSAG_RETURN_ERROR;
  }
  CreateIndexParam param;
  param.index_type_ = static_cast<obvsag::IndexType>(index_type);
  param.dtype_ = dtype;
  param.metric_ = metric;
  param.allocator_ = allocator;
  param.extra_info_size_ = extra_info_size;
  param.use_reorder_ = use_reorder;
  param.doc_prune_ratio_ = doc_prune_ratio;
  param.window_size_ = window_size;
  param.is_sparse_ = true;
  std::string err_msg;
  return create_native_index(index_handler, param, err_msg);
}

int build_index(obvsag::VectorIndexPtr index_handler, float* vectors,
                int64_t* ids, int dim, int size, char* extra_info)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  DenseBatch batch;
  const int ret = dense_batch(*native, vectors, ids, dim, size, extra_info, batch);
  return ret != OB_SUCCESS ? ret
      : native_status(*native, native->index_->build(batch.vectors, batch.ids, batch.extra_info));
}

int build_index(obvsag::VectorIndexPtr &index_handler, uint32_t *lens,
                uint32_t *dims, float *vals, int64_t *ids, int size, char *extra_info)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  SparseBatch batch;
  const int ret = sparse_batch(*native, lens, dims, vals, ids, size, extra_info, batch);
  return ret != OB_SUCCESS ? ret
      : native_status(*native, native->index_->build_sparse(
            batch.lens, batch.dims, batch.vals, batch.ids, batch.extra_info));
}

int add_index(obvsag::VectorIndexPtr index_handler, float* vectors,
              int64_t* ids, int dim, char *extra_info, int size)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  DenseBatch batch;
  const int ret = dense_batch(*native, vectors, ids, dim, size, extra_info, batch);
  return ret != OB_SUCCESS ? ret
      : native_status(*native, native->index_->add(batch.vectors, batch.ids, batch.extra_info));
}

int add_index(obvsag::VectorIndexPtr &index_handler, uint32_t *lens,
              uint32_t *dims, float *vals, int64_t *ids, int size, char *extra_info)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  SparseBatch batch;
  const int ret = sparse_batch(*native, lens, dims, vals, ids, size, extra_info, batch);
  return ret != OB_SUCCESS ? ret
      : native_status(*native, native->index_->add_sparse(
            batch.lens, batch.dims, batch.vals, batch.ids, batch.extra_info));
}

int get_index_number(obvsag::VectorIndexPtr index_handler, int64_t &size)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  size = native->index_->count();
  return OB_SUCCESS;
}

int get_index_type(obvsag::VectorIndexPtr index_handler)
{
  auto *native = native_index(index_handler);
  return native == nullptr ? obvsag::INVALID_INDEX_TYPE : native->index_->index_type();
}

int cal_distance_by_id(obvsag::VectorIndexPtr index_handler, const float *vector,
                       const int64_t *ids, int64_t count, const float *&distances)
{
  auto *native = native_index(index_handler);
  if (native == nullptr || vector == nullptr || ids == nullptr || count < 0) {
    return OB_INVALID_ARGUMENT;
  }
  const int ret = native_status(*native, native->index_->calculate_distances(
      float_slice(vector, native->index_->dim()), id_slice(ids, count)));
  if (ret == OB_SUCCESS) {
    distances = native->index_->calculated_distances().data();
  }
  return ret;
}

int cal_distance_by_id(obvsag::VectorIndexPtr index_handler, uint32_t len,
                       uint32_t *dims, float *vals, const int64_t *ids,
                       int64_t count, const float *&distances)
{
  auto *native = native_index(index_handler);
  if (native == nullptr || dims == nullptr || vals == nullptr || ids == nullptr || count < 0) {
    return OB_INVALID_ARGUMENT;
  }
  const int ret = native_status(*native, native->index_->calculate_sparse_distances(
      len, dim_slice(dims, len), float_slice(vals, len), id_slice(ids, count)));
  if (ret == OB_SUCCESS) {
    distances = native->index_->calculated_distances().data();
  }
  return ret;
}

int get_vid_bound(obvsag::VectorIndexPtr index_handler, int64_t &min_vid, int64_t &max_vid)
{
  auto *native = native_index(index_handler);
  return native == nullptr ? OB_INVALID_ARGUMENT
      : native_status(*native, native->index_->vid_bound(min_vid, max_vid));
}

int get_extra_info_by_ids(obvsag::VectorIndexPtr& index_handler,
                          const int64_t* ids, int64_t count, char *extra_infos)
{
  auto *native = native_index(index_handler);
  if (native == nullptr || ids == nullptr || extra_infos == nullptr || count < 0) {
    return OB_INVALID_ARGUMENT;
  }
  std::size_t output_size = 0;
  if (!multiply_size(count, native->index_->extra_info_size(), output_size)) {
    return OB_INVALID_ARGUMENT;
  }
  return native_status(*native, native->index_->get_extra_info(
      id_slice(ids, count), byte_slice(reinterpret_cast<std::uint8_t *>(extra_infos), output_size)));
}

int knn_search(obvsag::VectorIndexPtr index_handler, float* query_vector,
               int dim, int64_t topk, const float*& result_dist,
               const int64_t*& result_ids, const char *&extra_info,
               int64_t &result_size, int ef_search, void* invalid,
               bool reverse_filter, bool is_extra_info_filter, float valid_ratio,
               void *allocator, bool need_extra_info, float distance_threshold)
{
  UNUSED(distance_threshold);
  auto *native = native_index(index_handler);
  if (native == nullptr || query_vector == nullptr || dim < 0) {
    return OB_INVALID_ARGUMENT;
  }
  NativeFilter filter(static_cast<obvsag::FilterInterface *>(invalid));
  const std::uintptr_t filter_ptr = invalid == nullptr
      ? 0 : reinterpret_cast<std::uintptr_t>(&filter);
  const int ret = native_status(*native, native->index_->search(
      float_slice(query_vector, dim), topk, ef_search, filter_ptr, reverse_filter,
      is_extra_info_filter, valid_ratio, need_extra_info,
      reinterpret_cast<std::uintptr_t>(allocator)));
  if (ret == OB_SUCCESS) {
    copy_search_result(*native, result_dist, result_ids, extra_info, result_size, need_extra_info);
  }
  return ret;
}

int knn_search(obvsag::VectorIndexPtr index_handler, float* query_vector,
               int dim, int64_t topk, const float*& result_dist,
               const int64_t*& result_ids, const char *&extra_info,
               int64_t &result_size, int ef_search, void* invalid,
               bool reverse_filter, bool is_extra_info_filter, float valid_ratio,
               void *allocator, bool need_extra_info, void *&iter_ctx,
               bool is_last_search)
{
  auto *native = native_index(index_handler);
  if (native == nullptr || query_vector == nullptr || dim < 0) {
    return OB_INVALID_ARGUMENT;
  }
  NativeFilter filter(static_cast<obvsag::FilterInterface *>(invalid));
  const std::uintptr_t filter_ptr = invalid == nullptr
      ? 0 : reinterpret_cast<std::uintptr_t>(&filter);
  std::uintptr_t result_iterator = reinterpret_cast<std::uintptr_t>(iter_ctx);
  const int ret = native_status(*native, native->index_->search_iterative(
      float_slice(query_vector, dim), topk, ef_search, filter_ptr, reverse_filter,
      is_extra_info_filter, valid_ratio, need_extra_info,
      reinterpret_cast<std::uintptr_t>(allocator), reinterpret_cast<std::uintptr_t>(iter_ctx),
      result_iterator, is_last_search));
  if (ret == OB_SUCCESS) {
    iter_ctx = reinterpret_cast<void *>(result_iterator);
    copy_search_result(*native, result_dist, result_ids, extra_info, result_size, need_extra_info);
  }
  return ret;
}

int knn_search(obvsag::VectorIndexPtr index_handler, uint32_t len,
               uint32_t *dims, float *vals, int64_t topk,
               const float *&result_dist, const int64_t *&result_ids,
               const char *&extra_info, int64_t &result_size,
               float query_prune_ratio, int64_t n_candidate, void *invalid,
               bool reverse_filter, bool is_extra_info_filter, float valid_ratio,
               void *allocator, bool need_extra_info)
{
  UNUSED(is_extra_info_filter);
  UNUSED(allocator);
  auto *native = native_index(index_handler);
  if (native == nullptr || dims == nullptr || vals == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  NativeFilter filter(static_cast<obvsag::FilterInterface *>(invalid));
  const std::uintptr_t filter_ptr = invalid == nullptr
      ? 0 : reinterpret_cast<std::uintptr_t>(&filter);
  const int ret = native_status(*native, native->index_->search_sparse(
      len, dim_slice(dims, len), float_slice(vals, len), topk, query_prune_ratio,
      n_candidate, filter_ptr, reverse_filter, valid_ratio, need_extra_info));
  if (ret == OB_SUCCESS) {
    copy_search_result(*native, result_dist, result_ids, extra_info, result_size, need_extra_info);
  }
  return ret;
}

int fserialize(obvsag::VectorIndexPtr index_handler, std::ostream& out_stream)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  vector_engine::VsagStream stream(out_stream);
  return native_status(*native, native->index_->serialize(stream));
}

int fdeserialize(obvsag::VectorIndexPtr& index_handler, std::istream& in_stream)
{
  auto *native = native_index(index_handler);
  if (native == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  vector_engine::VsagStream stream(in_stream);
  return native_status(*native, native->index_->deserialize(stream));
}

int delete_index(obvsag::VectorIndexPtr& index_handler)
{
  delete native_index(index_handler);
  index_handler = nullptr;
  return OB_SUCCESS;
}

void delete_iter_ctx(void *iter_ctx)
{
  vector_engine::delete_vsag_iterator(reinterpret_cast<std::uintptr_t>(iter_ctx));
}

uint64_t estimate_memory(obvsag::VectorIndexPtr& index_handler,
                         const uint64_t row_count, const bool is_build)
{
  auto *native = native_index(index_handler);
  return native == nullptr ? 0 : native->index_->estimate(row_count, is_build);
}

int immutable_optimize(obvsag::VectorIndexPtr& index_handler)
{
  auto *native = native_index(index_handler);
  return native == nullptr ? OB_INVALID_ARGUMENT
      : native_status(*native, native->index_->set_immutable());
}

} // namespace obvectorutil
} // namespace common
} // namespace oceanbase
