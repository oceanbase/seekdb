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

#define USING_LOG_PREFIX RS


#include "ob_alter_table_constraint_checker.h"
#include "rust/sql_command.h"
#include "share/schema/ob_table_schema.h"
#include "share/schema/ob_schema_service.h"
#include "share/ob_rpc_struct.h"
#include "rootserver/ob_ddl_service.h"


namespace oceanbase
{
using namespace share::schema;
using namespace share;
using namespace obcall;

namespace rootserver
{
// check whether it's modify column not null or modify constraint state, which need send two rpc.
int ObAlterTableConstraintChecker::need_modify_not_null_constraint_validate(
  rootserver::ObDDLService &ddl_service, 
  const obcall::ObAlterTableArg &alter_table_arg,
  bool &is_add_not_null_col,
  bool &need_modify)
{
  int ret = OB_SUCCESS;
  need_modify = false;
  is_add_not_null_col = false;
  ObSchemaGetterGuard schema_guard;
  schema_guard.set_session_id(alter_table_arg.session_id_);
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  const ObString &origin_database_name = alter_table_schema.get_origin_database_name();
  const ObString &origin_table_name = alter_table_schema.get_origin_table_name();
  const ObTableSchema *orig_table_schema = NULL;
  if (!ddl_service.is_inited()) {
    ret = OB_NOT_INIT;
  } else if (obcall::ObAlterTableArg::ADD_CONSTRAINT != alter_table_arg.alter_constraint_type_
             && obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE != alter_table_arg.alter_constraint_type_) {
    // skip
  } else if (OB_FAIL(ddl_service.get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema(
                                                   origin_database_name,
                                                   origin_table_name,
                                                   false,
                                                   orig_table_schema))) {
  } else if (OB_ISNULL(orig_table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  } else {
    using namespace sql::command;
    const ConstraintTaskReader reader{alter_table_arg};
    const auto plan = plan_alter_not_null_validation(reader);
    is_add_not_null_col = plan.on_new_columns;
    need_modify = plan.on_existing_columns;
    switch (plan.error) {
      case NotNullValidationError::None:
        break;
      case NotNullValidationError::MixedActions:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "Add/modify not null constraint together with other DDLs");
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

int ObAlterTableConstraintChecker::modify_not_null_constraint_validate(
      const obcall::ObAlterTableArg &alter_table_arg,
      AlterTableSchema &alter_table_schema)
{
  int ret = OB_SUCCESS;
  ObTableSchema::constraint_iterator iter = alter_table_arg.alter_table_schema_.constraint_begin_for_non_const_iter();
  ObTableSchema::constraint_iterator it_end = alter_table_arg.alter_table_schema_.constraint_end_for_non_const_iter();
  for (; OB_SUCC(ret) && iter != it_end; iter++) {
    if (OB_ISNULL(iter) || OB_ISNULL(*iter)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const uint64_t col_id = *((*iter)->cst_col_begin());
      ObColumnSchemaV2 *col_schema = NULL;
      for (int64_t i = 0; OB_SUCC(ret) && i < alter_table_schema.get_column_count(); i++) {
        if (OB_ISNULL(alter_table_schema.get_column_schema_by_idx(i))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (alter_table_schema.get_column_schema_by_idx(i)->get_column_id() == col_id) {
          col_schema = alter_table_schema.get_column_schema_by_idx(i);
        }
      }
      if OB_FAIL(ret) {
      } else if (OB_ISNULL(col_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        col_schema->del_column_flag(NOT_NULL_VALIDATE_FLAG);
      }
    }
  }
  return ret;
}

}//end namespace rootserver
}//end namespace oceanbase
