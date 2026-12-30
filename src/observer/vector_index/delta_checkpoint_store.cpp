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

#include "observer/vector_index/delta_checkpoint_store.h"

#include <charconv>
#include <inttypes.h>
#include "lib/checksum/ob_crc64.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "observer/vector_index/ob_vector_index_async_task_util.h"
#include "share/lob/ob_lob_text_iter_context.h"
#include "share/ob_ddl_error_message_table_operator.h"
#include "share/ob_i_lob_read_service.h"
#include "share/ob_lob_access_utils.h"
#include "share/ob_server_struct.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/lob/ob_lob_util.h"
#include "storage/tx/ob_trans_service.h"
#include "storage/tx_storage/ob_access_service.h"

namespace oceanbase
{
namespace observer
{
using namespace common;
using namespace share;

namespace
{
// The snapshot tablet is already scoped to one index partition. Delta keys
// sort after numeric Base part keys and carry the binding for a single LOB.
constexpr char DELTA_PREFIX[] = "zdelta_";
// zdelta_<19 decimal SCN digits>_<16 hex fingerprint digits>_<16 hex CRC digits>
constexpr int64_t GENERATION_START = sizeof(DELTA_PREFIX) - 1;
constexpr int64_t FINGERPRINT_START = GENERATION_START + 19 + 1;
constexpr int64_t CHECKSUM_START = FINGERPRINT_START + 16 + 1;
constexpr int64_t DELTA_KEY_LENGTH = CHECKSUM_START + 16;

struct CheckpointRow
{
  ObString key_{};
  ObString locator_{};
  int64_t generation_ = 0;
  uint64_t checksum_ = 0;
};

uint64_t checkpoint_checksum(const DeltaCheckpointKey &key, int64_t generation, const ObString &blob)
{
  const uint64_t binding[] = {key.index_id_, key.tablet_id_, static_cast<uint64_t>(key.base_version_),
                              key.fingerprint_, static_cast<uint64_t>(generation),
                              static_cast<uint64_t>(blob.length())};
  return ob_crc64(ob_crc64(binding, sizeof(binding)), blob.ptr(), blob.length());
}

template <typename T>
bool parse_field(const char *begin, const char *end, int base, T &value)
{
  const auto result = std::from_chars(begin, end, value, base);
  return result.ec == std::errc{} && result.ptr == end;
}

int find_checkpoint(ObPluginVectorIndexAdaptor &adapter, SCN read_scn, const DeltaCheckpointKey &key,
                    int64_t before, ObIAllocator &allocator, CheckpointRow &best)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator scratch("VecCkptScan");
  storage::ObTableScanParam scan;
  schema::ObTableParam table(scratch);
  ObNewRowIterator *iter = nullptr;
  auto *access = server_service<storage::ObAccessService>();
  if (OB_ISNULL(access)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adapter, read_scn,
                 schema::INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL, scratch, scratch, scan, table, iter))) {
  } else {
    auto *rows = static_cast<storage::ObTableScanIterator *>(iter);
    blocksstable::ObDatumRow *row = nullptr;
    while (OB_SUCC(ret) && OB_SUCCESS == (ret = rows->get_next_row(row))) {
      if (OB_ISNULL(row) || row->get_column_count() < 2) {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
      const ObString raw = row->storage_datums_[0].get_string();
      const char *data = raw.ptr();
      int64_t generation = 0;
      uint64_t fingerprint = 0;
      uint64_t checksum = 0;
      if (raw.length() != DELTA_KEY_LENGTH || !DeltaCheckpointStore::is_delta_key(raw)
          || data[FINGERPRINT_START - 1] != '_' || data[CHECKSUM_START - 1] != '_'
          || !parse_field(data + GENERATION_START, data + FINGERPRINT_START - 1, 10, generation)
          || !parse_field(data + FINGERPRINT_START, data + CHECKSUM_START - 1, 16, fingerprint)
          || fingerprint != key.fingerprint_
          || !parse_field(data + CHECKSUM_START, data + DELTA_KEY_LENGTH, 16, checksum)
          || generation >= before || generation <= best.generation_) {
        continue;
      }
      // The iterator reuses its row buffer. Only materialize the chosen LOB after the scan.
      if (OB_FAIL(ob_write_string(allocator, raw, best.key_))) {
      } else if (OB_FAIL(ob_write_string(allocator, row->storage_datums_[1].get_string(), best.locator_))) {
      } else {
        best.generation_ = generation;
        best.checksum_ = checksum;
      }
    }
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }
  }
  if (iter != nullptr && access != nullptr) {
    access->revert_scan_iter(iter);
  }
  return ret;
}

// DROP INDEX cleans the snapshot LOBs before dropping the auxiliary tables.
// Its task targets the Delta Buffer ID while the auxiliary schemas can still
// look readable. Do not commit another LOB into a retiring snapshot tablet.
int check_publish_target(const DeltaCheckpointKey &key)
{
  int ret = OB_SUCCESS;
  schema::ObSchemaGetterGuard guard;
  const schema::ObTableSchema *index = nullptr;
  ObDDLErrorMessageTableOperator::ObDDLErrorInfo task;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(schema::ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_table_schema(key.index_id_, index))) {
  } else if (OB_ISNULL(index) || index->is_in_deleting() || index->is_in_recyclebin()) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(ObDDLErrorMessageTableOperator::get_index_task_info(*GCTX.sql_proxy_, *index, task))) {
    if (OB_ITER_END == ret) {
      ret = OB_SUCCESS;
    }
  } else {
    ret = OB_EAGAIN;
  }
  return ret;
}
} // namespace

