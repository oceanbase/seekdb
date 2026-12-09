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

#define USING_LOG_PREFIX STORAGE

#include <map>
#include <memory>
#include <optional>
#include "data_plane/ddl/ob_direct_insert.h"
#include "data_plane/ddl/ob_direct_load_type.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "query/engine/basic/ob_spill_batch_spool.h"
#include "rust/config.h"
#include "share/ob_batch_selector.h"
#include "share/config/ob_server_config.h"
#include "share/ob_ddl_common.h"
#include "share/ob_debug_sync.h"
#include "storage/ddl/ob_ddl_dag_thread_pool.h"
#include "storage/ddl/ob_ddl_insert_dag.h"
#include "storage/ddl/ob_ddl_tablet_context.h"
#include "storage/ddl/ob_ddl_storage_util.h"
#include "storage/ddl/ob_ddl_direct_load_utils.h"
#include "storage/ddl/ob_tablet_slice_writer.h"
#include "storage/ddl/ob_vector_index_ddl_pipeline.h"
#include "storage/lob/ob_lob_persistent_adaptor.h"
#include "storage/ls/transaction_lob_batch.h"
#include "storage/ls/transaction_row_batch.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "rust/tablet_storage.h"
#include "data_plane/scheduler/ob_dag_scheduler.h"

namespace oceanbase
{
namespace data_plane
{
namespace
{
using namespace common;
namespace tablet_rs = storage::tablet_storage_rs;
namespace tx_rs = transaction::transaction_rs;

int backfill_status(const tablet_rs::Status &status)
{
  using tablet_rs::StorageCode;
  switch (status.storage) {
    case StorageCode::Ok: return OB_SUCCESS;
    case StorageCode::Busy:
    case StorageCode::StaleRoot: return OB_EAGAIN;
    case StorageCode::Limit: return OB_SIZE_OVERFLOW;
    case StorageCode::TimedOut: return OB_TIMEOUT;
    case StorageCode::Transaction:
      switch (status.transaction) {
        case tx_rs::Code::DuplicateKey: return OB_ERR_DUPLICATED_UNIQUE_KEY;
        case tx_rs::Code::TimedOut: return OB_TIMEOUT;
        case tx_rs::Code::SnapshotExpired: return OB_SNAPSHOT_DISCARDED;
        case tx_rs::Code::AdmissionClosed:
        case tx_rs::Code::LocalAppendDisabled: return OB_NOT_MASTER;
        case tx_rs::Code::CommitUnknown: return OB_TRANS_UNKNOWN;
        default: return OB_ERR_UNEXPECTED;
      }
    default: return OB_IO_ERROR;
  }
}

void debug_sync_native_index_backfill(const share::schema::ObIndexType index_type,
    const ObTabletID &tablet)
{
  if (OB_UNLIKELY(config::debug_sync_timeout() > 0)) {
    LOG_INFO("native index backfill write", "index_type", static_cast<int>(index_type),
        "tablet_id", tablet.id());
  }
  switch (index_type) {
    case share::schema::INDEX_TYPE_ROWKEY_DOC_ID_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_ROWKEY_DOC_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_DOC_ID_ROWKEY_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_DOC_ROWKEY_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_FTS_INDEX_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_FTS_INDEX_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_FTS_DOC_WORD_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_FTS_DOC_WORD_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL:
    case share::schema::INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_MULTIVALUE_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_VEC_ROWKEY_VID_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_VECTOR_ROWKEY_VID_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_VECTOR_SNAPSHOT_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_VEC_IVFFLAT_CENTROID_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_VECTOR_CENTROID_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_VEC_IVFFLAT_CID_VECTOR_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_VECTOR_CID_VECTOR_BACKFILL_WRITE);
      break;
    case share::schema::INDEX_TYPE_VEC_IVFFLAT_ROWKEY_CID_LOCAL:
      DEBUG_SYNC(AFTER_NATIVE_VECTOR_ROWKEY_CID_BACKFILL_WRITE);
      break;
    default:
      DEBUG_SYNC(AFTER_NATIVE_INDEX_BACKFILL_WRITE);
      break;
  }
}

class NativeIndexBackfillAdapter final : public ObIDirectInsertWriter
{
public:
  NativeIndexBackfillAdapter(ObIAllocator &allocator, const tablet_rs::BackfillBuildHandle &build,
      const ObIArray<share::schema::ObColDesc> &columns, int64_t keys,
      const ObTabletID &tablet, int64_t slice, share::schema::ObIndexType index_type,
      bool has_lob_key, int64_t lob_inrow_threshold,
      const storage::TransactionRowBatch::InheritedKeys &inherited_keys,
      const ObTabletID &lob_meta, int64_t deadline)
    : allocator_(allocator), build_(build), row_(), count_(0), tablet_(tablet), slice_(slice),
      index_type_(index_type), columns_(columns), keys_(keys),
      batch_(columns, keys, tx_rs::WriteKind::Insert, has_lob_key, lob_inrow_threshold,
             inherited_keys, lob_meta.is_valid())
  {
    if (lob_meta.is_valid()) {
      lobs_ = std::make_unique<storage::TransactionLobBatch>(tablet, lob_meta, lob_inrow_threshold, deadline);
    }
  }

