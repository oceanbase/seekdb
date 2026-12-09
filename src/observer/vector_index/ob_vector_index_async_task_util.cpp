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

#define USING_LOG_PREFIX SHARE
#include <inttypes.h>

#include "rust/config.h"
#include "rust/table_access.h"
#include "ob_vector_index_async_task_util.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/vector_index/ob_vector_index_async_task.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/vector_index/ob_hybrid_vector_refresh_task.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/allocator/ob_shared_memory_allocator_mgr.h"
#include "storage/ob_common_id_utils.h"
#include "storage/tx_storage/ob_access_service.h"
#include "storage/ob_value_row_iterator.h"
#include "storage/ddl/ob_direct_load_struct.h"
#include "storage/ob_table_dml_param.h"
#include "data_plane/scheduler/ob_sys_task_stat.h"
#include "data_plane/vector/ob_i_vector_index_runtime.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/lob/ob_lob_manager.h"
#include "share/ob_common_id.h"
#include "storage/ls/ob_ls.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ob_value_row_iterator.h"
#include "observer/vector_index/ob_ivf_async_task.h"
#include "sql/das/ob_das_dml_vec_iter.h"

namespace oceanbase
{
using namespace sql;
using namespace common;
namespace share
{
ObVecIndexAsyncTaskCtx::~ObVecIndexAsyncTaskCtx()
{
  if (OB_NOT_NULL(extra_data_)) {
    ObIvfAuxTableInfo *aux_table = static_cast<ObIvfAuxTableInfo *>(extra_data_);
    aux_table->~ObIvfAuxTableInfo();
    allocator_.free(aux_table);
    extra_data_ = nullptr;
  }
  allocator_.reset();
}

ObVecIndexAsyncTaskOption::~ObVecIndexAsyncTaskOption()
{
  destroy();
}

int ObVecIndexAsyncTaskOption::init(const int64_t capacity)
{
  UNUSED(capacity);
  return OB_SUCCESS;
}

void ObVecIndexAsyncTaskOption::destroy()
{
  runtime_.clear_async_tasks();
  allocator_.reset();
}

int ObVecIndexAsyncTaskOption::add_task_ctx(ObTabletID &tablet_id,
                                            ObVecIndexAsyncTaskCtx *&task,
                                            bool &inc_new_task)
{
  int ret = OB_SUCCESS;
  inc_new_task = false;
  if (OB_ISNULL(task) || !tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    inc_new_task = runtime_.add_async_task(tablet_id.id(), reinterpret_cast<size_t>(task));
    task = nullptr;
  }
  return ret;
}

int ObVecIndexAsyncTaskOption::del_task_ctx(ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  runtime_.remove_async_task(tablet_id.id());
  return ret;
}

int ObVecIndexAsyncTaskOption::is_task_ctx_exist(ObTabletID &tablet_id, bool &is_exist)
{
  int ret = OB_SUCCESS;
  is_exist = false;
  is_exist = runtime_.contains_async_task(tablet_id.id());
  return ret;
}

int ObVecIndexAsyncTaskUtil::check_task_is_cancel(ObVecIndexAsyncTaskCtx *task_ctx, bool &is_cancel)
{
  int ret = OB_SUCCESS;
  is_cancel = false;
  if (OB_NOT_NULL(task_ctx)) {
    if (task_ctx->sys_task_id_.is_valid()) {
      if (OB_FAIL(SYS_TASK_STATUS_MGR.is_task_cancel(task_ctx->sys_task_id_, is_cancel))) {
      }
    }
  }
  return ret;
}

int ObVecIndexAsyncTaskUtil::insert_new_task(ObVecIndexTaskCtxArray &task_ctx_array)
{
  int ret = OB_SUCCESS;
  if (!task_ctx_array.empty()) {
    ObArenaAllocator allocator("VecTaskRows");
    ObSEArray<table_access::VectorTaskRecord, 10> rows;
    for (int64_t i = 0; OB_SUCC(ret) && i < task_ctx_array.count(); ++i) {
      const auto *ctx = task_ctx_array.at(i);
      if (OB_ISNULL(ctx)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const auto &task = ctx->task_status_;
        char trace_buffer[OB_MAX_TRACE_ID_BUFFER_SIZE] = {};
        const int64_t trace_length = task.trace_id_.to_string(trace_buffer, sizeof(trace_buffer));
        ObString trace;
        if (OB_FAIL(ob_write_string(allocator, ObString(trace_length, trace_buffer), trace))) {
        } else {
          table_access::VectorTaskRecord row{};
          row.table_id = static_cast<int64_t>(task.table_id_);
          row.tablet_id = static_cast<int64_t>(task.tablet_id_.id());
          row.task_id = task.task_id_;
          row.task_type = task.task_type_;
          row.trigger_type = task.trigger_type_;
          row.status = task.status_;
          row.target_scn = static_cast<int64_t>(task.target_scn_.get_val_for_sql());
          row.ret_code = task.ret_code_;
          row.trace = rust::Slice<const uint8_t>(
              reinterpret_cast<const uint8_t *>(trace.ptr()), trace.length());
          ret = rows.push_back(row);
        }
      }
    }
    if (OB_SUCC(ret)) {
      ret = table_access::insert_vector_tasks(
          rust::Slice<const table_access::VectorTaskRecord>(rows.get_data(), rows.count()));
    }
  }
  return ret;
}

/////////////////////////////
// ObVecIndexAsyncTaskUtil //
////////////////////////////
int ObVecIndexAsyncTaskUtil::in_active_time(
    bool& is_active_time)
{
  int ret = OB_SUCCESS;
  const auto window = config::vector_task_window();
  is_active_time = window == config::VectorTaskWindow::Active;
  if (window == config::VectorTaskWindow::Invalid) {
    ret = OB_INVALID_CONFIG;
  } else if (window == config::VectorTaskWindow::ClockUnavailable) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObVecIndexAsyncTaskUtil::fetch_new_task_id(int64_t &new_task_id)
{
  int ret = OB_SUCCESS;
  ObCommonID tmp_task_id;
  if (OB_FAIL(ObCommonIDUtils::gen_unique_id(tmp_task_id))) {
  } else {
    new_task_id = tmp_task_id.id();
  }
  return ret;
}

int64_t ObVecIndexAsyncTaskUtil::get_processing_task_cnt(ObVecIndexAsyncTaskOption &task_opt)
{
  int ret = OB_SUCCESS;
  int64_t processing_task_cnt = 0;
  auto tasks = task_opt.get_async_task_snapshot();
  for (size_t index = 0; OB_SUCC(ret) && index < tasks->len(); ++index) {
    auto lease = tasks->get(index);
    auto *task_ctx = reinterpret_cast<ObVecIndexAsyncTaskCtx *>(lease->task());
    if (OB_NOT_NULL(task_ctx)) {
      if (task_ctx->in_thread_pool_) {
        processing_task_cnt++;
      }
    }
  }
  return processing_task_cnt;
}

// table 3, 4, 5 refactor the same adapter, here only need to get table 3 table_id
int ObVecIndexAsyncTaskUtil::get_table_id_from_adapter(
    ObPluginVectorIndexAdaptor *adapter, const ObTabletID &tablet_id, int64_t &table_id)
{
  int ret = OB_SUCCESS;
  table_id = OB_INVALID_ID;
  if (OB_ISNULL(adapter) || !tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (adapter->is_inc_tablet_valid() && tablet_id == adapter->get_inc_tablet_id()) {
    table_id = adapter->get_inc_table_id();
  } else if (adapter->is_snap_tablet_valid() && tablet_id == adapter->get_snap_tablet_id()) {
  } else if (adapter->is_vbitmap_tablet_valid() && tablet_id == adapter->get_vbitmap_tablet_id()) {
  } else if (adapter->is_embedded_tablet_valid() && tablet_id == adapter->get_embedded_tablet_id()) {
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

bool ObVecIndexAsyncTaskUtil::check_runtime_ready()
{
  return ObMultiVersionSchemaService::get_instance().is_runtime_schema_ready();
}

int ObVecIndexAsyncTaskUtil::get_table_ids(ObIArray<uint64_t> &table_id_array)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  ObMultiVersionSchemaService &schema_service = ObMultiVersionSchemaService::get_instance();
  if (!schema_service.is_runtime_schema_ready()) {
    ret = OB_EAGAIN;
    LOG_INFO("runtime schema is not ready, retry later", KR(ret));
  } else if (OB_FAIL(schema_service.get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_ids_in_runtime(table_id_array))) {
  }
  return ret;
}

// batch insert (default 10)
int ObVecIndexAsyncTaskUtil::batch_insert_vec_task(
    const char* tname,
    common::ObISQLClient& proxy,
    ObVecIndexTaskCtxArray &task)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  int64_t affect_rows = 0;
  int64_t batch_size = DEFAULT_VEC_INSERT_BATCH_SIZE;

  if (task.size() <= batch_size) {
    if (OB_FAIL(insert_vec_tasks(tname, task.size(), proxy, task))) {
    }
  } else {
    ObVecIndexTaskCtxArray tmp_array;
    for (int64_t i = 0; OB_SUCC(ret) && i < task.size(); ++i) {
      // copy task to new array
      if (OB_FAIL(tmp_array.push_back(task.at(i)))) {
      } else if (tmp_array.count() % batch_size == 0 || i == task.size() - 1) {
        if (OB_FAIL(insert_vec_tasks(tname, tmp_array.size(), proxy, tmp_array))) {
        } else {
          tmp_array.reuse();
        }
      }
    }
  }
  return ret;
}

int ObVecIndexAsyncTaskUtil::insert_vec_tasks(
    const char* tname,
    const int64_t batch_size,
    common::ObISQLClient& proxy,
    ObVecIndexTaskCtxArray& task_ctx_array)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  int64_t affect_rows = 0;
  int64_t real_batch_size = 0;

  if (batch_size <= 0 || batch_size > task_ctx_array.size()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql.assign_fmt(" INSERT INTO %s"
                                    " (table_id, tablet_id,"
                                    " task_id, trigger_type, task_type, status, target_scn,"
                                    " ret_code, trace_id) VALUES",
                                    tname))) {
  } else {
    // values
    for (int64_t i = 0; OB_SUCC(ret) && i < batch_size; ++i) {
      ObVecIndexAsyncTaskCtx *task_ctx = task_ctx_array.at(i);
      if (OB_ISNULL(task_ctx)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObVecIndexTaskStatus &task = task_ctx->task_status_;
        char trace_id_str[256] = { 0 };
        task.trace_id_.to_string(trace_id_str, sizeof(trace_id_str));
        if (OB_FAIL(sql.append_fmt(" (%" PRId64 ", %" PRId64 ", %" PRId64 ", %" PRId64 ", %" PRId64 ", %" PRId64 ", %" PRId64 ", %" PRId64 ", '%s')",
                                  task.table_id_, task.tablet_id_.id(),
                                  task.task_id_, task.trigger_type_, task.task_type_,
                                  task.status_, task.target_scn_.get_val_for_sql(), task.ret_code_,
                                  trace_id_str))) {
        } else if ((i != batch_size - 1) && OB_FAIL(sql.append_fmt(","))) {
        }
      }
    }
  }
  LOG_INFO("insert vec tasks sql", K(sql.ptr()));
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(proxy.write(sql.ptr(), affect_rows))) {
  } else if (affect_rows != batch_size) {
    ret = OB_ERR_UNEXPECTED;
    LOG_INFO("execute sql, affect rows != batch_size", K(ret), K(affect_rows), K(batch_size));
  } else {
    LOG_INFO("success to insert_vec_tasks", K(ret), K(sql));
  }

