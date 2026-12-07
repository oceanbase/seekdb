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
#include <new>
#include "rust/config.h"
#include "rust/table_access.h"
#include "share/ob_share_util.h"
#include "rootserver/ob_bootstrap.h"
#include "lib/container/ob_array_wrap.h"
#include "share/ob_core_table_cells.h"
#include "share/ob_schema_status_proxy.h"
#include "rootserver/ob_runtime_ddl_service.h"
#include "rootserver/ob_ddl_service_launcher.h"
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

int ObBootstrap::execute_bootstrap(share::DdlJournalVersions &operation_versions,
    const table_access::RuntimeVariableInputs &variables)
{
  begin_ts_ = ObTimeUtility::current_time();
  BOOTSTRAP_LOG(INFO, "start do execute_bootstrap");
  table_access::CatalogBootstrap storage(*this, operation_versions);
  int ret = storage.valid()
      ? table_access::bootstrap_system_catalog(
          storage, OB_CORE_SCHEMA_VERSION, config::internal_sql_execute_timeout(), variables)
      : OB_ALLOCATE_MEMORY_FAILED;
  if (OB_SUCC(ret)) {
    MANAGEMENT_EVENT_ADD("bootstrap", "bootstrap_succeed");
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::load_all_schema(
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
  } else if (OB_FAIL(table_access::publish_bootstrap_versions(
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
int write_bootstrap_global_stat()
{
  CoreTableCell stats[] = {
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
  const ObArrayWrap<CoreTableCell> cells(stats, ARRAYSIZEOF(stats));
  return seed_core_table_cells("__all_global_stat", cells);
}
} // namespace

int ObBootstrap::create_core_related_partitions()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(check_inner_stat())) {
  } else {
    ret = with_catalog_write_transaction([&](transaction::ObTxDesc &tx, int64_t) {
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
    ret = with_catalog_write_transaction([&](transaction::ObTxDesc &tx, int64_t) {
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

int ObBootstrap::read_catalog_version(int64_t &schema_version)
{
  int ret = OB_SUCCESS;
  ObMultiVersionSchemaService &schema_service = ddl_service_.get_schema_service();
  ObSchemaGetterGuard guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service.get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(schema_version))) {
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
  } else if (OB_FAIL(write_bootstrap_global_stat())) {
  } else {
    ObRefreshSchemaStatus runtime_status(OB_INVALID_TIMESTAMP, OB_INVALID_VERSION);
    ret = schema_status_proxy->set_runtime_schema_status(runtime_status);
  }
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::prepare_system_runtime_schema(ObServerRuntimeSchema &runtime_schema)
{
  runtime_schema.set_schema_version(OB_CORE_SCHEMA_VERSION);
  const int ret = runtime_schema.set_runtime_name(OB_SERVER_RUNTIME_NAME);
  return ret == OB_SUCCESS ? runtime_schema.set_comment("server runtime") : ret;
}

int ObBootstrap::create_system_runtime(
    const ObIArray<ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables)
{
  int ret = OB_SUCCESS;
  ObServerRuntimeSchema runtime_schema;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(prepare_system_runtime_schema(runtime_schema))) {
  } else if (OB_FAIL(runtime_ddl_service_.create_system_runtime(runtime_schema, table_schemas, variables))) {
  }

  LOG_INFO("create server runtime", K(ret), K(runtime_schema));
  BOOTSTRAP_CHECK_SUCCESS();
  return ret;
}

int ObBootstrap::init_system_data(
    const ObIArray<ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables)
{
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_BOOTSTRAP_CREATE_RUNTIME_BEGIN,
                  DBA_STEP_INC_INFO(bootstrap),
                  "bootstrap create server runtime begin.");
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(create_system_runtime(table_schemas, variables))) {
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

namespace oceanbase::table_access
{

struct CatalogBootstrap::State
{
  State(rootserver::ObBootstrap &service, share::DdlJournalVersions &versions)
    : bootstrap(service), journal(versions),
      arena("InnerTableSchem", OB_MALLOC_MIDDLE_BLOCK_SIZE)
  {}

  rootserver::ObBootstrap &bootstrap;
  share::DdlJournalVersions &journal;
  common::ObArenaAllocator arena;
  common::ObSArray<share::schema::ObTableSchema> schemas;
  common::ObArray<share::ObLoadInnerTableSchemaInfo> rows;
  rootserver::ObPartitionCreator tablets;
};

CatalogBootstrap::CatalogBootstrap(rootserver::ObBootstrap &bootstrap,
                                   share::DdlJournalVersions &journal) noexcept
  : state_(new (std::nothrow) State(bootstrap, journal))
{}

CatalogBootstrap::~CatalogBootstrap() = default;

bool CatalogBootstrap::valid() const noexcept
{
  return state_ != nullptr;
}

int32_t CatalogBootstrap::read_catalog_version(int64_t &version) noexcept
{
  return state_->bootstrap.read_catalog_version(version);
}

int32_t CatalogBootstrap::create_core_tablets() noexcept
{
  return state_->bootstrap.create_core_related_partitions();
}

int32_t CatalogBootstrap::enter_catalog_bootstrap() noexcept
{
  return state_->bootstrap.set_in_bootstrap();
}

int32_t CatalogBootstrap::seed_global_catalog() noexcept
{
  return state_->bootstrap.init_global_stat();
}

int32_t CatalogBootstrap::prepare_system_definitions() noexcept
{
  int ret = state_->bootstrap.construct_all_schema(state_->schemas, state_->arena);
  if (OB_SUCC(ret)) {
    // Finishing bootstrap writes the journal using the original tablet versions.
    for (const auto &schema : state_->schemas) {
      state_->journal.observe(schema);
    }
    if (!state_->journal.valid()) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int32_t CatalogBootstrap::publish_system_definitions() noexcept
{
  return state_->bootstrap.publish_sys_schema(state_->schemas);
}

int32_t CatalogBootstrap::start_system_tablets() noexcept
{
  int ret = state_->tablets.init(&state_->bootstrap, &state_->schemas);
  if (OB_SUCC(ret)) {
    ret = state_->tablets.submit_create_partitions_task();
  }
  return ret;
}

int32_t CatalogBootstrap::load_system_definitions() noexcept
{
  return state_->bootstrap.load_all_schema(state_->schemas);
}

int32_t CatalogBootstrap::build_system_definitions(rust::Vec<BuiltinDefinition> &definitions) noexcept
{
  const int ret = share::schema::ObSchemaUtils::construct_inner_table_schemas(state_->schemas, state_->arena, true);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  definitions.reserve(state_->schemas.count());
  for (const auto &schema : state_->schemas) {
    const auto id = schema.get_table_id();
    uint64_t virtual_base = 0;
    auto kind = BuiltinObjectKind::Table;
    if (schema.is_index_table()) {
      kind = schema.is_global_index_table() ? BuiltinObjectKind::GlobalIndex : BuiltinObjectKind::LocalIndex;
      const auto base = schema.get_data_table_id();
      if (is_virtual_table(base)) {
        virtual_base = base;
      }
    } else if (schema.is_view_table()) {
      kind = BuiltinObjectKind::View;
    }
    definitions.push_back({id, 0, schema.get_database_id(), virtual_base, kind,
        is_core_table(id), is_sys_table(id)});
  }
  return OB_SUCCESS;
}

int32_t CatalogBootstrap::apply_system_definition_versions(rust::Slice<const BuiltinDefinition> definitions) noexcept
{
  if (definitions.size() != static_cast<size_t>(state_->schemas.count())) {
    return OB_INVALID_ARGUMENT;
  }
  for (size_t i = 0; i < definitions.size(); ++i) {
    if (definitions[i].version <= 0 || definitions[i].id != state_->schemas.at(i).get_table_id()) {
      return OB_INVALID_ARGUMENT;
    }
  }
  for (size_t i = 0; i < definitions.size(); ++i) {
    const auto &definition = definitions[i];
    auto &schema = state_->schemas.at(i);
    schema.set_schema_version(definition.version);
    for (auto column = schema.column_begin(); column != schema.column_end(); ++column) {
      (*column)->set_schema_version(definition.version);
      (*column)->set_table_id(definition.id);
    }
    state_->journal.observe(schema);
  }
  return state_->journal.valid() ? OB_SUCCESS : OB_ERR_UNEXPECTED;
}

namespace
{
int read_builtin_value(const common::ObObj &value, BuiltinValue &out)
{
  if (value.is_null()) {
    out.kind = CellKind::Null;
  } else if (value.is_string_type() || value.is_json() || value.is_geometry()) {
    const auto bytes = value.get_string();
    out.kind = CellKind::Bytes;
    out.bytes.reserve(bytes.length());
    for (int32_t i = 0; i < bytes.length(); ++i) {
      out.bytes.push_back(static_cast<uint8_t>(bytes.ptr()[i]));
    }
  } else if (value.get_meta().is_integer_type()) {
    if (value.get_type() <= common::ObIntType) {
      out.kind = CellKind::Integer;
      out.integer = value.get_int();
    } else {
      out.kind = CellKind::Unsigned;
      out.unsigned_value = value.get_uint64();
    }
  } else if (value.is_timestamp()) {
    out.kind = CellKind::Timestamp;
    out.integer = value.get_timestamp();
  } else if (value.is_ext() && value.get_ext() == common::ObActionFlag::OP_DEFAULT_NOW_FLAG) {
    out.kind = CellKind::Extended;
  } else {
    return OB_NOT_SUPPORTED;
  }
  return OB_SUCCESS;
}
}

int32_t CatalogBootstrap::system_column_default_facts(rust::Vec<BuiltinColumnDefaultFacts> &defaults) const noexcept
{
  for (const auto &schema : state_->schemas) {
    for (auto column = schema.column_begin(); column != schema.column_end(); ++column) {
      const auto &definition = **column;
      BuiltinColumnDefaultFacts facts{};
      facts.table = schema.get_table_id();
      facts.column = definition.get_column_id();
      int ret = read_builtin_value(definition.get_orig_default_value(), facts.original);
      if (OB_SUCC(ret)) {
        ret = read_builtin_value(definition.get_cur_default_value(), facts.current);
      }
      if (ret != OB_SUCCESS) {
        LOG_WARN("unsupported generated column default", KR(ret), K(facts.table), K(facts.column));
        return ret;
      }
      defaults.push_back(std::move(facts));
    }
  }
  return OB_SUCCESS;
}

int32_t CatalogBootstrap::system_catalog_rows(rust::Slice<const BuiltinColumnDefaults> defaults,
                                            rust::Vec<BootstrapRowGroup> &groups) noexcept
{
  share::ObInnerTableSchemaDumper dumper(state_->schemas, state_->arena);
  const int ret = dumper.get_catalog_row_groups(state_->rows, defaults);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  for (const auto &info : state_->rows) {
    BootstrapRowGroup group{info.get_inner_table_id(), {}};
    group.sources.reserve(info.get_row_count());
    for (int64_t i = 0; i < info.get_row_count(); ++i) {
      group.sources.push_back(info.get_source_table_id(i));
    }
    groups.push_back(std::move(group));
  }
  return OB_SUCCESS;
}

int32_t CatalogBootstrap::system_definition_fields(uint64_t table, int64_t position,
                                              rust::Vec<BuiltinHistoryField> &fields) const noexcept
{
  if (table != share::OB_ALL_TABLE_TID && table != share::OB_ALL_COLUMN_TID) {
    return OB_INVALID_ARGUMENT;
  }
  for (const auto &info : state_->rows) {
    if (info.get_inner_table_id() != table) {
      continue;
    }
    if (position < 0 || position >= info.get_row_count()) {
      return OB_INVALID_ARGUMENT;
    }
    const auto rows = info.get_catalog_rows();
    const auto &row = rows.at(position);
    fields.reserve(row.count);
    for (int64_t i = 0; i < row.count; ++i) {
      const auto &field = row.fields[i];
      BuiltinHistoryField out{};
      out.name = rust::String(field.name);
      const int ret = read_builtin_value(field.value, out.value);
      if (ret != OB_SUCCESS) {
        return ret;
      }
      fields.push_back(std::move(out));
    }
    return OB_SUCCESS;
  }
  return OB_INVALID_ARGUMENT;
}

int32_t CatalogBootstrap::write_system_catalog_rows(uint64_t source, uint64_t destination,
    rust::Slice<const int64_t> selection, rust::Slice<const WriteField> supplemental,
    int64_t rows_per_statement) const noexcept
{
  if (selection.empty() || rows_per_statement <= 0 || supplemental.size() > 1) {
    return OB_INVALID_ARGUMENT;
  }
  const share::schema::ObTableSchema *target = nullptr;
  for (const auto &schema : state_->schemas) {
    if (schema.get_table_id() == destination) {
      target = &schema;
      break;
    }
  }
  if (nullptr == target) {
    return OB_INVALID_ARGUMENT;
  }
  for (const auto &info : state_->rows) {
    if (info.get_inner_table_id() != source) {
      continue;
    }
    common::ObArray<int64_t> indexes;
    int ret = indexes.reserve(selection.size());
    for (const auto index : selection) {
      if (index < 0 || index >= info.get_row_count()) {
        return OB_INVALID_ARGUMENT;
      } else if (OB_SUCC(ret)) {
        ret = indexes.push_back(index);
      }
    }
    if (ret != OB_SUCCESS) {
      return ret;
    }
    return share::insert_generated_catalog_rows(state_->schemas, *target, info.get_catalog_rows(), indexes,
        rows_per_statement, supplemental.empty() ? nullptr : &supplemental[0]);
  }
  return OB_INVALID_ARGUMENT;
}

int32_t CatalogBootstrap::join_system_tablets() noexcept
{
  int result = OB_SUCCESS;
  const int ret = state_->tablets.wait_task_completion(result);
  return ret == OB_SUCCESS ? result : ret;
}

int32_t CatalogBootstrap::seed_runtime_catalog(rust::Slice<const BootstrapVariableRow> variables) noexcept
{
  auto &bootstrap = state_->bootstrap;
  ObServerRuntimeSchema runtime_schema;
  int ret = OB_SUCCESS;
  if (OB_FAIL(bootstrap.check_inner_stat())) {
  } else if (OB_FAIL(bootstrap.prepare_system_runtime_schema(runtime_schema))) {
  } else if (OB_FAIL(bootstrap.runtime_ddl_service_.write_system_runtime(runtime_schema, state_->schemas,
                                                                         variables))) {
  }
  LOG_INFO("seed runtime catalog", K(ret), K(runtime_schema));
  return ret;
}

int32_t CatalogBootstrap::refresh_system_catalog() noexcept
{
  LOG_DBA_INFO_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_BEGIN,
                  DBA_STEP_INC_INFO(bootstrap),
                  "bootstrap refresh all schema begin.");
  const int ret = state_->bootstrap.ddl_service_.refresh_schema(true, nullptr, &state_->schemas);
  if (ret == OB_SUCCESS) {
    LOG_DBA_INFO_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_SUCCESS,
                    DBA_STEP_INC_INFO(bootstrap), "bootstrap refresh all schema success.");
  } else {
    LOG_DBA_ERROR_V2(OB_BOOTSTRAP_REFRESH_ALL_SCHEMA_FAIL, ret,
                     DBA_STEP_INC_INFO(bootstrap), "bootstrap refresh all schema fail.");
  }
  return ret;
}

bool CatalogBootstrap::system_catalog_refresh_active() const noexcept
{
  return rootserver::ObDDLServiceLauncher::is_ddl_service_started();
}

int32_t CatalogBootstrap::refresh_system_catalog_once() noexcept
{
  return state_->bootstrap.ddl_service_.get_schema_service().refresh_and_add_schema(false, &state_->schemas);
}

int32_t CatalogBootstrap::publish_system_catalog_refresh() noexcept
{
  int64_t refreshed = OB_INVALID_VERSION;
  return state_->bootstrap.ddl_service_.get_schema_service().publish_local_schema_refresh(true, refreshed);
}

} // namespace oceanbase::table_access