  int init(int64_t count, const ObDirectInsertWriterRequest &request)
  {
    int ret = row_.init(count);
    if (OB_SUCC(ret)) {
      row_.count_ = count;
      if (request.layout_ == DIRECT_INSERT_HEAP_WRITER) {
        if (request.autoinc_column_index_ >= count) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          autoinc_.set_parallel_count(request.parallel_count_);
          autoinc_.set_autoinc_column_idx(request.autoinc_column_index_);
          autoinc_.set_use_idempotent_autoinc(request.idempotent_tablet_autoinc_);
          ret = autoinc_.init_autoinc_interval(tablet_, slice_);
        }
      }
    }
    return ret;
  }

  int append_row(const ObDirectInsertRowView &row) override
  {
    int ret = OB_SUCCESS;
    if (!row.is_valid() || row.datum_count_ != row_.count_) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < row.datum_count_; ++i) {
        if (autoinc_.is_valid() && i == autoinc_.get_autoinc_column_idx()) {
          uint64_t value = 0;
          if (OB_FAIL(next_autoinc(value))) {
          } else {
            row_.storage_datums_[i].reuse();
            row_.storage_datums_[i].set_uint(value);
          }
        } else if (row.datums_[i] == nullptr) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          row_.storage_datums_[i].shallow_copy_from_datum(*row.datums_[i]);
          if (row.lob_headers_ != nullptr && row.lob_headers_[i] && !row.datums_[i]->is_null()) {
            row_.storage_datums_[i].set_has_lob_header();
          }
        }
      }
    }
    const blocksstable::ObDatumRow *prepared = &row_;
    blocksstable::ObDatumRow replacement;
    batch_.reuse();
    if (OB_FAIL(ret)) {
    } else if (lobs_ && OB_FAIL(lobs_->prepare_backfill(columns_, keys_, prepared, replacement,
        [&](const storage::TransactionRowBatch &piece) {
          return backfill_status(piece.append_backfill(build_, lobs_->target().tablet));
        }))) {
    } else if (OB_FAIL(batch_.append(*prepared, nullptr, THIS_WORKER.get_timeout_ts()))) {
    } else if (OB_FAIL(backfill_status(batch_.append_backfill(build_, tablet_.id())))) {
      if (ret == OB_ERR_DUPLICATED_UNIQUE_KEY) {
        LOG_USER_ERROR(OB_ERR_PRIMARY_KEY_DUPLICATE, "", static_cast<int>(sizeof("UNIQUE IDX") - 1), "UNIQUE IDX");
      }
    } else {
      ++count_;
      debug_sync_native_index_backfill(index_type_, tablet_);
    }
    return ret;
  }

  int append_batch(const ObDirectInsertBatchView &) override { return OB_NOT_SUPPORTED; }
  int close() override
  {
    int ret = backfill_status(build_.flush_backfill_rows(tablet_.id()));
    if (OB_SUCC(ret) && autoinc_.is_valid()) {
      ret = sync_autoinc();
    }
    return ret;
  }
  int64_t get_row_count() const override { return count_; }
  const ObTabletID &get_tablet_id() const override { return tablet_; }
  int64_t get_slice_index() const override { return slice_; }

private:
  int sync_autoinc()
  {
    uint64_t last = 0;
    const int ret = autoinc_.get_last_autoinc_val(last);
    return ret == OB_SUCCESS ? storage::ObDDLStorageUtil::set_tablet_autoinc_seq(tablet_, last) : ret;
  }

  int next_autoinc(uint64_t &value)
  {
    int ret = OB_SUCCESS;
    if (autoinc_.remain_count() == 0) {
      if (OB_FAIL(sync_autoinc())) {
      } else {
        slice_ += autoinc_.get_parallel_count();
        ret = autoinc_.init_autoinc_interval(tablet_, slice_);
      }
    }
    return OB_SUCC(ret) ? autoinc_.get_next(value) : ret;
  }

  void destroy_self() override
  {
    ObIAllocator &allocator = allocator_;
    this->~NativeIndexBackfillAdapter();
    allocator.free(this);
  }

  ObIAllocator &allocator_;
  const tablet_rs::BackfillBuildHandle &build_;
  blocksstable::ObDatumRow row_;
  int64_t count_;
  ObTabletID tablet_;
  int64_t slice_;
  share::schema::ObIndexType index_type_;
  storage::ObHeapSliceInfo autoinc_;
  const ObIArray<share::schema::ObColDesc> &columns_;
  int64_t keys_;
  std::unique_ptr<storage::TransactionLobBatch> lobs_;
  storage::TransactionRowBatch batch_;
};

