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

#include "rootserver/ob_ddl_service.h"
#include "share/schema/ob_schema_guard_wrapper.h"

namespace oceanbase
{
namespace sql::command
{
struct SchemaChangeCatalog;
struct ActiveDdlDatabaseCatalog
{
  share::schema::ObSchemaGuardWrapper &guard;
  const common::ObString &name;
};
}
namespace common
{
class ObMySQLProxy;
}
namespace share
{
class ObIDGenerator;
namespace schema
{
class ObMultiVersionSchemaService;
class ObSchemaGuardWrapper;
}
}
namespace rootserver
{
class ObDDLSQLTransaction;
class ObDDLService;
class ObDDLHelper
{
public:
  ObDDLHelper(share::schema::ObMultiVersionSchemaService *schema_service, const char *ddl_type);
  virtual ~ObDDLHelper() = default;

  int init(ObDDLService &ddl_service);
  int execute();

protected:
  int check_inner_stat_();
  virtual int init_() { return OB_SUCCESS; }
  virtual int check_schemas_() { return OB_SUCCESS; }
  virtual int generate_schemas_() = 0;
  virtual int operate_schemas_() = 0;
  virtual int construct_and_adjust_result_(int ret) = 0;
  ObDDLSQLTransaction &get_trans_() { return trans_; }

  int gen_object_ids_(int64_t object_cnt, share::ObIDGenerator &id_generator);
  int gen_partition_object_and_tablet_ids_(ObIArray<ObTableSchema> &table_schemas);
  int admit_created_constraints_(
      const ObTableSchema &table, const common::ObIArray<share::schema::ObConstraint> &constraints);
  int bind_copied_constraints_(
      const ObTableSchema &table, const common::ObString &table_name, share::ObIDGenerator &ids);
  int check_database_legitimacy_(const ObString &database_name, uint64_t &database_id);
  int check_create_view_dependencies_(const obcall::ObCreateTableArg &arg);
  int check_create_table_dependencies_(const obcall::ObCreateTableArg &arg, uint64_t replacement_id);

  share::schema::ObMultiVersionSchemaService *schema_service_;
  ObDDLService *ddl_service_;
  common::ObMySQLProxy *sql_proxy_;
  common::ObArenaAllocator allocator_;
  share::schema::ObSchemaGuardWrapper schema_guard_wrapper_;

private:
  friend struct sql::command::SchemaChangeCatalog;
  const char *ddl_type_;
  ObDDLSQLTransaction trans_;
  DISALLOW_COPY_AND_ASSIGN(ObDDLHelper);
};

} // end namespace rootserver
} // end namespace oceanbase
