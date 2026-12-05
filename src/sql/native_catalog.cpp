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

#include "rust/sql_binding.h"

#include <new>
#include "common/ob_range.h"
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/transaction/ob_i_transaction_service.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "lib/time/ob_time_utility.h"
#include "query/engine/basic/ob_pushdown_filter.h"
#include "rust/config.h"
#include "share/ob_share_util.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_column_schema.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_table_schema.h"

namespace oceanbase::sql::binding
{
using namespace common;
using namespace share::schema;

struct NativeCatalog::State
{
  ObSchemaGetterGuard guard;
};

namespace
{
int read_stamp(ObSchemaGetterGuard &guard, NativeCatalogStamp &stamp)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(stamp.version))) {
  } else if (OB_FAIL(guard.get_runtime_name_case_mode(mode))) {
  } else {
    stamp.tenant_id = OB_SERVER_RUNTIME_ID;
    stamp.case_mode = static_cast<int32_t>(mode);
  }
  return ret;
}

rust::Vec<uint8_t> copy_name(const ObString &source)
{
  rust::Vec<uint8_t> name;
  name.reserve(source.length());
  for (int32_t i = 0; i < source.length(); ++i) {
    name.push_back(static_cast<uint8_t>(source.ptr()[i]));
  }
  return name;
}

// Stable wire bits shared with the Rust catalog.
uint8_t privilege_bits(ObPrivSet raw)
{
  return ((raw & OB_PRIV_SELECT) != 0 ? 1 : 0)
       | ((raw & OB_PRIV_INSERT) != 0 ? 2 : 0)
       | ((raw & OB_PRIV_UPDATE) != 0 ? 4 : 0);
}
} // namespace

