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

#define USING_LOG_PREFIX BOOTSTRAP

#if defined(__EMSCRIPTEN__)
#include "common/ob_timeout_ctx.h"
#endif
#include "lib/stat/ob_diagnostic_info_guard.h"
#include <charconv>
#include "data_plane/access/ob_dml_table_plan.h"
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/blocksstable/ob_datum_row_iterator.h"
#include "data_plane/ob_i_dml_service.h"
#include "data_plane/ob_i_write_context_service.h"
#include "data_plane/transaction/ob_i_transaction_service.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "query/engine/basic/ob_pushdown_filter.h"
#include "rust/config.h"
#include "share/ob_share_util.h"
#include "rootserver/ob_bootstrap.h"
#include "rootserver/ob_runtime_ddl_service.h"
#include "share/rc/ob_server_runtime.h"

#include "rootserver/ob_table_creator.h"
#include "rootserver/ob_local_management_service.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "rootserver/ob_load_inner_table_schema_executor.h"
#include "src/logservice/ob_server_log_block_mgr.h"
#include "share/inner_table/ob_dump_inner_table_schema.h"
#include "storage/tx_storage/ob_ls_service.h" // for ObLSService
#include "lib/hash/ob_hashset.h"
#include "rootserver/ob_partition_creator.h"
#include "share/ob_version.h" // for get_package_and_svn
#include "share/ob_server_struct.h" // GCTX

namespace oceanbase
{

using namespace common;
using namespace obcall;
using namespace share;
using namespace share::schema;
using namespace storage;
namespace rootserver
{

ObBaseBootstrap::ObBaseBootstrap()
    : step_id_(0)
{
}

int ObBaseBootstrap::check_inner_stat() const
{
  int ret = OB_SUCCESS;
  return ret;
}

ObPreBootstrap::ObPreBootstrap()
  : ObBaseBootstrap(),
    stop_(false),
    begin_ts_(0)
{
}

int ObPreBootstrap::prepare_bootstrap(ObAddr &master_rs)
{
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_BOOTSTRAP_PREPARE_BEGIN, "bootstrap prepare begin.");
  begin_ts_ = ObTimeUtility::current_time();
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(check_server_is_empty())) {
  } else if (OB_FAIL(create_ls())) {
  } else {
    master_rs = GCTX.self_addr();
  }
  BOOTSTRAP_CHECK_SUCCESS();
  if (OB_FAIL(ret)) {
    LOG_DBA_ERROR_V2(OB_BOOTSTRAP_PREPARE_FAIL, ret, "bootstrap prepare fail. "
                     "you may find solutions in previous error logs or seek help from official technicians.");
  } else {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_PREPARE_SUCCESS, "bootstrap prepare success.");
  }
  return ret;
}

