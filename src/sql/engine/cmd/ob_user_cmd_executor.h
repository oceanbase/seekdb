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

#ifndef OCEANBASE_SQL_ENGINE_CMD_USER_CMD_EXECUTOR_
#define OCEANBASE_SQL_ENGINE_CMD_USER_CMD_EXECUTOR_
#include "share/ob_define.h"
#include "lib/string/ob_string.h"
#include "lib/container/ob_array_serialization.h"
#include "share/schema/ob_schema_struct.h"

namespace oceanbase
{
namespace obcall
{
struct ObCreateUserArg;
struct ObLockUserArg;
struct ObDropUserArg;
}
namespace query
{
class ObIRootCommandService;
}
namespace sql
{
class ObExecContext;
namespace account_security
{
int encrypt_passwd(const common::ObString &passwd, common::ObString &encrypted_passwd, char *enc_buf,
                   int64_t buf_len);
int check_user_valid(share::schema::ObSchemaGetterGuard &schema_guard, uint64_t priv_set,
                     const common::ObString &user_name, const common::ObString &host_name,
                     const common::ObString &operation_name);
} // namespace account_security

class PasswordChangeStmt;
class PasswordChangeExecutor
{
public:
  int execute(ObExecContext &ctx, PasswordChangeStmt &stmt);
};

class UserCreationStmt;
class UserCreationExecutor
{
public:
  int execute(ObExecContext &ctx, UserCreationStmt &stmt);
};

class AccountManagementStmt;
class AccountManagementExecutor
{
public:
  int execute(ObExecContext &ctx, AccountManagementStmt &stmt);
};

class AccountLockStmt;
class AccountLockExecutor
{
public:
  int execute(ObExecContext &ctx, AccountLockStmt &stmt);
};

class ObAlterUserRoleStmt;
class ObAlterUserRoleExecutor
{
private:
  int set_role_exec(ObExecContext &ctx, ObAlterUserRoleStmt &stmt);
public:
  ObAlterUserRoleExecutor() {}
  virtual ~ObAlterUserRoleExecutor() {}
  int execute(ObExecContext &ctx, ObAlterUserRoleStmt &stmt);

  DISALLOW_COPY_AND_ASSIGN(ObAlterUserRoleExecutor);
};


}
}
#endif //OCEANBASE_SQL_ENGINE_CMD_USER_CMD_EXECUTOR_
