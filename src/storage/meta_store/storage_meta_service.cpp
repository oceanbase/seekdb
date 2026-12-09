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
#include <algorithm>
#include <cstring>
#ifndef _WIN32
#include <sys/statvfs.h>
#endif
#include "storage/meta_store/storage_meta_service.h"
#include "rust/storage_io.h"
#include "share/inner_table/local_table_schema.h"
#include "storage/api/storage/runtime/ob_i_server_runtime.h"
#include "storage/meta_store/ob_server_runtime_meta.h"
#include "storage/meta_store/tablet_loader.h"
#include "storage/ob_file_system_router.h"
#include "share/io_request.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ls/ob_ls.h"
#include "storage/tablet/ob_tablet.h"
#include "storage/tablet/transaction_row_coverage.h"
#include "lib/checksum/ob_crc64.h"
#include "lib/utility/serialization.h"
#include "share/ob_server_struct.h"
#include "share/schema/ob_table_schema.h"
#include "rust/tablet_storage.h"

namespace oceanbase { namespace storage {
using namespace common;
using namespace share;
struct NativeIndexVerification
{
  ::rust::Box<tablet_storage_rs::VerificationHandle> handle;
};

namespace {
int metadata_status(int code)
{
  return static_cast<local::Code>(code) == local::Code::Corrupt ? OB_CHECKSUM_ERROR : local_status(code);
}

int row_store_status(tablet_storage_rs::Status status)
{
  using Code = tablet_storage_rs::StorageCode;
  switch (status.storage) {
    case Code::Ok: return OB_SUCCESS;
    case Code::Busy: return OB_EAGAIN;
    case Code::StaleRoot: return OB_STATE_NOT_MATCH;
    case Code::Corrupt:
    case Code::NotRegistered: return OB_CHECKSUM_ERROR;
    default: return OB_IO_ERROR;
  }
}

template <class T>
int encode_record(const T &object, LocalValue &value)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator("StorageMeta");
  const int64_t size = object.get_serialize_size();
  char *buf = static_cast<char *>(allocator.alloc(size));
  int64_t pos = 0;
  if (OB_ISNULL(buf)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(object.serialize(buf, size, pos))) {
  } else {
    value = LocalValue::blob(buf, pos);
  }
  return ret;
}

template <class T>
int decode_record_bytes(const char *buf, int64_t size, T &object)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (OB_ISNULL(buf) || size <= 0) {
    ret = OB_DESERIALIZE_ERROR;
  } else if (OB_FAIL(object.deserialize(buf, size, pos))) {
  } else if (pos != size || !object.is_valid()) {
    ret = OB_DESERIALIZE_ERROR;
  }
  return ret;
}

template <class T>
int decode_record(LocalRowReader &row, int column, T &object)
{
  int size = 0;
  const auto *buf = static_cast<const char *>(row.get_blob(column, &size));
  return decode_record_bytes(buf, size, object);
}

}

StorageMetaService &StorageMetaService::get_instance()
{
  static StorageMetaService service;
  return service;
}

StorageMetaService::StorageMetaService() = default;
StorageMetaService::~StorageMetaService() = default;

int StorageMetaService::init(ObIServerRuntime &runtime, LocalStore &store,
    storage_io::BlockOwner &blocks)
{
  int ret = OB_SUCCESS;
  if (store_ != nullptr) {
    ret = OB_INIT_TWICE;
  } else if (!store.is_inited()) {
    ret = OB_NOT_INIT;
  } else {
#ifndef _WIN32
    struct statvfs data_fs, local_fs;
    if (0 != statvfs(OB_FILE_SYSTEM_ROUTER.get_sstable_dir(), &data_fs)
        || 0 != statvfs("./store/local", &local_fs)) {
      ret = OB_IO_ERROR;
    } else {
      need_reserved_ = data_fs.f_fsid == local_fs.f_fsid;
    }
#endif
    if (OB_SUCC(ret)) {
      const std::string path = std::string(OB_FILE_SYSTEM_ROUTER.get_data_dir()) + "/tablet";
      auto row_store = tablet_storage_rs::open_tablet_store(path);
      if (OB_FAIL(row_store_status(row_store->open_status()))) {
        LOG_ERROR("failed to open tablet row store", K(ret), KCSTRING(path.c_str()));
      } else {
        ATOMIC_STORE(&may_have_native_tablets_,
                     row_store->check_empty().storage != tablet_storage_rs::StorageCode::Ok);
        row_store_.emplace(std::move(row_store));
        store_ = &store;
        runtime_ = &runtime;
        blocks_ = &blocks;
      }
    }
  }
  return ret;
}

