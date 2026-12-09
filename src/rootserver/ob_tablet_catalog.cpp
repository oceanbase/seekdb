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

#include "rootserver/ob_tablet_catalog.h"
#include "common/mysqlclient/ob_mysql_transaction.h"
#include "common/ob_timeout_ctx.h"
#include "lib/container/ob_se_array.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "rust/config.h"
#include "rust/table_access.h"
#include "share/ob_core_table_cells.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_schema_service.h"
#include "share/tablet/ob_tablet_info.h"
#include <algorithm>

namespace oceanbase::rootserver::tablet_catalog
{
using namespace common;

namespace
{
constexpr int64_t MAPPING_BATCH_SIZE = 200;
constexpr int64_t HISTORY_BATCH_SIZE = 10000;

template <class Write>
int write_mapping_statement(common::ObMySQLTransaction &trans, Write write)
{
  int ret = OB_SUCCESS;
  common::ObTimeoutCtx timeout;
  data_plane::ILocalTransaction *tx = nullptr;
  auto *connection = trans.get_connection();
  if (!trans.check_inner_stat() || connection == nullptr) {
    ret = OB_INNER_STAT_ERROR;
  } else if (OB_FAIL(share::ObShareUtil::set_default_timeout_ctx(timeout, config::internal_sql_execute_timeout()))) {
  } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::catalog_transaction(*connection, tx))) {
  } else if (tx == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = share::with_catalog_statement(*tx, timeout.get_abs_timeout(), write);
    trans.record_direct_write(ret);
  }
  return ret;
}

template <class Row, class Input, class Encode, class Write>
int write_mapping_batches(common::ObMySQLTransaction &trans, const common::ObIArray<Input> &input,
    int64_t batch_size, Encode encode, Write write)
{
  int ret = OB_SUCCESS;
  for (int64_t first = 0; OB_SUCC(ret) && first < input.count(); first += batch_size) {
    const int64_t end = std::min(first + batch_size, input.count());
    common::ObSEArray<Row, 16> rows;
    for (int64_t i = first; OB_SUCC(ret) && i < end; ++i) {
      Row row{};
      if (OB_FAIL(encode(input.at(i), row))) {
      } else {
        ret = rows.push_back(row);
      }
    }
    if (OB_SUCC(ret)) {
      const rust::Slice<const Row> batch(rows.get_data(), rows.count());
      ret = write_mapping_statement(trans, [&](table_access::EngineStatement &statement) {
        return write(statement, batch);
      });
    }
  }
  return ret;
}

int encode_mapping(const share::ObTabletTablePair &pair, table_access::TabletMapping &row)
{
  if (!pair.is_valid() || !pair.get_tablet_id().is_valid()) {
    return OB_INVALID_ARGUMENT;
  }
  row = {pair.get_tablet_id().id(), pair.get_table_id()};
  return OB_SUCCESS;
}

int encode_tablet(const common::ObTabletID &tablet, uint64_t &id)
{
  id = tablet.id();
  return tablet.is_valid() ? OB_SUCCESS : OB_INVALID_ARGUMENT;
}

bool valid_history_revision(int64_t version)
{
  return version > 0 && share::schema::ObSchemaService::is_formal_version(version);
}
} // namespace

int publish_mappings(common::ObMySQLTransaction &trans, const common::ObIArray<share::ObTabletTablePair> &mappings)
{
  return write_mapping_batches<table_access::TabletMapping>(
      trans, mappings, MAPPING_BATCH_SIZE, encode_mapping, table_access::upsert_tablet_mappings);
}

int append_history(common::ObMySQLTransaction &trans, int64_t schema_version,
    const common::ObIArray<share::ObTabletTablePair> &mappings)
{
  if (mappings.empty() || !valid_history_revision(schema_version)) {
    return OB_INVALID_ARGUMENT;
  }
  return write_mapping_batches<table_access::TabletMapping>(trans, mappings, HISTORY_BATCH_SIZE, encode_mapping,
      [&](table_access::EngineStatement &statement, rust::Slice<const table_access::TabletMapping> batch) {
        return table_access::append_tablet_mapping_history(statement, schema_version, batch);
      });
}

int record_drop(common::ObMySQLTransaction &trans, int64_t schema_version,
    const common::ObIArray<common::ObTabletID> &tablets)
{
  if (tablets.empty()) {
    return OB_INVALID_ARGUMENT;
  }
  const int ret = write_mapping_batches<uint64_t>(
      trans, tablets, MAPPING_BATCH_SIZE, encode_tablet, table_access::delete_tablet_mappings);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  if (!valid_history_revision(schema_version)) {
    return OB_INVALID_ARGUMENT;
  }
  return write_mapping_batches<uint64_t>(trans, tablets, HISTORY_BATCH_SIZE, encode_tablet,
      [&](table_access::EngineStatement &statement, rust::Slice<const uint64_t> batch) {
        return table_access::append_tablet_tombstones(statement, schema_version, batch);
      });
}

int replace_owner(common::ObMySQLTransaction &trans, uint64_t table, const common::ObTabletID &tablet)
{
  if (!tablet.is_valid() || table == common::OB_INVALID_ID) {
    return OB_INVALID_ARGUMENT;
  }
  bool changed = false;
  const int ret = write_mapping_statement(trans, [&](table_access::EngineStatement &statement) {
    return table_access::replace_tablet_owner(statement, tablet.id(), table, changed);
  });
  return ret == OB_SUCCESS && !changed ? OB_ERR_UNEXPECTED : ret;
}
} // namespace oceanbase::rootserver::tablet_catalog