bool DeltaCheckpointStore::is_delta_key(const ObString &key)
{
  return key.prefix_match(ObString::make_string(DELTA_PREFIX));
}

int DeltaCheckpointStore::publish(ObPluginVectorIndexAdaptor &adapter, const DeltaCheckpointKey &key,
                                  int64_t generation, const ObString &blob)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("VecCkptWrite");
  transaction::ObTxDesc *tx_desc = nullptr;
  transaction::ObTxReadSnapshot snapshot;
  auto *txs = server_service<transaction::ObTransService>();
  const int64_t timeout = ObTimeUtility::current_time() + storage::ObInsertLobColumnHelper::LOB_TX_TIMEOUT;
  if (generation <= 0 || blob.empty() || blob.length() > MAX_BLOB_SIZE) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(txs)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(storage::ObInsertLobColumnHelper::start_trans(false, timeout, tx_desc))) {
  } else {
    CheckpointRow previous;
    char buffer[DELTA_KEY_LENGTH + 1];
    int64_t pos = 0;
    if (OB_ISNULL(tx_desc)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(txs->get_read_snapshot(*tx_desc, transaction::ObTxIsolationLevel::RC, timeout, snapshot))) {
    } else if (OB_FAIL(find_checkpoint(adapter, snapshot.version(), key, INT64_MAX, arena, previous))) {
    } else if (previous.generation_ >= generation) {
      ret = OB_EAGAIN;
    } else if (OB_FAIL(databuff_printf(buffer, sizeof(buffer), pos, "%s%019" PRId64 "_%016" PRIx64 "_%016" PRIx64,
                                       DELTA_PREFIX, generation, key.fingerprint_, checkpoint_checksum(key, generation, blob)))) {
    } else {
      DeltaSnapshotRow delta{ObString(pos, buffer), blob, previous.key_};
      VectorSnapshotWriter writer(arena);
      storage::ObDMLBaseParam dml;
      storage::ObStoreCtxGuard guard;
      dml.store_ctx_guard_ = &guard;
      ret = writer.write(adapter, tx_desc, snapshot, dml, &delta);
    }
    if (OB_SUCC(ret)) {
      ret = check_publish_target(key);
    }
    const int end_ret = storage::ObInsertLobColumnHelper::end_trans(tx_desc, ret != OB_SUCCESS, timeout);
    if (OB_SUCC(ret)) {
      ret = end_ret;
    }
  }
  return ret;
}

bool DeltaCheckpointStore::has_candidate(ObPluginVectorIndexAdaptor &adapter, SCN read_scn,
                                         const DeltaCheckpointKey &key)
{
  ObArenaAllocator arena("VecCkptProbe");
  CheckpointRow candidate;
  return OB_SUCCESS == find_checkpoint(adapter, read_scn, key, INT64_MAX, arena, candidate)
      && candidate.generation_ > 0;
}

int DeltaCheckpointStore::load(ObPluginVectorIndexAdaptor &adapter, SCN read_scn, const DeltaCheckpointKey &key,
                               int64_t before_generation, ObIAllocator &allocator, ObString &blob, int64_t &generation)
{
  const int64_t start = ObTimeUtility::current_time();
  int ret = OB_SUCCESS;
  blob.reset();
  generation = 0;
  CheckpointRow candidate;
  auto *service = server_service<ObPluginVectorIndexService>();
  if (OB_ISNULL(service) || OB_ISNULL(service->get_lob_read_service())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(find_checkpoint(adapter, read_scn, key, before_generation, allocator, candidate))) {
  } else if (candidate.generation_ == 0) {
    ret = OB_ENTRY_NOT_EXIST;
  } else {
    generation = candidate.generation_;
    const ObLobReadOptions options(*service->get_lob_read_service());
    ObLobLocatorV2 locator(candidate.locator_, true);
    int64_t bytes = 0;
    blob = candidate.locator_;
    if (blob.empty() || !locator.is_valid(false) || OB_FAIL(locator.get_lob_data_byte_len(bytes))
        || bytes <= 0 || bytes > MAX_BLOB_SIZE) {
      ret = OB_INVALID_DATA;
    } else if (!locator.has_inrow_data() && locator.is_persist_lob() && bytes >= 1_MB) {
      ObArenaAllocator scratch("VecDeltaRead");
      ObLobTextIterCtx context(locator, *options.read_service_, options.timeout_ts_, &allocator);
      context.init();
      context.prefetch_adjacent_blocks_ = true;
      if (OB_FAIL(options.read_service_->get_outrow_lob_full_data(context, CS_TYPE_BINARY, true, true, &scratch))) {
      } else {
        blob.assign_ptr(context.buff_, context.content_byte_len_);
      }
      context.reuse();
    } else {
      ret = lob_helper::read_real_string_data(&allocator, ObLongTextType, CS_TYPE_BINARY, true, blob, &options);
    }
    if (OB_SUCC(ret) && (bytes != blob.length() || checkpoint_checksum(key, generation, blob) != candidate.checksum_)) {
      ret = OB_INVALID_DATA;
    }
    const int64_t load_us = ObTimeUtility::current_time() - start;
    LOG_INFO("HNSW delta checkpoint load", K(ret), K(key.index_id_), K(generation), K(bytes), K(load_us));
  }
  return ret;
}
} // namespace observer
} // namespace oceanbase
