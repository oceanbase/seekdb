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
#pragma once

#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <vector>
#include "share/storage/local_store.h"
#include "share/resource/ob_server_runtime_config.h"
#include "storage/meta_mem/ob_meta_obj_struct.h"

namespace oceanbase::storage_io { struct BlockOwner; }
namespace oceanbase::transaction::transaction_rs {
struct EngineHandle;
struct RecoveryHandle;
struct StorageCommitHandle;
}
namespace oceanbase::share::schema { class ObTableSchema; }

namespace oceanbase { namespace storage {
class ObIServerRuntime;
class ObLSMeta;
class ObTablet;
class TabletBlockGroup;
struct TransactionRowCoverage;
struct NativeIndexVerification;
namespace tablet_storage_rs { struct StoreHandle; class ITabletImageReader; }

// Process-owned recovery state; the LocalStore is supplied by Observer.
class StorageMetaService
{
public:
  static StorageMetaService &get_instance();
  int init(ObIServerRuntime &runtime, share::LocalStore &store, storage_io::BlockOwner &blocks);
  int start(bool bootstrap);
  void stop() { ATOMIC_STORE(&is_started_, false); }
  void destroy();
  bool is_started() const { return ATOMIC_LOAD(&is_started_); }
  bool may_have_native_tablets() const { return ATOMIC_LOAD(&may_have_native_tablets_); }
  int get_reserved_size(int64_t &size) const;
  int commit_bootstrap();
  int write_resources(const share::ObServerRuntimeConfig &config);
  int update_ls_meta(const ObLSMeta &meta);
  int update_tablet(const ObTablet &tablet, const ObMetaDiskAddr &addr);
  int register_recovered_tablet(const ObTablet &tablet);
  int read_transaction_checkpoint(std::vector<uint8_t> &image);
  int write_transaction_checkpoint(uint64_t replay_lsn, ::rust::Slice<const uint8_t> image,
                                   bool refresh_at_same_lsn = false);
  int create_native_tablet(const ObTablet &tablet, ObMetaDiskAddr &addr, bool pending_backfill);
  int update_native_tablet(const ObTablet &tablet, ObMetaDiskAddr &addr);
  int apply_native_tablet_sequence(::rust::Slice<const uint8_t> payload);
  int apply_native_backfill_record(::rust::Slice<const uint8_t> payload, uint64_t commit_version);
  int finish_native_backfill(::rust::Slice<const uint8_t> payload,
      const transaction::transaction_rs::StorageCommitHandle &commit);
  int finish_native_backfill(::rust::Slice<const uint8_t> payload,
      const transaction::transaction_rs::RecoveryHandle &recovery, uint64_t lsn);
  int fork_native_tablet(const common::ObTabletID &source, const common::ObTabletID &target, uint64_t version,
      const transaction::transaction_rs::StorageCommitHandle &commit);
  int fork_native_tablet(const common::ObTabletID &source, const common::ObTabletID &target, uint64_t version,
      const transaction::transaction_rs::RecoveryHandle &recovery, uint64_t lsn);
  int import_native_tablet(const common::ObTabletID &id, tablet_storage_rs::ITabletImageReader &reader);
  int write_empty_shell_tablet(ObTablet *tablet, ObMetaDiskAddr &addr);
  int remove_tablet(const common::ObTabletID &id);
  int read_local_tablet(const ObMetaDiskAddr &addr, common::ObArenaAllocator &allocator,
                       char *&buf, int64_t &len);
  int get_native_row_store(const common::ObTabletID &id,
                           const tablet_storage_rs::StoreHandle *&store,
                           bool include_empty_shell = true) const;
  int index_backfill_state(const common::ObTabletID &id, bool &native, bool &published) const;
  int index_backfill_state(const common::ObIArray<common::ObTabletID> &tablets,
                           bool &native, bool &published) const;
  static int get_native_row_coverage(const tablet_storage_rs::StoreHandle &store,
                                     const common::ObTabletID &id, TransactionRowCoverage &coverage);
  static int get_native_major_sum(const tablet_storage_rs::StoreHandle &store, const common::ObTabletID &id,
                                  uint64_t cutoff, uint32_t column, uint64_t &version, double &sum);
  int verify_native_index(const share::schema::ObTableSchema &data,
                          const share::schema::ObTableSchema &index,
                          uint64_t version,
                          std::shared_ptr<NativeIndexVerification> &verification,
                          bool &applicable, bool redefinition = false) const;
  int compact_native_history(const transaction::transaction_rs::EngineHandle &engine) const;
private:
  StorageMetaService();
  ~StorageMetaService();
  int recover(bool bootstrap);
  int finish_block_recovery();
  int write_tablet(const common::ObTabletID &id, local::TabletRootKind kind, const share::LocalValue &payload);
  static int check_commit(int ret);
  int stage_tablet_root(uint64_t id, bool &inserted);
  void set_tablet_root(uint64_t id, const std::shared_ptr<TabletBlockGroup> &group);
  void discard_tablet_root(uint64_t id);
  std::mutex roots_mutex_;
  std::map<uint64_t, std::shared_ptr<TabletBlockGroup>> tablet_roots_;
  share::LocalStore *store_ = nullptr;
  storage_io::BlockOwner *blocks_ = nullptr;
  std::optional<::rust::Box<tablet_storage_rs::StoreHandle>> row_store_;
  ObIServerRuntime *runtime_ = nullptr;
  bool is_started_ = false;
  bool may_have_native_tablets_ = false;
  bool need_reserved_ = false;
};

#define STORAGE_META_SERVICE (oceanbase::storage::StorageMetaService::get_instance())
} } // namespace oceanbase::storage