  return ret;
}

int ObVecIndexAsyncTaskUtil::update_vec_task(
    const char* tname,
    common::ObISQLClient& proxy,
    ObVecIndexTaskKey& key,
    ObVecIndexFieldArray& update_fields)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;

  if (OB_FAIL(sql.assign_fmt("UPDATE %s SET ", tname))) {
  }
  for (size_t i = 0; OB_SUCC(ret) && i < update_fields.count(); ++i) {
    ObVecIndexTaskStatusField& field = update_fields.at(i);
    if (OB_FAIL(sql.append_fmt("%s =", field.field_name_.ptr()))) {
    } else if (field.type_ == ObVecIndexTaskStatusField::INT_TYPE) {
      if (OB_FAIL(sql.append_fmt("%" PRId64 "", field.data_.int_))) {
      }
    } else if (field.type_ == ObVecIndexTaskStatusField::UINT_TYPE) {
      if (OB_FAIL(sql.append_fmt("%" PRId64 "", field.data_.uint_))) {
      }
    } else if (field.type_ == ObVecIndexTaskStatusField::STRING_TYPE) {
      if (OB_FAIL(sql.append_fmt("%s", field.data_.str_.ptr()))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(sql.append_fmt("%s", i == update_fields.count() - 1 ? " " : ","))) {
      }
    }
  }
  // WHERE FILTER
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(sql.append_fmt(" WHERE "
                    "table_id = %" PRId64 " AND tablet_id = %" PRId64 " AND task_id = %" PRId64 "",
                    key.table_id_, key.tablet_id_, key.task_id_))) {
  }

  int64_t affect_rows = 0;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(proxy.write(sql.ptr(), affect_rows))) {
    if (ret == OB_ERR_EXCLUSIVE_LOCK_CONFLICT) {
      FLOG_INFO("fail to execute sql, this task/rowkey is locked by other thread, pls try again", K(ret), K(sql));
    }
  } else {
    LOG_INFO("success to execute vector inde task update sql", K(ret), K(sql), K(affect_rows));
  }

  return ret;
}


namespace
{
int decode_vector_task(const table_access::VectorTaskRecord &row, ObVecIndexTaskStatus &task)
{
  task.table_id_ = row.table_id;
  task.tablet_id_ = row.tablet_id;
  task.task_id_ = row.task_id;
  task.task_type_ = row.task_type;
  task.trigger_type_ = row.trigger_type;
  task.status_ = row.status;
  task.target_scn_.convert_for_sql(row.target_scn);
  task.ret_code_ = row.ret_code;
  char trace[OB_MAX_TRACE_ID_BUFFER_SIZE] = {};
  if (row.trace.size() >= sizeof(trace)) {
    return OB_SIZE_OVERFLOW;
  }
  if (!row.trace.empty()) {
    MEMCPY(trace, row.trace.data(), row.trace.size());
  }
  return task.trace_id_.parse_from_buf(trace);
}

int restore_vector_task(ObLS *ls, ObVecIndexAsyncTaskOption &tasks, const table_access::VectorTaskRecord &row)
{
  ObVecIndexTaskStatus task;
  int ret = decode_vector_task(row, task);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  ObTabletHandle tablet;
  if (ls != nullptr) {
    ret = ls->get_tablet_svr()->get_tablet(task.tablet_id_, tablet);
    if (ret != OB_SUCCESS) {
      return ret == OB_TABLET_NOT_EXIST ? OB_SUCCESS : ret;
    }
  }
  if (task.task_type_ == OB_VECTOR_ASYNC_INDEX_IVF_LOAD || task.task_type_ == OB_VECTOR_ASYNC_INDEX_IVF_CLEAN ||
      task.status_ == OB_VECTOR_ASYNC_TASK_FINISH) {
    return OB_SUCCESS;
  }
  const bool hybrid = task.task_type_ == OB_VECTOR_ASYNC_HYBRID_VECTOR_EMBEDDING;
  // The Rust registry releases every consumed context with ob_free, even
  // when it rejects a duplicate tablet key.
  ObVecIndexAsyncTaskCtx *ctx = hybrid
      ? OB_NEW(ObHybridVectorRefreshTaskCtx, "VecIdxATaskCtx")
      : OB_NEW(ObVecIndexAsyncTaskCtx, "VecIdxATaskCtx");
  if (ctx == nullptr) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  ctx->ls_ = ls;
  ctx->task_status_ = task;
  ctx->task_status_.status_ = OB_VECTOR_ASYNC_TASK_PREPARE;
  bool inserted = false;
  ret = tasks.add_task_ctx(task.tablet_id_, ctx, inserted);
  if (ctx != nullptr) {
    ctx->~ObVecIndexAsyncTaskCtx();
    ob_free(ctx);
  } else if (inserted) {
    LOG_INFO("resume task succ", K(task));
  }
  return ret;
}
} // namespace

int ObVecIndexAsyncTaskUtil::resume_task_from_inner_table(bool startup, ObLS *ls, ObVecIndexAsyncTaskOption &tasks)
{
  table_access::VectorTaskSink sink([&](const auto &row) { return restore_vector_task(ls, tasks, row); });
  return table_access::resume_vector_tasks(ls == nullptr, startup, sink);
}

int ObVecIndexAsyncTaskUtil::find_finished_task(int64_t task_id, bool &found)
{
  table_access::VectorTaskSink sink([](const auto &row) {
    ObVecIndexTaskStatus task;
    return decode_vector_task(row, task);
  });
  return table_access::find_vector_task_history(task_id, sink, found);
}

int ObVecIndexAsyncTaskUtil::add_sys_task(ObVecIndexAsyncTaskCtx *task)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(task)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    share::ObSysTaskStat sys_task_status;
    sys_task_status.start_time_ = ObTimeUtility::fast_current_time();
    sys_task_status.task_id_ = task->task_status_.trace_id_;
    
    sys_task_status.task_type_ = VECTOR_INDEX_ASYNC_TASK;
    if (OB_FAIL(SYS_TASK_STATUS_MGR.add_task(sys_task_status))) {
      if (OB_ENTRY_EXIST == ret) {
        ret = OB_SUCCESS;
        LOG_INFO("sys task already exist", K(sys_task_status.task_id_), KPC(task));
      } else {
      }
    }
    if (OB_SUCC(ret)) { // if ret = OB_ENTRY_EXIST, return same sys_task_id to task
      task->sys_task_id_ = sys_task_status.task_id_;
      LOG_INFO("add sys task", K(sys_task_status.task_id_), KPC(task));
    }
  }

  return ret;
}

