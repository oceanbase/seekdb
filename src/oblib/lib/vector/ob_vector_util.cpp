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

namespace oceanbase {
namespace common {
namespace obvectorutil {

void ObVsagLogger::SetLevel(Level Log_level)
{
}

void ObVsagLogger::Trace(const std::string& msg)
{
    ObString Log = ObString(msg.size(), msg.c_str());
}

void ObVsagLogger::Debug(const std::string& msg)
{
    ObString Log = ObString(msg.size(), msg.c_str());
}

void ObVsagLogger::Info(const std::string& msg)
{
    ObString Log = ObString(msg.size(), msg.c_str());
}

void ObVsagLogger::Warn(const std::string& msg)
{   
    ObString Log = ObString(msg.size(), msg.c_str());
    LOG_WARN_RET(OB_ERR_VSAG_RETURN_ERROR, "[Vsag]",K(Log));
}

void ObVsagLogger::Error(const std::string& msg)
{
    ObString Log = ObString(msg.size(), msg.c_str());
    LOG_ERROR_RET(OB_ERR_VSAG_RETURN_ERROR, "[Vsag]",K(Log));
}

void ObVsagLogger::Critical(const std::string& msg)
{
    ObVsagLogger::Error(msg);
}

int init_vasg_logger(void* logger)
{
    if (!check_vsag_init()) {
        return -4016;
    } else {
        obvsag::set_logger(logger);
        obvsag::set_log_level(static_cast<vsag::Logger::Level>(OB_LOGGER.get_log_level()));
    }
    return 0;
}


bool check_vsag_init()
{
    return obvsag::is_init();
}


int create_index(obvsag::VectorIndexPtr& index_handler, int index_type,
                 const char* dtype, const char* metric, int dim,
                 int max_degree, int ef_construction, int ef_search,
                 void* allocator, int extra_info_size /*= 0*/,
                 int16_t refine_type /*= 0*/, int16_t bq_bits_query /*= 32*/,
                 bool bq_use_fht /*= false*/)
{
  obvsag::set_block_size_limit(2*1024*1024);
  LOG_INFO("vector index create params: ", K(index_type), K(dim), KCSTRING(dtype), KCSTRING(metric), K(max_degree), K(ef_construction), K(ef_search),
      KP(allocator), K(extra_info_size), K(refine_type), K(bq_bits_query), K(bq_use_fht));
  return obvsag::create_index(index_handler,
                                   static_cast<obvsag::IndexType>(index_type),
                                   dtype, metric,
                                   dim,
                                   max_degree,
                                   ef_construction,
                                   ef_search,
                                   allocator,
                                   extra_info_size,
                                   refine_type,
                                   bq_bits_query,
                                   bq_use_fht);
}

int validate_create_index(const CreateIndexParam &param, std::string &err_msg)
{
  obvsag::set_block_size_limit(2*1024*1024);
  LOG_INFO("vector index validate params: ", K(param.index_type_), KCSTRING(param.dtype_),
      KCSTRING(param.metric_), K(param.is_sparse_), K(param.dim_), K(param.max_degree_),
      K(param.ef_construction_), K(param.ef_search_), K(param.extra_info_size_),
      K(param.refine_type_), K(param.bq_bits_query_), K(param.bq_use_fht_),
      K(param.use_reorder_), K(param.doc_prune_ratio_), K(param.window_size_), KP(param.allocator_));
  return obvsag::validate_create_index(param, err_msg);
}

int create_index(obvsag::VectorIndexPtr &index_handler, int index_type, const char *dtype, const char *metric,
    bool use_reorder, float doc_prune_ratio, int window_size, void *allocator, int extra_info_size /* 0 */)
{
  obvsag::set_block_size_limit(2*1024*1024);
  LOG_INFO("vector index create params: ", K(index_type), KCSTRING(dtype), KCSTRING(metric), K(use_reorder), K(doc_prune_ratio), K(window_size), KP(allocator), K(extra_info_size));
  return obvsag::create_index(index_handler, static_cast<obvsag::IndexType>(index_type),
                                   dtype, metric, use_reorder, doc_prune_ratio, window_size,
                                   allocator, extra_info_size);
}

int build_index(obvsag::VectorIndexPtr index_handler, float* vector_list, int64_t* ids, int dim, int size, char* extra_info /*= nullptr*/)
{
  return obvsag::build_index(index_handler, vector_list, ids, dim, size, extra_info);
}

int build_index(obvsag::VectorIndexPtr &index_handler, uint32_t *lens, uint32_t *dims, float *vals, int64_t *ids,
    int size, char *extra_infos /*= nullptr*/)
{
  return obvsag::build_index(index_handler, lens, dims, vals, ids, size, extra_infos);
}

int add_index(obvsag::VectorIndexPtr index_handler, float* vector_list, int64_t* ids, int dim, char *extra_info, int size)
{
  return obvsag::add_index(index_handler, vector_list, ids, dim, size, extra_info);
}

int add_index(obvsag::VectorIndexPtr &index_handler, uint32_t *lens, uint32_t *dims, float *vals, int64_t *ids, int size,
    char *extra_infos)
{
  return obvsag::add_index(index_handler, lens, dims, vals, ids, size, extra_infos);
}

int get_index_number(obvsag::VectorIndexPtr index_handler, int64_t &size)
{
    return obvsag::get_index_number(index_handler, size);
}

int get_index_type(obvsag::VectorIndexPtr index_handler)
{
    return obvsag::get_index_type(index_handler);
}

int cal_distance_by_id(obvsag::VectorIndexPtr index_handler,
                       const float *vector,
                       const int64_t *ids,
                       int64_t count,
                       const float *&distances)
{
    return obvsag::cal_distance_by_id(index_handler, vector, ids, count, distances);
}

int cal_distance_by_id(obvsag::VectorIndexPtr index_handler,
                       uint32_t len, uint32_t *dims, float *vals,
                       const int64_t *ids,
                       int64_t count,
                       const float *&distances)
{
    return obvsag::cal_distance_by_id(index_handler, len, dims, vals, ids, count, distances);
}

int get_vid_bound(obvsag::VectorIndexPtr index_handler, int64_t &min_vid, int64_t &max_vid)
{
    return obvsag::get_vid_bound(index_handler, min_vid, max_vid);
}

int get_extra_info_by_ids(obvsag::VectorIndexPtr& index_handler, 
                          const int64_t* ids, 
                          int64_t count, 
                          char *extra_infos) {
    return obvsag::get_extra_info_by_ids(index_handler, ids, count, extra_infos);
}

int knn_search(obvsag::VectorIndexPtr index_handler, float* query_vector,int dim, int64_t topk,
               const float*& result_dist, const int64_t*& result_ids, const char *&extra_info, int64_t &result_size, int ef_search,
               void* invalid, bool reverse_filter, bool is_extra_info_filter, float valid_ratio, void *allocator, bool need_extra_info,
               float distance_threshold)
{
  return obvsag::knn_search(index_handler, query_vector, dim, topk,
                                  result_dist, result_ids, result_size, 
                                  ef_search, need_extra_info, extra_info, 
                                  invalid, reverse_filter, is_extra_info_filter,
                                  allocator, valid_ratio, distance_threshold);
}

int knn_search(obvsag::VectorIndexPtr index_handler, float* query_vector,int dim, int64_t topk,
               const float*& result_dist, const int64_t*& result_ids, const char *&extra_info, int64_t &result_size, int ef_search,
               void* invalid, bool reverse_filter, bool is_extra_info_filter, float valid_ratio, void *allocator,
               bool need_extra_info, void *&iter_ctx, bool is_last_search)
{
  return obvsag::knn_search(index_handler, query_vector, dim, topk,
                                result_dist, result_ids, result_size, 
                                ef_search, need_extra_info, extra_info, 
                                invalid, reverse_filter, is_extra_info_filter,
                                valid_ratio, iter_ctx, is_last_search, allocator);
}

int knn_search(obvsag::VectorIndexPtr index_handler, uint32_t len, uint32_t *dims, float *vals, int64_t topk,
    const float *&result_dist, const int64_t *&result_ids, const char *&extra_info, int64_t &result_size, float query_prune_ratio, int64_t n_candidate,
    void *invalid, bool reverse_filter,
    bool is_extra_info_filter, float valid_ratio, void *allocator, bool need_extra_info)
{
  return obvsag::knn_search(index_handler, len, dims, vals, topk,
                                  result_dist, result_ids, extra_info, result_size, 
                                  query_prune_ratio, n_candidate,  
                                  invalid, reverse_filter, is_extra_info_filter,
                                  valid_ratio, allocator, need_extra_info);
}

int fserialize(obvsag::VectorIndexPtr index_handler, std::ostream& out_stream)
{
    return obvsag::fserialize(index_handler, out_stream);
}

int fdeserialize(obvsag::VectorIndexPtr& index_handler, std::istream& in_stream)
{
    return obvsag::fdeserialize(index_handler,in_stream);
}

int get_serialize_size(obvsag::VectorIndexPtr index_handler, int64_t &size)
{
  return obvsag::get_serialize_size(index_handler, size);
}

int check_id_exists(obvsag::VectorIndexPtr index_handler, int64_t vid, bool &exists)
{
  return obvsag::check_id_exists(index_handler, vid, exists);
}

int serialize_to_buffer(obvsag::VectorIndexPtr index_handler, char *buffer, int64_t capacity, int64_t &written)
{
  return obvsag::serialize_to_buffer(index_handler, buffer, capacity, written);
}

int deserialize_from_buffer(obvsag::VectorIndexPtr &index_handler, const char *buffer, int64_t length)
{
  return obvsag::deserialize_from_buffer(index_handler, buffer, length);
}

int delete_index(obvsag::VectorIndexPtr& index_handler)
{
    return obvsag::delete_index(index_handler);
}

void delete_iter_ctx(void *iter_ctx)
{
    obvsag::delete_iter_ctx(iter_ctx);
}

// return byte
uint64_t estimate_memory(obvsag::VectorIndexPtr& index_handler, const uint64_t row_count, const bool is_build)
{
  return obvsag::estimate_memory(index_handler, row_count, is_build);
}

int immutable_optimize(obvsag::VectorIndexPtr& index_handler)
{
  return obvsag::immutable_optimize(index_handler);
}

} //namespace obvectorlib
} //namespace common
} //namespace oceanbase
