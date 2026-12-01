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

#define USING_LOG_PREFIX SQL_RESV
#include "rust/sql_command.h"
#include "sql/resolver/cmd/ob_variable_set_stmt.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
command::DispatchRoute ObVariableSetStmt::dispatch_route() const
{
  return global_update() == nullptr ? command::DispatchRoute::None : command::DispatchRoute::GlobalVariables;
}

void ObVariableSetStmt::ReleaseGlobalUpdate::operator()(command::GlobalVariableBinding *binding) const noexcept
{
  auto request = rust::Box<command::GlobalVariableBinding>::from_raw(binding);
}

void ObVariableSetStmt::bind_global_variables(const peg::Node &syntax)
{
  auto request = command::bind_global_variables(syntax);
  if (request->has_global_assignments()) {
    global_update_.reset(request.into_raw());
  }
}

bool ObVariableSetStmt::has_global_variable() const
{
  return global_update_ != nullptr && global_update_->global_variables_require_privilege();
}

int ObVariableSetStmt::get_variable_node(int64_t index,
                                         ObVariableSetStmt::VariableSetNode &var_node) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(index < 0 || index >= variable_nodes_.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(variable_nodes_.at(index, var_node))) {
  } else {}
  return ret;
}

}//end of namespace sql
}//end of namespace oceanbase 