int ObPreBootstrap::create_ls()
{
  int ret = OB_SUCCESS;
  SERVER_MODULE_SCOPE {
    ObLSService *ls_svr = ::oceanbase::share::server_service<::oceanbase::storage::ObLSService>();
    if (OB_FAIL(check_inner_stat())) {
    } else if (OB_ISNULL(ls_svr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ls_svr->create_ls())) {
    } else {
      LOG_INFO("succeed to create ls");
    }
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObPreBootstrap::check_server_is_empty()
{
  int ret = OB_SUCCESS;
  bool is_server_empty = false;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(rootserver_local_runtime())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(rootserver_local_runtime()->check_server_empty(is_server_empty))) {
  } else if (!is_server_empty) {
    ret = OB_INIT_TWICE;
    LOG_WARN("cannot do bootstrap on not empty server", KR(ret));
  } else {
    GCTX.in_bootstrap_ = true;
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

bool ObBootstrap::TableIdCompare::operator() (const ObSimpleTableSchemaV2* left, const ObSimpleTableSchemaV2* right)
{
  bool bret = false;

  if (OB_ISNULL(left) || OB_ISNULL(right)) {
    ret_ = OB_INVALID_ARGUMENT;
    LOG_WARN_RET(ret_, "invalid argument", K_(ret), KP(left), KP(right));
  } else {
    bool left_is_sys_index = left->is_index_table() && is_sys_table(left->get_table_id());
    bool right_is_sys_index = right->is_index_table() && is_sys_table(right->get_table_id());
    uint64_t left_table_id = left->get_table_id();
    uint64_t left_data_table_id = left->get_data_table_id();
    uint64_t right_table_id = right->get_table_id();
    uint64_t right_data_table_id = right->get_data_table_id();
    if (!left_is_sys_index && !right_is_sys_index) {
      bret = left_table_id < right_table_id;
    } else if (left_is_sys_index && right_is_sys_index) {
      bret = left_data_table_id < right_data_table_id;
    } else if (left_is_sys_index) {
      if (left_data_table_id == right_table_id) {
        bret = true;
      } else {
        bret = left_data_table_id < right_table_id;
      }
    } else {
      if (left_table_id == right_data_table_id) {
        bret = false;
      } else {
        bret = left_table_id < right_data_table_id;
      }
    }
  }
  return bret;
}

ObBootstrap::ObBootstrap(
    ObDDLService &ddl_service,
    ObRuntimeDDLService &runtime_ddl_service)
  : ObBaseBootstrap(),
    ddl_service_(ddl_service),
    runtime_ddl_service_(runtime_ddl_service),
    begin_ts_(0)
{
}

int ObBootstrap::execute_bootstrap()
{
  int ret = OB_SUCCESS;
  bool already_bootstrap = true;
  ObArenaAllocator arena_allocator("InnerTableSchem", OB_MALLOC_MIDDLE_BLOCK_SIZE);
  ObSArray<ObTableSchema> table_schemas;
  begin_ts_ = ObTimeUtility::current_time();
  ObPartitionCreator partition_creator;

  BOOTSTRAP_LOG(INFO, "start do execute_bootstrap");

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(check_is_already_bootstrap(already_bootstrap))) {
  } else if (already_bootstrap) {
    ret = OB_INIT_TWICE;
    LOG_WARN("ob system is already bootstrap, cannot bootstrap again", K(ret));
  } else if (OB_FAIL(create_core_related_partitions())) {
  } else if (OB_FAIL(set_in_bootstrap())) {
  } else if (OB_FAIL(init_global_stat())) {
  } else if (OB_FAIL(construct_all_schema(table_schemas, arena_allocator))) {
  } else if (OB_FAIL(publish_sys_schema(table_schemas))) {
  } else if (OB_FAIL(partition_creator.init(this, &table_schemas))) {
  } else if (OB_FAIL(partition_creator.submit_create_partitions_task())) {
  } else {
    LOG_INFO("succeed to submit partition creator task", K(ret));
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(load_all_schema(ddl_service_, table_schemas))) {
    } else {
      BOOTSTRAP_CHECK_SUCCESS_V2("load_all_schema");
    }
  }

  // wait partition creator to create sys table partitions
  if (OB_SUCC(ret)) {
    int task_ret = OB_SUCCESS;
    if (OB_FAIL(partition_creator.wait_task_completion(task_ret))) {
    } else {
      LOG_INFO("succeed to wait partition creator task completion", KR(task_ret));
      ret = task_ret;
    }
  }

  if (FAILEDx(init_system_data())) {
  } else {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_BEGIN,
                    DBA_STEP_INC_INFO(bootstrap),
                    "bootstrap refresh all schema begin.");
  }
  if (FAILEDx(ddl_service_.refresh_schema(true, nullptr, &table_schemas))) {
    LOG_DBA_ERROR_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_FAIL, ret,
                     DBA_STEP_INC_INFO(bootstrap),
                     "bootstrap refresh all schema fail. [suggestion] you can: "
                     "1. Search previous error logs that may indicate the cause of this failure. "
                     "2. Check if other nodes are accessible via ssh. "
                     "2. Check whether other nodes can establish connections through sql client. "
                     "3. Check the alert.log on others node to see if there are other error logs.");
  } else {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_SUCCESS,
                    DBA_STEP_INC_INFO(bootstrap),
                    "bootstrap refresh all schema success.");
  }
  BOOTSTRAP_CHECK_SUCCESS_V2("refresh_schema");

  MANAGEMENT_EVENT_ADD("bootstrap", "bootstrap_succeed");
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::load_all_schema(
    ObDDLService &ddl_service,
    common::ObIArray<share::schema::ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  const int64_t begin_time = ObTimeUtility::current_time();
  LOG_INFO("start load all schemas", "table count", table_schemas.count());
  LOG_DBA_INFO_V2(OB_BOOTSTRAP_CREATE_ALL_SCHEMA_BEGIN,
                  DBA_STEP_INC_INFO(bootstrap),
                  "bootstrap create all schema begin.");
  ObLoadInnerTableSchemaExecutor executor;
  if (OB_FAIL(executor.init(table_schemas, get_cpu_count()))) {
  } else if (OB_FAIL(executor.execute())) {
  } else if (OB_FAIL(ObLoadInnerTableSchemaExecutor::load_schema_version(ddl_service.get_sql_proxy(),
          ObSchemaUtils::get_inner_table_core_schema_version(table_schemas),
          ObSchemaUtils::get_inner_table_sys_schema_version(table_schemas)))) {
  }
  LOG_INFO("finish load all schemas", KR(ret), "cost", ObTimeUtility::current_time() - begin_time);
  if (OB_FAIL(ret)) {
    LOG_DBA_ERROR_V2(OB_BOOTSTRAP_CREATE_ALL_SCHEMA_FAIL, ret,
                     DBA_STEP_INC_INFO(bootstrap),
                     "bootstrap create all schema fail. "
                     "you may find solutions in previous error logs or seek help from official technicians.");
  } else {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_CREATE_ALL_SCHEMA_SUCCESS,
                    DBA_STEP_INC_INFO(bootstrap),
                    "bootstrap create all schema success.");
  }
  return ret;
}

