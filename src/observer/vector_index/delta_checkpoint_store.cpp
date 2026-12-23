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

#include <inttypes.h>
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "common/mysqlclient/ob_mysql_result.h"
#include "common/mysqlclient/ob_mysql_transaction.h"
#include "lib/checksum/ob_crc64.h"
#include "lib/utility/utility.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "share/ob_lob_access_utils.h"
#include "share/ob_server_struct.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
namespace observer
{
using namespace common;
using share::OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME;

namespace
{
// Keep each internal SQL statement bounded, including hex encoding. The primary
// key orders the chunks, so readers only need one chunk of LOB scratch space.
constexpr int64_t DELTA_CHUNK_BYTES = 1L << 20;

uint64_t checkpoint_checksum(const DeltaCheckpointKey &key, int64_t generation, const ObString &blob)
{
  const uint64_t binding[] = {key.index_id_, key.tablet_id_, static_cast<uint64_t>(key.base_version_),
                              key.fingerprint_, static_cast<uint64_t>(generation),
                              static_cast<uint64_t>(blob.length())};
  return ob_crc64(ob_crc64(binding, sizeof(binding)), blob.ptr(), blob.length());
}

int latest_generation(ObISQLClient &client, const DeltaCheckpointKey &key, int64_t before_generation,
                      bool for_update, int64_t &generation)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  generation = 0;
  SMART_VAR(ObMySQLProxy::MySQLResult, res) {
    sqlclient::ObMySQLResult *result = nullptr;
    if (OB_FAIL(sql.assign_fmt("SELECT generation FROM oceanbase.%s WHERE index_id=%" PRIu64
                               " AND tablet_id=%" PRIu64 " AND base_version=%" PRId64
                               " AND fingerprint=%" PRIu64 " AND generation<%" PRId64
                               " ORDER BY generation DESC,chunk_id DESC LIMIT 1%s",
                               OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, key.index_id_, key.tablet_id_,
                               key.base_version_, key.fingerprint_, before_generation,
                               for_update ? " FOR UPDATE" : ""))) {
    } else if (OB_FAIL(client.read(res, sql.ptr()))) {
    } else if (OB_ISNULL(result = res.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(result->next())) {
      if (OB_ITER_END == ret) { ret = OB_SUCCESS; }
    } else if (OB_FAIL(result->get_int("generation", generation))) {
    }
  }
  return ret;
}

int insert_chunks(ObMySQLTransaction &transaction, const DeltaCheckpointKey &key,
                  int64_t generation, const ObString &blob, uint64_t checksum)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  for (int64_t offset = 0; OB_SUCC(ret) && offset < blob.length(); offset += DELTA_CHUNK_BYTES) {
    sql.reuse();
    int64_t affected = 0;
    const int64_t bytes = std::min<int64_t>(blob.length() - offset, DELTA_CHUNK_BYTES);
    if (OB_FAIL(sql.append_fmt("INSERT INTO oceanbase.%s (index_id,tablet_id,base_version,fingerprint,"
                               "generation,chunk_id,payload_length,payload_checksum,payload) VALUES "
                               "(%" PRIu64 ",%" PRIu64 ",%" PRId64 ",%" PRIu64 ",%" PRId64 ",%" PRId64
                               ",%d,%" PRIu64 ",",
                               OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, key.index_id_, key.tablet_id_,
                               key.base_version_, key.fingerprint_, generation, offset / DELTA_CHUNK_BYTES,
                               blob.length(), checksum))) {
    } else if (OB_FAIL(sql_append_hex_escape_str(blob.ptr() + offset, bytes, sql))) {
    } else if (OB_FAIL(sql.append(")"))) {
    } else if (OB_FAIL(transaction.write(sql.ptr(), affected))) {
    } else if (affected != 1) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int read_chunk_payload(const ObObj &payload, int64_t expected, const ObLobReadOptions &options,
                       ObIAllocator &scratch, ObString &chunk)
{
  int ret = OB_SUCCESS;
  int64_t bytes = 0;
  // Check the locator before materializing any out-of-row data. A malformed
  // row must not turn the one-chunk scratch budget into an arbitrary allocation.
  ObLobLocatorV2 locator(payload.get_string(), payload.has_lob_header());
  if (!locator.is_valid(false) || OB_FAIL(locator.get_lob_data_byte_len(bytes)) || bytes != expected) {
    ret = OB_CHECKSUM_ERROR;
  } else if (OB_FAIL(lob_helper::read_real_string_data(&scratch, payload, chunk, &options))) {
  } else if (chunk.length() != expected) {
    ret = OB_CHECKSUM_ERROR;
  }
  return ret;
}

int read_chunks(sqlclient::ObMySQLResult &result, const DeltaCheckpointKey &key, int64_t generation,
                const ObLobReadOptions &options, ObIAllocator &allocator, ObString &blob)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator scratch("VecCkptLob");
  int64_t length = 0;
  uint64_t checksum = 0;
  int64_t copied = 0;
  char *buffer = nullptr;
  while (OB_SUCC(ret) && OB_SUCC(ret = result.next())) {
    scratch.reuse();
    int64_t chunk_id = 0;
    int64_t row_length = 0;
    uint64_t row_checksum = 0;
    ObObj payload;
    ObString chunk;
    if (OB_FAIL(result.get_int("chunk_id", chunk_id))) {
    } else if (OB_FAIL(result.get_int("payload_length", row_length))) {
    } else if (OB_FAIL(result.get_uint("payload_checksum", row_checksum))) {
    } else if (row_length <= 0 || row_length > DeltaCheckpointStore::MAX_BLOB_SIZE
               || chunk_id != copied / DELTA_CHUNK_BYTES || copied >= row_length
               || (copied > 0 && (row_length != length || row_checksum != checksum))) {
      ret = OB_CHECKSUM_ERROR;
    } else if (OB_FAIL(result.get_obj("payload", payload))) {
    } else if (OB_FAIL(read_chunk_payload(payload, std::min(row_length - copied, DELTA_CHUNK_BYTES),
                                          options, scratch, chunk))) {
    } else if (copied == 0 && OB_ISNULL(buffer = static_cast<char *>(allocator.alloc(row_length)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      length = row_length;
      checksum = row_checksum;
      MEMCPY(buffer + copied, chunk.ptr(), chunk.length());
      copied += chunk.length();
    }
  }
  if (ret == OB_ITER_END) {
    const ObString candidate(length, buffer);
    if (copied == 0 || copied != length || checkpoint_checksum(key, generation, candidate) != checksum) {
      ret = OB_CHECKSUM_ERROR;
    } else {
      blob = candidate;
      ret = OB_SUCCESS;
    }
  }
  if (ret != OB_SUCCESS && buffer != nullptr) {
    allocator.free(buffer);
  }
  return ret;
}
} // namespace

int DeltaCheckpointStore::publish(const DeltaCheckpointKey &key, int64_t generation, const ObString &blob)
{
  int ret = OB_SUCCESS;
  ObMySQLTransaction transaction;
  int64_t previous = 0;
  if (generation <= 0 || generation == INT64_MAX || blob.ptr() == nullptr
      || blob.length() <= 0 || blob.length() > MAX_BLOB_SIZE) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else {
    const uint64_t checksum = checkpoint_checksum(key, generation, blob);
    if (OB_FAIL(transaction.start(GCTX.sql_proxy_))) {
    } else if (OB_FAIL(latest_generation(transaction, key, INT64_MAX, true, previous))) {
    } else if (generation <= previous) {
      ret = OB_EAGAIN;
    } else if (OB_FAIL(insert_chunks(transaction, key, generation, blob, checksum))) {
    } else {
      // Immutable generations are published together with retirement of their
      // predecessors. A late task can never retire a newer base or generation.
      ObSqlString sql;
      int64_t affected = 0;
      if (OB_FAIL(sql.assign_fmt("DELETE FROM oceanbase.%s WHERE index_id=%" PRIu64
                                 " AND tablet_id=%" PRIu64 " AND (base_version<%" PRId64
                                 " OR (base_version=%" PRId64 " AND fingerprint=%" PRIu64
                                 " AND generation<%" PRId64 "))",
                                 OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, key.index_id_, key.tablet_id_,
                                 key.base_version_, key.base_version_, key.fingerprint_, previous))) {
      } else if (OB_FAIL(transaction.write(sql.ptr(), affected))) {
      }
    }
  }
  return transaction.handle_trans_in_the_end(ret);
}

int DeltaCheckpointStore::load(const DeltaCheckpointKey &key, int64_t before_generation,
                               ObIAllocator &allocator, ObString &blob, int64_t &generation)
{
  int ret = OB_SUCCESS;
  blob.reset();
  generation = 0;
  auto *service = share::server_service<share::ObPluginVectorIndexService>();
  if (OB_ISNULL(GCTX.sql_proxy_) || OB_ISNULL(service) || OB_ISNULL(service->get_lob_read_service())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(latest_generation(*GCTX.sql_proxy_, key, before_generation, false, generation))) {
  } else if (generation <= 0) {
    ret = OB_ENTRY_NOT_EXIST;
  } else {
    const ObLobReadOptions options(*service->get_lob_read_service());
    ObSqlString sql;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = nullptr;
      if (OB_FAIL(sql.assign_fmt("SELECT chunk_id,payload_length,payload_checksum,payload FROM oceanbase.%s "
                                 "WHERE index_id=%" PRIu64 " AND tablet_id=%" PRIu64
                                 " AND base_version=%" PRId64 " AND fingerprint=%" PRIu64
                                 " AND generation=%" PRId64 " ORDER BY chunk_id",
                                 OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, key.index_id_, key.tablet_id_,
                                 key.base_version_, key.fingerprint_, generation))) {
      } else if (OB_FAIL(GCTX.sql_proxy_->read(res, sql.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(read_chunks(*result, key, generation, options, allocator, blob))) {
      }
    }
  }
  return ret;
}

int DeltaCheckpointStore::purge_obsolete()
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  int64_t affected = 0;
  // Bound each timer tick even if a dropped database owned many indexes.
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(sql.assign_fmt("DELETE FROM oceanbase.%s WHERE NOT EXISTS "
                                    "(SELECT 1 FROM oceanbase.%s m JOIN oceanbase.%s t ON t.table_id=m.table_id "
                                    "WHERE m.tablet_id=%s.tablet_id AND m.table_id=%s.index_id "
                                    "AND t.database_id<>%" PRIu64 ") LIMIT 64",
                                    OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, share::OB_ALL_TABLET_TO_TABLE_TNAME,
                                    share::OB_ALL_TABLE_TNAME, OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME,
                                    OB_ALL_VECTOR_DELTA_CHECKPOINT_TNAME, OB_RECYCLEBIN_SCHEMA_ID))) {
  } else if (OB_FAIL(GCTX.sql_proxy_->write(sql.ptr(), affected))) {
  }
  return ret;
}

} // namespace observer
} // namespace oceanbase