int StorageMetaService::get_reserved_size(int64_t &size) const
{
  // Leave growth headroom for recovery metadata when both files share a device.
  size = need_reserved_ ? 128L * 1024 * 1024 : 0;
  return store_ == nullptr ? OB_NOT_INIT : OB_SUCCESS;
}

int StorageMetaService::start(bool bootstrap)
{
  int ret = OB_SUCCESS;
  if (store_ == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(recover(bootstrap))) {
  } else {
    ATOMIC_STORE(&is_started_, true);
  }
  return ret;
}

void StorageMetaService::destroy()
{
  stop();
  for (const auto &entry : tablet_roots_) {
    ObTablet::set_group_published(entry.second, false);
  }
  tablet_roots_.clear();
  row_store_.reset();
  ATOMIC_STORE(&may_have_native_tablets_, false);
  store_ = nullptr;
  runtime_ = nullptr;
  blocks_ = nullptr;
  need_reserved_ = false;
}

int StorageMetaService::check_commit(int ret)
{
  if (OB_IO_ERROR == ret) {
    // A failed root sync may already have committed. Continuing could free live blocks.
    LOG_ERROR("local storage commit is uncertain; stop before releasing referenced blocks", K(ret));
    ob_abort();
  }
  return ret;
}

int StorageMetaService::write_resources(const ObServerRuntimeConfig &config)
{
  int ret = OB_SUCCESS;
  LocalValue payload;
  using namespace storage_runtime;
  if (store_ == nullptr) {
    ret = OB_NOT_INIT;
  } else if (!config.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(encode_record(config, payload))) {
  } else {
    ret = check_commit(store_->write([&](LocalTransaction &tx) {
      int64_t initialized = 0;
      int result = tx.query(LocalRequest::select(storage_runtime::schema(), {Initialized}).eq(Id, int64_t(0)),
          [&](LocalRowReader &row) { initialized = row.get_int64(); return OB_SUCCESS; });
      if (OB_SUCCESS == result || OB_ENTRY_NOT_EXIST == result) {
        result = tx.execute(LocalRequest::upsert(storage_runtime::schema()).set(Id, int64_t(0))
            .set(Initialized, initialized).set(Payload, payload));
      }
      return result;
    }));
  }
  return ret;
}

int StorageMetaService::commit_bootstrap()
{
  int ret = OB_SUCCESS;
  if (store_ == nullptr || runtime_->is_hidden()) {
    ret = OB_STATE_NOT_MATCH;
  } else {
    ret = check_commit(store_->write([&](LocalTransaction &tx) {
      ObLSMeta meta;
      int result = tx.query(LocalRequest::select(storage_ls::schema(), {storage_ls::Payload})
          .eq(storage_ls::Id, int64_t(0)), [&](LocalRowReader &row) { return decode_record(row, 0, meta); });
      int64_t affected = 0;
      if (OB_SUCCESS == result) {
        result = tx.execute(LocalRequest::update(storage_runtime::schema())
            .eq(storage_runtime::Id, int64_t(0)).set(storage_runtime::Initialized, int64_t(1)), &affected);
        if (OB_SUCCESS == result && affected != 1) { result = OB_STATE_NOT_MATCH; }
      }
      return result;
    }));
  }
  return ret;
}

int StorageMetaService::update_ls_meta(const ObLSMeta &meta)
{
  int ret = OB_SUCCESS;
  LocalValue payload;
  if (store_ == nullptr) {
    ret = OB_NOT_INIT;
  } else if (!meta.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(encode_record(meta, payload))) {
  } else {
    ret = check_commit(store_->execute(LocalRequest::upsert(storage_ls::schema())
        .set(storage_ls::Id, int64_t(0)).set(storage_ls::Payload, payload)));
  }
  return ret;
}

int StorageMetaService::read_transaction_checkpoint(std::vector<uint8_t> &image)
{
  if (store_ == nullptr) {
    return OB_NOT_INIT;
  }
  image.clear();
  const local::CheckpointReader reader([&](::rust::Slice<const uint8_t> bytes) {
    image.insert(image.end(), bytes.begin(), bytes.end());
  });
  return metadata_status(store_->handle().visit_transaction_checkpoint(
      storage_transaction_checkpoint::schema(), reader));
}

