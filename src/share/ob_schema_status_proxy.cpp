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

#define USING_LOG_PREFIX SHARE

#include "ob_schema_status_proxy.h"
#include "lib/container/ob_array_wrap.h"
#include "share/ob_core_table_cells.h"
#include "share/ob_server_struct.h"
#include "rust/table_access.h"

namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace share
{
const char *ObSchemaStatusProxy::OB_ALL_SCHEMA_STATUS_TNAME = "__all_schema_status";
const char *ObSchemaStatusProxy::ROW_ID_CNAME = "id";
const char *ObSchemaStatusProxy::SNAPSHOT_TIMESTAMP_CNAME = "snapshot_timestamp";
const char *ObSchemaStatusProxy::READABLE_SCHEMA_VERSION_CNAME = "readable_schema_version";

namespace
{
void update_schema_status(const ObRefreshSchemaStatus &new_status,
                          ObRefreshSchemaStatus &current_status)
{
  if (OB_INVALID_TIMESTAMP == new_status.snapshot_timestamp_) {
    if (new_status.snapshot_timestamp_ != current_status.snapshot_timestamp_) {
      LOG_INFO("[SCHEMA_STATUS], reset schema status", "old_schema_status", current_status,
               "new_schema_status", new_status);
    }
    current_status = new_status;
  } else if (new_status.snapshot_timestamp_ >= current_status.snapshot_timestamp_) {
    if (new_status.snapshot_timestamp_ != current_status.snapshot_timestamp_) {
      LOG_INFO("[SCHEMA_STATUS] update schema status",
               "old_schema_status", current_status,
               "new_schema_status", new_status);
    }
    current_status = new_status;
  } else {
    LOG_INFO("[SCHEMA_STATUS] schema status is older than the current value, ignore it",
             K(current_status), K(new_status));
  }
}
} // namespace

int ObSchemaStatusProxy::init()
{
  int ret = OB_SUCCESS;
  ObRefreshSchemaStatus schema_status;
  
  if (is_inited_) {
    ret = OB_INIT_TWICE;
  } else {
    common::SpinWLockGuard guard(schema_status_cache_lock_);
    schema_status_cache_ = schema_status;
    is_inited_ = true;
  }
  return ret;
}

int ObSchemaStatusProxy::check_inner_stat()
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  }
  return ret;
}


int ObSchemaStatusProxy::get_refresh_schema_status(
    ObRefreshSchemaStatus &refresh_schema_status)
{
  int ret = OB_SUCCESS;
  refresh_schema_status.reset();
  if (OB_FAIL(check_inner_stat())) {
  } else {
    common::SpinRLockGuard guard(schema_status_cache_lock_);
    refresh_schema_status = schema_status_cache_;
  }
  return ret;
}

int ObSchemaStatusProxy::get_refresh_schema_status(
    ObIArray<ObRefreshSchemaStatus> &refresh_schema_status_array)
{
  int ret = OB_SUCCESS;
  refresh_schema_status_array.reset();
  if (OB_FAIL(check_inner_stat())) {
  } else {
    common::SpinRLockGuard guard(schema_status_cache_lock_);
    if (OB_FAIL(refresh_schema_status_array.push_back(schema_status_cache_))) {
    }
  }
  return ret;
}

int ObSchemaStatusProxy::load_refresh_schema_status()
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard persistence(persistence_lock_);
  if (OB_FAIL(persistence.get_ret())) {
  } else if (OB_FAIL(check_inner_stat())) {
  } else {
    CoreTableCell fields[] = {
      {ROW_ID_CNAME, 0},
      {SNAPSHOT_TIMESTAMP_CNAME, OB_INVALID_TIMESTAMP},
      {READABLE_SCHEMA_VERSION_CNAME, OB_INVALID_VERSION},
    };
    ObArrayWrap<CoreTableCell> cells(fields, ARRAYSIZEOF(fields));
    if (OB_FAIL(read_core_table_cells(OB_ALL_SCHEMA_STATUS_TNAME, 1, cells))) {
      if (OB_ENTRY_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
      }
    } else if (fields[0].value != 1) {
      ret = OB_INVALID_DATA;
    } else {
      ObRefreshSchemaStatus status(fields[1].value, fields[2].value);
      common::SpinWLockGuard guard(schema_status_cache_lock_);
      update_schema_status(status, schema_status_cache_);
    }
  }

  LOG_INFO("[SCHEMA_STATUS] load refreshed schema status", K(ret));
  return ret;
}