enum DirectInsertWriterImplType
{
  INVALID_WRITER_IMPL = 0,
  HEAP_ROW_WRITER_IMPL,
  HEAP_BATCH_WRITER_IMPL,
  ORDERED_ROW_WRITER_IMPL,
  ORDERED_BATCH_WRITER_IMPL
};

// Adapts a public, non-owning pointer span to the legacy storage writer
// contract without copying or allocating per row/batch.
template <typename T>
class BorrowedIArray final : public common::ObIArray<T>
{
public:
  BorrowedIArray(const T *data, const int64_t count)
    : common::ObIArray<T>(const_cast<T *>(data), count)
  {}

  int push_back(const T &) override { return common::OB_NOT_SUPPORTED; }
  void pop_back() override {}
  int pop_back(T &) override { return common::OB_NOT_SUPPORTED; }
  int remove(int64_t) override { return common::OB_NOT_SUPPORTED; }
  int at(const int64_t idx, T &obj) const override
  {
    int ret = common::OB_SUCCESS;
    if (OB_UNLIKELY(idx < 0 || idx >= this->count_)) {
      ret = common::OB_INVALID_ARGUMENT;
    } else {
      obj = this->data_[idx];
    }
    return ret;
  }
  void reset() override {}
  void reuse() override {}
  void destroy() override {}
  int reserve(int64_t) override { return common::OB_NOT_SUPPORTED; }
  int assign(const common::ObIArray<T> &) override
  {
    return common::OB_NOT_SUPPORTED;
  }
  int prepare_allocate(int64_t) override { return common::OB_NOT_SUPPORTED; }
  void extra_access_check() const override {}
};

void destroy_writer_impl(common::ObIAllocator &allocator,
                         storage::ObISliceWriter *&writer,
                         const DirectInsertWriterImplType type)
{
  if (nullptr != writer) {
    switch (type) {
      case HEAP_ROW_WRITER_IMPL:
        static_cast<storage::ObHeapRsSliceWriter *>(writer)->~ObHeapRsSliceWriter();
        break;
      case HEAP_BATCH_WRITER_IMPL:
        static_cast<storage::ObHeapBatchSliceWriter *>(writer)->~ObHeapBatchSliceWriter();
        break;
      case ORDERED_ROW_WRITER_IMPL:
        static_cast<storage::ObRsSliceWriter *>(writer)->~ObRsSliceWriter();
        break;
      case ORDERED_BATCH_WRITER_IMPL:
        static_cast<storage::ObBatchSliceWriter *>(writer)->~ObBatchSliceWriter();
        break;
      default: {
        const int ret = common::OB_ERR_UNEXPECTED;
        LOG_ERROR("invalid direct insert writer implementation", K(type), KP(writer));
        break;
      }
    }
    allocator.free(writer);
    writer = nullptr;
  }
}

class ObDirectInsertWriterAdapter final : public ObIDirectInsertWriter
{
public:
  ObDirectInsertWriterAdapter(common::ObIAllocator &allocator,
                              storage::ObISliceWriter &writer,
                              const DirectInsertWriterImplType type)
    : allocator_(&allocator), writer_(&writer), type_(type)
  {}

  ~ObDirectInsertWriterAdapter() override
  {
    destroy_writer_impl(*allocator_, writer_, type_);
  }

  int append_row(const ObDirectInsertRowView &row) override
  {
    int ret = common::OB_SUCCESS;
    if (OB_UNLIKELY(!row.is_valid())) {
      ret = common::OB_INVALID_ARGUMENT;
    } else {
      BorrowedIArray<common::ObDatum *> datums(row.datums_, row.datum_count_);
      if (OB_FAIL(writer_->append_current_row(datums))) {
      }
    }
    return ret;
  }

  int append_batch(const ObDirectInsertBatchView &batch) override
  {
    int ret = common::OB_SUCCESS;
    if (OB_UNLIKELY(!batch.is_valid())) {
      ret = common::OB_INVALID_ARGUMENT;
    } else {
      share::ObBatchSelector selector;
      if (ObDirectInsertBatchView::CONTIGUOUS_SELECTION == batch.selection_type_) {
        selector.set_continous_rows(batch.offset_, batch.row_count_);
      } else {
        selector.set_active_array(batch.indices_, batch.row_count_);
      }
      BorrowedIArray<common::ObIVector *> vectors(
          batch.vectors_, batch.vector_count_);
      if (OB_FAIL(writer_->append_current_batch(vectors, selector))) {
      }
    }
    return ret;
  }

  int close() override
  {
    return writer_->close();
  }

  int64_t get_row_count() const override
  {
    return writer_->get_row_count();
  }

  const common::ObTabletID &get_tablet_id() const override
  {
    return writer_->get_tablet_id();
  }