int StorageMetaService::write_transaction_checkpoint(const uint64_t replay_lsn,
                                                      const ::rust::Slice<const uint8_t> image,
                                                      const bool refresh_at_same_lsn)
{
  if (store_ == nullptr) {
    return OB_NOT_INIT;
  }
  const local::CheckpointObserver observer([] { DEBUG_SYNC(AFTER_TRANSACTION_CHECKPOINT_CHUNK_BATCH); });
  const auto publication = store_->handle().publish_transaction_checkpoint(
      storage_transaction_checkpoint::schema(), replay_lsn, image, refresh_at_same_lsn, observer);
  const int ret = check_commit(metadata_status(publication.code));
  if (OB_SUCCESS == ret && publication.cleanup_code != 0) {
    const int cleanup = check_commit(metadata_status(publication.cleanup_code));
    LOG_WARN("failed to erase inactive transaction checkpoint", K(cleanup), K(replay_lsn));
  }
  return OB_SUCCESS == ret && publication.superseded ? OB_STATE_NOT_MATCH : ret;
}

int StorageMetaService::write_tablet(const ObTabletID &id, local::TabletRootKind kind, const LocalValue &payload)
{
  return store_ == nullptr ? OB_NOT_INIT : check_commit(metadata_status(store_->handle().publish_tablet_root(
      storage_tablet::schema(), id.id(), kind,
      {reinterpret_cast<const uint8_t *>(payload.bytes.data()), payload.bytes.size()})));
}

// Tablet updates are serialized by the Tablet service across the local-store commit.
int StorageMetaService::stage_tablet_root(uint64_t id, bool &inserted)
{
  std::lock_guard lock(roots_mutex_);
  try {
    inserted = tablet_roots_.try_emplace(id).second;
  } catch (const std::bad_alloc &) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  return OB_SUCCESS;
}

void StorageMetaService::set_tablet_root(uint64_t id, const std::shared_ptr<TabletBlockGroup> &group)
{
  std::shared_ptr<TabletBlockGroup> previous;
  {
    std::lock_guard lock(roots_mutex_);
    const auto pos = tablet_roots_.find(id);
    if (pos == tablet_roots_.end()) {
      abort_unless(!group);
    } else if (pos->second != group) {
      ObTablet::set_group_published(group, true);
      ObTablet::set_group_published(pos->second, false);
      previous = std::move(pos->second);
      if (group) {
        pos->second = group;
      } else {
        tablet_roots_.erase(pos);
      }
    }
  }
}

void StorageMetaService::discard_tablet_root(uint64_t id)
{
  std::lock_guard lock(roots_mutex_);
  const auto pos = tablet_roots_.find(id);
  abort_unless(pos != tablet_roots_.end() && !pos->second);
  tablet_roots_.erase(pos);
}

int StorageMetaService::register_recovered_tablet(const ObTablet &tablet)
{
  if (!tablet.block_group_) { return OB_SUCCESS; }
  const uint64_t id = tablet.get_tablet_id().id();
  bool inserted = false;
  const int ret = stage_tablet_root(id, inserted);
  if (OB_SUCCESS == ret) {
    set_tablet_root(id, tablet.block_group_);
  }
  return ret;
}

int StorageMetaService::update_tablet(const ObTablet &tablet, const ObMetaDiskAddr &addr)
{
  int ret = OB_SUCCESS;
  const ObTabletID &id = tablet.get_tablet_id();
  LocalValue payload;
  bool inserted = false;
  if (!id.is_valid() || !addr.is_block() || addr != tablet.get_tablet_addr() || !tablet.block_group_) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(encode_record(addr, payload))) {
  } else if (OB_FAIL(stage_tablet_root(id.id(), inserted))) {
  } else if (OB_FAIL(common::convert_block_status(blocks_->sync_blocks()))) {
  } else if (OB_FAIL(write_tablet(id, local::TabletRootKind::Block, payload))) {
  } else {
    set_tablet_root(id.id(), tablet.block_group_);
  }
  if (OB_FAIL(ret) && inserted) {
    discard_tablet_root(id.id());
  }
  return ret;
}

static int encode_local_tablet(const ObTablet &tablet, ObMetaDiskAddr &addr, LocalValue &payload)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(encode_record(tablet, payload))) {
  } else if (OB_FAIL(addr.set_local_addr(tablet.get_tablet_id().id(), payload.bytes.size(),
                                        ob_crc64(payload.bytes.data(), payload.bytes.size())))) {
  }
  return ret;
}