int ObSchemaStatusProxy::set_runtime_schema_status(
    const ObRefreshSchemaStatus &refresh_schema_status)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard persistence(persistence_lock_);
  if (OB_FAIL(persistence.get_ret())) {
  } else if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(OB_INVALID_TIMESTAMP != refresh_schema_status.snapshot_timestamp_
                         && 0 != refresh_schema_status.snapshot_timestamp_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    CoreTableCell fields[] = {
      {ROW_ID_CNAME, 1},
      {SNAPSHOT_TIMESTAMP_CNAME, refresh_schema_status.snapshot_timestamp_},
      {READABLE_SCHEMA_VERSION_CNAME, refresh_schema_status.readable_schema_version_},
    };
    const ObArrayWrap<CoreTableCell> cells(fields, ARRAYSIZEOF(fields));
    if (OB_FAIL(write_core_table_cells(OB_ALL_SCHEMA_STATUS_TNAME, 1, cells))) {
    } else {
      common::SpinWLockGuard guard(schema_status_cache_lock_);
      update_schema_status(refresh_schema_status, schema_status_cache_);
      LOG_INFO("[SCHEMA_STATUS] set create status", K(refresh_schema_status));
    }
  }
  return ret;
}

} // namespace share
} // namespace oceanbase

namespace oceanbase::table_access
{
using namespace common;
using namespace share;

int32_t with_schema_status_storage(rust::Fn<int32_t(SchemaStatusStorage &)> work) noexcept
{
  return SchemaStatusStorage::with_lock(work);
}

int32_t SchemaStatusStorage::with_lock(rust::Fn<int32_t(SchemaStatusStorage &)> work) noexcept
{
  auto *cache = GCTX.schema_status_proxy_;
  if (cache == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  lib::ObMutexGuard persistence(cache->persistence_lock_);
  const int lock_status = persistence.get_ret();
  if (lock_status != OB_SUCCESS) {
    return lock_status;
  }
  const int ret = cache->check_inner_stat();
  if (ret != OB_SUCCESS) {
    return ret;
  }
  SchemaStatusStorage storage(*cache);
  return work(storage);
}

int32_t SchemaStatusStorage::read(StoredSchemaStatus &row) const noexcept
{
  CoreTableCell fields[] = {
    {ObSchemaStatusProxy::ROW_ID_CNAME, 0},
    {ObSchemaStatusProxy::SNAPSHOT_TIMESTAMP_CNAME, 0},
    {ObSchemaStatusProxy::READABLE_SCHEMA_VERSION_CNAME, 0},
  };
  ObArrayWrap<CoreTableCell> cells(fields, ARRAYSIZEOF(fields));
  const int ret = read_core_table_cells(ObSchemaStatusProxy::OB_ALL_SCHEMA_STATUS_TNAME, 1, cells);
  if (ret == OB_SUCCESS) {
    row = {fields[0].value, {fields[1].value, fields[2].value}};
  }
  return ret;
}

int32_t SchemaStatusStorage::write(const SchemaStatusValues &status) noexcept
{
  CoreTableCell fields[] = {
    {ObSchemaStatusProxy::ROW_ID_CNAME, 1},
    {ObSchemaStatusProxy::SNAPSHOT_TIMESTAMP_CNAME, status.snapshot_timestamp},
    {ObSchemaStatusProxy::READABLE_SCHEMA_VERSION_CNAME, status.readable_schema_version},
  };
  const ObArrayWrap<CoreTableCell> cells(fields, ARRAYSIZEOF(fields));
  return write_core_table_cells(ObSchemaStatusProxy::OB_ALL_SCHEMA_STATUS_TNAME, 1, cells);
}

SchemaStatusValues SchemaStatusStorage::current() const noexcept
{
  ObSpinRLockGuard guard(cache_.schema_status_cache_lock_);
  return {cache_.schema_status_cache_.snapshot_timestamp_, cache_.schema_status_cache_.readable_schema_version_};
}

void SchemaStatusStorage::publish(const SchemaStatusValues &status) noexcept
{
  ObSpinWLockGuard guard(cache_.schema_status_cache_lock_);
  cache_.schema_status_cache_ = schema::ObRefreshSchemaStatus(status.snapshot_timestamp,
      status.readable_schema_version);
}
} // namespace oceanbase::table_access
