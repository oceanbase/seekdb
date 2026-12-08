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

#ifndef OCEANBASE_ROOTSERVER_OB_BOOTSTRAP_H_
#define OCEANBASE_ROOTSERVER_OB_BOOTSTRAP_H_

#include <typeinfo>
#include <inttypes.h>
#include "lib/allocator/ob_allocator.h"
#include "lib/container/ob_array_serialization.h"
#include "lib/hash/ob_hashmap.h"
#include "lib/hash/ob_hashset.h"
#include "share/ob_define.h"
#include "share/inner_table/ob_inner_table_schema.h"
#include "rust/cxx.h"

namespace oceanbase::share { struct DdlJournalVersions; }
namespace oceanbase::table_access {
class CatalogBootstrap;
struct BootstrapVariableRow;
struct RuntimeVariableInputs;
}

namespace oceanbase
{
namespace common
{
class ObDataBuffer;
class ObMySQLProxy;
class ObAddr;
class ObISQLClient;
}

namespace obcall
{
}

namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
class ObTableSchema;
class ObServerRuntimeSchema;
class ObSimpleTableSchemaV2;
}
}

namespace rootserver
{
class ObTableCreator;
class ObDDLService;
class ObRuntimeDDLService;

class ObBaseBootstrap
{
public:
  ObBaseBootstrap();
  virtual ~ObBaseBootstrap() {}


protected:
  virtual int check_inner_stat() const;
public:
  int64_t step_id_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObBaseBootstrap);
};

class ObPreBootstrap : public ObBaseBootstrap
{
public:
  ObPreBootstrap();
  virtual ~ObPreBootstrap() {}
  virtual int prepare_bootstrap(common::ObAddr &master_rs);

private:
  // wait leader elect time + local DDL service start time
  static const int64_t WAIT_ELECT_SYS_LEADER_TIMEOUT_US = 30 * 1000 * 1000;
  static const int64_t NOTIFY_RESOURCE_RPC_TIMEOUT = 9 * 1000 * 1000; // 9 second

  virtual int check_server_is_empty();
  virtual int create_ls();

private:
  volatile bool stop_;
  int64_t begin_ts_;
  DISALLOW_COPY_AND_ASSIGN(ObPreBootstrap);
};

class ObBootstrap : public ObBaseBootstrap
{
  friend class table_access::CatalogBootstrap;

public:
  class TableIdCompare
  {
  public:
    TableIdCompare() : ret_(common::OB_SUCCESS) {}
    ~TableIdCompare() {}
    bool operator() (const share::schema::ObSimpleTableSchemaV2* left,
                     const share::schema::ObSimpleTableSchemaV2* right);
    int get_ret() const { return ret_; }
private:
    int ret_;
  };
  explicit ObBootstrap(share::schema::ObMultiVersionSchemaService &schema_service);
  ObBootstrap(ObDDLService &ddl_service, ObRuntimeDDLService &runtime_ddl_service);

  virtual ~ObBootstrap() {}
  virtual int execute_bootstrap(share::DdlJournalVersions &operation_versions,
      const table_access::RuntimeVariableInputs &variables);
  int load_all_schema(
      common::ObIArray<share::schema::ObTableSchema> &table_schemas);
  int construct_all_schema(
      common::ObSArray<share::schema::ObTableSchema> &table_schemas,
      common::ObIAllocator &allocator);
  virtual int create_sys_table_partitions(const common::ObIArray<share::schema::ObTableSchema> &table_schemas);
private:
  static const int64_t HEAT_BEAT_INTERVAL_US = 2 * 1000 * 1000; //2s
  static const int64_t BATCH_INSERT_SCHEMA_CNT = 128;
  virtual int generate_table_schema_array_for_create_partition(
      const share::schema::ObTableSchema &tschema,
      common::ObIArray<share::schema::ObTableSchema> &table_schema_array);
  virtual int prepare_create_partition(
      ObTableCreator &creator,
      const share::schema_create_func func);
  virtual int prepare_create_partitions(
      ObTableCreator &creator,
      const share::schema::ObTableSchema &tschema,
      const common::hash::ObHashMap<uint64_t, const share::schema::ObTableSchema*> &table_id_to_schema);
  virtual int create_core_related_partitions();
  virtual int get_core_related_table_ids(common::hash::ObHashSet<uint64_t> &table_id_set);
  virtual int publish_sys_schema(const common::ObSArray<share::schema::ObTableSchema> &table_schemas);
  int read_catalog_version(int64_t &schema_version);
  virtual int init_global_stat();
  virtual int init_system_data(const common::ObIArray<share::schema::ObTableSchema> &table_schemas,
      rust::Slice<const table_access::BootstrapVariableRow> variables);
  static int prepare_system_runtime_schema(share::schema::ObServerRuntimeSchema &runtime_schema);
  int create_system_runtime(const common::ObIArray<share::schema::ObTableSchema> &table_schemas,
      rust::Slice<const table_access::BootstrapVariableRow> variables);
  int set_in_bootstrap();
  int add_sys_table_lob_aux_table(
      uint64_t data_table_id,
      common::ObIArray<share::schema::ObTableSchema> &table_schemas);
private:
  share::schema::ObMultiVersionSchemaService &schema_service_;
  ObDDLService *legacy_ddl_service_ = nullptr;
  ObRuntimeDDLService *legacy_runtime_ddl_service_ = nullptr;
  int64_t begin_ts_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObBootstrap);
};

#define BOOTSTRAP_CHECK_SUCCESS_V2(function_name) \
    do { \
      step_id_ ++;   \
      int64_t major_step = 1; \
      if (NULL == strstr(typeid(*this).name(), "ObPreBootstrap")) { \
        major_step = 3; \
      } else { \
        major_step = 2; \
      } \
      int64_t end_ts = ObTimeUtility::current_time(); \
      int64_t cost = end_ts - begin_ts_; \
      begin_ts_ = end_ts ; \
      if (OB_SUCC(ret)) { \
        _BOOTSTRAP_LOG(INFO, "STEP_%" PRId64 ".%" PRId64 ":%s execute success, cost=%" PRId64 "", \
                       major_step, step_id_, function_name, cost); \
      } else { \
        _BOOTSTRAP_LOG(WARN, "STEP_%" PRId64 ".%" PRId64 ":%s execute fail, ret=%d, cost=%" PRId64 "", \
                       major_step, step_id_, function_name, ret, cost); \
      }\
    } while (0)

#define BOOTSTRAP_CHECK_SUCCESS() \
    do { \
      step_id_ ++;   \
      int64_t major_step = 1; \
      if (NULL == strstr(typeid(*this).name(), "ObPreBootstrap")) { \
        major_step = 3; \
      } else { \
        major_step = 2; \
      } \
      int64_t end_ts = ObTimeUtility::current_time(); \
      int64_t cost = end_ts - begin_ts_; \
      begin_ts_ = end_ts ; \
      if (OB_SUCC(ret)) { \
        _BOOTSTRAP_LOG(INFO, "STEP_%" PRId64 ".%" PRId64 ":%s execute success, cost=%" PRId64 "", \
                       major_step, step_id_, __FUNCTION__, cost); \
      } else { \
        _BOOTSTRAP_LOG(WARN, "STEP_%" PRId64 ".%" PRId64 ":%s execute fail, ret=%d, cost=%" PRId64 "", \
                       major_step, step_id_, __FUNCTION__, ret, cost); \
      }\
    } while (0)

} // end namespace rootserver
} // end namespace oceanbase

#endif // OCEANBASE_ROOTSERVER_OB_BOOTSTRAP_H_