int ObVecIndexAsyncTaskUtil::remove_sys_task(ObVecIndexAsyncTaskCtx *task)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(task)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObCurTraceId::TraceId &task_id = task->sys_task_id_;
    if (!task_id.is_invalid()) {
      if (OB_FAIL(SYS_TASK_STATUS_MGR.del_task(task_id))) {
      } else {
        LOG_INFO("remove sys task", K(task_id), KPC(task));
      }
    }
  }
  return ret;
}

int ObVecIndexAsyncTaskUtil::fetch_new_trace_id(
    const uint64_t basic_num, ObIAllocator *allocator, TraceId &new_trace_id)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    uint64_t *new_trace_buf = static_cast<uint64_t *>(allocator->alloc(sizeof(uint64_t) * 4));
    if (OB_ISNULL(new_trace_buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      TraceId ori_trace = *ObCurTraceId::get_trace_id();
      const uint64_t *ori_trace_buf = ori_trace.get();
      if (OB_ISNULL(ori_trace_buf)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        new_trace_buf[0] = ori_trace_buf[0];
        new_trace_buf[1] = ori_trace_buf[1];
        new_trace_buf[2] = ori_trace_buf[2];
        new_trace_buf[3] = basic_num;
        if (OB_FAIL(new_trace_id.set(new_trace_buf))) {
        }
      }
    }
    if (OB_NOT_NULL(new_trace_buf)) {
      allocator->free(new_trace_buf);
      new_trace_buf = nullptr;
    }
  }
  return ret;
}

/**************************** ObVecIndexAsyncTaskHandler ******************************/
ObVecIndexAsyncTaskHandler::ObVecIndexAsyncTaskHandler()
  : common::ObSimpleThreadPool(),
    is_inited_(false),
    stopped_(false)
{
}

ObVecIndexAsyncTaskHandler::~ObVecIndexAsyncTaskHandler()
{
}

int ObVecIndexAsyncTaskHandler::init()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(common::ObSimpleThreadPool::init(
      MIN_THREAD_COUNT,
      MAX_QUEUE_SIZE,
      "VectorAsyncTask"))) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

int ObVecIndexAsyncTaskHandler::start()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(common::ObSimpleThreadPool::set_adaptive_thread(MIN_THREAD_COUNT, MAX_THREAD_COUNT))) {
  } else if (common::ObSimpleThreadPool::get_thread_count() <= 0
      && !common::ObSimpleThreadPool::try_expand_one(MIN_THREAD_COUNT)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    LOG_INFO("succ to start vector index async task handler");
  }
  return ret;
}

void ObVecIndexAsyncTaskHandler::stop()
{
  LOG_INFO("vector index async task handler start to stop");
  set_stop();
  if (is_inited_) {
    common::ObSimpleThreadPool::stop();
  }
  LOG_INFO("vector index async task handler finish to stop");
}


void ObVecIndexAsyncTaskHandler::destroy()
{
  LOG_INFO("vector index async task handler start to destroy");
  if (is_inited_) {
    common::ObSimpleThreadPool::stop();
    common::ObSimpleThreadPool::wait();
    common::ObSimpleThreadPool::destroy();
  }
  is_inited_ = false;
  LOG_INFO("vector index async task handler finish to destroy");
}

int ObVecIndexAsyncTaskHandler::push_task(rust::Box<vector_engine::VectorAsyncTaskLease> lease)
{
  int ret = OB_SUCCESS;
  auto *ctx = reinterpret_cast<ObVecIndexAsyncTaskCtx *>(lease->task());
  ObVecIndexIAsyncTask *work = nullptr;
  ObHybridVectorRefreshTask *hybrid = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(ctx)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (ctx->task_status_.status_ != OB_VECTOR_ASYNC_TASK_PREPARE) {
    // Only prepare-state tasks can enter the worker queue.
  } else {
    const auto type = ctx->task_status_.task_type_;
    switch (type) {
      case OB_VECTOR_ASYNC_INDEX_OPTINAL:
        work = OB_NEW(ObVecIndexAsyncTask, "VecIdxWork");
        break;
      case OB_VECTOR_ASYNC_HYBRID_VECTOR_EMBEDDING:
        hybrid = OB_NEW(ObHybridVectorRefreshTask, "VecIdxWork");
        work = hybrid;
        break;
      case OB_VECTOR_ASYNC_INDEX_IVF_LOAD:
      case OB_VECTOR_ASYNC_INDEX_IVF_CLEAN:
        work = OB_NEW(ObIvfAsyncTask, "VecIdxWork");
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(work)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(work->init(type, std::move(lease)))) {
    } else if (OB_FAIL(common::ObSimpleThreadPool::push(work))) {
    } else if (hybrid == nullptr ||
               hybrid->current_status() == ObHybridVectorRefreshTaskStatus::TASK_PREPARE ||
               hybrid->current_status() == ObHybridVectorRefreshTaskStatus::TASK_FINISH) {
      // The submitter holds the context lock until this publication completes.
      if (hybrid != nullptr) {
        hybrid->reset_status();
      }
      update_processing_task_count(true);
    }
    if (OB_FAIL(ret) && OB_NOT_NULL(work)) {
      work->~ObVecIndexIAsyncTask();
      ob_free(work);
    }
  }
  return ret;
}

void ObVecIndexAsyncTaskHandler::handle(void *task)
{
  int ret = OB_SUCCESS;
  ObVecIndexIAsyncTask *async_task = nullptr;
  bool is_cancel = false;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(task)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    async_task = static_cast<ObVecIndexIAsyncTask *>(task);
    ObPluginVectorIndexService *vector_index_service = ::oceanbase::share::server_service<::oceanbase::share::ObPluginVectorIndexService>();
    if (async_task->get_task_type() == ObVecIndexAsyncTaskType::OB_VECTOR_ASYNC_INDEX_OPTINAL 
    || async_task->get_task_type() == ObVecIndexAsyncTaskType::OB_VECTOR_ASYNC_HYBRID_VECTOR_EMBEDDING
    || async_task->get_task_type() == ObVecIndexAsyncTaskType::OB_VECTOR_ASYNC_INDEX_IVF_LOAD
    || async_task->get_task_type() == ObVecIndexAsyncTaskType::OB_VECTOR_ASYNC_INDEX_IVF_CLEAN) {
      ObVecIndexAsyncTaskCtx *task_ctx = async_task->get_task_ctx();
      if (OB_ISNULL(task_ctx)) {
        ret = OB_ERR_UNEXPECTED;
      }
      if (OB_SUCC(ret)) {
        common::ObSpinLockGuard ctx_guard(task_ctx->lock_); // lock ctx
        task_ctx->task_status_.status_ = ObVecIndexAsyncTaskStatus::OB_VECTOR_ASYNC_TASK_RUNNING;
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObVecIndexAsyncTaskUtil::check_task_is_cancel(task_ctx, is_cancel))) {
      } else if (is_cancel || (OB_NOT_NULL(vector_index_service) && vector_index_service->get_vec_async_task_handle().is_stopped())) {
        async_task->check_task_free();
        async_task->get_task_ctx()->task_status_.ret_code_ = OB_CANCELED;
      } else if (OB_FAIL(async_task->do_work())) {
      }
    } else {  // TODO: will support index built later
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (OB_NOT_NULL(async_task) 
      && (async_task->get_task_type() != ObVecIndexAsyncTaskType::OB_VECTOR_ASYNC_HYBRID_VECTOR_EMBEDDING || async_task->all_finished())) {
    update_processing_task_count(false);
  }
  if (OB_NOT_NULL(async_task)) {
    async_task->~ObVecIndexIAsyncTask();
    ob_free(async_task);
  }
}

void ObVecIndexAsyncTaskHandler::handle_drop(void *task)
{
  auto *work = static_cast<ObVecIndexIAsyncTask *>(task);
  if (OB_NOT_NULL(work)) {
    update_processing_task_count(false);
    work->~ObVecIndexIAsyncTask();
    ob_free(work);
  }
}

