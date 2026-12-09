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

#include <stdint.h>
#include <functional>
#include "lib/container/ob_array_wrap.h"
#include "lib/string/ob_string.h"

namespace oceanbase::blocksstable
{
struct ObStorageDatum;
}

namespace oceanbase::common
{
class ObNewRange;
}

namespace oceanbase::share::schema
{
class ObTableSchema;
}

namespace oceanbase::table_access { class EngineStatement; }

namespace oceanbase::data_plane
{
class ILocalTransaction;
}

namespace oceanbase::share
{
class CoreTableRow;
class SCN;
using CoreRowVisitor = std::function<int(const CoreTableRow &)>;
using CoreTableScan = std::function<int(const char *, const CoreRowVisitor &)>;

// All scans within read see one committed snapshot. A visitor borrows a row until it returns.
int read_core_table_snapshot(const std::function<int(const CoreTableScan &)> &read);
int read_core_table_snapshot(const table_access::EngineStatement &statement,
    const std::function<int(const CoreTableScan &)> &read);

struct CoreTableCell
{
  const char *name;
  int64_t value;
};

struct CoreTableBootstrapRow
{
  common::ObString table_name;
  int64_t row_id;
  common::ObString column_name;
  // A null pointer represents SQL NULL. A non-null zero-length value is empty.
  common::ObString value;
};

int insert_core_table_bootstrap_rows(const common::ObArrayWrap<CoreTableBootstrapRow> &rows,
    const common::ObIArray<int64_t> &indexes, int64_t rows_per_statement);

// The callback borrows the projected row until it returns.
int scan_catalog_rows(const schema::ObTableSchema &schema, int64_t runtime_schema_version,
    const common::ObNewRange &range, const common::ObIArray<uint64_t> &columns,
    const std::function<int(const blocksstable::ObStorageDatum *)> &consume);

enum class SystemVariableProjection { Value, Definition };

struct SystemVariableRevision
{
  common::ObString name;
  int64_t version;
  bool deleted;
  int64_t data_type;
  bool has_value;
  common::ObString value;
  int64_t flags;
  common::ObString minimum;
  common::ObString maximum;
  common::ObString info;
};

// Row strings are borrowed for the duration of the visitor. A positive
// snapshot timestamp selects the same committed SCN for every row.
int visit_system_variable_history(int64_t runtime_version, int64_t snapshot_timestamp,
    const std::function<int(const SystemVariableRevision &)> &consume,
    SystemVariableProjection projection = SystemVariableProjection::Value);

// Return the greatest committed DDL log key at the requested SCN (or at the current
// statement snapshot), and zero for an empty log. The output changes only on success.
int read_ddl_log_version(int64_t &version, const SCN *as_of = nullptr);

struct DdlLogRow
{
  int64_t operation;
  uint64_t table_id;
  uint64_t database_id;
  uint64_t column_id;
  uint64_t user_id;
  int64_t version;
  common::ObString database_name;
  common::ObString table_name;
};

// The callback borrows the names for the duration of one invocation.
// Both readers use one committed snapshot over the key range (after, through].
int visit_ddl_operations(int64_t after, int64_t through, int64_t snapshot_timestamp,
    const std::function<int(const DdlLogRow &)> &consume);
int find_ddl_table_change(int64_t after, int64_t through, int64_t snapshot_timestamp,
    const std::function<bool(int64_t, uint64_t)> &matches, bool &changed);

// Seed the single logical row in a bootstrap-owned key range. Existing cells
// must match. An empty range starts at physical row ID 1.
int seed_core_table_cells(const char *table, const common::ObArrayWrap<CoreTableCell> &cells);

// The owner serializes writes to its logical row. Missing cells are inserted.
int write_core_table_cells(const char *table, int64_t row_id, const common::ObArrayWrap<CoreTableCell> &cells);

// The callback borrows the active transaction for its duration.
// Borrow one statement without completing the caller's surrounding transaction.
int with_catalog_statement(data_plane::ILocalTransaction &tx, int64_t deadline,
    const std::function<int(table_access::EngineStatement &)> &work);
int with_catalog_write_transaction(const std::function<int(data_plane::ILocalTransaction &, int64_t)> &write);

int parse_snapshot_gc_scn(const common::ObString &value, SCN &scn);

// Publish the normal version without an independent commit.
int publish_runtime_schema_version(data_plane::ILocalTransaction &tx, int64_t deadline, int64_t version);

// Read one logical global row, with all requested versions from one snapshot.
int read_global_schema_versions(common::ObArrayWrap<CoreTableCell> &cells);
int read_baseline_schema_version(int64_t &version);
int advance_baseline_schema_version(int64_t version);

// Returns OB_ENTRY_NOT_EXIST for an absent logical row.
int read_core_table_cells(const char *table, int64_t row_id, common::ObArrayWrap<CoreTableCell> &cells);
} // namespace oceanbase::share
