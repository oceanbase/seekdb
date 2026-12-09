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

namespace oceanbase::common
{
class ObObjMeta;
}

namespace oceanbase::table_access
{
class EngineStatement;
}

namespace oceanbase::sql::binding
{
int32_t mysql_datetime_epoch(int64_t storage, int64_t &epoch) noexcept;
struct NativeFulltextIndex;
struct NativeFulltextRequest;
struct NativeIntegerRow;
enum class NativePostingStart : uint8_t;

class NativeFulltextScan
{
public:
  ~NativeFulltextScan();
  size_t terms() const noexcept;
  int32_t postings(size_t term, NativePostingStart start, uint64_t after,
      rust::Slice<uint64_t> out, size_t &count, bool &end) noexcept;
  int32_t lookup(uint64_t doc, NativeIntegerRow &row, bool &found) noexcept;

private:
  struct State;
  explicit NativeFulltextScan(std::unique_ptr<State> state) noexcept;
  friend std::unique_ptr<NativeFulltextScan> open_native_fulltext(
      table_access::EngineStatement &, const NativeFulltextRequest &, int32_t &) noexcept;
  std::unique_ptr<State> state_;
};

int32_t native_fulltext_indexes(uint64_t table, int64_t version, int64_t catalog_version,
    rust::Vec<NativeFulltextIndex> &out) noexcept;
std::unique_ptr<NativeFulltextScan> open_native_fulltext(
    table_access::EngineStatement &statement, const NativeFulltextRequest &request, int32_t &code) noexcept;

struct NativeAnnIndex;
struct NativeAnnRequest;

int32_t native_ann_indexes(uint64_t table, int64_t version, int64_t catalog_version,
    rust::Vec<NativeAnnIndex> &out) noexcept;
class NativeAnnScan
{
public:
  ~NativeAnnScan();
  int32_t lookup(uint64_t vid, NativeIntegerRow &row, bool &found) noexcept;

private:
  struct State;
  explicit NativeAnnScan(std::unique_ptr<State>) noexcept;
  friend std::unique_ptr<NativeAnnScan> open_native_ann(table_access::EngineStatement &,
      const NativeAnnRequest &, rust::Vec<uint64_t> &, int32_t &) noexcept;
  std::unique_ptr<State> state_;
};

std::unique_ptr<NativeAnnScan> open_native_ann(table_access::EngineStatement &statement,
    const NativeAnnRequest &request, rust::Vec<uint64_t> &candidates, int32_t &code) noexcept;

struct NativeRowLayout;
struct NativeScanRequest;
struct NativeRowWrite;
struct NativePointCell;
struct NativeCreateTable;
enum class NativeColumnType : uint8_t;

int native_storage_meta(NativeColumnType kind, common::ObObjMeta &type) noexcept;
class DdlSerialization
{
public:
  ~DdlSerialization();
  DdlSerialization(const DdlSerialization &) = delete;
  DdlSerialization &operator=(const DdlSerialization &) = delete;

private:
  DdlSerialization() = default;
  friend std::unique_ptr<DdlSerialization> acquire_ddl_serialization(
      int64_t &deadline, int64_t &cached_version, int32_t &code) noexcept;
};

std::unique_ptr<DdlSerialization> acquire_ddl_serialization(
    int64_t &deadline, int64_t &cached_version, int32_t &code) noexcept;
int32_t stage_native_table(table_access::EngineStatement &statement, const NativeCreateTable &request,
    uint64_t id, uint64_t tablet, int64_t &version) noexcept;
int32_t allocate_native_object_id(int64_t deadline, uint64_t &id) noexcept;
int32_t allocate_native_schema_revision(int64_t &version) noexcept;
int32_t create_native_tablet(table_access::EngineStatement &statement, const NativeCreateTable &request,
    rust::Slice<const uint8_t> catalog_name, uint64_t id, uint64_t tablet, int64_t version) noexcept;
int32_t remove_native_tablets(table_access::EngineStatement &statement,
    rust::Slice<const uint64_t> tablets) noexcept;
int32_t lock_native_index_base(table_access::EngineStatement &statement, uint64_t id) noexcept;
int32_t refresh_physical_catalog(int64_t expected_version, int64_t deadline) noexcept;

class NativeScanRow;
class ScanSnapshot
{
public:
  ~ScanSnapshot();
  std::unique_ptr<NativeScanRow> open_partition(uint64_t table, uint64_t tablet,
      int64_t catalog_version, int64_t version, const NativeRowLayout &layout,
      int64_t first, int64_t last, int32_t &code) const noexcept;

private:
  struct State;
  explicit ScanSnapshot(std::unique_ptr<State> state) noexcept;
  friend std::unique_ptr<ScanSnapshot> capture_scan_snapshot(
      const table_access::EngineStatement &, int32_t &) noexcept;
  std::unique_ptr<State> state_;
};

std::unique_ptr<ScanSnapshot> capture_scan_snapshot(
    const table_access::EngineStatement &statement, int32_t &code) noexcept;

class NativeScanRow
{
public:
  ~NativeScanRow();
  NativePointCell cell(size_t column) const noexcept;
  int32_t advance(bool &found) noexcept;

private:
  friend class PointAccess;
  friend class ScanSnapshot;
  friend std::unique_ptr<NativeScanRow> scan_native_rows(table_access::EngineStatement &statement,
      const NativeScanRequest &request, const NativeRowLayout &layout, int32_t &code) noexcept;
  struct State;
  explicit NativeScanRow(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;
};

int32_t insert_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept;
int32_t update_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload, std::unique_ptr<NativeScanRow> before) noexcept;
std::unique_ptr<NativeScanRow> get_native_point(table_access::EngineStatement &statement, uint64_t table_id,
    int64_t catalog_version, int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, int32_t &code) noexcept;
std::unique_ptr<NativeScanRow> scan_native_rows(table_access::EngineStatement &statement,
    const NativeScanRequest &request, const NativeRowLayout &layout, int32_t &code) noexcept;
int32_t write_native_row(table_access::EngineStatement &statement,
    const NativeRowWrite &request, const NativeRowLayout &layout) noexcept;
} // namespace oceanbase::sql::binding
