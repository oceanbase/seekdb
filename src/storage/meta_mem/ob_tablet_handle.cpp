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

#include "ob_tablet_handle.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/meta_mem/ob_storage_meta_mem_mgr.h"
namespace oceanbase
{
namespace storage
{
ObTabletHandle::ObTabletHandle()
  : Base(),
    wash_priority_(WashTabletPriority::WTP_MAX),
    allow_copy_and_assign_(true)
{
}

ObTabletHandle::ObTabletHandle(const ObTabletHandle &other)
  : Base(),
    wash_priority_(WashTabletPriority::WTP_MAX),
    allow_copy_and_assign_(true)
{
  *this = other;
}

ObTabletHandle::~ObTabletHandle()
{
  reset();
}

ObTabletHandle &ObTabletHandle::operator=(const ObTabletHandle &other)
{
  if (this != &other) {
    abort_unless(other.allow_copy_and_assign_);
    reset();
    Base::operator=(other);
    wash_priority_ = other.wash_priority_;
    allow_copy_and_assign_ = other.allow_copy_and_assign_;
  }
  return *this;
}

void ObTabletHandle::set_obj(ObMetaObj<ObTablet> &obj)
{
  Base::set_obj(obj);
}

void ObTabletHandle::set_obj(ObTablet *obj, common::ObIAllocator *allocator, ObStorageMetaMemMgr *t3m)
{
  Base::set_obj(obj, allocator, t3m);
}

void ObTabletHandle::reset()
{
  if (nullptr != obj_) {
    int ret = OB_SUCCESS;
    obj_->update_wash_score(calc_wash_score(wash_priority_));
    if (OB_UNLIKELY(!is_valid())) {
      STORAGE_LOG(ERROR, "object pool and allocator is nullptr", K_(obj), K_(obj_pool), K_(allocator));
      ob_abort();
    } else {
      const int64_t ref_cnt = obj_->dec_ref();
      const int64_t hold_time = ObClockGenerator::getClock() - hold_start_time_;
      if (OB_UNLIKELY(hold_time > HOLD_OBJ_MAX_TIME && need_hold_time_check())) {
        int ret = OB_ERR_TOO_MUCH_TIME;
        STORAGE_LOG(WARN, "The meta obj reference count was held for more "
            "than two hours ", K(ref_cnt), KP(this), K(hold_time), K(hold_start_time_), KPC(this), K(common::lbt()));
      }
      if (OB_UNLIKELY(ref_cnt < 0)) {
        STORAGE_LOG(ERROR, "obj ref cnt may be leaked", K(ref_cnt), KPC(this));
      } else if (0 == ref_cnt) {
        if (obj_->is_external_tablet()) {
          int tmp_ret = OB_SUCCESS; // let tablet finish deconstruct in case some resource can't be released
          if (allow_copy_and_assign_) {
            tmp_ret = OB_ERR_UNEXPECTED;
            LOG_ERROR("allow_copy_and_assign_ of external_tablet must be false", K(tmp_ret), KPC(this), KPC(obj_), K(lbt()));
          } else if (OB_TMP_FAIL(t3m_->dec_external_tablet_cnt(obj_->get_tablet_id().id()))) {
          }
        }
        if (OB_FAIL(ret)) {
        } else if (!allow_copy_and_assign_) {
          // all in memory, no need to dec macro ref
          if (OB_NOT_NULL(obj_pool_)) {
            ob_usleep(1000 * 1000);
            ob_abort();
          }
          obj_->~ObTablet();
          allocator_->free(obj_);
        } else if (OB_FAIL(t3m_->push_tablet_into_gc_queue(obj_))) {
        }
      }
      obj_ = nullptr;
    }
  }
  wash_priority_ = WashTabletPriority::WTP_MAX;
  allow_copy_and_assign_ = true;
  obj_pool_ = nullptr;
  allocator_ = nullptr;
  t3m_ = nullptr;
}

int64_t ObTabletHandle::calc_wash_score(const WashTabletPriority priority) const
{
  int ret = OB_SUCCESS;
  int64_t score = INT64_MIN;
  if (OB_UNLIKELY(WashTabletPriority::WTP_HIGH != priority
               && WashTabletPriority::WTP_LOW != priority)) {
    ret = OB_NOT_SUPPORTED;
    LOG_ERROR("this priority value hasn't be supported", K(ret), KPC(this));
  } else {
    // Formula:
    //   score = (1 - priority) * t + priority * (t - INT64_MAX)
    const int64_t t = ObClockGenerator::getClock() * 1000;
    score = WashTabletPriority::WTP_HIGH == priority ? t : t - INT64_MAX;
  }
  return score;
}

int64_t ObTabletHandle::to_string(char *buf, const int64_t buf_len) const
{
  int64_t pos = 0;
  J_OBJ_START();
  J_KV(KP_(obj),
       KP_(obj_pool),
       KP_(allocator),
       K_(wash_priority),
       K_(allow_copy_and_assign));
  J_OBJ_END();
  return pos;
}

int ObTabletTableIterator::assign(const ObTabletTableIterator& other)
{
  int ret = OB_SUCCESS;
  if (this != &other) {
    if (other.tablet_handle_.is_valid()) {
      tablet_handle_ = other.tablet_handle_;
    } else if (tablet_handle_.is_valid()) {
      tablet_handle_.reset();
    }
    if (OB_FAIL(ret)) {
    } else if (other.table_store_iter_.is_valid()) {
      if (OB_FAIL(table_store_iter_.assign(other.table_store_iter_))) {
      }
    } else if (table_store_iter_.is_valid()) {
      table_store_iter_.reset();
    }

    if (OB_FAIL(ret)) {
    } else if (nullptr == other.fork_ctx_) {
      destroy_fork_ctx_();
    } else if (OB_FAIL(build_fork_ctx_())) {
    } else if (OB_FAIL(fork_ctx_->fork_infos_.assign(other.fork_ctx_->fork_infos_))) {
    } else if (OB_FAIL(fork_ctx_->fork_tablet_handles_.assign(other.fork_ctx_->fork_tablet_handles_))) {
    }
  }
  return ret;
}

ObTableStoreIterator *ObTabletTableIterator::table_iter()
{
  return &table_store_iter_;
}

const ObTableStoreIterator *ObTabletTableIterator::table_iter() const
{
  return &table_store_iter_;
}

TransactionRowCoverage ObTabletTableIterator::certify_transaction_rows(
    const ObIArray<ObITable *> &tables, const bool applies_truncate_filter) const
{
  const auto *tablet = get_tablet();
  return tablet == nullptr || get_fork_infos() != nullptr
      ? TransactionRowCoverage{}
      : tablet->certify_transaction_read_tables(tables, applies_truncate_filter);
}

TransactionRowCoverage ObTabletTableIterator::certify_complete_transaction_rows(
    const int64_t snapshot_version, const bool applies_truncate_filter) const
{
  ObTabletTableIterator complete;
  ObSEArray<ObITable *, 8> selected;
  return get_tablet() != nullptr && get_fork_infos() == nullptr
      && complete.set_tablet_handle(tablet_handle_) == OB_SUCCESS
      && complete.get_read_tables_from_tablet(snapshot_version, false, false, selected) == OB_SUCCESS
      ? complete.certify_transaction_rows(selected, applies_truncate_filter) : TransactionRowCoverage{};
}

int ObTabletTableIterator::set_tablet_handle(const ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(tablet_handle_.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    tablet_handle_ = tablet_handle;
  }
  return ret;
}

int ObTabletTableIterator::add_fork_tablet_handle(const ObTabletHandle &tablet_handle,
    ObForkTabletInfo &fork_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(build_fork_ctx_())) {
  } else if (OB_FAIL(fork_ctx_->fork_infos_.push_back(fork_info))) {
  } else if (OB_FAIL(fork_ctx_->fork_tablet_handles_.push_back(tablet_handle))) {
  }
  return ret;
}

int ObTabletTableIterator::refresh_read_tables_from_tablet(
    const int64_t snapshot_version,
    const bool allow_no_ready_read,
    const bool major_sstable_only)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!tablet_handle_.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (major_sstable_only) {
    if (OB_FAIL(tablet_handle_.get_obj()->get_read_major_sstable(
        snapshot_version, *this))) {
    }
  } else {
    if (OB_FAIL(tablet_handle_.get_obj()->get_read_tables(
        snapshot_version, *this, allow_no_ready_read))) {
    }
  }
  return ret;
}

