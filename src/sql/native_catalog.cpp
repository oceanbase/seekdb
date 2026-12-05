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

#include "rust/native_sql.h"

#include <new>
#include "common/ob_range.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "lib/time/ob_time_utility.h"
#include "share/ob_core_table_cells.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_column_schema.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_table_schema.h"
#include "share/schema/ob_sys_variable_mgr.h"
#include "share/system_variable/ob_system_variable_alias.h"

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
uint8_t privilege_bits(const blocksstable::ObStorageDatum *fields)
{
  return (fields[0].get_int() == 1 ? 1 : 0)    // priv_select
       | (fields[1].get_int() == 1 ? 2 : 0)    // priv_insert
       | (fields[2].get_int() == 1 ? 4 : 0);   // priv_update
}
} // namespace

NativeCatalog::NativeCatalog(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeCatalog::~NativeCatalog() = default;

int32_t read_greeting_autocommit(bool &enabled) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  const ObSimpleSysVariableSchema *settings = nullptr;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_sys_variable_schema(settings))) {
  } else if (settings == nullptr || settings->get_autocommit() == -1) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (settings->get_autocommit() != 0 && settings->get_autocommit() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    enabled = settings->get_autocommit() == 1;
  }
  return ret;
}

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
    const char *const (&fields)[Count], Consume consume, int64_t exact_version = 0)
{
  if (prefix > INT64_MAX) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = OB_SUCCESS;
  ObArenaAllocator arena(ObMemAttr("CatalogHistory"));
  ObTableSchema history(&arena);
  ObSEArray<uint64_t, Count> columns;
  ObObj first[4];
  ObObj last[4];
  ObNewRange range;
  int64_t runtime_version = 0;

  if (OB_FAIL(build_schema(history))) {
  } else if (exact_version != 0 && (exact_version < 0 || prefix == 0 || history.get_rowkey_column_num() != 2)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (prefix != 0 && (history.get_rowkey_column_num() < 1 || history.get_rowkey_column_num() > ARRAYSIZEOF(first))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(guard.get_schema_version(runtime_version))) {
  } else {
    for (const char *field : fields) {
      if (OB_FAIL(ret)) {
        break;
      }
      const auto *column = history.get_column_schema(field);
      if (OB_ISNULL(column)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(columns.push_back(column->get_column_id()))) {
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
      if (exact_version > 0) {
        first[1].set_int(exact_version);
        last[1].set_int(exact_version);
      }
      range.start_key_.assign(first, history.get_rowkey_column_num());
      range.end_key_.assign(last, history.get_rowkey_column_num());
      range.border_flag_.set_inclusive_start();
      range.border_flag_.set_inclusive_end();
    }
    ret = share::scan_catalog_rows(history, runtime_version, range, columns, consume);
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

int32_t NativeCatalog::login_names(rust::Vec<NativeLoginName> &out) const noexcept
{
  static constexpr const char *FIELDS[] = {"user_id", "schema_version", "is_deleted", "user_name"};
  return read_catalog_history(state_->guard, share::ObInnerTableSchema::all_user_history_schema,
      0, FIELDS, [&](const blocksstable::ObStorageDatum *row) -> int {
        for (int i = 0; i < 3; ++i) {
          if (row[i].is_null() || row[i].is_ext()) {
            return OB_ERR_UNEXPECTED;
          }
        }
        NativeLoginName fact{};
        fact.id = row[0].get_int();
        fact.version = row[1].get_int();
        fact.deleted = row[2].get_int() != 0;
        if (!fact.deleted) {
          if (row[3].is_null() || row[3].is_ext()) {
            return OB_ERR_UNEXPECTED;
          }
          fact.name = copy_name(row[3].get_string());
        }
        out.push_back(std::move(fact));
        return OB_SUCCESS;
      });
}

int32_t NativeCatalog::login_credential(uint64_t id, int64_t version, LoginCredential &out) const noexcept
{
  enum Field { DELETED, HOST, VERIFIER, LOCKED, TYPE, TLS_TYPE, CIPHER, ISSUER, SUBJECT, CHANGED_AT };
  static constexpr const char *FIELDS[] = {"is_deleted", "host", "passwd", "is_locked", "type",
      "ssl_type", "ssl_cipher", "x509_issuer", "x509_subject", "password_last_changed"};
  if (id == 0 || version <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  bool found = false;
  int ret = read_catalog_history(state_->guard, share::ObInnerTableSchema::all_user_history_schema,
      id, FIELDS, [&](const blocksstable::ObStorageDatum *row) -> int {
        if (found || row[DELETED].is_ext() || row[DELETED].is_null() || row[DELETED].get_int() != 0) {
          return OB_ERR_UNEXPECTED;
        }
        for (int i = HOST; i <= CHANGED_AT; ++i) {
          if (row[i].is_ext() || (row[i].is_null() && i != TYPE && i != CHANGED_AT)) {
            return OB_ERR_UNEXPECTED;
          }
        }
        out.host = copy_name(row[HOST].get_string());
        out.verifier = copy_name(row[VERIFIER].get_string());
        out.locked = row[LOCKED].get_int() != 0;
        out.role = !row[TYPE].is_null() && row[TYPE].get_int() == OB_ROLE;
        out.tls_type = row[TLS_TYPE].get_int();
        out.cipher = copy_name(row[CIPHER].get_string());
        out.issuer = copy_name(row[ISSUER].get_string());
        out.subject = copy_name(row[SUBJECT].get_string());
        out.changed_at = row[CHANGED_AT].is_null() ? -1 : row[CHANGED_AT].get_timestamp();
        found = true;
        return OB_SUCCESS;
      }, version);
  return ret == OB_SUCCESS && !found ? OB_SCHEMA_EAGAIN : ret;
}

int32_t NativeCatalog::login_settings(rust::Vec<NativeLoginSetting> &out) const noexcept
{
  int64_t version = 0;
  int ret = state_->guard.get_schema_version(version);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  return share::visit_system_variable_history(version, 0,
      [&](const share::SystemVariableRevision &row) -> int {
        const ObString name = row.name;
        NativeLoginSetting fact{};
        if (name == share::OB_SV_ACTIVATE_ALL_ROLES_ON_LOGIN) {
          fact.setting = LoginSetting::ActivateAllRoles;
        } else if (name == share::OB_SV_DEFAULT_PASSWORD_LIFETIME) {
          fact.setting = LoginSetting::PasswordLifetime;
        } else if (name == share::OB_SV_TCP_INVITED_NODES) {
          fact.setting = LoginSetting::InvitedNodes;
        } else if (name == share::OB_SV_INIT_CONNECT) {
          fact.setting = LoginSetting::InitConnect;
        } else {
          return OB_SUCCESS;
        }
        fact.version = row.version;
        fact.deleted = row.deleted;
        if (!fact.deleted) {
          if (!row.has_value) {
            return OB_ERR_UNEXPECTED;
          }
          fact.value = copy_name(row.value);
        }
        out.push_back(std::move(fact));
        return OB_SUCCESS;
      });
}

int32_t NativeCatalog::account_history(uint64_t id, rust::Vec<NativeAccountRevision> &out) const noexcept
{
  if (id == 0) {
    return OB_INVALID_ARGUMENT;
  }
  enum AccountField { ID, VERSION, DELETED, LOCKED, TYPE, CAN_SELECT, CAN_INSERT, CAN_UPDATE };
  static constexpr const char *ACCOUNT_FIELDS[] = {"user_id", "schema_version", "is_deleted",
      "is_locked", "type", "priv_select", "priv_insert", "priv_update"};
  const auto account = [&](const blocksstable::ObStorageDatum *row) -> int {
    for (int i = ID; i <= DELETED; ++i) {
      if (row[i].is_ext() || row[i].is_null()) {
        return OB_ERR_UNEXPECTED;
      }
    }
    NativeAccountRevision fact{};
    fact.id = row[ID].get_int();
    fact.version = row[VERSION].get_int();
    fact.deleted = row[DELETED].get_int() != 0;
    if (!fact.deleted) {
      for (int i = LOCKED; i <= CAN_UPDATE; ++i) {
        if (row[i].is_ext() || (i != TYPE && row[i].is_null())) {
          return OB_ERR_UNEXPECTED;
        }
      }
      fact.locked = row[LOCKED].get_int() != 0;
      fact.is_role = !row[TYPE].is_null() && row[TYPE].get_int() == OB_ROLE;
      fact.privileges = privilege_bits(row + CAN_SELECT);
    }
    out.push_back(fact);
    return OB_SUCCESS;
  };
  return read_catalog_history(state_->guard, share::ObInnerTableSchema::all_user_history_schema, id, ACCOUNT_FIELDS, account);
}

int32_t NativeCatalog::role_history(uint64_t id, rust::Vec<NativeRoleRevision> &out) const noexcept
{
  if (id == 0) {
    return OB_INVALID_ARGUMENT;
  }
  static constexpr const char *FIELDS[] = {"role_id", "schema_version", "is_deleted", "disable_flag"};
  return read_catalog_history(state_->guard, share::ObInnerTableSchema::all_role_grantee_map_history_schema,
      id, FIELDS, [&](const blocksstable::ObStorageDatum *row) -> int {
        for (int i = 0; i < 3; ++i) {
          if (row[i].is_ext() || row[i].is_null()) {
            return OB_ERR_UNEXPECTED;
          }
        }
        const bool deleted = row[2].get_int() != 0;
        if (!deleted && (row[3].is_ext() || row[3].is_null())) {
          return OB_ERR_UNEXPECTED;
        }
        out.push_back({row[0].get_int(), row[1].get_int(), deleted, !deleted && (row[3].get_int() & 1) != 0});
        return OB_SUCCESS;
      });
}

int32_t NativeCatalog::principal(uint64_t id, NativePrincipal &out) const noexcept
{
  using Inner = share::ObInnerTableSchema;
  enum Field { VERSION, DELETED, DATABASE, CAN_SELECT, CAN_INSERT, CAN_UPDATE, TABLE };
  static constexpr const char *DB_FIELDS[] = {
      "schema_version", "is_deleted", "database_name", "priv_select", "priv_insert", "priv_update"};
  static constexpr const char *TABLE_FIELDS[] = {
      "schema_version", "is_deleted", "database_name", "priv_select", "priv_insert", "priv_update", "table_name"};
  const auto append = [&](const blocksstable::ObStorageDatum *row, bool table_level) -> int {
    if (row[VERSION].is_null() || row[VERSION].is_ext() || row[DELETED].is_null() || row[DELETED].is_ext()
        || row[DATABASE].is_null() || row[DATABASE].is_ext() || row[DATABASE].get_string().empty()
        || (table_level && (row[TABLE].is_null() || row[TABLE].is_ext() || row[TABLE].get_string().empty()))) {
      return OB_ERR_UNEXPECTED;
    }
    NativeGrantRevision fact{};
    fact.version = row[VERSION].get_int();
    fact.deleted = row[DELETED].get_int() != 0;
    fact.database = copy_name(row[DATABASE].get_string());
    if (table_level) {
      fact.table = copy_name(row[TABLE].get_string());
    }
    if (!fact.deleted) {
      for (int i = CAN_SELECT; i <= CAN_UPDATE; ++i) {
        if (row[i].is_ext() || row[i].is_null()) {
          return OB_ERR_UNEXPECTED;
        }
      }
      fact.privileges = privilege_bits(row + CAN_SELECT);
    }
    out.grants.push_back(std::move(fact));
    return OB_SUCCESS;
  };
  int ret = OB_SUCCESS;
  if (OB_FAIL(account_history(id, out.accounts))) {
  } else if (OB_FAIL(role_history(id, out.roles))) {
  } else if (OB_FAIL(read_catalog_history(state_->guard, Inner::all_database_privilege_history_schema,
      id, DB_FIELDS, [&](const auto *row) { return append(row, false); }))) {
  } else {
    ret = read_catalog_history(state_->guard, Inner::all_table_privilege_history_schema,
        id, TABLE_FIELDS, [&](const auto *row) { return append(row, true); });
  }
  return ret;
}
} // namespace oceanbase::sql::binding