void ObVecIndexAsyncTaskHandler::update_processing_task_count(const bool is_inc)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexService *vector_index_service = ::oceanbase::share::server_service<::oceanbase::share::ObPluginVectorIndexService>();
  ObPluginVectorIndexMgr *vec_idx_mgr = nullptr;
  if (OB_ISNULL(vector_index_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (is_inc) {
    vec_idx_mgr = &vector_index_service->get_index_mgr();
    vec_idx_mgr->get_async_task_opt().inc_processing_task_cnt();
  } else {
    vec_idx_mgr = &vector_index_service->get_index_mgr();
    vec_idx_mgr->get_async_task_opt().dec_processing_task_cnt();
  }
}

/**************************** ObVecIndexIAsyncTask ******************************/
int ObVecIndexIAsyncTask::init(
  const int task_type,
  rust::Box<vector_engine::VectorAsyncTaskLease> lease)
{
  int ret = OB_SUCCESS;
  auto *ctx = reinterpret_cast<ObVecIndexAsyncTaskCtx *>(lease->task());
  ObPluginVectorIndexService *vector_index_service = ::oceanbase::share::server_service<::oceanbase::share::ObPluginVectorIndexService>();
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(vector_index_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(vec_idx_mgr_ = &vector_index_service->get_index_mgr())) {
  } else if (OB_ISNULL(ctx)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    lease_.emplace(std::move(lease));
    ctx_ = ctx;
    task_type_ = task_type;
    is_inited_ = true;
  }
  return ret;
}

int ObVecIndexATaskUpdIterator::init() {
  int ret = OB_SUCCESS;
  if (OB_FAIL(old_row_.init())) {
  } else if (OB_FAIL(new_row_.init())) {
  }
  return ret;
}

int ObVecIndexATaskUpdIterator::add_row(blocksstable::ObDatumRow &old_datum_row, blocksstable::ObDatumRow &new_datum_row) {
  int ret = OB_SUCCESS;
  if (OB_FAIL(old_row_.add_row(old_datum_row))) {
  } else if (OB_FAIL(new_row_.add_row(new_datum_row))) {
  }
  return ret;
}

int ObVecIndexATaskUpdIterator::get_next_row(blocksstable::ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  if (!got_old_row_) {
    got_old_row_ = true;
    if (OB_FAIL(old_row_.get_next_row(row))) {
      if (OB_ITER_END != ret) {
      }
    }
  } else {
    got_old_row_ = false;
    if (OB_FAIL(new_row_.get_next_row(row))) {
      if (OB_ITER_END != ret) {
      }
    }
  }
  return ret;
}

/**************************** ObVecIndexAsyncTask ******************************/
int ObVecIndexAsyncTask::do_work()
{
  int ret = OB_SUCCESS;
  bool task_started = false;
  ObPluginVectorIndexAdapterGuard adpt_guard;
  ObPluginVectorIndexService *vector_index_service = ::oceanbase::share::server_service<::oceanbase::share::ObPluginVectorIndexService>();
  ObPluginVectorIndexAdaptor *new_adapter = nullptr;
  LOG_INFO("start do_work", K(ret), K(ctx_->task_status_));
  void *adpt_buff = nullptr;
  DEBUG_SYNC(HANDLE_VECTOR_INDEX_ASYNC_TASK);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(ctx_) || OB_ISNULL(vector_index_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(vec_idx_mgr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(vec_idx_mgr_->get_adapter_inst_guard(ctx_->task_status_.tablet_id_, adpt_guard))) {
    if (OB_HASH_NOT_EXIST == ret) {
      // An adapter can be reloaded, but a replacement index has a different table ID.
      ObSchemaGetterGuard guard;
      const schema::ObSimpleTableSchemaV2 *index_schema = nullptr;
      if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
      } else if (OB_FAIL(guard.get_simple_table_schema(ctx_->task_status_.table_id_, index_schema))) {
      } else if (OB_ISNULL(index_schema) || index_schema->is_in_recyclebin()) {
        ret = OB_TABLE_NOT_EXIST;
      } else {
        ret = OB_EAGAIN;
      }
    } else {
    }
  } else if (OB_ISNULL(adpt_guard.get_adatper())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(task_started = true)) {
  } else if (adpt_guard.get_adatper()->has_doing_vector_index_task()) {
    ret = OB_EAGAIN;
    LOG_INFO("there is other vector index task running", K(ret), KP(adpt_guard.get_adatper()));
  } else if (!adpt_guard.get_adatper()->is_complete()) {
    ret = OB_EAGAIN;
    LOG_INFO("adapter not complete, need wait", K(ret), KP(adpt_guard.get_adatper()));
  } else if (!check_task_satisfied_memory_limited(*adpt_guard.get_adatper())) {
    ret = OB_EAGAIN; // will retry
    LOG_INFO("skip async task due to the vector memory limit", KR(ret), KPC(ctx_));
  } else if (FALSE_IT(set_old_adapter(adpt_guard.get_adatper()))) {
  } else {
    adpt_buff = vector_index_service->get_allocator().alloc(sizeof(ObPluginVectorIndexAdaptor));
    if (OB_ISNULL(adpt_buff)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      new_adapter = new(adpt_buff)ObPluginVectorIndexAdaptor(&vector_index_service->get_allocator(), vec_idx_mgr_->get_memory_context());
      new_adapter->set_create_type(adpt_guard.get_adatper()->get_create_type());
      if (OB_FAIL(new_adapter->copy_meta_info(*adpt_guard.get_adatper()))) {
      } else if (OB_FAIL(new_adapter->init(vec_idx_mgr_->get_memory_context(), vec_idx_mgr_->get_all_vsag_use_mem()))) {
      } else if (OB_FAIL(new_adapter->set_index_identity(adpt_guard.get_adatper()->get_index_identity()))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(optimize_vector_index(*new_adapter))) {
  }
  if (task_started) {
    adpt_guard.get_adatper()->vector_index_task_finish();
  }
  if (OB_FAIL(ret) && OB_NOT_NULL(new_adapter)) {
    LOG_INFO("release new adapter memory in failure", K(ret));
    new_adapter->~ObPluginVectorIndexAdaptor();
    vector_index_service->get_allocator().free(adpt_buff);
    adpt_buff = nullptr;
    new_adapter = nullptr;
  }

  if (OB_NOT_NULL(ctx_)) {
    common::ObSpinLockGuard ctx_guard(ctx_->lock_);
    ctx_->task_status_.ret_code_ = ret;
  }
  LOG_INFO("end do_work", K(ret), K(ctx_->task_status_));
  return ret;
}

bool ObVecIndexAsyncTask::check_task_satisfied_memory_limited(ObPluginVectorIndexAdaptor &adaptor)
{
  int ret = OB_SUCCESS;
  bool available = false;
  int64_t held_bytes = 0;
  int64_t estimated_bytes = 0;
  int64_t limit_bytes = 0;
  const uint64_t snapshot_table_id = adaptor.get_snapshot_table_id();

  if (snapshot_table_id != OB_INVALID_ID) {
    ObSchemaGetterGuard schema_guard;
    const ObTableSchema *index_schema = nullptr;
    int64_t incremental_rows = 0;
    int64_t snapshot_rows = 0;
    if (OB_FAIL(adaptor.get_inc_index_row_cnt(incremental_rows))) {
    } else if (OB_FAIL(adaptor.get_snap_index_row_cnt(snapshot_rows))) {
    } else if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(snapshot_table_id, index_schema))) {
    } else if (OB_ISNULL(index_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      SERVER_MODULE_SCOPE {
        auto *service = server_service<ObPluginVectorIndexService>();
        auto *shared_mem = server_service<ObSharedMemAllocMgr>();
        if (OB_ISNULL(service) || OB_ISNULL(shared_mem)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          held_bytes = shared_mem->vector_allocator().hold();
          if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(limit_bytes))) {
          } else if (OB_FAIL(ObVectorIndexUtil::estimate_vector_memory_used(
              schema_guard, *index_schema, incremental_rows + snapshot_rows, estimated_bytes))) {
          } else {
            available = true;
          }
        }
      }
    }
  }

  const bool allowed = table_access::vector_task_memory_allows(
      available, held_bytes, estimated_bytes, limit_bytes);
  if (!allowed || OB_FAIL(ret)) {
    LOG_INFO("vector task memory admission", KR(ret), K(allowed), K(snapshot_table_id),
             K(held_bytes), K(estimated_bytes), K(limit_bytes));
  }
  return allowed;
}

