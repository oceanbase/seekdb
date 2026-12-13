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
#include "rust/cxx.h"
#include <cstdint>
#include <functional>
#include <utility>

namespace oceanbase { namespace local {
class Transaction;
struct Value;
class WriteCallback {
public:
  explicit WriteCallback(std::function<int32_t(const Transaction &)> callback)
    : callback_(std::move(callback)) {}
  int32_t run(const Transaction &transaction) const { return callback_(transaction); }
private:
  std::function<int32_t(const Transaction &)> callback_;
};
class RowCallback {
public:
  explicit RowCallback(std::function<int32_t(rust::Slice<const Value>)> callback)
    : callback_(std::move(callback)) {}
  int32_t visit(rust::Slice<const Value> row) const { return callback_(row); }
private:
  std::function<int32_t(rust::Slice<const Value>)> callback_;
};
class CheckpointReader {
public:
  explicit CheckpointReader(std::function<void(rust::Slice<const uint8_t>)> chunk)
    : chunk_(std::move(chunk)) {}
  void append_checkpoint_chunk(rust::Slice<const uint8_t> bytes) const { chunk_(bytes); }
private:
  std::function<void(rust::Slice<const uint8_t>)> chunk_;
};
class CheckpointObserver {
public:
  explicit CheckpointObserver(std::function<void()> callback)
    : callback_(std::move(callback)) {}
  void checkpoint_batch_persisted() const { callback_(); }
private:
  std::function<void()> callback_;
};
enum class TabletRootKind : uint8_t;
enum class TabletStorageOwner : uint8_t;
class TabletRootVisitor {
public:
  explicit TabletRootVisitor(std::function<int32_t(uint64_t, TabletRootKind, TabletStorageOwner,
                                                  rust::Slice<const uint8_t>)> visit)
    : visit_(std::move(visit)) {}
  int32_t visit_tablet_root(uint64_t tablet, TabletRootKind kind, TabletStorageOwner owner,
                            rust::Slice<const uint8_t> bytes) const
  { return visit_(tablet, kind, owner, bytes); }
private:
  std::function<int32_t(uint64_t, TabletRootKind, TabletStorageOwner, rust::Slice<const uint8_t>)> visit_;
};
} } // namespace oceanbase::local
