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

#include "rootserver/ddl/ob_ddl_helper.h"
#include "lib/hash/ob_hashmap.h"

namespace oceanbase
{
namespace sql::command
{
struct CreateAuxiliaryCatalog;
struct CreateBaseCatalog;
}
namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
class ObMockFKParentTableSchema;
}
}
namespace rootserver
{
class MockFKParentTableNameWrapper;
class ObTableHelper : public ObDDLHelper
{
protected:
  using ObDDLHelper::ObDDLHelper;

  int try_replace_mock_fk_parent_table_(
      const uint64_t replace_mock_fk_parent_table_id,
      share::schema::ObMockFKParentTableSchema *&new_mock_fk_parent_table);
  virtual int generate_schemas_() override;
  int inner_generate_table_schema_(const ObCreateTableArg &arg, ObTableSchema &new_table);
  virtual int generate_table_schema_() = 0;
  virtual int generate_aux_table_schemas_() = 0;
  virtual int generate_foreign_keys_() = 0;
  int create_table_checked_(const ObString &ddl_stmt_str,
                            const uint64_t replace_mock_fk_parent_table_id);
  int inner_create_table_(const ObString *ddl_stmt_str,
                          const uint64_t replace_mock_fk_parent_table_id);
  int create_schemas_(const ObString *ddl_stmt_str,
                      const uint64_t replace_mock_fk_parent_table_id);
  int create_tables_(const ObString *ddl_stmt_str);
  int generate_create_auxiliaries_(const ObCreateTableArg &arg);
  int build_create_lob_pair_(share::ObIDGenerator &ids, bool from_index);
  int deal_with_mock_fk_parent_tables_(
      const uint64_t replace_mock_fk_parent_table_id);
  int create_tablets_();
  void adjust_create_if_not_exist_(int &ret, bool if_not_exist, bool &do_nothing);

protected:
  common::ObArray<ObTableSchema> new_tables_;
  common::ObArray<ObMockFKParentTableSchema *> new_mock_fk_parent_tables_;
private:
  friend struct sql::command::CreateAuxiliaryCatalog;
  friend struct sql::command::CreateBaseCatalog;
  DISALLOW_COPY_AND_ASSIGN(ObTableHelper);
};

} // end namespace rootserver
} // end namespace oceanbase