  int64_t get_slice_index() const override
  {
    return writer_->get_slice_idx();
  }

private:
  void destroy_self() override
  {
    common::ObIAllocator *allocator = allocator_;
    this->~ObDirectInsertWriterAdapter();
    allocator->free(this);
  }

private:
  common::ObIAllocator *allocator_;
  storage::ObISliceWriter *writer_;
  DirectInsertWriterImplType type_;
};

class ObDirectInsertSessionImpl final
  : public ObIDirectInsertSession,
    public ObIDirectInsertWriterFactory
{
public:
  enum State
  {
    CREATED = 0,
    RUNNING,
    FINISHED
  };

  explicit ObDirectInsertSessionImpl(common::ObIAllocator &allocator)
    : allocator_(&allocator), dag_(nullptr), thread_pool_(),
      dag_initialized_(false), pool_started_(false), state_(CREATED)
  {}

  ~ObDirectInsertSessionImpl() override
  {
    int ret = finish();
    if (OB_SUCCESS != ret) {
    }
  }

  int start(const ObDirectInsertStartParam &param,
            ObIDirectInsertWorkerContext &worker_context)
  {
    int ret = common::OB_SUCCESS;
    if (OB_UNLIKELY(CREATED != state_)) {
      ret = common::OB_INIT_TWICE;
    } else if (OB_UNLIKELY(!param.is_valid())) {
      ret = common::OB_INVALID_ARGUMENT;
    } else {
      uint64_t tenant_data_version = 0;
      share::ObDDLTaskDataInfo task_data_info;
      storage::ObDDLInsertDagInitParam dag_param;
      bool native = false;
      bool published = false;
      bool train_vectors = false;

      if (OB_FAIL(share::ObDDLUtil::get_data_information(
              *GCTX.sql_proxy_, param.ddl_task_id_, task_data_info))) {
      } else if (OB_FAIL(STORAGE_META_SERVICE.index_backfill_state(
              param.participants_, native, published))) {
      } else if (native && OB_FAIL(start_native(param, task_data_info.snapshot_version_, train_vectors))) {
      } else if (native && !train_vectors) {
        native_offline_rebuild_ = task_data_info.is_offline_index_rebuild_;
        state_ = RUNNING;
        return OB_SUCCESS;
      } else if (FALSE_IT(tenant_data_version = task_data_info.data_format_version_)) {
      } else if (tenant_data_version < storage::DDL_IDEM_DATA_FORMAT_VERSION) {
        ret = common::OB_NOT_SUPPORTED;
      } else {
        dag_param.direct_load_type_ =
            storage::ObDDLDirectLoadUtil::ddl_get_direct_load_type();
        dag_param.ddl_thread_count_ = param.worker_count_;
        dag_param.px_thread_count_ = param.worker_count_;
        dag_param.ddl_task_param_.ddl_task_id_ = param.ddl_task_id_;
        dag_param.ddl_task_param_.execution_id_ = param.execution_id_;
        dag_param.ddl_task_param_.data_format_version_ = tenant_data_version;
        dag_param.ddl_task_param_.snapshot_version_ = task_data_info.snapshot_version_;
        dag_param.ddl_task_param_.target_table_id_ = param.table_id_;
        dag_param.ddl_task_param_.schema_version_ = task_data_info.schema_version_;
        dag_param.ddl_task_param_.is_offline_index_rebuild_ =
            task_data_info.is_offline_index_rebuild_;
        dag_param.native_backfill_ = native ? &**native_build_ : nullptr;
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(dag_param.tablet_ids_.assign(param.participants_))) {
      } else if (OB_FAIL(share::ObDagScheduler::alloc_dag(
                     *allocator_, false /* is_ha_dag */, dag_))) {
      } else if (OB_FAIL(dag_->init(&dag_param, nullptr, true /* add trace id */))) {
      } else if (FALSE_IT(dag_initialized_ = true)) {
      } else {
        const share::schema::ObIndexType index_type =
            dag_->get_ddl_table_schema().table_item_.index_type_;
        if (share::schema::is_vec_delta_buffer_type(index_type)
            || share::schema::is_hybrid_vec_index_log_type(index_type)
            || share::schema::is_vec_index_id_type(index_type)) {
          ret = common::OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(thread_pool_.init(param.worker_count_, dag_, worker_context))) {
        } else if (OB_FAIL(thread_pool_.start())) {
        } else {
          pool_started_ = true;
          dag_->set_start_time();
          state_ = RUNNING;
          FLOG_INFO("started direct insert session", K(param.ddl_task_id_),
              K(param.execution_id_), K(param.table_id_), K(param.worker_count_));
        }
      }
    }
    return ret;
  }

  int finish()
  {
    int ret = common::OB_SUCCESS;
    if (FINISHED != state_) {
      if (nullptr != dag_) {
        if (dag_initialized_) {
          dag_->simply_set_stop();
          if (pool_started_) {
            thread_pool_.stop();
            thread_pool_.wait();
          }
          ret = dag_->get_dag_ret();
        }
        dag_->~ObDDLInsertDag();
        allocator_->free(dag_);
        dag_ = nullptr;
      }
      state_ = FINISHED;
      native_build_.reset();
      FLOG_INFO("finished direct insert session", K(ret));
    }
    return ret;
  }

  bool is_final() const override
  {
    return RUNNING != state_ || (nullptr != dag_ && dag_->is_final_status());
  }

  int prepare_ordered_input() override
  {
    int ret = check_running();
    if (OB_SUCC(ret) && nullptr != dag_ && OB_FAIL(dag_->update_tablet_range_count())) {
    }
    return ret;
  }

  int complete_px_worker() override
  {
    if (native_build_.has_value() && nullptr == dag_) {
      return backfill_status((*native_build_)->backfill_worker_finished());
    }
    int ret = check_running();
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(dag_->set_px_finished())) {
    } else if (OB_FAIL(dag_->process())) {
    }

    if (OB_SUCC(ret)) {
      ret = dag_->get_dag_ret();
      if (OB_SUCC(ret) && native_build_.has_value()) {
        ret = backfill_status((*native_build_)->backfill_worker_finished());
      }
    } else if (nullptr != dag_ && dag_->is_dag_failed()) {
      const int worker_ret = ret;
      ret = dag_->get_dag_ret();
    }
    return ret;
  }

  int resolve_write_policy(const ObDirectInsertPlanFacts &facts,
                           ObDirectInsertWritePolicy &policy) const override
  {
    int ret = check_running();
    if (OB_SUCC(ret) && native_build_.has_value()) {
      policy = ObDirectInsertWritePolicy{};
      policy.vector_generated_id_ = facts.vector_rowkey_vid_;
      policy.idempotent_tablet_autoinc_ = facts.vector_rowkey_vid_ && native_offline_rebuild_;
    } else if (OB_SUCC(ret)) {
      const bool offline_rebuild =
          dag_->get_ddl_task_param().is_offline_index_rebuild_;
      ObDirectInsertWritePolicy staged;
      staged.vector_generated_id_ = facts.vector_rowkey_vid_;
      staged.idempotent_tablet_autoinc_ = facts.regenerate_heap_table_pk_
          || (facts.vector_rowkey_vid_ && offline_rebuild);
      staged.idempotent_table_autoinc_ = facts.has_table_autoinc_
          && !facts.regenerate_heap_table_pk_;
      staged.idempotent_doc_id_ = facts.rowkey_doc_id_ && offline_rebuild
          && !facts.data_table_without_pk_;
      policy = staged;
    }
    return ret;
  }

  int build_autoinc_param(const ObDirectInsertAutoincScope scope,
                          const common::ObTabletID &tablet_id,
                          const int64_t slice_index,
                          ObDirectInsertAutoincParam &param) override
  {
    int ret = check_running();
    storage::ObDDLTabletContext *tablet_context = nullptr;
    ObDirectInsertAutoincParam staged;
    if (OB_FAIL(ret)) {
    } else if (native_build_.has_value()) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_UNLIKELY(!tablet_id.is_valid() || slice_index < 0
               || (DIRECT_INSERT_TABLE_AUTOINC != scope
                   && DIRECT_INSERT_TABLET_AUTOINC != scope))) {
      ret = common::OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(dag_->get_tablet_context(tablet_id, tablet_context))) {
    } else {
      staged.enabled_ = true;
      staged.range_interval_ = ObDirectInsertAutoincParam::RANGE_INTERVAL;
      if (DIRECT_INSERT_TABLE_AUTOINC == scope) {
        staged.slice_count_ = dag_->get_total_slice_count();
        staged.slice_index_ = tablet_context->table_slice_offset_ + slice_index;
      } else {
        staged.slice_count_ = tablet_context->slice_count_;
        staged.slice_index_ = slice_index;
      }
      if (OB_UNLIKELY(!staged.is_valid())) {
        ret = common::OB_ERR_UNEXPECTED;
      } else {
        param = staged;
      }
    }
    return ret;
  }

  int sync_tablet_autoinc(const common::ObTabletID &tablet_id,
                          const common::ObTabletID &target_tablet_id,
                          const int64_t slice_index,
                          const int64_t row_count) override
  {
    int ret = check_running();
    storage::ObDDLTabletContext *tablet_context = nullptr;
    if (OB_FAIL(ret)) {
    } else if (native_build_.has_value()) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_UNLIKELY(!tablet_id.is_valid() || !target_tablet_id.is_valid()
               || slice_index < 0 || row_count < 0)) {
      ret = common::OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(dag_->get_tablet_context(tablet_id, tablet_context))) {
    } else {
      const int64_t last_value = share::ObDDLUtil::generate_idempotent_value(
          tablet_context->slice_count_, slice_index,
          ObDirectInsertAutoincParam::RANGE_INTERVAL, row_count);
      if (OB_FAIL(ObDDLStorageUtil::set_tablet_autoinc_seq(
              target_tablet_id, last_value))) {
      }
    }
    return ret;
  }

  ObIDirectInsertWriterFactory &get_writer_factory() override
  {
    return *this;
  }

  common::ObIAllocator &get_allocator() const
  {
    return *allocator_;
  }

  int create(common::ObIAllocator &allocator,
             const ObDirectInsertWriterRequest &request,
             ObIDirectInsertWriter *&writer) override
  {
    int ret = check_running();
    if (OB_SUCC(ret) && native_build_.has_value() && nullptr == dag_) {
      return create_native_writer(allocator, request, writer);
    }
    storage::ObISliceWriter *impl = nullptr;
    DirectInsertWriterImplType impl_type = INVALID_WRITER_IMPL;
    storage::ObWriteMacroParam write_param;
    writer = nullptr;
    if (OB_FAIL(ret)) {
    } else if (OB_UNLIKELY(!request.is_valid())) {
      ret = common::OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(ObDDLStorageUtil::fill_writer_param(
                   request.tablet_id_, request.slice_index_, dag_,
                   0 /* max_batch_size */, write_param))) {
    } else if (DIRECT_INSERT_HEAP_WRITER == request.layout_
               && DIRECT_INSERT_BATCH_INPUT == request.input_format_) {
      storage::ObHeapBatchSliceWriter *typed_writer = nullptr;
      impl_type = HEAP_BATCH_WRITER_IMPL;
      if (OB_ISNULL(typed_writer = OB_NEWx(storage::ObHeapBatchSliceWriter, &allocator))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(impl = typed_writer)) {
      } else if (OB_FAIL(typed_writer->init(
                     write_param, request.parallel_count_,
                     request.autoinc_column_index_, true /* direct write */,
                     request.max_batch_size_, request.idempotent_tablet_autoinc_,
                     *request.spool_factory_))) {
      }
    } else if (DIRECT_INSERT_HEAP_WRITER == request.layout_) {
      storage::ObHeapRsSliceWriter *typed_writer = nullptr;
      impl_type = HEAP_ROW_WRITER_IMPL;
      if (OB_ISNULL(typed_writer = OB_NEWx(storage::ObHeapRsSliceWriter, &allocator))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(impl = typed_writer)) {
      } else if (OB_FAIL(typed_writer->init(
                     write_param, request.parallel_count_,
                     request.autoinc_column_index_,
                     request.idempotent_tablet_autoinc_))) {
      }
    } else if (dag_->get_ddl_table_schema().table_item_.vec_dim_ > 0) {
      storage::ObBatchSliceWriter *typed_writer = nullptr;
      impl_type = ORDERED_BATCH_WRITER_IMPL;
      if (OB_ISNULL(request.spool_factory_)) {
        ret = common::OB_INVALID_ARGUMENT;
      } else if (OB_ISNULL(typed_writer = OB_NEWx(storage::ObBatchSliceWriter, &allocator))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(impl = typed_writer)) {
      } else if (OB_FAIL(typed_writer->init(
                     write_param, false /* direct write macro block */,
                     request.append_batch_, 0 /* unused max batch size */,
                     *request.spool_factory_))) {
      }
    } else {
      storage::ObRsSliceWriter *typed_writer = nullptr;
      impl_type = ORDERED_ROW_WRITER_IMPL;
      if (OB_ISNULL(typed_writer = OB_NEWx(storage::ObRsSliceWriter, &allocator))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(impl = typed_writer)) {
      } else if (OB_FAIL(typed_writer->init(write_param))) {
      }
    }

    if (OB_SUCC(ret)) {
      ObDirectInsertWriterAdapter *adapter =
          OB_NEWx(ObDirectInsertWriterAdapter, &allocator,
                  allocator, *impl, impl_type);
      if (OB_ISNULL(adapter)) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else {
        writer = adapter;
      }
    }
    if (OB_FAIL(ret)) {
      destroy_writer_impl(allocator, impl, impl_type);
    }
    return ret;
  }

