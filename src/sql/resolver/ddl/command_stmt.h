// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include <optional>
#include <utility>
#include "rust/cxx.h"
#include "sql/resolver/ddl/ob_ddl_stmt.h"

namespace oceanbase::sql
{
// The SQL statement factory owns this envelope and Rust owns the request.
template <typename Request, typename Metadata = obcall::ObDDLArg>
class DdlCommandStmt : public ObDDLStmt
{
public:
  explicit DdlCommandStmt(stmt::StmtType type) : ObDDLStmt(type) {}
  obcall::ObDDLArg &get_ddl_arg() override { return metadata_; }

  void set_request(rust::Box<Request> request)
  {
    request_.emplace(std::move(request));
  }

  const Request *request() const
  {
    return request_.has_value() ? &**request_ : nullptr;
  }

private:
  Metadata metadata_;
  std::optional<rust::Box<Request>> request_;
};

} // namespace oceanbase::sql