int ObBootstrap::generate_table_schema_array_for_create_partition(
    const share::schema::ObTableSchema &tschema,
    common::ObIArray<share::schema::ObTableSchema> &table_schema_array)
{
  int ret = OB_SUCCESS;
  table_schema_array.reset();
  const uint64_t table_id = tschema.get_table_id();
  int64_t tschema_idx = table_schema_array.count();

  if (OB_FAIL(table_schema_array.push_back(tschema))) {
  } else if (OB_FAIL(ObSysTableChecker::append_sys_table_index_schemas(
             table_id, table_schema_array))) {
  } else if (OB_FAIL(add_sys_table_lob_aux_table(table_id, table_schema_array))) {
  }
  return ret;
}

int ObBootstrap::prepare_create_partitions(
    ObTableCreator &creator,
    const share::schema::ObTableSchema &tschema,
    const common::hash::ObHashMap<uint64_t, const share::schema::ObTableSchema*> &table_id_to_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (tschema.has_partition()) {
    common::ObArray<const share::schema::ObTableSchema*> table_schema_ptrs;
    common::ObArray<bool> need_create_empty_majors;
    ObArray<uint64_t> index_tids;
    uint64_t lob_meta_table_id = 0;
    uint64_t lob_piece_table_id = 0;
    const uint64_t data_table_id = tschema.get_table_id();

    if (ObSysTableChecker::is_sys_table_has_index(data_table_id)
        && OB_FAIL(ObSysTableChecker::get_sys_table_index_tids(data_table_id, index_tids))) {
    } else if (!get_sys_table_lob_aux_table_id(data_table_id, lob_meta_table_id, lob_piece_table_id)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(table_schema_ptrs.push_back(&tschema))) {
    } else {
      for (int64_t j = 0; OB_SUCC(ret) && j < index_tids.count(); ++j) {
        const share::schema::ObTableSchema* schema_ptr = nullptr;
        if (OB_FAIL(table_id_to_schema.get_refactored(index_tids.at(j), schema_ptr))) {
        } else if (OB_FAIL(table_schema_ptrs.push_back(schema_ptr))) {
        }
      }
    }

    if (OB_SUCC(ret)) {
      const share::schema::ObTableSchema* lob_meta_schema_ptr = nullptr;
      const share::schema::ObTableSchema* lob_piece_schema_ptr = nullptr;
      if (OB_FAIL(table_id_to_schema.get_refactored(lob_meta_table_id, lob_meta_schema_ptr))) {
      } else if (OB_FAIL(table_schema_ptrs.push_back(lob_meta_schema_ptr))) {
      } else if (OB_FAIL(table_id_to_schema.get_refactored(lob_piece_table_id, lob_piece_schema_ptr))) {
      } else if (OB_FAIL(table_schema_ptrs.push_back(lob_piece_schema_ptr))) {
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < table_schema_ptrs.count(); ++j) {
          if (OB_FAIL(need_create_empty_majors.push_back(true))) {
          }
        }

      }
    }

    if (OB_SUCC(ret) && OB_FAIL(creator.add_create_tablets_of_tables_arg(
        table_schema_ptrs,
        DATA_CURRENT_VERSION,
        need_create_empty_majors/*need_create_empty_major_sstable*/))) {
      LOG_ERROR("fail to add create tablet arg", KR(ret));
    }
  }

  if (OB_SUCC(ret)) {
    LOG_INFO("succeed prepare create table partition with table schemas",
             "table_id", tschema.get_table_id(),
             "table_name", tschema.get_table_name());
  }

  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::prepare_create_partition(
    ObTableCreator &creator,
    const share::schema_create_func func)
{
  int ret = OB_SUCCESS;
  ObTableSchema tschema;
  if (OB_FAIL(check_inner_stat())) {
  } else if (NULL == func) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(func(tschema))) {
  } else if (tschema.has_partition()) {
    common::ObArray<share::schema::ObTableSchema> table_schema_array;
    common::ObArray<const share::schema::ObTableSchema*> table_schema_ptrs;
    common::ObArray<bool> need_create_empty_majors;
    if (OB_FAIL(generate_table_schema_array_for_create_partition(tschema, table_schema_array))) {
    } else if (OB_UNLIKELY(table_schema_array.count() < 1)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(table_schema_ptrs.reserve(table_schema_array.count()))
      || OB_FAIL(need_create_empty_majors.reserve(table_schema_array.count()))) {
    } else {
      for (int i = 0; i < table_schema_array.count() && OB_SUCC(ret); ++i) {
        if (OB_FAIL(table_schema_ptrs.push_back(&table_schema_array.at(i)))
          || OB_FAIL(need_create_empty_majors.push_back(true))) {
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(creator.add_create_tablets_of_tables_arg(
            table_schema_ptrs,
            DATA_CURRENT_VERSION,
            need_create_empty_majors/*need_create_empty_major_sstable*/))) {
    }
  }

  if (OB_SUCC(ret)) {
    LOG_INFO("succeed prepare create table partition",
             "table_id", tschema.get_table_id(),
             "table_name", tschema.get_table_name());
  }

  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

namespace
{
template <typename Work>
int with_bootstrap_transaction(Work work)
{
  int ret = OB_SUCCESS;
  auto *service = data_plane::query_transaction_service();
  transaction::ObTxDesc *tx = nullptr;
  transaction::ObTxParam options;
  int64_t deadline = 0;
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObShareUtil::get_abs_timeout(config::internal_sql_execute_timeout(), deadline))) {
  } else if (FALSE_IT(options.timeout_us_ = deadline - ObTimeUtility::current_time())) {
  } else if (options.timeout_us_ <= 0) {
    ret = OB_TIMEOUT;
  } else if (OB_FAIL(service->acquire_tx(tx))) {
  } else if (OB_FAIL(service->start_tx(*tx, options))) {
  } else {
    ret = work(*tx, deadline);
    const int finish = OB_SUCC(ret) ? service->commit_tx(*tx, deadline) : service->rollback_tx(*tx, deadline);
    if (OB_SUCCESS != finish) {
      LOG_WARN("finish bootstrap transaction failed", KR(ret), K(finish));
      if (OB_SUCC(ret)) {
        ret = finish;
      }
    }
  }
  if (nullptr != tx) {
    const int released = service->release_tx(*tx);
    if (OB_SUCCESS != released && OB_SUCC(ret)) {
      ret = released;
    }
  }
  return ret;
}
struct BootstrapStat
{
  const char *name;
  int64_t value;
  bool present = false;
};

ObString decimal_stat(int64_t value, char (&buffer)[32])
{
  const auto converted = std::to_chars(buffer, buffer + sizeof(buffer), value);
  return ObString(static_cast<int32_t>(converted.ptr - buffer), buffer);
}

// This key range has a single writer during bootstrap. Check already committed
// cells before inserting missing ones so retry cannot overwrite global state.
template <size_t N>
int read_bootstrap_stats(BootstrapStat (&stats)[N], transaction::ObTxDesc &tx,
    const ObTableSchema &schema, const transaction::ObTxReadSnapshot &snapshot,
    const ObIArray<uint64_t> &columns, ObIAllocator &arena, int64_t deadline, int64_t &row_id)
{
  using namespace data_plane;
  using namespace blocksstable;
  int ret = OB_SUCCESS;
  auto *service = share::server_service<ObITabletScan>();
  ObTableParam table_param(arena);
  ObTableScanParam scan;
  ObNewRange range;
  ObObj start[3];
  ObObj end[3];
  start[0].set_varchar("__all_global_stat");
  start[0].set_collation_type(schema.get_column_schema(columns.at(0))->get_collation_type());
  end[0] = start[0];
  for (int i = 1; i < 3; ++i) {
    start[i].set_min_value();
    end[i].set_max_value();
  }
  range.table_id_ = schema.get_table_id();
  range.start_key_.assign(start, 3);
  range.end_key_.assign(end, 3);
  range.border_flag_.set_inclusive_start();
  range.border_flag_.set_inclusive_end();
  scan.tablet_id_ = schema.get_tablet_id();
  scan.index_id_ = schema.get_table_id();
  scan.schema_version_ = schema.get_schema_version();
  scan.runtime_schema_version_ = OB_CORE_SCHEMA_VERSION;
  scan.timeout_ = deadline;
  scan.allocator_ = &arena;
  scan.scan_allocator_ = &arena;
  scan.table_param_ = &table_param;
  scan.reserved_cell_count_ = columns.count();
  scan.tx_id_ = tx_desc_id(&tx);
  scan.tx_seq_base_ = tx_desc_seq_base(&tx);
  ObNewRowIterator *iterator = nullptr;
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(scan.column_ids_.assign(columns))) {
  } else if (OB_FAIL(scan.key_ranges_.push_back(range))) {
  } else if (OB_FAIL(table_param.convert(schema, columns, sql::ObStoragePushdownFlag()))) {
  } else if (OB_FAIL(scan.snapshot_.assign(snapshot))) {
  } else if (OB_FAIL(service->table_scan(scan, iterator))) {
  }
  while (OB_SUCC(ret)) {
    ObDatumRow *row = nullptr;
    if (OB_FAIL(table_scan_next_datum_row(iterator, row))) {
    } else if (OB_ISNULL(row) || row->get_column_count() != columns.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const auto *cells = row->storage_datums_;
      const int64_t id = cells[1].get_int();
      if (id <= 0 || (row_id != 0 && row_id != id)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        row_id = id;
        for (auto &stat : stats) {
          if (cells[2].get_string() == ObString::make_string(stat.name)) {
            char buffer[32];
            if (cells[3].is_null() || cells[3].get_string() != decimal_stat(stat.value, buffer)) {
              ret = OB_STATE_NOT_MATCH;
              LOG_WARN("global stat differs from bootstrap value", "name", stat.name, K(row_id), KR(ret));
            } else {
              stat.present = true;
            }
            break;
          }
        }
      }
    }
  }
  if (ret == OB_ITER_END) {
    ret = OB_SUCCESS;
  }
  if (nullptr != iterator) {
    const int reverted = service->revert_scan_iter(iterator);
    if (OB_SUCC(ret)) {
      ret = reverted;
    }
  }
  return ret;
}