int ObVecIndexAsyncTask::process_data_for_index(
    ObPluginVectorIndexAdaptor &adaptor, const transaction::ObTxReadSnapshot *snapshot)
{
  int ret = OB_SUCCESS;
  int64_t dim = 0;
  float *vectors = nullptr;
  int64_t *vids = nullptr;
  int extra_column_count = 0;
  ObVecExtraInfoObj *out_extra_obj = nullptr;
  ObVidBound vid_bound;
  schema::ObTableParam vid_table_param(allocator_);
  schema::ObTableParam data_table_param(allocator_);
  //  hnsw:    [rowkey(extra_colun)]  [vid]              rowkey_vid_table.
  common::ObNewRowIterator *vid_id_iter = nullptr;
  //  hnsw:    [vector]  [rowkey(extra_colun)]           data_table.
  //  hybrid:  [vid]                  [vector]           embedded_table.
  common::ObNewRowIterator *data_iter = nullptr;
  ObAccessService *tsc_service = ::oceanbase::share::server_service<::oceanbase::storage::ObAccessService>();
  const uint32_t VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD = 10000;
  // (dim: 128 + vals: 128) * 4 = 1024
  const uint32_t VEC_INDEX_IPIVF_BUILD_COUNT_THRESHOLD = 10000 * 1024;
  uint32_t current_count = 0;
  int64_t loop_cnt = 0; // check task is cancel
  uint32_t *sparse_byte_lens = nullptr;
  const uint64_t timeout_us = ObTimeUtility::current_time() + ObInsertLobColumnHelper::LOB_TX_TIMEOUT;
  const bool is_hybrid_index = adaptor.is_hybrid_index();
  const schema::ObIndexType vid_table_type = INDEX_TYPE_VEC_ROWKEY_VID_LOCAL;
  const schema::ObIndexType data_table_type = is_hybrid_index? INDEX_TYPE_HYBRID_INDEX_EMBEDDED_LOCAL : INDEX_TYPE_IS_NOT;
  SMART_VARS_2((storage::ObTableScanParam, vid_id_scan_param),
               (storage::ObTableScanParam, data_scan_param)) {
    if (OB_FAIL(adaptor.get_dim(dim))) {
    } else if (adaptor.is_sparse_vector_index_type()) {
      if (OB_ISNULL(sparse_byte_lens = static_cast<uint32_t *>(allocator_.alloc(sizeof(uint32_t) * VEC_INDEX_IPIVF_BUILD_COUNT_THRESHOLD)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(vectors = static_cast<float *>(allocator_.alloc(sizeof(char) * VEC_INDEX_IPIVF_BUILD_COUNT_THRESHOLD)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      }
    } else if (OB_ISNULL(vectors = static_cast<float *>(allocator_.alloc(sizeof(float) * dim * VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } 
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(vids = static_cast<int64_t *>(allocator_.alloc(sizeof(int64_t) * VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (!is_hybrid_index && adaptor.get_is_need_vid() && OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adaptor,
                                  ctx_->task_status_.target_scn_,
                                  vid_table_type,
                                  allocator_,
                                  allocator_,
                                  vid_id_scan_param,
                                  vid_table_param,
                                  vid_id_iter, nullptr, false, false, nullptr, snapshot))) {
    } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adaptor,
                                        ctx_->task_status_.target_scn_,
                                        data_table_type,
                                        allocator_,
                                        allocator_,
                                        data_scan_param,
                                        data_table_param,
                                        data_iter,
                                        nullptr,
                                        is_hybrid_index, false, nullptr, snapshot))) {
    } else if (OB_FAIL(ObPluginVectorIndexUtils::get_extra_column_count(adaptor, extra_column_count))) {
    } else if (extra_column_count > 0) {
      char *buf = nullptr;
      if (OB_ISNULL(buf = static_cast<char *>(allocator_.alloc(sizeof(ObVecExtraInfoObj) * extra_column_count * VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FALSE_IT(out_extra_obj = new (buf) ObVecExtraInfoObj[extra_column_count * VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD])) {
      }
    }

    if (OB_FAIL(ret)) {
    } else {
      ObTableScanIterator *vid_scan_iter = nullptr;
      ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(data_iter);
      int32_t data_table_rowkey_count = is_hybrid_index? data_table_param.get_output_projector().count() - 2: vid_table_param.get_output_projector().count() - 1;
      int64_t current_incr_count = 0;
      int64_t current_snapshot_count = 0;
      if (adaptor.get_is_need_vid()) {
        vid_scan_iter = static_cast<ObTableScanIterator *>(vid_id_iter);
      } else {
        data_table_rowkey_count = 1;  // pk_increrment
      }
      int32_t vid_column_pos = is_hybrid_index && !adaptor.get_is_need_vid()? 0: data_table_rowkey_count;
      if (OB_ISNULL(table_scan_iter)) {
        ret = OB_ERR_UNEXPECTED;
      }
      char *curr_vector_ptr = (char *)vectors;
      uint32_t curr_total_length = 0;
      while (OB_SUCC(ret)) {
        blocksstable::ObDatumRow *datum_vid = nullptr;
        blocksstable::ObDatumRow *datum_row = nullptr;
        blocksstable::ObDatumRow *vid_datum = nullptr;
        if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
          if (OB_ITER_END != ret) {
          }
        } else if (OB_ISNULL(datum_row) || !datum_row->is_valid()) {
          ret = OB_ERR_UNEXPECTED;
        } else if (datum_row->get_column_count() < extra_column_count + 1) {
          ret = OB_ERR_UNEXPECTED;
        } else if (is_hybrid_index || !adaptor.get_is_need_vid()) {
        } else if (OB_ISNULL(vid_scan_iter)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(vid_scan_iter->get_next_row(datum_vid))) {
          if (OB_ITER_END != ret) {
          } else {
            ret = OB_ERR_UNEXPECTED;
            LOG_ERROR("data table row count mismatched", K(ret));
          }
        } else if (OB_ISNULL(datum_vid) || !datum_vid->is_valid()) {
          ret = OB_ERR_UNEXPECTED;
        } else if (datum_vid->get_column_count() != data_table_rowkey_count + 1) {
          ret = OB_ERR_UNEXPECTED;
        }
        vid_datum = is_hybrid_index || !adaptor.get_is_need_vid()? datum_row: datum_vid;
        if (OB_FAIL(ret)) {
        } else {
          //  hnsw:    [vector]                  [rowkey(extra_column)]
          //  hybrid:  [rowkey(extra_column)]    [vid]                    [vector]
          //  hybrid without vid_rowkey_tbl:  [pk(vid)] [vector]
          if (extra_column_count > 0) {
            const ObIArray<int32_t> &out_idxs = data_table_param.get_output_projector();
            const ObIArray<share::schema::ObColumnParam *> *out_col_param =
                data_scan_param.table_param_->get_read_info().get_columns();
            const int extra_column_offset = is_hybrid_index? 0: 1;
            if (OB_ISNULL(out_col_param) || out_idxs.count() < extra_column_count + extra_column_offset) {
              ret = OB_ERR_UNEXPECTED;
            }
            for (int i = 0; OB_SUCC(ret) && i < extra_column_count; ++i) {
              ObObj tmp_obj;
              if (out_idxs.at(i + extra_column_offset) >= out_col_param->count()) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                ObObjMeta meta_type = out_col_param->at(out_idxs.at(i + extra_column_offset))->get_meta_type();
                const ObDatum &extra_datum = datum_row->storage_datums_[i + extra_column_offset];
                if (OB_FALSE_IT(out_extra_obj[current_count * extra_column_count + i].reset())) {
                } else if (OB_FAIL(out_extra_obj[current_count * extra_column_count + i].from_datum(
                               extra_datum, meta_type, &allocator_))) {
                }
              }
            }
          }
          ObString vector_str;
          float *vector_ptr = nullptr;
          const int64_t vec_col_idx = 0;  // ObPluginVectorIndexUtils::read_local_tablet get from INDEX_TYPE_IS_NOT output vector column first
          blocksstable::ObDatumRow *vector_row = datum_row;
          int32_t vector_column_pos = is_hybrid_index? data_table_rowkey_count + 1: vec_col_idx;
          if (is_hybrid_index && !adaptor.get_is_need_vid()) {
            //  hybrid without vid_rowkey_tbl:  [pk(vid)] [part_key] [vector]
            vector_column_pos = vector_row->get_column_count() - 1;
          }
          if (OB_FAIL(ret)) {
          } else if (vector_row->storage_datums_[vector_column_pos].is_null() || vector_row->storage_datums_[vector_column_pos].is_nop()) { // skip null row
          } else if (FALSE_IT(vector_str = vector_row->storage_datums_[vector_column_pos].get_string())) {
          } else if (vector_str.length() == 0) {  // skip null row
          } else if (!adaptor.is_sparse_vector_index_type() && vector_str.length() != dim * sizeof(float)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_ISNULL(vector_ptr = reinterpret_cast<float *>(vector_str.ptr()))) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            if (adaptor.is_sparse_vector_index_type()) {
              curr_total_length += vector_str.length();
              if(curr_total_length <= VEC_INDEX_IPIVF_BUILD_COUNT_THRESHOLD) {
                sparse_byte_lens[current_count] = vector_str.length();
                MEMCPY(curr_vector_ptr, vector_str.ptr(), vector_str.length());
                curr_vector_ptr += vector_str.length();
              }
            } else {
              for (int j = 0; OB_SUCC(ret) && j < dim; j++) {
                vectors[current_count * dim + j] = vector_ptr[j];
              }
            }
            vids[current_count] = vid_datum->storage_datums_[vid_column_pos].get_int();
            vid_bound.set_vid(vid_datum->storage_datums_[vid_column_pos].get_int());
            current_count += 1;
            if (adaptor.is_sparse_vector_index_type()) {
              if (curr_total_length >= VEC_INDEX_IPIVF_BUILD_COUNT_THRESHOLD
                  || current_count >= VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD) {
                if (OB_FAIL(adaptor.add_snap_index(
                        vectors, vids, out_extra_obj, extra_column_count, current_count, sparse_byte_lens))) {
                } else {
                  current_count = 0;
                  curr_vector_ptr = (char *)vectors;
                  curr_total_length = 0;
                  // copy next data
                  sparse_byte_lens[current_count] = vector_str.length();
                  MEMCPY(curr_vector_ptr, vector_str.ptr(), vector_str.length());
                  curr_vector_ptr += vector_str.length();
                }
              }
            } else {
              if (current_count >= VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD) {
                if (OB_FAIL(adaptor.add_snap_index(vectors, vids, out_extra_obj, extra_column_count, current_count))) {
                } else {
                  current_count = 0;
                }
              }
            }
          }
        }
        DEBUG_SYNC(CANCEL_VEC_TASK_ADD_SNAP_INDEX);
        CHECK_TASK_CANCELLED_IN_PROCESS(ret, loop_cnt, ctx_);
      }
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
      }
    }
  }

  if (OB_NOT_NULL(tsc_service)) {
    int tmp_ret = OB_SUCCESS;
    if (OB_NOT_NULL(vid_id_iter)) {
      tmp_ret = tsc_service->revert_scan_iter(vid_id_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
    vid_id_iter = nullptr;
    if (OB_NOT_NULL(data_iter)) {
      tmp_ret = tsc_service->revert_scan_iter(data_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
    data_iter = nullptr;
  }
  if (OB_SUCC(ret) && current_count > 0) {
    if (adaptor.is_sparse_vector_index_type()) {
      if (OB_FAIL(adaptor.add_snap_index(vectors, vids, out_extra_obj, extra_column_count, current_count, sparse_byte_lens))) {
      }
    } else {
      if (OB_FAIL(adaptor.add_snap_index(vectors, vids, out_extra_obj, extra_column_count, current_count))) {
      }
    }
  }
  return ret;
}

int ObVecIndexAsyncTask::optimize_vector_index(ObPluginVectorIndexAdaptor &adaptor)
{
  int ret = OB_SUCCESS;
  transaction::ObTxReadSnapshot snapshot;
  const int64_t timeout_us = ObTimeUtility::current_time() + ObInsertLobColumnHelper::LOB_TX_TIMEOUT;
  std::unique_ptr<data_plane::ILocalTransaction> local_tx;
  data_plane::ILocalWritableTransaction *writable = nullptr;
  data_plane::ILocalStatementWriter *writer = nullptr;
  transaction::ObTxParam param;
  param.access_mode_ = transaction::ObTxAccessMode::RW;
  param.isolation_ = transaction::ObTxIsolationLevel::RC;
  param.timeout_us_ = ObInsertLobColumnHelper::LOB_TX_TIMEOUT;
  if (OB_FAIL(data_plane::begin_local_transaction(param, false, timeout_us, 0, local_tx))) {
  } else if (!local_tx) {
    ret = OB_NOT_MASTER;
  } else if (OB_ISNULL(writable = local_tx->writable())) {
    ret = OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
  } else if (OB_FAIL(writable->begin_write_statement(snapshot, writer))) {
  }
  if (OB_FAIL(ret)) {
  } else if (FALSE_IT(ctx_->task_status_.target_scn_ = snapshot.version())) {
  } else if (OB_FAIL(process_data_for_index(adaptor, &snapshot))) {
  } else if (OB_FAIL(refresh_snapshot_index_data(adaptor, snapshot, timeout_us, *writer))) {
  } else if (OB_FAIL(adaptor.renew_single_snap_index(adaptor.get_snap_index_type() == VIAT_HNSW_BQ))) {
  } else if (OB_FAIL(adaptor.init_vbitmap_scn_after_snapshot_build(snapshot.version()))) {
  }
  /* Warning!!!
  * In the process of loading data for a query, the query_lock is acquired first, followed by the adapter_map_lock.
  * Therefore, the order of these two locks must not be reversed;
  * otherwise, a deadlock could occur between the query and asynchronous tasks. */
  RWLock::WLockGuard query_lock_guard(old_adapter_->get_query_lock()); // lock for query before end trans
  RWLock::WLockGuard lock_guard(vec_idx_mgr_->get_adapter_map_lock());
  int tmp_ret = OB_SUCCESS;
  if (local_tx) {
    if (OB_SUCC(ret)) {
      ret = writable->finish_write_statement(false);
    }
    tmp_ret = local_tx->finish(ret != OB_SUCCESS);
    if (OB_SUCC(ret)) {
      ret = tmp_ret;
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(vec_idx_mgr_->replace_old_adapter(&adaptor))) {
  }

  return ret;
}

int write_vector_tablet_rows(
    data_plane::ILocalStatementWriter &tx,
    const data_plane::LocalWriteMode mode,
    const ObTabletID &tablet,
    const ObTableSchema &schema,
    const ObIArray<uint64_t> &column_ids,
    const transaction::ObTxReadSnapshot &snapshot,
    const int64_t deadline,
    blocksstable::ObDatumRowIterator &input,
    const ObIArray<uint64_t> *updated_column_ids)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColDesc, 8> stored_columns;
  ObSEArray<ObColDesc, 8> columns;
  ObSEArray<int64_t, 8> projection;
  const auto key_count = schema.get_rowkey_column_num();
  if (OB_FAIL(schema.get_store_column_ids(stored_columns))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < stored_columns.count(); ++i) {
    const auto &column = stored_columns.at(i);
    int64_t from = 0;
    while (from < column_ids.count() && column_ids.at(from) != column.col_id_) {
      ++from;
    }
    if (from < column_ids.count()) {
      if (OB_FAIL(columns.push_back(column))) {
      } else if (OB_FAIL(projection.push_back(from))) {
      }
    } else if (i < key_count || mode != data_plane::LocalWriteMode::DELETE) {
      ret = OB_INVALID_ARGUMENT;
    }
  }

  constexpr int64_t BATCH_ROWS = 32;
  ObArenaAllocator arena(ObMemAttr("VecTxRows"));
  blocksstable::ObDatumRow rows[BATCH_ROWS];
  blocksstable::ObDatumRow old_rows[BATCH_ROWS];
  const bool update = mode == data_plane::LocalWriteMode::UPDATE;
  auto write_schema = data_plane::LocalWriteSchema::from(schema);
  write_schema.updated_column_ids = updated_column_ids;
  const auto project = [&](const blocksstable::ObDatumRow *source, blocksstable::ObDatumRow &row) {
    int ret = OB_SUCCESS;
    if (OB_ISNULL(source) || source->get_column_count() != column_ids.count()) {
      ret = OB_INVALID_DATA;
    } else if (!row.is_valid() && OB_FAIL(row.init(arena, columns.count()))) {
    } else {
      for (int64_t i = 0; i < projection.count(); ++i) {
        const auto &datum = source->storage_datums_[projection.at(i)];
        if (datum.is_nop() && i >= key_count && mode == data_plane::LocalWriteMode::INSERT) {
          row.storage_datums_[i].set_null();
        } else {
          row.storage_datums_[i] = datum;
        }
      }
    }
    return ret;
  };
  int64_t count = 0;
  bool have_input = true;
  while (OB_SUCC(ret) && have_input) {
    blocksstable::ObDatumRow *source = nullptr;
    if (OB_FAIL(input.get_next_row(source))) {
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
        have_input = false;
      }
    } else {
      if (update) {
        if (OB_FAIL(project(source, old_rows[count]))) {
        } else if (OB_FAIL(input.get_next_row(source)) && ret == OB_ITER_END) {
          ret = OB_INVALID_DATA;
        }
      }
      if (OB_SUCC(ret) && OB_SUCCESS == (ret = project(source, rows[count]))) {
        ++count;
      }
    }
    if (OB_SUCC(ret) && count > 0 && (count == BATCH_ROWS || !have_input)) {
      ret = tx.write_rows(mode, tablet, write_schema, snapshot, deadline,
                          columns, key_count, rows, count, update ? old_rows : nullptr);
      count = 0;
    }
  }
  return ret;
}

int ObVecIndexAsyncTask::refresh_snapshot_index_data(
    ObPluginVectorIndexAdaptor &adaptor, const transaction::ObTxReadSnapshot &snapshot,
    const int64_t timeout_us, data_plane::ILocalStatementWriter &local_tx)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *data_table_schema;
  const ObTableSchema *snapshot_table_schema;
  int64_t lob_inrow_threshold;
  ObAccessService *oas = ::oceanbase::share::server_service<::oceanbase::storage::ObAccessService>();
  ObSEArray<uint64_t, 4> all_column_ids;
  ObSEArray<uint64_t, 4> dml_column_ids;
  storage::ObValueRowIterator row_iter;
  storage::ObValueRowIterator delete_row_iter;
  common::ObNewRowIterator *snap_data_iter = nullptr;
  int64_t vector_key_col_idx = -1;
  int64_t vector_data_col_idx = -1;
  int64_t vector_vid_col_idx = -1;
  int64_t vector_col_idx = -1;
  int64_t pk_increment_col_idx = -1;
  ObSEArray<int64_t, 4> extra_column_idxs;
  const int64_t snapshot_column_count = 4;
  int64_t loop_cnt = 0;
  if OB_FAIL(ret) {
  } else {
    HEAP_VARS_2((storage::ObTableScanParam, snap_scan_param), (schema::ObTableParam, snap_table_param, allocator_)) {
      if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_table_schema( adaptor.get_snapshot_table_id(), snapshot_table_schema))) {
      } else if (OB_FAIL(schema_guard.get_table_schema( adaptor.get_data_table_id(), data_table_schema))) {
      } else if (OB_ISNULL(snapshot_table_schema) || snapshot_table_schema->is_in_recyclebin() || OB_ISNULL(data_table_schema) || data_table_schema->is_in_recyclebin()) {
        ret = OB_TABLE_NOT_EXIST;
      } else if (FALSE_IT(lob_inrow_threshold = snapshot_table_schema->get_lob_inrow_threshold())) {
      } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adaptor,
                                            ctx_->task_status_.target_scn_,
                                            INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL,
                                            allocator_,
                                            allocator_,
                                            snap_scan_param,
                                            snap_table_param,
                                            snap_data_iter, nullptr, false, false, nullptr,
                                            &snapshot))) {
      } else if (OB_FAIL(snapshot_table_schema->get_all_column_ids(all_column_ids))) {
      } else {
        for (uint64_t i = 0; i < all_column_ids.count() && OB_SUCC(ret); i++) {
          const ObColumnSchemaV2 *column_schema;
          if (OB_FAIL(dml_column_ids.push_back(all_column_ids.at(i)))) {
          } else if (OB_ISNULL(column_schema = data_table_schema->get_column_schema(all_column_ids.at(i)))) {
            ret = OB_ERR_UNEXPECTED;
          } else if (column_schema->is_vec_hnsw_vid_column() ) {
            vector_vid_col_idx = i;
            if (!column_schema->is_nullable()) {
              ObString index_name;
              if (OB_FAIL(snapshot_table_schema->get_index_name(index_name))) {
              } else {
                ret = OB_NOT_SUPPORTED;
                LOG_INFO("vector index created before 4.3.5.2 do not support vector index optimize task, please rebuild vector index.", K(ret), K(index_name));
              }
            }
          } else if (column_schema->is_hidden_pk_column_id(all_column_ids.at(i))) {
            pk_increment_col_idx = i;
          } else if (column_schema->is_vec_hnsw_vector_column()) {
            vector_col_idx = i;
          } else if (column_schema->is_vec_hnsw_key_column()) {
            vector_key_col_idx = i;
          } else if (column_schema->is_vec_hnsw_data_column()) {
            vector_data_col_idx = i;
          } else { // set extra column id
            if (OB_FAIL(extra_column_idxs.push_back(i))) {
            }
          }
        } // end for.

        if (OB_FAIL(ret)) {
        } else if (vector_vid_col_idx == -1 && pk_increment_col_idx == -1) {
          ret = OB_ERR_UNEXPECTED;
        } else if (vector_vid_col_idx == -1 && pk_increment_col_idx != -1) {
          vector_vid_col_idx = pk_increment_col_idx;
        } else if (vector_vid_col_idx != -1 && pk_increment_col_idx != -1) {
          if (OB_FAIL(extra_column_idxs.push_back(pk_increment_col_idx))) {
          }
        }
        if (OB_SUCC(ret)) {
          if (vector_vid_col_idx == -1 || vector_col_idx == -1 || vector_key_col_idx == -1 || vector_data_col_idx == -1) {
            ret = OB_ERR_UNEXPECTED;
          }
        }
      }
      // insert data to snapshot index table.
      ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(snap_data_iter);
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(oas)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(get_old_snapshot_data(snapshot_column_count, vector_key_col_idx,
          vector_data_col_idx, vector_vid_col_idx, vector_col_idx, extra_column_idxs, table_scan_iter, delete_row_iter))) {
      } else if (OB_ISNULL(adaptor.get_snap_data_()) || !adaptor.get_snap_data_()->is_inited()) {  // adaptor created by vector index async task, there won't be access from other threads.
        LOG_INFO("data table is empty, won't create snapshot index");
      } else {
        if (OB_FAIL(row_iter.init())) {
        } else if (OB_FAIL(adaptor.set_snapshot_key_prefix(adaptor.get_snap_tablet_id().id(),
                       snapshot.version().get_val_for_inner_table_field(), OB_VEC_IDX_SNAPSHOT_KEY_LENGTH))) {
        } else if (OB_FAIL(adaptor.check_snap_hnswsq_index())) {
        } else {
          ObOStreamBuf::CbParam param;
          ObArenaAllocator chunk_allocator(ObMemAttr("VecTxLob"));
          int64_t part = 0;
          int64_t buffered = 0;
          const auto type = adaptor.get_snap_index_type();
          const char *algorithm = nullptr;
          switch (type) {
            case VIAT_HNSW: algorithm = "hnsw"; break;
            case VIAT_HGRAPH: algorithm = "hgraph"; break;
            case VIAT_HNSW_SQ: algorithm = "hnsw_sq"; break;
            case VIAT_HNSW_BQ: algorithm = "hnsw_bq"; break;
            case VIAT_IPIVF: algorithm = "ipivf"; break;
            default: break;
          }
          auto flush = [&]() {
            const int status = write_vector_tablet_rows(local_tx, data_plane::LocalWriteMode::INSERT,
                adaptor.get_snap_tablet_id(), *snapshot_table_schema, dml_column_ids,
                snapshot, timeout_us, row_iter);
            buffered = 0;
            row_iter.reset();
            return status == OB_SUCCESS ? row_iter.init() : status;
          };
          ObOStreamBuf::Callback cb = [&](const char *data, int64_t length, ObOStreamBuf::CbParam &) {
            int ret = OB_SUCCESS;
            char key[OB_VEC_IDX_SNAPSHOT_KEY_LENGTH];
            int64_t key_length = 0;
            ObString bytes(length, data);
            ObString lob;
            blocksstable::ObDatumRow row;
            chunk_allocator.reuse();
            if (OB_FAIL(databuff_printf(key, sizeof(key), key_length, "%" PRIu64 "_%" PRIu64 "_%s_data_part%020" PRId64,
                                        adaptor.get_snap_tablet_id().id(),
                                        snapshot.version().get_val_for_inner_table_field(), algorithm, part++))) {
            } else if (OB_FAIL(ObLobManager::fill_lob_header(chunk_allocator, bytes, lob))) {
            } else if (OB_FAIL(row.init(chunk_allocator, dml_column_ids.count()))) {
            } else {
              for (int64_t i = 0; i < dml_column_ids.count(); ++i) {
                row.storage_datums_[i].set_null();
              }
              row.storage_datums_[vector_key_col_idx].set_string(key, key_length);
              row.storage_datums_[vector_data_col_idx].set_string(lob);
              row.storage_datums_[vector_data_col_idx].set_has_lob_header();
              if (OB_FAIL(row_iter.add_row(row))) {
              } else if (++buffered == 32) {
                ret = flush();
              }
            }
            CHECK_TASK_CANCELLED_IN_PROCESS(ret, loop_cnt, ctx_);
            return ret;
          };
          const int64_t capacity = MIN(MAX(lob_inrow_threshold, OB_DEFAULT_LOB_INROW_THRESHOLD),
                                       OB_MAX_LOB_INROW_THRESHOLD_FOR_VEC_ASYNC_INDEX) - sizeof(ObLobCommon);
          if (algorithm == nullptr) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(adaptor.serialize(&allocator_, param, cb, capacity))) {
          } else if (buffered != 0) {
            ret = flush();
          }
        }
      }
    } // heap var.
  }

  if (OB_SUCC(ret)) {
    ret = write_vector_tablet_rows(local_tx, data_plane::LocalWriteMode::DELETE,
        adaptor.get_snap_tablet_id(), *snapshot_table_schema, dml_column_ids, snapshot,
        timeout_us, delete_row_iter);
  }
  delete_row_iter.reset();
  if (OB_NOT_NULL(oas)) {
    int tmp_ret = OB_SUCCESS;
    if (OB_NOT_NULL(snap_data_iter)) {
      tmp_ret = oas->revert_scan_iter(snap_data_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
    snap_data_iter = nullptr;
  }

  // delete 3, 4 index table data.
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(delete_incr_table_data(adaptor, snapshot, timeout_us, local_tx))) {
  }
  return ret;
}