private:
  int start_native(const ObDirectInsertStartParam &param, int64_t snapshot, bool &train_vectors)
  {
    int ret = OB_SUCCESS;
    storage::TransactionEngineLease lease;
    const auto now = ObTimeUtility::current_time();
    share::schema::ObSchemaGetterGuard guard;
    const share::schema::ObTableSchema *schema = nullptr;
    if (param.snapshot_hold_id_ == 0) {
      ret = OB_NOT_SUPPORTED;
    } else if (param.deadline_ <= now) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(share::server_service<storage::ObLSService>()->lease_transaction_engine(
        lease, param.deadline_))) {
    } else if (OB_FAIL(share::schema::ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
    } else if (OB_FAIL(guard.get_table_schema(param.table_id_, schema))) {
    } else if (OB_ISNULL(schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else if (OB_FAIL(schema->get_store_column_ids(native_columns_))) {
    } else {
      const auto type = schema->get_index_type();
      native_index_type_ = type;
      native_rowkey_vid_ = share::schema::is_vec_rowkey_vid_type(type);
      train_vectors = share::ObDDLUtil::is_vector_index_complement(type);
      native_keys_ = schema->get_rowkey_column_num();
      native_lob_inrow_threshold_ = schema->get_lob_inrow_threshold();
      for (int64_t i = 0; !native_has_lob_key_ && i < native_keys_; ++i) {
        native_has_lob_key_ = ob_is_text_tc(native_columns_.at(i).col_type_.get_type());
      }
      if (native_has_lob_key_) {
        const share::schema::ObTableSchema *base_schema = schema;
        if (native_keys_ > static_cast<int64_t>(native_inherited_keys_.size())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (schema->is_index_table() && OB_FAIL(guard.get_table_schema(schema->get_data_table_id(), base_schema))) {
        } else if (OB_ISNULL(base_schema)) {
          ret = OB_TABLE_NOT_EXIST;
        } else {
          for (int64_t i = 0; i < native_keys_; ++i) {
            const auto &key = native_columns_.at(i);
            const auto *base_column = base_schema->get_column_schema(key.col_id_);
            if (ob_is_text_tc(key.col_type_.get_type()) && base_column != nullptr && base_column->is_rowkey_column()) {
              native_inherited_keys_.set(i);
            }
          }
        }
      }
      const tablet_rs::StoreHandle *store = nullptr;
      ObSEArray<uint64_t, 8> tablets;
      const bool rebuild_lobs = schema->is_user_hidden_table() && !schema->is_index_table()
          && is_valid_id(schema->get_aux_lob_meta_tid());
      transaction::ObTxReadSnapshot held;
      if (OB_SUCC(ret) && rebuild_lobs && OB_FAIL(open_held_local_snapshot(param.snapshot_hold_id_, param.deadline_, held))) {
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < param.participants_.count(); ++i) {
        const auto &tablet = param.participants_.at(i);
        if (OB_FAIL(tablets.push_back(tablet.id()))) {
        } else if (rebuild_lobs) {
          storage::ObPersistentLobApator adaptor;
          storage::ObLobAccessParam lob;
          lob.tablet_id_ = tablet;
          lob.timeout_ = param.deadline_;
          if (OB_FAIL(lob.snapshot_.assign(held))) {
          } else if (OB_FAIL(adaptor.prepare_lob_tablet_id(lob))) {
          } else if (OB_FAIL(tablets.push_back(lob.lob_meta_tablet_id_.id()))) {
          } else {
            native_lob_tablets_.emplace(tablet.id(), lob.lob_meta_tablet_id_);
          }
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(param.participants_.at(0), store))) {
      } else if (OB_ISNULL(store)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const tablet_rs::BackfillSource source{
            param.snapshot_hold_id_, static_cast<uint64_t>(snapshot),
            static_cast<uint64_t>(param.execution_id_) + 1};
        auto build = store->start_backfill(*lease.get(),
            {&tablets.at(0), static_cast<size_t>(tablets.count())},
            source, param.worker_count_, param.deadline_ - now);
        if (OB_FAIL(backfill_status(build->backfill_status()))) {
        } else {
          native_build_.emplace(std::move(build));
        }
      }
    }
    return ret;
  }

  int create_native_writer(ObIAllocator &allocator, const ObDirectInsertWriterRequest &request,
      ObIDirectInsertWriter *&writer)
  {
    int ret = OB_SUCCESS;
    writer = nullptr;
    if (!request.is_valid() || !(*native_build_)->contains_tablet(request.tablet_id_.id())
        || (request.layout_ != DIRECT_INSERT_ORDERED_WRITER
            && !(native_rowkey_vid_ && request.layout_ == DIRECT_INSERT_HEAP_WRITER))
        || request.input_format_ != DIRECT_INSERT_ROW_INPUT) {
      ret = OB_NOT_SUPPORTED;
    } else {
      const auto meta = native_lob_tablets_.find(request.tablet_id_.id());
      auto *adapter = OB_NEWx(NativeIndexBackfillAdapter, &allocator, allocator, **native_build_,
          native_columns_, native_keys_, request.tablet_id_, request.slice_index_,
          native_index_type_, native_has_lob_key_, native_lob_inrow_threshold_, native_inherited_keys_,
          meta == native_lob_tablets_.end() ? ObTabletID{} : meta->second, THIS_WORKER.get_timeout_ts());
      if (OB_ISNULL(adapter)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        writer = adapter;
        if (OB_FAIL(adapter->init(native_columns_.count(), request))) {
          ObIDirectInsertWriterFactory::destroy(writer);
        }
      }
    }
    return ret;
  }

  int check_running() const
  {
    int ret = common::OB_SUCCESS;
    if (OB_UNLIKELY(RUNNING != state_ || (nullptr == dag_ && !native_build_))) {
      ret = common::OB_NOT_INIT;
    }
    return ret;
  }

private:
  common::ObIAllocator *allocator_;
  storage::ObDDLInsertDag *dag_;
  storage::ObDDLDagThreadPool thread_pool_;
  bool dag_initialized_;
  bool pool_started_;
  State state_;
  ObSEArray<share::schema::ObColDesc, 8> native_columns_;
  int64_t native_keys_ = 0;
  int64_t native_lob_inrow_threshold_ = 0;
  storage::TransactionRowBatch::InheritedKeys native_inherited_keys_;
  bool native_has_lob_key_ = false;
  share::schema::ObIndexType native_index_type_ = share::schema::INDEX_TYPE_IS_NOT;
  bool native_rowkey_vid_ = false;
  bool native_offline_rebuild_ = false;
  std::map<uint64_t, ObTabletID> native_lob_tablets_;
  std::optional<::rust::Box<tablet_rs::BackfillBuildHandle>> native_build_;
};

} // namespace

void ObIDirectInsertWriterFactory::destroy(ObIDirectInsertWriter *&writer)
{
  if (nullptr != writer) {
    writer->destroy_self();
    writer = nullptr;
  }
}

int ObDirectInsertOrchestrator::start(
    common::ObIAllocator &allocator,
    const ObDirectInsertStartParam &param,
    ObIDirectInsertWorkerContext &worker_context,
    ObIDirectInsertSession *&session)
{
  int ret = common::OB_SUCCESS;
  session = nullptr;
  ObDirectInsertSessionImpl *impl = nullptr;
  if (OB_UNLIKELY(!param.is_valid())) {
    ret = common::OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(impl = OB_NEWx(ObDirectInsertSessionImpl, &allocator,
                                     allocator))) {
    ret = common::OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(impl->start(param, worker_context))) {
  } else {
    session = impl;
  }

  if (OB_FAIL(ret) && nullptr != impl) {
    const int cleanup_ret = impl->finish();
    if (common::OB_SUCCESS != cleanup_ret) {
    }
    impl->~ObDirectInsertSessionImpl();
    allocator.free(impl);
  }
  return ret;
}

int ObDirectInsertOrchestrator::finish(ObIDirectInsertSession *&session)
{
  int ret = common::OB_SUCCESS;
  if (nullptr != session) {
    ObDirectInsertSessionImpl *impl =
        static_cast<ObDirectInsertSessionImpl *>(session);
    common::ObIAllocator &allocator = impl->get_allocator();
    ret = impl->finish();
    impl->~ObDirectInsertSessionImpl();
    allocator.free(impl);
    session = nullptr;
  }
  return ret;
}

} // namespace data_plane