int write_bootstrap_global_stat(transaction::ObTxDesc &tx, int64_t deadline)
{
  using namespace data_plane;
  using namespace blocksstable;
  int ret = OB_SUCCESS;
  BootstrapStat stats[] = {
    {"core_schema_version", OB_CORE_SCHEMA_VERSION},
    {"sys_schema_version", OB_CORE_SCHEMA_VERSION},
    {"normal_schema_version", OB_CORE_SCHEMA_VERSION},
    {"baseline_schema_version", OB_INVALID_VERSION},
    {"snapshot_gc_scn", static_cast<int64_t>(SCN::min_scn().get_val_for_inner_table_field())},
    {"gc_schema_version", 0},
    {"ddl_epoch", 0},
    {"change_stream_applied_scn", 0},
    {"change_stream_min_dep_lsn", 0},
  };
  ObArenaAllocator arena("BootCoreStat");
  ObTableSchema schema(&arena);
  enum Field { TABLE_NAME, ROW_ID, COLUMN_NAME, CELL_VALUE, CREATED, MODIFIED, FIELD_COUNT };
  ObSEArray<uint64_t, FIELD_COUNT> projection;
  ObSEArray<uint64_t, FIELD_COUNT> columns;
  ObSEArray<ObColDesc, FIELD_COUNT> descriptors;
  int64_t slot[FIELD_COUNT]{};
  if (OB_FAIL(ObInnerTableSchema::all_core_table_schema(schema))) {
    return ret;
  }
  for (const char *name : {"table_name", "row_id", "column_name", "column_value", "gmt_create", "gmt_modified"}) {
    const auto *column = schema.get_column_schema(name);
    if (OB_ISNULL(column)) {
      return OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(projection.push_back(column->get_column_id()))) {
      return ret;
    }
  }
  // Scan output is caller-ordered. Writes into a complete row use physical order.
  if (OB_FAIL(schema.get_column_ids(descriptors))) {
    return ret;
  }
  if (descriptors.count() != FIELD_COUNT) {
    return OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; i < descriptors.count(); ++i) {
    const uint64_t id = descriptors.at(i).col_id_;
    int64_t field = 0;
    while (field < FIELD_COUNT && projection.at(field) != id) {
      ++field;
    }
    if (field == FIELD_COUNT) {
      return OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(columns.push_back(id))) {
      return ret;
    }
    slot[field] = i;
  }

  auto *transactions = query_transaction_service();
  auto *dml = share::server_service<ObIDmlService>();
  auto *writer = share::server_service<ObIWriteContextService>();
  transaction::ObTxReadSnapshot snapshot;
  ObDmlTablePlan plan(arena);
  ObWriteContext write_context;
  concurrent_control::ObWriteFlag flags;
  ObDmlExecution execution;
  ObDmlWriteSpec spec;
  spec.timeout_ = deadline;
  spec.schema_version_ = schema.get_schema_version();
  int64_t row_id = 0;
  prepare_tx_for_statement(tx);
  if (OB_ISNULL(transactions) || OB_ISNULL(dml) || OB_ISNULL(writer)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(transactions->get_read_snapshot(
      tx, transaction::ObTxIsolationLevel::RC, deadline, snapshot))) {
  } else if (OB_FAIL(read_bootstrap_stats(stats, tx, schema, snapshot, projection, arena, deadline, row_id))) {
  } else if (OB_FAIL(plan.build(&schema, OB_CORE_SCHEMA_VERSION, columns))) {
  } else if (OB_FAIL(writer->acquire_write_context(deadline, tx, snapshot, 0, flags, write_context))) {
  } else if (OB_FAIL(dml->prepare_execution(spec, plan, snapshot, arena, write_context, flags, execution))) {
  } else {
    const int64_t now = ObTimeUtility::current_time();
    ObDatumRow row;
    if (OB_FAIL(row.init(arena, columns.count()))) {
      return ret;
    }
    if (row_id == 0) {
      row_id = 1;
    }
    for (const auto &stat : stats) {
      if (stat.present) {
        continue;
      }
      char buffer[32];
      auto *cells = row.storage_datums_;
      const ObString name = ObString::make_string("__all_global_stat");
      const ObString column = ObString::make_string(stat.name);
      const ObString value = decimal_stat(stat.value, buffer);
      cells[slot[TABLE_NAME]].set_string(name.ptr(), name.length());
      cells[slot[ROW_ID]].set_int(row_id);
      cells[slot[COLUMN_NAME]].set_string(column.ptr(), column.length());
      cells[slot[CELL_VALUE]].set_string(value.ptr(), value.length());
      cells[slot[CREATED]].set_int(now);
      cells[slot[MODIFIED]].set_int(now);
      row.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
      ObSingleDatumRowIteratorWrapper rows(&row);
      int64_t affected = 0;
      if (OB_FAIL(dml->insert_rows(schema.get_tablet_id(), tx, execution, columns, &rows, affected))) {
        break;
      } else if (affected != 1) {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
    }
  }
  return ret;
}
} // namespace