NativeCatalog::NativeCatalog(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeCatalog::~NativeCatalog() = default;

int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept
{
  ObSchemaGetterGuard guard;
  return read_stamp(guard, stamp);
}

std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &stamp, int32_t &code) noexcept
{
  auto state = std::unique_ptr<NativeCatalog::State>(new (std::nothrow) NativeCatalog::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = read_stamp(state->guard, stamp);
  std::unique_ptr<NativeCatalog> result;
  if (OB_SUCCESS == code) {
    result.reset(new (std::nothrow) NativeCatalog(std::move(state)));
    if (!result) {
      code = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  return result;
}

int32_t NativeCatalog::databases(rust::Vec<NativeDatabaseDefinition> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObDatabaseSchema *, 16> databases;
  if (OB_FAIL(state_->guard.get_database_schemas_in_runtime(databases))) {
  } else {
    out.reserve(databases.count());
    for (const auto *database : databases) {
      if (nullptr == database) {
        return OB_ERR_UNEXPECTED;
      }
      out.push_back({database->get_database_id(), database->get_schema_version(),
          copy_name(database->get_database_name_str()), database->is_in_recyclebin()});
    }
  }
  return ret;
}

int32_t NativeCatalog::tables(uint64_t database_id, rust::Vec<NativeTableDefinition> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObSimpleTableSchemaV2 *, 32> tables;
  if (OB_FAIL(state_->guard.get_table_schemas_in_database(database_id, tables))) {
  } else {
    out.reserve(tables.count());
    for (const auto *table : tables) {
      if (nullptr == table) {
        return OB_ERR_UNEXPECTED;
      }
      out.push_back({table->get_table_id(), table->get_schema_version(),
          copy_name(table->get_table_name_str()), table->is_user_table(), table->is_user_hidden_table(),
          table->is_in_recyclebin(), table->is_index_table()});
    }
  }
  return ret;
}

namespace
{
template <size_t Count, typename Consume>
int read_catalog_history(ObSchemaGetterGuard &guard,
    int (*build_schema)(ObTableSchema &), uint64_t prefix,
    const char *const (&fields)[Count], Consume consume)
{
  using namespace data_plane;
  using namespace storage;
  using namespace transaction;
  if (prefix > INT64_MAX) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = OB_SUCCESS;
  auto *scanner = share::server_service<ObITabletScan>();
  auto *transactions = query_transaction_service();
  ObArenaAllocator arena(ObMemAttr("CatalogHistory"));
  ObTableSchema history(&arena);
  ObTableParam table_param(arena);
  ObTableScanParam scan;
  ObTxDesc *transaction = nullptr;
  ObNewRowIterator *iterator = nullptr;
  bool started = false;
  ObTxParam options;
  ObObj first[3];
  ObObj last[3];
  ObNewRange range;

  if (OB_ISNULL(scanner) || OB_ISNULL(transactions)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(build_schema(history))) {
  } else if (prefix != 0 && (history.get_rowkey_column_num() < 1 || history.get_rowkey_column_num() > 3)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(share::ObShareUtil::get_abs_timeout(config::internal_sql_execute_timeout(), scan.timeout_))) {
  } else {
    for (const char *field : fields) {
      if (OB_FAIL(ret)) {
        break;
      }
      const auto *column = history.get_column_schema(field);
      if (OB_ISNULL(column)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(scan.column_ids_.push_back(column->get_column_id()))) {
      }
    }
  }
  if (OB_SUCC(ret)) {
    range.table_id_ = history.get_table_id();
    if (prefix == 0) {
      range.set_whole_range();
    } else {
      first[0].set_int(prefix);
      last[0].set_int(prefix);
      for (int i = 1; i < history.get_rowkey_column_num(); ++i) {
        first[i].set_min_value();
        last[i].set_max_value();
      }
      range.start_key_.assign(first, history.get_rowkey_column_num());
      range.end_key_.assign(last, history.get_rowkey_column_num());
      range.border_flag_.set_inclusive_start();
      range.border_flag_.set_inclusive_end();
    }
    options.access_mode_ = ObTxAccessMode::RD_ONLY;
    options.timeout_us_ = scan.timeout_ - ObTimeUtility::current_time();
    scan.tablet_id_ = history.get_tablet_id();
    scan.index_id_ = history.get_table_id();
    scan.schema_version_ = share::OB_CORE_SCHEMA_VERSION;
    scan.allocator_ = &arena;
    scan.scan_allocator_ = &arena;
    scan.table_param_ = &table_param;
    scan.reserved_cell_count_ = scan.column_ids_.count();
    if (options.timeout_us_ <= 0) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(guard.get_schema_version(scan.runtime_schema_version_))) {
    } else if (OB_FAIL(scan.key_ranges_.push_back(range))) {
    } else if (OB_FAIL(table_param.convert(history, scan.column_ids_, ObStoragePushdownFlag()))) {
    } else if (OB_FAIL(transactions->acquire_tx(transaction))) {
    } else if (OB_FAIL(transactions->start_tx(*transaction, options))) {
    } else {
      started = true;
      prepare_tx_for_statement(*transaction);
      scan.tx_id_ = tx_desc_id(transaction);
      scan.tx_seq_base_ = tx_desc_seq_base(transaction);
      if (OB_FAIL(transactions->get_read_snapshot(*transaction, ObTxIsolationLevel::RC, scan.timeout_, scan.snapshot_))) {
      } else if (OB_FAIL(scanner->table_scan(scan, iterator))) {
      }
    }
  }

  while (OB_SUCC(ret)) {
    blocksstable::ObDatumRow *row = nullptr;
    if (OB_FAIL(table_scan_next_datum_row(iterator, row))) {
    } else if (OB_ISNULL(row) || row->get_column_count() != scan.column_ids_.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = consume(row->storage_datums_);
    }
  }
  if (OB_ITER_END == ret) {
    ret = OB_SUCCESS;
  }
  if (nullptr != iterator) {
    const int reverted = scanner->revert_scan_iter(iterator);
    if (OB_SUCC(ret)) {
      ret = reverted;
    }
  }
  if (nullptr != transaction) {
    if (started) {
      const int rolled_back = transactions->rollback_tx(*transaction, scan.timeout_);
      if (OB_SUCC(ret)) {
        ret = rolled_back;
      }
    }
    const int released = transactions->release_tx(*transaction);
    if (OB_SUCC(ret)) {
      ret = released;
    }
  }
  return ret;
}

} // namespace

int32_t NativeCatalog::column_history(uint64_t table_id,
    rust::Vec<NativeColumnHistory> &out) const noexcept
{
  enum Field {
    COLUMN_ID, VERSION, DELETED, NAME, TYPE, COLLATION, LENGTH,
    KEY_POSITION, NULLABLE, HIDDEN, FLAGS, ORDER, AUTOINCREMENT,
    PRECISION, SCALE, SKIP_INDEX_ATTR, ORIG_DEFAULT, ORIG_DEFAULT_V2, CUR_DEFAULT, CUR_DEFAULT_V2, FIELD_COUNT,
  };
  static constexpr const char *FIELDS[FIELD_COUNT] = {
    "column_id", "schema_version", "is_deleted", "column_name", "data_type",
    "collation_type", "data_length", "rowkey_position", "nullable", "is_hidden", "column_flags",
    "order_in_rowkey", "autoincrement", "data_precision", "data_scale", "skip_index_attr",
    "orig_default_value", "orig_default_value_v2", "cur_default_value", "cur_default_value_v2",
  };

  if (table_id == 0) {
    return OB_INVALID_ARGUMENT;
  }
  return read_catalog_history(state_->guard, share::ObInnerTableSchema::all_column_history_schema,
      table_id, FIELDS, [&](const blocksstable::ObStorageDatum *cells) -> int {
      const auto present = [&](int first_field, int last_field) {
        for (int i = first_field; i <= last_field; ++i) {
          if (cells[i].is_null() || cells[i].is_ext()) {
            return false;
          }
        }
        return true;
      };
      if (!present(COLUMN_ID, DELETED)
          || (cells[DELETED].get_int() == 0
              && (!present(NAME, HIDDEN) || !present(ORDER, AUTOINCREMENT)))) {
        return OB_ERR_UNEXPECTED;
      }
      NativeColumnHistory fact{};
      fact.column.id = cells[COLUMN_ID].get_int();
      fact.version = cells[VERSION].get_int();
      fact.deleted = cells[DELETED].get_int() != 0;
      auto &column = fact.column;
      column.data_type = NativeColumnType::Other;
      if (!fact.deleted) {
        column.name = copy_name(cells[NAME].get_string());
        const int64_t type = cells[TYPE].get_int();
        if (ObInt32Type == type) {
          column.data_type = NativeColumnType::Signed32;
        } else if (ObIntType == type) {
          column.data_type = NativeColumnType::Signed64;
        } else if (ObVarcharType == type && CS_TYPE_BINARY == cells[COLLATION].get_int()) {
          column.data_type = NativeColumnType::Varbinary;
        }
        const int64_t size = cells[LENGTH].get_int();
        column.size = size > 0 ? static_cast<uint32_t>(size) : 0;
        column.key_position = cells[KEY_POSITION].get_int();
        column.nullable = cells[NULLABLE].get_int() != 0;
        const int64_t flags = cells[FLAGS].is_null() ? 0 : cells[FLAGS].get_int();
        column.visible = cells[HIDDEN].get_int() == 0 && !(flags & INVISIBLE_COLUMN_FLAG);
        column.generated = (flags & (VIRTUAL_GENERATED_COLUMN_FLAG | STORED_GENERATED_COLUMN_FLAG)) != 0;
        const bool not_null_constraint = (flags & COLUMN_NOT_NULL_CONSTRAINT_FLAG) != 0;
        column.not_null_relied = not_null_constraint && (flags & NOT_NULL_RELY_FLAG) != 0;
        column.not_null_validated = not_null_constraint && (flags & NOT_NULL_VALIDATE_FLAG) != 0;
        column.not_null_enabled = not_null_constraint && (flags & NOT_NULL_ENABLE_FLAG) != 0;
        auto &storage = column.storage;
        storage.id = static_cast<uint64_t>(column.id);
        storage.data_type = column.data_type;
        storage.size = column.size;
        storage.precision = cells[PRECISION].is_null() ? -1 : cells[PRECISION].get_int();
        storage.scale = cells[SCALE].is_null() ? -1 : cells[SCALE].get_int();
        const int64_t order = cells[ORDER].get_int();
        if (order != ASC && order != DESC) {
          return OB_ERR_UNEXPECTED;
        }
        storage.descending = order == DESC;
        storage.autoincrement = cells[AUTOINCREMENT].get_int() != 0;
        storage.skip_index_attr = cells[SKIP_INDEX_ATTR].is_null() ? 0 : cells[SKIP_INDEX_ATTR].get_int();
        const auto &original = cells[ORIG_DEFAULT_V2].is_null() ? cells[ORIG_DEFAULT] : cells[ORIG_DEFAULT_V2];
        if (original.is_ext()) {
          return OB_ERR_UNEXPECTED;
        }
        storage.has_original_default = !original.is_null();
        if (storage.has_original_default) {
          storage.original_default = copy_name(original.get_string());
        }
        const auto &current = cells[CUR_DEFAULT_V2].is_null() ? cells[CUR_DEFAULT] : cells[CUR_DEFAULT_V2];
        if (current.is_ext()) {
          return OB_ERR_UNEXPECTED;
        }
        storage.current_default_is_expression = (flags & DEFAULT_EXPR_V2_COLUMN_FLAG) != 0;
        storage.has_current_default = !current.is_null();
        if (storage.has_current_default) {
          storage.current_default = copy_name(current.get_string());
        }
      }
      out.push_back(std::move(fact));
      return OB_SUCCESS;
    });
}

int32_t NativeCatalog::table_storage_facts(uint64_t table_id, NativeTableStorageFacts &out) noexcept
{
  const ObSimpleTableSchemaV2 *table = nullptr;
  ObSEArray<const ObSimpleTableSchemaV2 *, 4> indexes;
  int ret = OB_SUCCESS;
  if (OB_FAIL(state_->guard.get_simple_table_schema(table_id, table))) {
  } else if (OB_ISNULL(table)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(state_->guard.get_index_schemas_with_data_table_id(table_id, indexes))) {
  } else {
    out.version = table->get_schema_version();
    out.tablet_id = table->get_tablet_id().id();
    out.partitioned = table->get_part_level() != PARTITION_LEVEL_ZERO;
    out.index_organized = table->is_index_organized_table();
    out.secondary_index_count = indexes.count();
  }
  return ret;
}

int32_t NativeCatalog::relation_history(NativeRelationKind kind, uint64_t table_id,
    rust::Vec<NativeRelationHistory> &out) const noexcept
{
  using Inner = share::ObInnerTableSchema;
  const auto append = [&](const blocksstable::ObStorageDatum *cells, bool foreign_key) {
    const int count = foreign_key ? 5 : 4;
    for (int i = 0; i < count; ++i) {
      if (cells[i].is_ext() || (i < 3 && cells[i].is_null())) {
        return OB_ERR_UNEXPECTED;
      }
    }
    const int64_t source = cells[3].is_null() ? 0 : cells[3].get_int();
    const int64_t target = foreign_key && !cells[4].is_null() ? cells[4].get_int() : 0;
    out.push_back({cells[0].get_int(), cells[1].get_int(), cells[2].get_int() != 0, source, target});
    return OB_SUCCESS;
  };

  if (NativeRelationKind::Constraint == kind) {
    static constexpr const char *FIELDS[] = {"constraint_id", "schema_version", "is_deleted", "table_id"};
    return read_catalog_history(state_->guard, Inner::all_constraint_history_schema,
        table_id, FIELDS, [&](const auto *row) { return append(row, false); });
  } else if (NativeRelationKind::ForeignKey == kind) {
    static constexpr const char *FIELDS[] = {"foreign_key_id", "schema_version", "is_deleted",
        "child_table_id", "parent_table_id"};
    return read_catalog_history(state_->guard, Inner::all_foreign_key_history_schema,
        0, FIELDS, [&](const auto *row) { return append(row, true); });
  } else if (NativeRelationKind::Trigger == kind) {
    static constexpr const char *FIELDS[] = {"trigger_id", "schema_version", "is_deleted", "base_object_id"};
    return read_catalog_history(state_->guard, Inner::all_trigger_history_schema,
        0, FIELDS, [&](const auto *row) { return append(row, false); });
  }
  return OB_INVALID_ARGUMENT;
}

int32_t NativeCatalog::principal(uint64_t id, NativePrincipal &out) noexcept
{
  auto &guard = state_->guard;
  const ObUserInfo *user = nullptr;
  ObSEArray<const ObDBPriv *, 8> db_grants;
  ObSEArray<const ObTablePriv *, 8> table_grants;
  int ret = OB_SUCCESS;
  if (OB_FAIL(guard.get_user_info(id, user))) {
  } else if (nullptr == user) {
    out.found = false;
  } else if (OB_FAIL(guard.get_db_priv_with_user_id(id, db_grants))) {
  } else if (OB_FAIL(guard.get_table_priv_with_user_id(id, table_grants))) {
  } else {
    out.found = true;
    out.locked = user->get_is_locked();
    out.is_role = user->is_role();
    out.privileges = privilege_bits(user->get_priv_set());
    for (uint64_t role : user->get_role_id_array()) {
      out.roles.push_back(role);
    }
    out.grants.reserve(db_grants.count() + table_grants.count());
    for (const auto *grant : db_grants) {
      if (nullptr == grant) {
        return OB_ERR_UNEXPECTED;
      }
      out.grants.push_back({copy_name(grant->get_database_name_str()), {}, privilege_bits(grant->get_priv_set())});
    }
    for (const auto *grant : table_grants) {
      if (nullptr == grant) {
        return OB_ERR_UNEXPECTED;
      }
      out.grants.push_back({copy_name(grant->get_database_name_str()),
          copy_name(grant->get_table_name_str()), privilege_bits(grant->get_priv_set())});
    }
  }
  return ret;
}
} // namespace oceanbase::sql::binding
