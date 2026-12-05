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

#include <memory>
#include "rust/cxx.h"

namespace oceanbase::sql::binding
{
class NativeTransaction;
struct NativePointLayout;

class NativeScanRow
{
public:
  ~NativeScanRow();
  int64_t key() const noexcept;
  bool payload_is_null() const noexcept;
  rust::Slice<const uint8_t> payload() const noexcept;

private:
  friend class NativeTransaction;
  struct State;
  explicit NativeScanRow(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;
};

class NativeTransaction
{
public:
  ~NativeTransaction();
  int32_t start_statement() noexcept;
  int32_t finish_statement(bool succeeded) noexcept;
  int32_t commit() noexcept;
  int32_t rollback() noexcept;
  int32_t insert(uint64_t table_id, int64_t catalog_version, int64_t table_version,
                 uint64_t tablet_id, const NativePointLayout &layout,
                 int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept;
  int32_t update(uint64_t table_id, int64_t catalog_version, int64_t table_version,
                 uint64_t tablet_id, const NativePointLayout &layout,
                 int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
                 int64_t &matched, bool &changed) noexcept;
  std::unique_ptr<NativeScanRow> get(uint64_t table_id, int64_t catalog_version,
      int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
      int64_t key, int32_t &code) noexcept;

private:
  struct State;
  explicit NativeTransaction(std::unique_ptr<State> state) noexcept;
  int32_t finish(bool commit) noexcept;
  std::unique_ptr<NativeScanRow> scan_row(std::unique_ptr<NativeScanRow::State> state,
      uint64_t table_id, uint64_t tablet_id, int64_t catalog_version, int64_t table_version,
      int64_t key, int32_t &code) noexcept;
  int32_t write_payload(uint64_t table_id, int64_t catalog_version, int64_t table_version,
      uint64_t tablet_id, const NativePointLayout &layout,
      int64_t key, bool has_payload, rust::Slice<const uint8_t> payload, bool updating,
      int64_t &matched, bool &changed) noexcept;
  std::unique_ptr<State> state_;

  friend std::unique_ptr<NativeTransaction> start_native_transaction(
      uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;
};

std::unique_ptr<NativeTransaction> start_native_transaction(
    uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;
} // namespace oceanbase::sql::binding