int ObBootstrap::create_core_related_partitions()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(check_inner_stat())) {
  } else {
    ret = with_bootstrap_transaction([&](transaction::ObTxDesc &tx, int64_t) {
      int ret = OB_SUCCESS;
      ObTableCreator table_creator(SCN::base_scn());
      if (OB_FAIL(table_creator.init(false/*need_tablet_cnt_check*/))) {
      } else {
        // create core related table partitions
        for (int64_t i = 0; OB_SUCC(ret) && NULL != core_related_table_schema_creators[i]; ++i) {
          if (OB_FAIL(prepare_create_partition(
              table_creator, core_related_table_schema_creators[i]))) {
          }
        }
        // execute creating tablet
        if (OB_SUCC(ret)) {
          if (OB_FAIL(table_creator.execute_system(tx))) {
          }
        }
      }

      return ret;
    });
  }

  LOG_INFO("finish creating core related table partitions", K(ret));
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::get_core_related_table_ids(common::hash::ObHashSet<uint64_t> &table_id_set)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    int64_t table_count = ARRAYSIZEOF(core_related_table_schema_creators) - 1;
    if (table_count > 0) {
      if (OB_FAIL(table_id_set.create(hash::cal_next_prime(table_count)))) {
      } else {
        for (int64_t i = 0; OB_SUCC(ret) && i < table_count; ++i) {
          ObTableSchema table_schema;
          if (OB_FAIL(core_related_table_schema_creators[i](table_schema))) {
          } else if (OB_FAIL(table_id_set.set_refactored(table_schema.get_table_id()))) {
          }
        }
      }
    }
  }
  return ret;
}

