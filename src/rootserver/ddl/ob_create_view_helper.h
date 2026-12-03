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

namespace oceanbase
{
namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
}
}
namespace obcall
{
class ObCreateTableArg;
class ObCreateTableRes;
}
namespace rootserver
{
class ObCreateViewHelper : public virtual ObDDLHelper
{
public:
  ObCreateViewHelper(
    share::schema::ObMultiVersionSchemaService *schema_service,
    const obcall::ObCreateTableArg &arg,
    obcall::ObCreateTableRes &res);
  virtual ~ObCreateViewHelper();

protected:
  int init_() override;
  virtual int check_schemas_() override;
  int check_view_name_();
  int fetch_view_dependencies_();
  int check_view_dependencies_();
  virtual int generate_schemas_() override;
  int drop_schemas_();
  int drop_trigger_schemas_();
  int drop_obj_privs_();
  int modify_obj_status_();
  int drop_table_();
  int create_schemas_();
  int create_table_();
  int print_view_expanded_definition_();
  int insert_schema_object_dependency_();
  int check_max_dependency_version_(const common::ObIArray<uint64_t> &obj_ids,
                                    const common::ObIArray<ObSchemaIdVersion> &versions);
  int restore_obj_privs_();
  int handle_error_info_();
  virtual int operate_schemas_() override;
  virtual int construct_and_adjust_result_(int ret) override;
protected:
  const obcall::ObCreateTableArg &arg_;
  obcall::ObCreateTableRes &res_;
  ObTableSchema* new_view_schema_;
  ObString ddl_stmt_str_;
  const ObDatabaseSchema* database_schema_;
  uint64_t orig_table_id_;
  const ObTableSchema* orig_table_schema_;
  ObArray<std::pair<uint64_t, share::schema::ObObjectType>> dep_objs_;
  ObArray<const ObTableSchema*> dep_views_;
  ObArray<const ObTriggerInfo*> trigger_infos_;
  ObArray<ObObjPriv> obj_privs_;
  ObArray<std::pair<ObRawObjPrivArray, ObRawObjPrivArray>> raw_obj_privs_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObCreateViewHelper);
};

} // end namespace rootserver
} // end namespace oceanbase