int StorageMetaService::create_native_tablet(const ObTablet &tablet, ObMetaDiskAddr &addr, const bool pending_backfill)
{
  int ret = OB_SUCCESS;
  const ObTabletID id = tablet.get_tablet_id();
  LocalValue payload;
  const bool local = tablet.get_tablet_addr().is_local();
  bool inserted = false;
  if (store_ == nullptr || !row_store_) {
    ret = OB_NOT_INIT;
  } else if (!id.is_valid() || id.is_ls_inner_tablet() || tablet.is_empty_shell()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (local ? OB_FAIL(encode_local_tablet(tablet, addr, payload))
                   : OB_FAIL(encode_record(tablet.get_tablet_addr(), payload))) {
  } else if (!local && (!tablet.get_tablet_addr().is_block() || !tablet.block_group_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!local && OB_FAIL(stage_tablet_root(id.id(), inserted))) {
  } else if (!tablet.has_inline_storage_schema() && OB_FAIL(common::convert_block_status(blocks_->sync_blocks()))) {
  } else if (OB_FAIL(row_store_status(pending_backfill
      ? (*row_store_)->register_pending_backfill(id.id())
      : (*row_store_)->register_tablet(id.id())))) {
  } else {
    // A retry may find the registered empty root before the catalog record.
    const auto code = store_->handle().create_tablet_root(storage_tablet::schema(), id.id(),
        local ? local::TabletRootKind::Descriptor : local::TabletRootKind::Block,
        local::TabletStorageOwner::Rust,
        {reinterpret_cast<const uint8_t *>(payload.bytes.data()), payload.bytes.size()});
    ret = check_commit(metadata_status(code));
    if (OB_SUCC(ret)) {
      ATOMIC_STORE(&may_have_native_tablets_, true);
      if (!local) {
        set_tablet_root(id.id(), tablet.block_group_);
      }
    }
  }
  if (OB_FAIL(ret) && inserted) {
    discard_tablet_root(id.id());
  }
  return ret;
}

int StorageMetaService::update_native_tablet(const ObTablet &tablet, ObMetaDiskAddr &addr)
{
  int ret = OB_SUCCESS;
  LocalValue payload;
  if (OB_FAIL(encode_local_tablet(tablet, addr, payload))) {
  } else if (!tablet.has_inline_storage_schema() && OB_FAIL(common::convert_block_status(blocks_->sync_blocks()))) {
  } else if (OB_FAIL(write_tablet(tablet.get_tablet_id(), local::TabletRootKind::Descriptor, payload))) {
  } else {
    set_tablet_root(tablet.get_tablet_id().id(), nullptr);
  }
  return ret;
}

int StorageMetaService::apply_native_tablet_sequence(::rust::Slice<const uint8_t> payload)
{
  return row_store_ ? row_store_status((*row_store_)->apply_tablet_sequence(payload)) : OB_NOT_INIT;
}

int StorageMetaService::apply_native_backfill_record(
    ::rust::Slice<const uint8_t> payload, uint64_t commit_version)
{
  return row_store_ ? row_store_status((*row_store_)->apply_backfill_record(payload, commit_version))
                    : OB_NOT_INIT;
}

int StorageMetaService::finish_native_backfill(::rust::Slice<const uint8_t> payload,
    const transaction::transaction_rs::StorageCommitHandle &commit)
{
  return row_store_ ? row_store_status((*row_store_)->finish_backfill_commit(payload, commit))
                    : OB_NOT_INIT;
}

int StorageMetaService::finish_native_backfill(::rust::Slice<const uint8_t> payload,
    const transaction::transaction_rs::RecoveryHandle &recovery, uint64_t lsn)
{
  return row_store_ ? row_store_status((*row_store_)->finish_backfill_replay(payload, recovery, lsn))
                    : OB_NOT_INIT;
}

int StorageMetaService::fork_native_tablet(const ObTabletID &source, const ObTabletID &target, uint64_t version,
    const transaction::transaction_rs::StorageCommitHandle &commit)
{
  return row_store_ ? row_store_status((*row_store_)->fork_tablet_commit(source.id(), target.id(), version, commit))
                    : OB_NOT_INIT;
}

int StorageMetaService::fork_native_tablet(const ObTabletID &source, const ObTabletID &target, uint64_t version,
    const transaction::transaction_rs::RecoveryHandle &recovery, uint64_t lsn)
{
  return row_store_ ? row_store_status((*row_store_)->fork_tablet_replay(source.id(), target.id(), version, recovery, lsn))
                    : OB_NOT_INIT;
}

int StorageMetaService::import_native_tablet(
    const ObTabletID &id, tablet_storage_rs::ITabletImageReader &reader)
{
  if (store_ == nullptr || !row_store_) {
    return OB_NOT_INIT;
  }
  if (!id.is_valid() || id.is_ls_inner_tablet()) {
    return OB_INVALID_ARGUMENT;
  }
  return row_store_status((*row_store_)->import_tablet_image(id.id(), reader));
}

int StorageMetaService::write_empty_shell_tablet(ObTablet *tablet, ObMetaDiskAddr &addr)
{
  int ret = OB_SUCCESS;
  LocalValue payload;
  if (OB_ISNULL(tablet) || !tablet->is_empty_shell()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(encode_local_tablet(*tablet, addr, payload))) {
  } else if (OB_FAIL(write_tablet(tablet->get_tablet_meta().tablet_id_, local::TabletRootKind::EmptyShell, payload))) {
  } else {
    set_tablet_root(tablet->get_tablet_id().id(), nullptr);
  }
  return ret;
}

int StorageMetaService::remove_tablet(const ObTabletID &id)
{
  int ret = OB_SUCCESS;
  if (store_ == nullptr) {
    ret = OB_NOT_INIT;
  } else if (!id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (may_have_native_tablets() && !id.is_ls_inner_tablet()) {
      const local::TabletRootVisitor visitor([&](uint64_t, local::TabletRootKind kind,
                                                 local::TabletStorageOwner owner,
                                                 ::rust::Slice<const uint8_t>) {
        if (owner == local::TabletStorageOwner::Legacy) {
          return OB_SUCCESS;
        } else if (kind != local::TabletRootKind::EmptyShell || !row_store_) {
          return OB_STATE_NOT_MATCH;
        }
        bool done = false;
        const int status = row_store_status((*row_store_)->remove_retired_tablet(id.id(), 256, done));
        return status == OB_SUCCESS && !done ? OB_EAGAIN : status;
      });
      ret = metadata_status(store_->handle().read_tablet_root(storage_tablet::schema(), id.id(), visitor));
      if (ret == OB_ENTRY_NOT_EXIST) {
        ret = OB_SUCCESS;
      }
    }
    if (OB_SUCC(ret)) {
      ret = check_commit(metadata_status(store_->handle().remove_tablet_root(storage_tablet::schema(), id.id())));
    }
    if (OB_SUCC(ret)) {
      set_tablet_root(id.id(), nullptr);
    }
  }
  return ret;
}

int StorageMetaService::get_native_row_store(
    const ObTabletID &id, const tablet_storage_rs::StoreHandle *&store, bool include_empty_shell) const
{
  store = nullptr;
  if (store_ == nullptr || !row_store_) {
    return OB_NOT_INIT;
  }
  const local::TabletRootVisitor visitor([&](uint64_t, local::TabletRootKind kind,
                                             local::TabletStorageOwner owner,
                                             ::rust::Slice<const uint8_t>) {
    if (!include_empty_shell && kind == local::TabletRootKind::EmptyShell) {
      return OB_ENTRY_NOT_EXIST;
    } else if (owner == local::TabletStorageOwner::Rust) {
      store = &**row_store_;
    }
    return OB_SUCCESS;
  });
  const int ret = metadata_status(store_->handle().read_tablet_root(
      storage_tablet::schema(), id.id(), visitor));
  return ret == OB_ENTRY_NOT_EXIST ? OB_TABLET_NOT_EXIST : ret;
}

int StorageMetaService::index_backfill_state(
    const ObTabletID &id, bool &native, bool &published) const
{
  native = false;
  published = false;
  const tablet_storage_rs::StoreHandle *store = nullptr;
  int ret = get_native_row_store(id, store);
  if (OB_SUCC(ret) && store != nullptr) {
    const auto root = store->tablet_root(id.id());
    if (OB_FAIL(row_store_status(root.status))) {
    } else {
      native = root.backfill;
      published = native && root.through > 0;
    }
  }
  return ret;
}

int StorageMetaService::index_backfill_state(
    const ObIArray<ObTabletID> &tablets, bool &native, bool &published) const
{
  int ret = OB_SUCCESS;
  native = false;
  published = !tablets.empty();
  for (int64_t i = 0; OB_SUCC(ret) && i < tablets.count(); ++i) {
    bool tablet_native = false;
    bool tablet_published = false;
    if (OB_FAIL(index_backfill_state(tablets.at(i), tablet_native, tablet_published))) {
    } else if (i > 0 && tablet_native != native) {
      ret = OB_NOT_SUPPORTED;
    } else {
      native = tablet_native;
      published = published && tablet_published;
    }
  }
  return ret;
}

int StorageMetaService::get_native_row_coverage(const tablet_storage_rs::StoreHandle &store,
    const ObTabletID &id, TransactionRowCoverage &coverage)
{
  const auto root = store.tablet_root(id.id());
  coverage = {0, root.through, root.replay_lsn};
  return root.status.storage == tablet_storage_rs::StorageCode::NotRegistered
      ? OB_TABLET_NOT_EXIST : row_store_status(root.status);
}

int StorageMetaService::get_native_major_sum(const tablet_storage_rs::StoreHandle &store,
    const ObTabletID &id, uint64_t cutoff, uint32_t column, uint64_t &version, double &sum)
{
  const auto result = store.major_sum(id.id(), cutoff, column);
  version = result.version;
  sum = result.sum;
  return result.status.storage == tablet_storage_rs::StorageCode::NotRegistered
      ? OB_TABLET_NOT_EXIST : row_store_status(result.status);
}

int StorageMetaService::verify_native_index(const schema::ObTableSchema &data,
                                            const schema::ObTableSchema &index,
                                            const uint64_t version,
                                            std::shared_ptr<NativeIndexVerification> &verification,
                                            bool &applicable, const bool redefinition) const
{
  using tablet_storage_rs::StorageCode;
  int ret = OB_SUCCESS;
  applicable = false;
  const tablet_storage_rs::StoreHandle *store = nullptr;
  std::vector<uint64_t> data_ids;
  std::vector<uint64_t> index_ids;
  const auto collect = [&](const schema::ObTableSchema &table, std::vector<uint64_t> &ids) -> int {
    int ret = OB_SUCCESS;
    ObSEArray<ObTabletID, 8> tablets;
    if (OB_FAIL(table.get_tablet_ids(tablets))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < tablets.count(); ++i) {
      if (OB_FAIL(get_native_row_store(tablets.at(i), store, false))) {
      } else if (store == nullptr) {
        break;
      } else {
        ids.push_back(tablets.at(i).id());
      }
    }
    if (ids.size() != static_cast<size_t>(tablets.count())) {
      ids.clear();
    }
    return ret == OB_TABLET_NOT_EXIST ? OB_EAGAIN : ret;
  };
  if (verification != nullptr || !may_have_native_tablets()) {
  } else if (OB_FAIL(collect(index, index_ids)) || index_ids.empty()) {
  } else if (OB_FAIL(collect(data, data_ids)) || data_ids.empty()) {
  } else {
    applicable = true;
    ObSEArray<schema::ObColDesc, 16> index_columns;
    std::vector<tablet_storage_rs::VerificationColumn> columns;
    std::vector<uint8_t> defaults;
    if (OB_FAIL(index.get_column_ids(index_columns))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < index_columns.count(); ++i) {
      const auto id = index_columns.at(i).col_id_;
      const auto *column = data.get_column_schema(id);
      if (is_shadow_column(id) || column == nullptr || !column->is_column_stored_in_sstable()
          || column->get_meta_type().is_lob_storage()) {
        continue;
      }
      if (redefinition) {
        const auto *target = index.get_column_schema(id);
        if (target == nullptr || !target->is_column_stored_in_sstable() || column->is_generated_column()
            || target->is_generated_column() || (!column->is_autoincrement() && target->is_autoincrement())
            || target->get_column_name_str() != column->get_column_name_str()
            || target->get_data_type() != column->get_data_type()
            || target->get_collation_type() != column->get_collation_type()
            || target->get_data_length() != column->get_data_length()
            || target->get_data_precision() != column->get_data_precision()
            || target->get_data_scale() != column->get_data_scale()) {
          continue;
        }
      }
      blocksstable::ObStorageDatum datum;
      const auto &value = column->get_orig_default_value();
      if (!value.is_ext() && OB_FAIL(datum.from_obj_enhance(value))) {
      } else {
        const bool is_null = value.is_ext() || datum.is_null();
        const size_t length = is_null ? 0 : datum.len_;
        columns.push_back({static_cast<uint32_t>(id), is_null, {defaults.size(), length}});
        if (length > 0) {
          const auto *bytes = reinterpret_cast<const uint8_t *>(datum.ptr_);
          defaults.insert(defaults.end(), bytes, bytes + length);
        }
      }
    }
    if (OB_SUCC(ret)) {
      std::sort(columns.begin(), columns.end(), [](const auto &a, const auto &b) { return a.id < b.id; });
      verification = std::make_shared<NativeIndexVerification>(NativeIndexVerification{
          store->start_index_verification(
              {data_ids.data(), data_ids.size()}, {index_ids.data(), index_ids.size()},
              {columns.data(), columns.size()}, {defaults.data(), defaults.size()}, version)});
    }
  }
  if (OB_SUCC(ret) && verification != nullptr) {
    applicable = true;
    constexpr size_t key_budget = 64 * 1024;
    constexpr uint64_t check_timeout_us = 100 * 1000;
    const auto check = verification->handle->advance(key_budget, check_timeout_us);
    if (check.status.storage == StorageCode::Ok && !check.complete) {
      return OB_EAGAIN;
    }
    verification.reset();
    if (check.status.storage == StorageCode::NotRegistered) {
      ret = OB_EAGAIN;
    } else if (check.status.storage == StorageCode::Transaction
        && check.status.transaction == transaction::transaction_rs::Code::SnapshotExpired) {
      ret = OB_SNAPSHOT_DISCARDED;
    } else if (OB_FAIL(row_store_status(check.status))) {
    } else if (check.data_rows != check.index_rows || check.data_hash != check.index_hash) {
      ret = OB_CHECKSUM_ERROR;
      LOG_ERROR("native index differs from its data table at major freeze", KR(ret),
          "data", data.get_table_id(), "index", index.get_table_id(), K(version),
          "data_rows", check.data_rows, "index_rows", check.index_rows);
    } else {
      LOG_INFO("verified native data and index at major freeze",
          "data", data.get_table_id(), "index", index.get_table_id(), K(version), "rows", check.data_rows);
    }
  }
  return ret;
}

int StorageMetaService::compact_native_history(const transaction::transaction_rs::EngineHandle &engine) const
{
  if (!is_started() || !may_have_native_tablets()) {
    return OB_SUCCESS;
  }
  return row_store_status((*row_store_)->compact_next_tablet(engine, 256));
}

int StorageMetaService::read_local_tablet(const ObMetaDiskAddr &addr, ObArenaAllocator &allocator,
                                        char *&buf, int64_t &len)
{
  int ret = OB_SUCCESS;
  buf = nullptr;
  len = 0;
  if (store_ == nullptr) {
    ret = OB_NOT_INIT;
  } else if (!addr.is_valid() || !addr.is_local()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const local::TabletRootVisitor visitor([&](uint64_t, local::TabletRootKind kind,
                                               local::TabletStorageOwner,
                                               ::rust::Slice<const uint8_t> bytes) {
      const char *data = reinterpret_cast<const char *>(bytes.data());
      const int64_t size = bytes.size();
      int result = OB_SUCCESS;
      if (kind == local::TabletRootKind::Block || size != addr.size()
          || ob_crc64(data, size) != addr.local_checksum()) {
        result = OB_SEARCH_NOT_FOUND;
      } else if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(size)))) {
        result = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(buf, data, size);
        len = size;
      }
      return result;
    });
    ret = metadata_status(store_->handle().read_tablet_root(storage_tablet::schema(), addr.local_id(), visitor));
    if (OB_ENTRY_NOT_EXIST == ret) { ret = OB_SEARCH_NOT_FOUND; }
  }
  return ret;
}

