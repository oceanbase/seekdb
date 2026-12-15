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

#include "observer/change_stream/ob_change_stream_plugin.h"
#include "lib/hash/ob_hashset.h"
#include "lib/hash/ob_hashmap.h"
#include "observer/ob_inner_sql_connection.h"
#include "sql/engine/basic/ob_chunk_datum_store.h"
#include "observer/omt/ob_ai_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_ai_column_schema.h"
#include "share/tablet/ob_tablet_mapping_operator.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"

namespace oceanbase
{
namespace share
{
using namespace common;

namespace
{

class AIColumnPlugin final : public ObCSPlugin
{
public:
  int prepare(ObCSExecCtx &ctx) override;
  int process(ObIArray<ObCSRow> &, ObCSExecCtx &) override { return OB_SUCCESS; }
  int commit(ObMySQLTransaction &transaction) override;

private:
  int64_t scan_progress_scn_ = 0;
  sql::ObChunkDatumStore payloads_{"AIColPayload"};
  ObSEArray<omt::AIColumnResult, 4> results_;
};

int get_ai_connection(sqlclient::ObISQLConnectionGuard &holder, observer::ObInnerSQLConnection *&conn)
{
  int ret = OB_SUCCESS;
  if (conn == nullptr) {
    if (OB_FAIL(observer::ObInnerSQLConnection::create_connection_with_owned_session(false, 0, holder))) {
    } else if (OB_ISNULL(conn = static_cast<observer::ObInnerSQLConnection *>(holder.get_ptr()))) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int handle_ai_definition(schema::ObSchemaGetterGuard &guard, observer::ObInnerSQLConnection &writer,
                         const ObStoreRowkey &key, bool history)
{
  int ret = OB_SUCCESS;
  int64_t table_id = 0;
  int64_t column_id = 0;
  int64_t ddl_version = 0;
  int64_t loaded_version = 0;
  const schema::ObTableSchema *table = nullptr;
  const schema::ObAIColumnSchema *definition = nullptr;
  const schema::ObDatabaseSchema *database = nullptr;
  if (key.get_obj_cnt() != (history ? 3 : 2)) {
    ret = OB_INVALID_DATA;
  } else if (OB_FAIL(key.get_obj_ptr()[0].get_int(table_id))) {
  } else if (OB_FAIL(key.get_obj_ptr()[1].get_int(column_id))) {
  } else if (history && OB_FAIL(key.get_obj_ptr()[2].get_int(ddl_version))) {
  } else if (OB_FAIL(guard.get_schema_version(loaded_version))) {
  } else if (loaded_version < ddl_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(guard.get_table_schema(table_id, table))) {
  } else if (table == nullptr || table->is_in_recyclebin()
             || (definition = table->get_ai_column_schema(column_id)) == nullptr) {
    // A committed DROP supersedes the scan.
  } else if (OB_FAIL(guard.get_database_schema(table->get_database_id(), database))) {
  } else if (OB_ISNULL(database)) {
    ret = OB_SCHEMA_ERROR;
  } else if (!database->is_in_recyclebin()) {
    // An activation event also recovers definitions whose DDL preceded log retention.
    ObSqlString query;
    bool needs_scan = false;
    {
      ObISQLClient::ReadResult result;
      sqlclient::ObMySQLResult *rows = nullptr;
      if (OB_FAIL(query.assign_fmt("SELECT 1 FROM oceanbase.%s WHERE table_id=%ld AND column_id=%ld"
                                   " AND spec_version=%ld AND scan_spec<spec_version",
                                   OB_ALL_AI_COLUMN_TNAME, table_id, column_id, definition->get_spec_version()))) {
      } else if (OB_FAIL(writer.execute_read(query.string(), result))) {
      } else if (OB_ISNULL(rows = result.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(rows->next())) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
        }
      } else {
        needs_scan = true;
      }
    }
    if (OB_SUCC(ret) && needs_scan) {
      ret = omt::scan_ai_column_baseline(writer, *database, *table, *definition);
    }
  }
  return ret;
}

struct ChangedRowKey
{
  ObTabletID tablet_;
  ObStoreRowkey key_;
  int hash(uint64_t &value) const
  {
    value = key_.murmurhash(tablet_.hash());
    return OB_SUCCESS;
  }
  bool operator==(const ChangedRowKey &other) const { return tablet_ == other.tablet_ && key_ == other.key_; }
};

using TabletSchemas = hash::ObHashMap<uint64_t, const schema::ObTableSchema *, hash::NoPthreadDefendMode>;

int get_ai_table_schema(schema::ObSchemaGetterGuard &guard, const ObTabletID &tablet,
                        TabletSchemas &cache, const schema::ObTableSchema *&table)
{
  int ret = cache.get_refactored(tablet.id(), table);
  if (ret == OB_HASH_NOT_EXIST) {
    ObSEArray<ObTabletID, 1> ids;
    ObSEArray<ObTabletTablePair, 1> mapping;
    table = nullptr;
    if (OB_FAIL(ids.push_back(tablet))) {
    } else if (OB_FAIL(ObTabletMappingTableOperator::batch_get(*GCTX.sql_proxy_, ids, mapping))) {
      if (ret == OB_ITEM_NOT_MATCH) {
        ret = OB_SUCCESS;
      }
    } else if (mapping.count() != 1) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(guard.get_table_schema(mapping.at(0).get_table_id(), table))) {
    }
    if (OB_SUCC(ret)) {
      ret = cache.set_refactored(tablet.id(), table);
    }
  }
  return ret;
}

int AIColumnPlugin::prepare(ObCSExecCtx &ctx)
{
  int ret = OB_SUCCESS;
  schema::ObSchemaGetterGuard guard;
  sqlclient::ObISQLConnectionGuard connection;
  observer::ObInnerSQLConnection *conn = nullptr;
  ObArenaAllocator scratch("AIColRequest");
  TabletSchemas tables;
  if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard_with_version_in_inner_table(guard))) {
    return ret;
  } else if (OB_FAIL(tables.create(32, "AIColTable"))) {
    return ret;
  }
  for (int64_t slice = 0; OB_SUCC(ret) && slice < ctx.sub_tasks_.count(); ++slice) {
    const auto &rows = ctx.sub_tasks_.at(slice).get_rows();
    if (rows.empty()) {
      continue;
    }
    hash::ObHashSet<ChangedRowKey, hash::NoPthreadDefendMode> seen;
    if (OB_FAIL(seen.create(rows.count(), ObMemAttr("AIColKeys")))) {
      break;
    }
    for (int64_t i = rows.count() - 1; OB_SUCC(ret) && i >= 0; --i) {
      const auto &row = rows.at(i);
      if (row.is_ai_definition_change_ || row.is_ai_scan_progress_) {
        if (row.is_ai_scan_progress_) {
          scan_progress_scn_ = ctx.max_commit_scn_;
        }
        if (OB_FAIL(get_ai_connection(connection, conn))) {
        } else if (OB_FAIL(handle_ai_definition(guard, *conn, row.rowkey_, row.is_ai_definition_change_))) {
          LOG_WARN("failed to scan AI column after definition change", KR(ret), K(row.commit_version_));
        }
        continue;
      }
      // Traverse newest first and retain deletes in the set to suppress older values.
      const ChangedRowKey key{row.tablet_id_, row.rowkey_};
      const int insert_ret = seen.set_refactored(key, 0);
      if (insert_ret == OB_HASH_EXIST) {
        continue;
      } else if (OB_FAIL(insert_ret)) {
        break;
      } else if (row.dml_flag_ == blocksstable::DF_DELETE) {
        continue;
      }
      const schema::ObTableSchema *table = nullptr;
      const schema::ObDatabaseSchema *database = nullptr;
      if (OB_FAIL(get_ai_table_schema(guard, row.tablet_id_, tables, table))) {
      } else if (table == nullptr || table->is_in_recyclebin() || table->get_ai_column_schema_count() == 0) {
      } else if (OB_FAIL(guard.get_database_schema(table->get_database_id(), database))) {
      } else if (OB_ISNULL(database)) {
        ret = OB_SCHEMA_ERROR;
      } else if (!database->is_in_recyclebin()) {
        if (OB_FAIL(get_ai_connection(connection, conn))) {
          LOG_WARN("failed to open AI evaluation connection", KR(ret));
        }
        for (int64_t col = 0; OB_SUCC(ret) && col < table->get_ai_column_schema_count(); ++col) {
          const auto *definition = table->get_ai_column_schema_by_idx(col);
          scratch.reuse();
          omt::AIColumnResult result{};
          bool publish = false;
          if (OB_ISNULL(definition)) {
            ret = OB_SCHEMA_ERROR;
          } else if (OB_FAIL(omt::evaluate_ai_column_change(*conn, *database, *table, *definition,
                                                            row.rowkey_, scratch,
                                                            result, publish))) {
          } else if (publish) {
            ObDatum values[2];
            values[0].set_string(result.request_hex_);
            values[1].set_string(result.result_hex_);
            if (!payloads_.is_inited() && OB_FAIL(payloads_.init(32L * 1024 * 1024))) {
            } else if (results_.empty() && OB_FAIL(payloads_.alloc_dir_id())) {
            } else if (OB_FAIL(payloads_.add_row(values, 2, 0, nullptr))) {
            } else {
              result.request_hex_.reset();
              result.result_hex_.reset();
              ret = results_.push_back(result);
            }
          }
        }
      }
    }
  }
  if (OB_SUCC(ret) && payloads_.is_inited()) {
    ret = payloads_.finish_add_row();
  }
  return ret;
}

int AIColumnPlugin::commit(ObMySQLTransaction &transaction)
{
  int ret = OB_SUCCESS;
  if (results_.empty() && scan_progress_scn_ == 0) {
    return ret;
  }
  auto *conn = static_cast<observer::ObInnerSQLConnection *>(transaction.get_connection());
  if (OB_ISNULL(conn)) {
    return OB_ERR_UNEXPECTED;
  }
  auto &session = conn->get_session();
  const bool internal = session.is_ai_column_internal_dml();
  session.set_ai_column_internal_dml(true);
  sql::ObChunkDatumStore::Iterator payloads;
  if (!results_.empty()) {
    ret = payloads_.begin(payloads);
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < results_.count(); ++i) {
    const sql::ObChunkDatumStore::StoredRow *row = nullptr;
    if (OB_FAIL(payloads.get_next_row(row))) {
    } else if (OB_ISNULL(row) || row->cnt_ != 2) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      omt::AIColumnResult result = results_.at(i);
      result.request_hex_ = row->cells()[0].get_string();
      result.result_hex_ = row->cells()[1].get_string();
      ret = omt::publish_ai_column_change(*conn, result);
    }
  }
  if (OB_SUCC(ret) && scan_progress_scn_ > 0) {
    ObSqlString advance;
    int64_t affected_rows = 0;
    if (!server_is_write_enabled() || !is_primary_role(server_role())) {
      ret = OB_NOT_MASTER;
    } else if (OB_FAIL(advance.assign_fmt("UPDATE oceanbase.%s SET backfilled_spec=scan_spec"
                                          " WHERE backfilled_spec<scan_spec AND scan_spec=spec_version"
                                          " AND scan_fence>0 AND scan_fence<=%ld",
                                          OB_ALL_AI_COLUMN_TNAME, scan_progress_scn_))) {
    } else if (OB_FAIL(conn->execute_write(advance.string(), affected_rows))) {
    }
  }
  session.set_ai_column_internal_dml(internal);
  return ret;
}
} // namespace

ObCSPlugin *create_ai_column_plugin()
{
  return OB_NEW(AIColumnPlugin, ObMemAttr("AIColumnBatch"));
}
} // namespace share
} // namespace oceanbase
