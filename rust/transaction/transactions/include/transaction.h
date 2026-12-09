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

#include <cstdint>
#include <memory>

namespace oceanbase::data_plane
{
class ILocalTransaction;
}

namespace oceanbase::table_access
{
class EngineStatement;
using StatementHandle = EngineStatement;

class EngineTransaction
{
public:
  ~EngineTransaction();
  EngineStatement &statement() noexcept;
  int32_t refresh_statement() noexcept;
  int32_t start_savepoint_statement(int64_t deadline) noexcept;
  int32_t finish_savepoint_statement(bool succeeded) noexcept;
  data_plane::ILocalTransaction *descriptor() const noexcept;
  int32_t finish(bool commit) noexcept;

private:
  friend std::unique_ptr<EngineTransaction> begin_transaction(bool read_only, int64_t deadline, int32_t &code) noexcept;
  friend std::unique_ptr<EngineTransaction> begin_connected_transaction(
      uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;
  int32_t refresh_statement_before(int64_t deadline) noexcept;
  struct State;
  explicit EngineTransaction(std::unique_ptr<State> state);
  std::unique_ptr<State> state_;
};

std::unique_ptr<EngineTransaction> begin_transaction(bool read_only, int64_t deadline, int32_t &code) noexcept;
std::unique_ptr<EngineTransaction> begin_connected_transaction(
    uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;

} // namespace oceanbase::table_access