int ObBootstrap::create_sys_table_partitions(const common::ObIArray<share::schema::ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
#if defined(__EMSCRIPTEN__)
  ObTimeoutCtx startup_timeout;
  if (!startup_timeout.is_timeout_set()
      && OB_FAIL(startup_timeout.set_timeout(5LL * 60 * 1000000))) {
    return ret;
  }
#endif
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ret = with_bootstrap_transaction([&](transaction::ObTxDesc &tx, int64_t) {
      int ret = OB_SUCCESS;
      ObTableCreator table_creator(SCN::base_scn());
      if (OB_FAIL(table_creator.init(false/*need_tablet_cnt_check*/))) {
      } else {
        // construct hashset table_id -> table_schema
        common::hash::ObHashMap<uint64_t, const share::schema::ObTableSchema*> table_id_to_schema;
        if (OB_SUCC(ret)) {
          if (OB_FAIL(table_id_to_schema.create(hash::cal_next_prime(table_schemas.count()), "TidToSchemaMap"))) {
          } else {
            for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); ++i) {
              if (OB_FAIL(table_id_to_schema.set_refactored(table_schemas.at(i).get_table_id(), &table_schemas.at(i)))) {
              }
            }
          }
        }

        if (OB_SUCC(ret)) {
          common::hash::ObHashSet<uint64_t> core_related_table_id_set;
          if (OB_FAIL(get_core_related_table_ids(core_related_table_id_set))) {
          } else {
            for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); ++i) {
              const share::schema::ObTableSchema &table_schema = table_schemas.at(i);
              const uint64_t table_id = table_schema.get_table_id();
              if (is_system_table(table_id)) {
                int exist_ret = core_related_table_id_set.exist_refactored(table_id);
                if (OB_HASH_EXIST == exist_ret) {
                  LOG_INFO("skip creating partition for core related table",
                    "table_name", table_schema.get_table_name(),
                    "table_id", table_id);
                } else if (OB_HASH_NOT_EXIST == exist_ret) {
                  if (OB_FAIL(prepare_create_partitions(table_creator, table_schema, table_id_to_schema))) {
                  }
                } else {
                  ret = exist_ret;
                }
              } else {
                LOG_INFO("skip creating partition for non-system table",
                  "table_name", table_schema.get_table_name(),
                  "table_id", table_id);
              }
            }
          }
        }

        if (OB_SUCC(ret)) {
          if (OB_FAIL(table_creator.execute_system(tx))) {
          }
        }
      }
      return ret;
    });
  }

  LOG_INFO("finish creating sys table partitions", K(ret));
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::add_sys_table_lob_aux_table(
    uint64_t data_table_id,
    ObIArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  if (is_system_table(data_table_id)) {
    HEAP_VARS_2((ObTableSchema, lob_meta_schema), (ObTableSchema, lob_piece_schema)) {
      if (OB_ALL_CORE_TABLE_TID == data_table_id) {
        // do nothing
      } else if (OB_FAIL(get_sys_table_lob_aux_schema(data_table_id, lob_meta_schema, lob_piece_schema))) {
      } else if (OB_FAIL(table_schemas.push_back(lob_meta_schema))) {
      } else if (OB_FAIL(table_schemas.push_back(lob_piece_schema))) {
      }
    }
  }
  return ret;
}