int storage::ObDDLIndependentDag::stage_trained_rows(
    const ObTabletID &tablet, ObVectorIndexRowIterator &rows, const int64_t deadline)
{
  return stage_trained_rows(tablet, [&](const TrainedRowSink &append) {
    int ret = OB_SUCCESS;
    blocksstable::ObDatumRow *trained = nullptr;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(rows.get_next_row(trained))) {
        break;
      }
      ret = append(*trained);
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  }, deadline);
}

int storage::ObDDLIndependentDag::stage_trained_rows(
    const ObTabletID &tablet, const std::function<int(const TrainedRowSink &)> &produce,
    const int64_t deadline)
{
  using namespace common;
  const auto &schema = get_ddl_table_schema();
  const int64_t key_count = schema.table_item_.rowkey_column_num_;
  ObSEArray<share::schema::ObColDesc, 8> columns;
  ObSEArray<int64_t, 8> positions;
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < schema.column_items_.count(); ++i) {
    if (schema.column_items_.at(i).is_valid_) {
      if (OB_FAIL(columns.push_back(schema.column_descs_.at(i)))) {
      } else if (OB_FAIL(positions.push_back(i))) {
      }
    }
  }
  blocksstable::ObDatumRow row;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(row.init(columns.count()))) {
  } else {
    row.count_ = columns.count();
    row.row_flag_.set_flag(blocksstable::DF_INSERT);
    TransactionRowBatch batch(columns, key_count, TransactionRowBatch::WriteKind::Insert, false, 0, {});
    const TrainedRowSink append = [&](const blocksstable::ObDatumRow &trained) {
      int ret = OB_SUCCESS;
      for (int64_t i = 0; i < positions.count(); ++i) {
        auto &datum = row.storage_datums_[i];
        datum.shallow_copy_from_datum(trained.storage_datums_[positions.at(i)]);
        if (columns.at(i).col_type_.is_lob_storage() && !datum.is_null()) {
          datum.set_has_lob_header();
        }
      }
      batch.reuse();
      if (OB_FAIL(batch.append(row, nullptr, deadline))) {
      } else if (OB_FAIL(data_plane::backfill_status(
          batch.append_backfill(*native_backfill_, tablet.id())))) {
      } else {
        data_plane::debug_sync_native_index_backfill(schema.table_item_.index_type_, tablet);
      }
      return ret;
    };
    ret = produce(append);
  }
  return ret;
}

} // namespace oceanbase