int ObTabletTableIterator::get_mds_sstables_from_tablet(const int64_t snapshot_version)
{
  UNUSED(snapshot_version);
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!tablet_handle_.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(tablet_handle_.get_obj()->inner_get_mds_sstables(table_store_iter_))) {
  }

  return ret;
}

int ObTabletTableIterator::get_read_tables_from_tablet(
    const int64_t snapshot_version,
    const bool allow_no_ready_read,
    const bool major_sstable_only,
    ObIArray<ObITable *> &tables)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(refresh_read_tables_from_tablet(snapshot_version, allow_no_ready_read, major_sstable_only))) {
  } else {
    while(OB_SUCC(ret)) {
      ObITable *table = nullptr;
      if (OB_FAIL(table_store_iter_.get_next(table))) {
          if (OB_LIKELY(OB_ITER_END == ret)) {
          ret = OB_SUCCESS;
          break;
        } else {
          STORAGE_LOG(WARN, "failed to get next table iter", K(ret), KPC(this));
        }
      } else if (OB_ISNULL(table)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tables.push_back(table))) {
      }
    }
  }
  return ret;
}

TabletPhysicalRead::TabletPhysicalRead() = default;
TabletPhysicalRead::TabletPhysicalRead(TabletPhysicalRead &&other) noexcept = default;
TabletPhysicalRead::~TabletPhysicalRead() = default;

void TabletPhysicalRead::reset()
{
  read_.reset();
  native_rows_.reset();
  coverage_ = {};
}

int TabletPhysicalRead::open_native(const data_plane::ILocalReadView &view, const common::ObTabletID tablet_id)
{
  return view.pin_native_rows(tablet_id.id(), native_rows_);
}

const data_plane::ILocalRowSource *TabletPhysicalRead::rows() const
{
  return native_rows_ ? native_rows_.get() : read_.get();
}

int TabletPhysicalRead::open(const data_plane::ILocalReadView &view, const common::ObTabletID tablet_id,
                             const ObTabletTableIterator &source, const TransactionRowCoverage proof,
                             const bool allow_physical_only, const common::ObIArray<share::schema::ObColDesc> *projection)
{
  int ret = OB_SUCCESS;
  if (source.get_tablet() == nullptr || source.get_tablet()->get_tablet_id() != tablet_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const data_plane::LocalTabletCoverage coverage{
        proof.from_version_, proof.through_version_, proof.replay_lsn_};
    if (OB_FAIL(view.pin_physical(tablet_id.id(), coverage, allow_physical_only, projection, read_))) {
    } else {
      coverage_ = proof;
    }
  }
  return ret;
}

} // end namespace storage
} // end namespace oceanbase