int ObBootstrap::construct_all_schema(ObSArray<ObTableSchema> &table_schemas, ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(ObSchemaUtils::construct_inner_table_schemas(table_schemas, allocator, true))) {
  } else if (OB_FAIL(ObSchemaUtils::generate_hard_code_schema_version(table_schemas))) {
  }

  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::publish_sys_schema(const ObSArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  ObMultiVersionSchemaService &schema_service = ddl_service_.get_schema_service();
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service.broadcast_runtime_schema(table_schemas))) {
  } else {
    LOG_INFO("successfully published sys schema");
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::check_is_already_bootstrap(bool &is_bootstrap)
{
  int ret = OB_SUCCESS;
  int64_t schema_version = OB_INVALID_VERSION;
  is_bootstrap = true;
  ObMultiVersionSchemaService &schema_service = ddl_service_.get_schema_service();
  ObSchemaGetterGuard guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service.get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(schema_version))) {
  } else if (OB_CORE_SCHEMA_VERSION == schema_version) {
    is_bootstrap = false;
  } else {
    // don't need to set ret
    //LOG_WARN("observer is bootstrap already", "schema_table_count", guard->get_table_count());
    LOG_WARN("observer is already bootstrap");
    //const bool is_verbose = false;
    //guard->print_info(is_verbose);
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::init_global_stat()
{
  int ret = OB_SUCCESS;
  ObSchemaStatusProxy *schema_status_proxy = GCTX.schema_status_proxy_;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_status_proxy)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(with_bootstrap_transaction(write_bootstrap_global_stat))) {
  } else {
    ObRefreshSchemaStatus runtime_status(OB_INVALID_TIMESTAMP, OB_INVALID_VERSION);
    ret = schema_status_proxy->set_runtime_schema_status(runtime_status);
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::create_system_runtime()
{
  int ret = OB_SUCCESS;
  ObServerRuntimeSchema runtime_schema;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    runtime_schema.set_schema_version(OB_CORE_SCHEMA_VERSION);

    if (OB_FAIL(runtime_schema.set_runtime_name(OB_SERVER_RUNTIME_NAME))) {
    } else if (OB_FAIL(runtime_schema.set_comment("server runtime"))) {
    } else if (OB_FAIL(runtime_ddl_service_.create_system_runtime(runtime_schema))) {
    }
  }

  LOG_INFO("create server runtime", K(ret), K(runtime_schema));
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::init_system_data()
{
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_BOOTSTRAP_CREATE_RUNTIME_BEGIN,
                  DBA_STEP_INC_INFO(bootstrap),
                  "bootstrap create server runtime begin.");
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(create_system_runtime())) {
  }
  if (OB_FAIL(ret)) {
    LOG_DBA_ERROR_V2(OB_BOOTSTRAP_CREATE_RUNTIME_FAIL, ret,
                     DBA_STEP_INC_INFO(bootstrap),
                     "bootstrap create server runtime failed. maybe some resources are not enough. "
                     "you may find solutions in previous error logs or seek help from official technicians.");
  } else {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_CREATE_RUNTIME_SUCCESS,
                    DBA_STEP_INC_INFO(bootstrap),
                    "bootstrap create server runtime success.");
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::set_in_bootstrap()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObMultiVersionSchemaService &multi_schema_service = ddl_service_.get_schema_service();
    ObSchemaService *schema_service = multi_schema_service.get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      schema_service->set_cluster_schema_status(
          ObClusterSchemaStatus::BOOTSTRAP_STATUS);
    }
  }
  return ret;
}

} // end namespace rootserver
} // end namespace oceanbase
