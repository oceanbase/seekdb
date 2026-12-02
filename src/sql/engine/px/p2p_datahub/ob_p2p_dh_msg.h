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
#ifndef __SQL_ENG_P2P_DH_MSG_H__
#define __SQL_ENG_P2P_DH_MSG_H__
#include "lib/ob_define.h"
#include "lib/hash/ob_hashmap.h"
#include "lib/container/ob_iarray.h"
#include "lib/allocator/page_arena.h"
#include "sql/engine/expr/ob_expr_join_filter.h"


namespace oceanbase
{
namespace common
{
struct ObDatum;
}
namespace sql
{
class ObDynamicFilterExecutor;

class ObBatchRows;
class ObPxQueryRangeInfo;
class ObP2PDatahubMsgBase
{
public:
#define P2P_DATAHUB_MSG_TYPE(ACT)                                                                  \
  ACT(NOT_INIT, = 0)                                                                               \
  ACT(BLOOM_FILTER_MSG, )                                                                          \
  ACT(RANGE_FILTER_MSG, )                                                                          \
  ACT(IN_FILTER_MSG, )                                                                             \
  ACT(PD_TOPN_FILTER_MSG, )                                                                           \
  ACT(MAX_TYPE, )

  DECLARE_ENUM(ObP2PDatahubMsgType, p2p_datahub_msg_type, P2P_DATAHUB_MSG_TYPE, static);

public:
  ObP2PDatahubMsgBase() : trace_id_(), p2p_datahub_id_(OB_INVALID_ID),
      px_sequence_id_(OB_INVALID_ID), task_id_(OB_INVALID_ID), timeout_ts_(0),
      start_time_(0), msg_type_(NOT_INIT),
      lock_(), allocator_(), is_active_(true),
      is_ready_(false), is_empty_(true), ref_count_(0) {}
  virtual ~ObP2PDatahubMsgBase() {}

  // Copy the message state needed by the local datahub.
  virtual int assign(const ObP2PDatahubMsgBase &);
  virtual int merge(ObP2PDatahubMsgBase &) = 0;
  virtual int deep_copy_msg(ObP2PDatahubMsgBase *&new_msg_ptr) = 0;
  virtual int might_contain(const ObExpr &expr,
      ObEvalCtx &ctx,
      ObExprJoinFilter::ObExprJoinFilterContext &filter_ctx,
      ObDatum &res)
  { return OB_SUCCESS; }
  virtual int might_contain_batch(
      const ObExpr &expr,
      ObEvalCtx &ctx,
      const ObBitVector &skip,
      const int64_t batch_size,
      ObExprJoinFilter::ObExprJoinFilterContext &filter_ctx)
  { return OB_SUCCESS; }
  virtual int insert_by_row(
      const common::ObIArray<ObExpr *> &expr_array,
      const common::ObHashFuncs &hash_funcs_,
      const ObExpr *calc_tablet_id_expr,
    ObEvalCtx &eval_ctx)
  { return OB_SUCCESS; }
  virtual int insert_by_row_batch(
      const ObBatchRows *child_brs,
      const common::ObIArray<ObExpr *> &expr_array,
      const common::ObHashFuncs &hash_funcs,
      const ObExpr *calc_tablet_id_expr,
      ObEvalCtx &eval_ctx,
      uint64_t *batch_hash_values)
  { return OB_SUCCESS; }
  virtual void after_process() {}
  virtual int try_extract_query_range(bool &has_extract, ObIArray<ObNewRange> &ranges,
                                      bool need_deep_copy = false,
                                      common::ObIAllocator *allocator = nullptr)
  {
    return OB_SUCCESS;
  }
  virtual int destroy() = 0;
  virtual int reuse() { return OB_SUCCESS; }
  virtual int prepare_storage_white_filter_data(ObDynamicFilterExecutor &dynamic_filter,
                                ObEvalCtx &eval_ctx,
                                ObRuntimeFilterParams &params,
                                bool &is_data_prepared) { return OB_SUCCESS; }
  bool check_ready() const { return is_ready_; }
  ObP2PDatahubMsgType get_msg_type() const { return msg_type_; }
  void set_msg_type(ObP2PDatahubMsgType type) { msg_type_ = type; }
  int64_t get_p2p_datahub_id() const { return p2p_datahub_id_; }
  
  int64_t get_timeout_ts() const { return timeout_ts_; }
  void reset_status() {
    is_active_ = true;
    is_ready_ = false;
    is_empty_ = true;
  }
  bool is_active() const { return is_active_; }
  void set_is_active(bool flag) { is_active_ = flag; }
  bool is_empty() const { return is_empty_; }
  int init(int64_t p2p_dh_id, int64_t px_seq_id, int64_t task_id, int64_t timeout_ts);
  common::ObIAllocator &get_allocator() { return allocator_; }
  int64_t get_task_id() const { return task_id_; }
  void set_is_ready(bool flag) { is_ready_ = flag; }
  common::ObCurTraceId::TraceId get_trace_id() const { return trace_id_; }
  int64_t get_start_time() const { return start_time_; }
  void set_start_time(int64_t start_time) { start_time_ = start_time; }
  int64_t get_px_seq_id() const { return px_sequence_id_; }
  // The map and each temporary reader hold one reference.
  void inc_ref_count(int64_t count=1) { ATOMIC_AAF(&ref_count_, count); }
  // appear in pairs with increase
  int64_t dec_ref_count() { return ATOMIC_SAF(&ref_count_, 1); }
  int64_t cas_ref_count(int64_t expect, int64_t new_val) { return ATOMIC_CAS(&ref_count_, expect, new_val); }
  TO_STRING_KV(K(p2p_datahub_id_), K_(px_sequence_id), K(timeout_ts_), K(is_active_), K(msg_type_));
protected:
  int copy_filter_cell(const common::ObDatum &src, common::ObDatum &target, int64_t &cell_size);
  int fill_empty_query_range(const ObPxQueryRangeInfo &query_range_info,
                             common::ObIAllocator &allocator, ObNewRange &query_range);

protected:
  common::ObCurTraceId::TraceId trace_id_;
  int64_t p2p_datahub_id_;
  int64_t px_sequence_id_;
  int64_t task_id_;
  
  int64_t timeout_ts_;
  int64_t start_time_;
  ObP2PDatahubMsgType msg_type_;
  mutable common::ObSpinLock lock_;
  common::ObArenaAllocator allocator_;
  bool is_active_; //only for ObRFInFilterMsg, when NDV>1024, set is_active_ = false;
  bool is_ready_;
  bool is_empty_;
  int64_t ref_count_;
  DISALLOW_COPY_AND_ASSIGN(ObP2PDatahubMsgBase);
};

// Guard ownership while publishing a message into the local PX datahub map.
struct ObP2PDatahubMsgGuard
{
  ObP2PDatahubMsgGuard(ObP2PDatahubMsgBase *msg);
  ~ObP2PDatahubMsgGuard();
  void dec_msg_ref_count();
  void release();
  ObP2PDatahubMsgBase *msg_;
};

}
}


#endif
