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

#ifndef OCEANBASE_ROOTSERVER_OB_RUNTIME_DDL_SERVICE_H_
#define OCEANBASE_ROOTSERVER_OB_RUNTIME_DDL_SERVICE_H_

#include "share/ob_rpc_struct.h"
#include "share/config/ob_server_config.h"
#include "rust/cxx.h"

namespace oceanbase::table_access { struct BootstrapVariableRow; }

namespace oceanbase
{
namespace common
{
using ObAddrIArray = ObIArray<ObAddr>;
using ObAddrArray = ObSEArray<ObAddr, 3>;
}
namespace rootserver
{
int write_bootstrap_runtime_catalog(share::schema::ObMultiVersionSchemaService &schema_service,
    share::schema::ObServerRuntimeSchema &runtime_schema,
    const common::ObIArray<share::schema::ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables);

struct ObSysStat
{
  struct Item;
  typedef common::ObDList<Item> ItemList;

  struct Item : public common::ObDLinkBase<Item>
  {
    Item() : name_(NULL), value_(), info_(NULL) {}
    Item(ItemList &list, const char *name, const char *info);

    TO_STRING_KV("name", common::ObString(name_), K_(value), "info", common::ObString(info_));
    const char *name_;
    common::ObObj value_;
    const char *info_;
  };

  ObSysStat();

  // set values after bootstrap
  int set_initial_values();

  TO_STRING_KV(K_(item_list));

  ItemList item_list_;

  // Server-wide identifiers.
  Item ob_max_used_server_id_;
  Item ob_max_used_ddl_task_id_;

  // Runtime-local identifiers.
  Item ob_max_used_normal_rowid_table_tablet_id_;
  Item ob_max_used_sys_pl_object_id_;
  Item ob_max_used_object_id_;
};
class ObRuntimeDDLService
{
public:
  ObRuntimeDDLService() : inited_(false), stopped_(false), schema_service_(NULL) {}

  virtual int create_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
      const common::ObIArray<share::schema::ObTableSchema> &table_schemas,
      rust::Slice<const table_access::BootstrapVariableRow> variables);
  void stop() { stopped_ = true; }
  void restart() { stopped_ = false; }
  bool is_stopped() { return stopped_; }

  int init(
      share::schema::ObMultiVersionSchemaService &schema_service);

private:
  int write_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
      const common::ObIArray<share::schema::ObTableSchema> &table_schemas,
      rust::Slice<const table_access::BootstrapVariableRow> variables);
  int insert_global_merge_info_();
  int check_inner_stat();

private:
  bool inited_;
  volatile bool stopped_;
  share::schema::ObMultiVersionSchemaService *schema_service_;
};
}
}
#endif // OCEANBASE_ROOTSERVER_OB_RUNTIME_DDL_SERVICE_H_
