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
namespace oceanbase::rpc {
enum class Method : uint8_t;
struct Frame;
struct Writer;
struct Trace;
struct CallReport;
struct FetchedWalGroup;
void report_call(const CallReport &report);

class IWalRead {
public:
  virtual ~IWalRead() = default;
  virtual int32_t position(uint64_t &begin_lsn, uint64_t &end_lsn) const noexcept = 0;
  virtual int32_t seek(uint64_t start_lsn) noexcept = 0;
  virtual int32_t next(FetchedWalGroup &group) noexcept = 0;
  virtual int32_t end_scn(uint64_t &scn) const noexcept = 0;
};

std::unique_ptr<IWalRead> open_wal_read(const Trace &trace, int32_t &error) noexcept;

class Service {
public:
  virtual ~Service() = default;
  virtual int32_t dispatch(Method method, Frame request, const Trace &trace, const Writer &writer) const = 0;
};
}
