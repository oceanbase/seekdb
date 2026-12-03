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
#ifndef OCEANBASE_ROOTSERVER_OB_ALTER_TABLE_CONSTRAINT_CHECKER_H_
#define OCEANBASE_ROOTSERVER_OB_ALTER_TABLE_CONSTRAINT_CHECKER_H_
#include "lib/ob_define.h"
#include "share/ob_ddl_common.h"
namespace oceanbase
{
namespace share
{
namespace schema
{
class ObTableSchema;
class AlterTableSchema; 
}
}
namespace obcall
{
class ObAlterTableArg;
}

namespace rootserver
{
class ObDDLService;
class ObAlterTableConstraintChecker {
public:

  static int need_modify_not_null_constraint_validate(
      rootserver::ObDDLService &ddl_service, 
      const obcall::ObAlterTableArg &alter_table_arg,
      bool &is_add_not_null_col,
      bool &need_modify);
  static int modify_not_null_constraint_validate(
      const obcall::ObAlterTableArg &alter_table_arg,
      share::schema::AlterTableSchema &alter_table_schema);
};

} // end namespace rootserver
} // end namespace oceanbase

#endif // OCEANBASE_ROOTSERVER_OB_ALTER_TABLE_CONSTRAINT_CHECKER_H_
