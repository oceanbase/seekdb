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

#ifndef OB_KILL_STMT_H_
#define OB_KILL_STMT_H_

#include <optional>
#include <utility>
#include "rust/sql_command.h"
#include "sql/resolver/cmd/ob_cmd_stmt.h"
namespace oceanbase
{
namespace sql
{
class ObKillStmt : public ObCMDStmt
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::SessionKill; }
  ObKillStmt() : ObCMDStmt(stmt::T_KILL) {}

  void bind(rust::Box<command::SessionKillBinding> request, ObRawExpr *target)
  {
    request_.emplace(std::move(request));
    target_ = target;
  }

  const command::SessionKillBinding *request() const
  {
    return request_.has_value() ? &**request_ : nullptr;
  }

  ObRawExpr *target() const { return target_; }

private:
  std::optional<rust::Box<command::SessionKillBinding>> request_;
  ObRawExpr *target_ = nullptr;
  DISALLOW_COPY_AND_ASSIGN(ObKillStmt);
};


} // sql
} // oceanbase
#endif