int ObVecIndexAsyncTask::get_old_snapshot_data(
    const int64_t snapshot_column_count,
    int64_t vector_key_col_idx,
    int64_t vector_data_col_idx,
    int64_t vector_vid_col_idx,
    int64_t vector_col_idx,
    ObSEArray<int64_t, 4> &extra_column_idxs,
    ObTableScanIterator *table_scan_iter,
    storage::ObValueRowIterator &delete_row_iter)
{
  int ret = OB_SUCCESS;
  int64_t loop_cnt = 0;
  if (OB_ISNULL(table_scan_iter)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(delete_row_iter.init())) {
  }
  HEAP_VAR(blocksstable::ObDatumRow, d_row) {
    if (OB_SUCC(ret) && OB_FAIL(d_row.init(snapshot_column_count + extra_column_idxs.count()))) {
    }
    while (OB_SUCC(ret)) {
      blocksstable::ObDatumRow *datum_row = nullptr;
      if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_ISNULL(datum_row) || !datum_row->is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (datum_row->get_column_count() < 2) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObString data = datum_row->storage_datums_[1].get_string();
        ObLobLocatorV2 lob(data, data.length() > 0);
        if (!lob.has_inrow_data()) {
          ret = OB_INVALID_DATA;
        }
        if (OB_SUCC(ret)) {
          d_row.storage_datums_[vector_key_col_idx].set_string(datum_row->storage_datums_[0].get_string());
          d_row.storage_datums_[vector_data_col_idx].set_string(datum_row->storage_datums_[1].get_string());
          d_row.storage_datums_[vector_data_col_idx].set_has_lob_header();
          d_row.storage_datums_[vector_vid_col_idx].set_null();
          d_row.storage_datums_[vector_col_idx].set_null();
          // set extra column default value
          if (extra_column_idxs.count() > 0) {
            for (int64_t i = 0; OB_SUCC(ret) && i < extra_column_idxs.count(); i++) {
              if (extra_column_idxs.at(i) == vector_key_col_idx ||
                  extra_column_idxs.at(i) == vector_data_col_idx ||
                  extra_column_idxs.at(i) == vector_vid_col_idx ||
                  extra_column_idxs.at(i) == vector_col_idx) {
                ret = OB_ERR_UNEXPECTED;
                LOG_WARN("unexpected extra column idx", K(i), K(extra_column_idxs.at(i)),
                  K(vector_key_col_idx), K(vector_data_col_idx), K(vector_vid_col_idx), K(vector_col_idx));
              } else {
                d_row.storage_datums_[extra_column_idxs.at(i)].set_null();
              }
            }
          }
        }
        if (OB_SUCC(ret) && OB_FAIL(delete_row_iter.add_row(d_row))) {
        }
        d_row.reuse();
      }
      CHECK_TASK_CANCELLED_IN_PROCESS(ret, loop_cnt, ctx_);
    } // end while
  }
  if (ret == OB_ITER_END) {
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObVecIndexAsyncTask::delete_tablet_data(
    const ObTabletID &tablet_id,
    const transaction::ObTxReadSnapshot &snapshot,
    const int64_t timeout_us,
    ObTableScanIterator *table_scan_iter,
    ObSEArray<uint64_t, 4> &dml_column_ids,
    const ObTableSchema &table_schema,
    data_plane::ILocalStatementWriter &local_tx,
    bool check_null_chunk)
{
  int ret = OB_SUCCESS;
  int64_t loop_cnt = 0;
  bool delete_unfinish = true;
  storage::ObValueRowIterator row_iter;
  if (OB_ISNULL(table_scan_iter)) {
    ret = OB_ERR_UNEXPECTED;
  }
  while (OB_SUCC(ret) && delete_unfinish) {
    int cur_row_count = 0;
    if (OB_FAIL(row_iter.init())) {
    }
    while (OB_SUCC(ret) && cur_row_count <= BATCH_CNT) {
      blocksstable::ObDatumRow *datum_row = nullptr;
      if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_ISNULL(datum_row) || !datum_row->is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (check_null_chunk &&
                 (!datum_row->storage_datums_[2].is_null() ||
                  datum_row->storage_datums_[1].get_string() !=
                      ObString::make_string(ObVecIndexDMLIterator::VEC_DELTA_INSERT))) {
        // log_table: [vid] [type] [chunk].
        // Keep pending inserts and their delete markers together until refresh
        // consumes them. A NULL chunk on a delete does not mean it was embedded.
      } else if (OB_FAIL(row_iter.add_row(*datum_row))) {
      } else {
        cur_row_count += 1;
      }
      CHECK_TASK_CANCELLED_IN_PROCESS(ret, loop_cnt, ctx_);
    }
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }
    if (OB_FAIL(ret)) {
    } else if (cur_row_count == 0) {
      delete_unfinish = false;
    } else {
      ret = write_vector_tablet_rows(local_tx, data_plane::LocalWriteMode::DELETE,
          tablet_id, table_schema, dml_column_ids, snapshot, timeout_us, row_iter);
    }
    row_iter.reset();
  }
  if (ret == OB_ITER_END) {
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObVecIndexAsyncTask::delete_incr_table_data(
    ObPluginVectorIndexAdaptor &adaptor, const transaction::ObTxReadSnapshot &snapshot,
    const int64_t timeout_us, data_plane::ILocalStatementWriter &local_tx)
{
  int ret = OB_SUCCESS;
  // You can consider using inner SQL to delete data.
  // 1. get 3, 4 index table scan iter.
  // 2. use iter to delete data.
  schema::ObTableParam delta_table_param(allocator_);
  schema::ObTableParam index_table_param(allocator_);
  common::ObNewRowIterator *delta_table_iter = nullptr;
  common::ObNewRowIterator *index_table_iter = nullptr;
  ObSEArray<uint64_t, 4> delta_dml_column_ids;
  ObSEArray<uint64_t, 4> index_dml_column_ids;
  ObAccessService *oas = ::oceanbase::share::server_service<::oceanbase::storage::ObAccessService>();
  const ObTableSchema *delta_table_schema;
  const ObTableSchema *index_table_schema;
  ObSchemaGetterGuard schema_guard;
  SMART_VARS_2((storage::ObTableScanParam, delta_scan_param),
               (storage::ObTableScanParam, index_scan_param)) {
    if (OB_ISNULL(oas)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( adaptor.get_inc_table_id(), delta_table_schema))) {
    } else if (OB_ISNULL(delta_table_schema) || delta_table_schema->is_in_recyclebin()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_table_schema( adaptor.get_vbitmap_table_id(), index_table_schema))) {
    } else if (OB_ISNULL(index_table_schema) || index_table_schema->is_in_recyclebin()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adaptor,
                                  ctx_->task_status_.target_scn_,
                                  INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL,
                                  allocator_,
                                  allocator_,
                                  delta_scan_param,
                                  delta_table_param,
                                  delta_table_iter,
                                  &delta_dml_column_ids,
                                  true, false, nullptr, &snapshot))) {
    } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adaptor,
                                        ctx_->task_status_.target_scn_,
                                        INDEX_TYPE_VEC_INDEX_ID_LOCAL,
                                        allocator_,
                                        allocator_,
                                        index_scan_param,
                                        index_table_param,
                                        index_table_iter,
                                        &index_dml_column_ids,
                                        true, false, nullptr, &snapshot))) {
    } else {
      ObTableScanIterator *delta_scan_iter = static_cast<ObTableScanIterator *>(delta_table_iter);
      ObTableScanIterator *index_scan_iter = static_cast<ObTableScanIterator *>(index_table_iter);
      if (OB_ISNULL(delta_scan_iter) || OB_ISNULL(index_scan_iter)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(delete_tablet_data(adaptor.get_inc_tablet_id(), snapshot, timeout_us,
                                           delta_scan_iter, delta_dml_column_ids,
                                           *delta_table_schema, local_tx, adaptor.is_hybrid_index()))) {
      } else if (OB_FAIL(delete_tablet_data(adaptor.get_vbitmap_tablet_id(), snapshot, timeout_us,
                                           index_scan_iter, index_dml_column_ids,
                                           *index_table_schema, local_tx))) {
      }
    }
  }

  if (OB_NOT_NULL(oas)) {
    int tmp_ret = OB_SUCCESS;
    if (OB_NOT_NULL(delta_table_iter)) {
      tmp_ret = oas->revert_scan_iter(delta_table_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
    delta_table_iter = nullptr;
    if (OB_NOT_NULL(index_table_iter)) {
      tmp_ret = oas->revert_scan_iter(index_table_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
    index_table_iter = nullptr;
  }
  return ret;
}

}
}