int StorageMetaService::finish_block_recovery()
{
  const int ret = common::convert_block_status(blocks_->finish_marking());
  storage_io::BlockStats stats{};
  if (ret == OB_SUCCESS &&
      common::convert_block_status(blocks_->block_stats(stats)) == OB_SUCCESS &&
      stats.reclamation_failures > 0) {
    LOG_WARN("block reclamation failed during recovery", "failures", stats.reclamation_failures);
  }
  return ret;
}

int StorageMetaService::recover(bool bootstrap)
{
  int ret = OB_SUCCESS;
  omt::ObServerRuntimeMeta meta;
  int64_t initialized = 0;
  ret = store_->query(LocalRequest::select(storage_runtime::schema(),
      {storage_runtime::Initialized, storage_runtime::Payload}).eq(storage_runtime::Id, int64_t(0)),
      [&](LocalRowReader &row) { initialized = row.get_int64(0); return decode_record(row, 1, meta.runtime_config_); });
  if (bootstrap) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = row_store_status((*row_store_)->check_empty());
      // No prior recovery records may be paired with a newly formatted data file.
      for (const auto *schema : {&storage_ls::schema(), &storage_tablet::schema(), &storage_transaction_checkpoint::schema()}) {
        if (OB_FAIL(ret)) { break; }
        const int found = store_->query(LocalRequest::select(*schema, {0}).take(1),
            [](LocalRowReader &) { return OB_SUCCESS; });
        if (OB_ENTRY_NOT_EXIST != found) { ret = OB_SUCCESS == found ? OB_STATE_NOT_MATCH : found; break; }
      }
      if (OB_SUCC(ret)) { ret = finish_block_recovery(); }
    } else if (OB_SUCCESS == ret) {
      ret = OB_STATE_NOT_MATCH;
    }
  } else if (OB_FAIL(ret)) {
  } else if (initialized != 1) {
    ret = OB_STATE_NOT_MATCH;
  } else {
    meta.is_hidden_ = false;
    ObLSMeta ls_meta;
    ObSEArray<TabletLoadItem, 16> tablets;
    if (OB_FAIL(store_->query(LocalRequest::select(storage_ls::schema(), {storage_ls::Payload})
        .eq(storage_ls::Id, int64_t(0)), [&](LocalRowReader &row) { return decode_record(row, 0, ls_meta); }))) {
    } else if (OB_FAIL(runtime_->create_runtime(meta))) {
    } else if (OB_FAIL(server_service<ObLSService>()->replay_create_ls(ls_meta))) {
    } else {
      const local::TabletRootVisitor visitor([&](uint64_t tablet, local::TabletRootKind kind,
                                                 local::TabletStorageOwner owner,
                                                 ::rust::Slice<const uint8_t> bytes) {
        ObTabletID id(tablet);
        ObMetaDiskAddr addr;
        const char *data = reinterpret_cast<const char *>(bytes.data());
        int result = OB_SUCCESS;
        if (owner == local::TabletStorageOwner::Rust && kind != local::TabletRootKind::EmptyShell) {
          const auto root = (*row_store_)->tablet_root(tablet);
          result = row_store_status(root.status);
        }
        if (OB_SUCCESS != result) {
        } else if (kind == local::TabletRootKind::Block) {
          result = decode_record_bytes(data, bytes.size(), addr);
          if (OB_SUCCESS == result && !addr.is_block()) { result = OB_DESERIALIZE_ERROR; }
        } else {
          result = addr.set_local_addr(id.id(), bytes.size(), ob_crc64(data, bytes.size()));
        }
        if (OB_SUCCESS == result) { result = tablets.push_back(TabletLoadItem(ObTabletMapKey(id), addr)); }
        return result;
      });
      ret = metadata_status(store_->handle().visit_tablet_roots(storage_tablet::schema(), visitor));
    }
    TabletLoader loader(tablets, *blocks_);
    ObLS *ls = nullptr;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(loader.load(server_service<ObStartupAccelTaskHandler>()))) {
    } else if (OB_FAIL(finish_block_recovery())) {
    } else if (OB_FAIL(server_service<ObLSService>()->get_ls(ls))) {
    } else if (OB_FAIL(ls->finish_storage_meta_replay())) {
    } else if (OB_FAIL(server_service<ObLSService>()->finish_ls_recovery())) {
    } else if (OB_FAIL(server_service<ObLSService>()->online_ls())) {
    } else {
      runtime_->set_synced();
    }
  }
  LOG_INFO("finish loading local storage metadata", K(ret), K(bootstrap));
  return ret;
}
} } // namespace oceanbase::storage

namespace oceanbase::storage_io
{
PrimaryRedoStartup recovered_redo_capacity(storage::ObIServerRuntime &runtime) noexcept
{
  int64_t bytes = 0;
  const int code = runtime.get_server_log_disk_size(bytes);
  return {code == common::OB_SERVER_RUNTIME_NOT_READY ? common::OB_SUCCESS : code,
          code == common::OB_SUCCESS, bytes};
}
} // namespace oceanbase::storage_io
