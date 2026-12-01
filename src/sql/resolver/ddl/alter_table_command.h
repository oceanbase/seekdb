/*
 * Copyright (c) 2026 OceanBase.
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

#include <optional>
#include <utility>
#include "rust/sql_command.h"
#include "sql/resolver/ddl/ob_alter_table_stmt.h"

namespace oceanbase::sql
{
class AlterTableCommandStmt final : public ObAlterTableStmt
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::AlterTable; }
  void set_alteration_request(rust::Box<command::TableAlterationBinding> request)
  {
    request_.emplace(std::move(request));
  }

  const command::TableAlterationBinding *alteration_request() const
  {
    return request_.has_value() ? &**request_ : nullptr;
  }

private:
  std::optional<rust::Box<command::TableAlterationBinding>> request_;
};
} // namespace oceanbase::sql
