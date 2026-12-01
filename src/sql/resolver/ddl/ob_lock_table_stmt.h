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

#ifndef OCEANBASE_SQL_RESOLVER_DML_OB_LOCK_TABLE_STMT_
#define OCEANBASE_SQL_RESOLVER_DML_OB_LOCK_TABLE_STMT_
#include <optional>
#include <utility>
#include "rust/sql_command.h"
#include "sql/resolver/dml/ob_dml_stmt.h"
#include "sql/resolver/ob_cmd.h"

namespace oceanbase
{
namespace sql
{

class ObLockTableStmt : public ObDMLStmt, public ObICmd
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::TableLock; }
  ObLockTableStmt() : ObDMLStmt(stmt::T_LOCK_TABLE) {}
  int get_cmd_type() const override { return get_stmt_type(); }
  int check_is_simple_lock_stmt(bool &is_valid) const override
  {
    is_valid = true;
    return common::OB_SUCCESS;
  }

  void bind(rust::Box<command::TableLockBinding> request)
  {
    request_.emplace(std::move(request));
  }

  const command::TableLockBinding *request() const
  {
    return request_.has_value() ? &**request_ : nullptr;
  }

private:
  std::optional<rust::Box<command::TableLockBinding>> request_;
  DISALLOW_COPY_AND_ASSIGN(ObLockTableStmt);
};
} // namespace sql
} // namespace oceanbase

#endif
