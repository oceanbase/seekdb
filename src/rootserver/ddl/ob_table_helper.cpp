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

#define USING_LOG_PREFIX RS
#include "rootserver/ddl/ob_table_helper.h"
#include "rootserver/ob_index_builder.h"
#include "rootserver/ob_lob_meta_builder.h"
#include "rootserver/ob_lob_piece_builder.h"
#include "rootserver/ob_table_creator.h"
#include "rootserver/freeze/ob_major_freeze_helper.h"
#include "share/ob_rpc_struct.h"
#include "share/ob_debug_sync_point.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/engine/cmd/ob_partition_executor_utils.h"
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "sql/resolver/ddl/ob_index_builder_util.h"
#include "rust/sql_command.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::rootserver;



namespace oceanbase::sql::command
{
struct ReplacementColumnReader
{
  ObSchemaGuardWrapper &guard;
  const ObTableSchema &parent;
  const ObMockFKParentTableSchema &mock;
  const ObForeignKeyInfo *foreign_key = nullptr;
  const ObTableSchema *child = nullptr;
  const ObColumnSchemaV2 *child_column = nullptr;
  const ObColumnSchemaV2 *parent_column = nullptr;

  const ObColumnSchemaV2 *stored_child_column(size_t slot) const
  {
    return child->get_column_schema(foreign_key->child_column_ids_.at(slot));
  }

  bool stored_parent_name(size_t slot, ObString &name) const
  {
    bool exists = false;
    (void) mock.get_column_name_by_column_id(foreign_key->parent_column_ids_.at(slot), name, exists);
    return exists;
  }
};

ReplacementColumnLayout load_replacement_child(ReplacementColumnReader &reader, size_t foreign_key) noexcept
{
  reader.foreign_key = &reader.mock.get_foreign_key_infos().at(foreign_key);
  const int code = reader.guard.get_table_schema(reader.foreign_key->child_table_id_, reader.child);
  const bool present = code == OB_SUCCESS && reader.child != nullptr;
  return {code, present, static_cast<size_t>(reader.foreign_key->child_column_ids_.count()),
      static_cast<size_t>(reader.foreign_key->parent_column_ids_.count()),
      present && reader.child->get_table_id() == reader.parent.get_table_id()};
}

bool replacement_has_child_column(const ReplacementColumnReader &reader, size_t slot) noexcept
{
  return reader.stored_child_column(slot) != nullptr;
}

bool replacement_has_parent_name(const ReplacementColumnReader &reader, size_t slot) noexcept
{
  ObString name;
  return reader.stored_parent_name(slot, name);
}

bool replacement_columns_share_name(const ReplacementColumnReader &reader, size_t slot) noexcept
{
  ObString name;
  const auto *child = reader.stored_child_column(slot);
  return child != nullptr && reader.stored_parent_name(slot, name)
      && 0 == name.compare(child->get_column_name_str());
}

ForeignKeyStoragePair read_replacement_column_pair(ReplacementColumnReader &reader, size_t slot) noexcept
{
  ObString parent_name;
  reader.parent_column = reader.stored_parent_name(slot, parent_name)
      ? reader.parent.get_column_schema(parent_name) : nullptr;
  const auto *stored_child = reader.stored_child_column(slot);
  reader.child_column = stored_child != nullptr
      ? reader.child->get_column_schema(stored_child->get_column_name_str()) : nullptr;
  return reader.parent_column == nullptr || reader.child_column == nullptr ? ForeignKeyStoragePair{}
      : ForeignKeyStoragePair{true, foreign_key_storage_column(*reader.child_column),
          foreign_key_storage_column(*reader.parent_column)};
}

static int admit_replacement_columns(ObSchemaGuardWrapper &guard,
    const ObTableSchema &parent, const ObMockFKParentTableSchema &mock)
{
  ReplacementColumnReader reader{guard, parent, mock};
  const auto result = check_mock_replacement_columns(
      reader, mock.get_foreign_key_infos().count(), OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
  switch (result.status) {
    case ReplacementColumnStatus::Valid:
      return OB_SUCCESS;
    case ReplacementColumnStatus::ServiceError:
      return result.code;
    case ReplacementColumnStatus::MissingChild:
      return OB_ERR_PARALLEL_DDL_CONFLICT;
    case ReplacementColumnStatus::InvalidCatalog:
      return OB_ERR_UNEXPECTED;
    case ReplacementColumnStatus::ColumnError:
      (void) report_foreign_key_column_diagnostic(result.column, reader.child_column, reader.parent_column);
      return OB_ERR_CANNOT_ADD_FOREIGN;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace oceanbase::sql::command

int ObTableHelper::try_replace_mock_fk_parent_table_(
                   const uint64_t replace_mock_fk_parent_table_id,
                   ObMockFKParentTableSchema *&new_mock_fk_parent_table)
{
  int ret = OB_SUCCESS;
  new_mock_fk_parent_table = NULL;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_INVALID_ID == replace_mock_fk_parent_table_id) {
    // do nothing
  } else if (OB_UNLIKELY(new_tables_.count() <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    // check if data table's columns are matched with existed mock fk parent table
    const ObTableSchema &data_table = new_tables_.at(0);

    ObArray<const share::schema::ObTableSchema*> index_schemas;
    for (int64_t i = 1; OB_SUCC(ret) && i < new_tables_.count(); ++i) {
      if (new_tables_.at(i).is_unique_index()
          && OB_FAIL(index_schemas.push_back(&new_tables_.at(i)))) {
      }
    } // end for

    const ObMockFKParentTableSchema *mock_fk_parent_table = NULL;
    if (FAILEDx(schema_guard_wrapper_.get_mock_fk_parent_table_schema(
        replace_mock_fk_parent_table_id, mock_fk_parent_table))) {
    } else if (OB_ISNULL(mock_fk_parent_table)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(sql::command::admit_replacement_columns(
               schema_guard_wrapper_, data_table, *mock_fk_parent_table))) {
    } else if (OB_FAIL(ObSchemaUtils::alloc_schema(
               allocator_, *mock_fk_parent_table, new_mock_fk_parent_table))) {
    } else {
      (void) new_mock_fk_parent_table->set_operation_type(
             ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_REPLACED_BY_REAL_PREANT_TABLE);
      ret = ObDDLService::bind_mock_parent_replacement(
          data_table, *mock_fk_parent_table, index_schemas, *new_mock_fk_parent_table, false);
    }
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct CreateSchemaCatalog
{
  ObMultiVersionSchemaService &versions;
  ObTableSqlService &table_sql;
  ObDDLSQLTransaction &transaction;
  ObIArray<ObTableSchema> &tables;
  const ObString *ddl;
};

int32_t lock_create_dictionary(CreateSchemaCatalog &catalog, size_t slot) noexcept
{
  return ObFtsIndexBuilderUtil::try_load_and_lock_dictionary_tables(catalog.tables.at(slot), catalog.transaction);
}

int32_t stamp_create_schema_version(CreateSchemaCatalog &catalog, size_t slot) noexcept
{
  int64_t version = OB_INVALID_VERSION;
  const int code = catalog.versions.gen_new_schema_version(version);
  if (code == OB_SUCCESS) {
    catalog.tables.at(slot).set_schema_version(version);
  }
  return code;
}

bool create_schema_is_vector_delta(const CreateSchemaCatalog &catalog, size_t slot) noexcept
{
  return catalog.tables.at(slot).is_vec_delta_buffer_type();
}

int32_t add_create_vector_jobs(CreateSchemaCatalog &catalog, size_t slot) noexcept
{
  const auto &table = catalog.tables.at(slot);
  return ObVectorIndexUtil::add_dbms_vector_jobs(catalog.transaction, table.get_table_id(), table.get_exec_env());
}

int32_t write_create_schema_batch(CreateSchemaCatalog &catalog) noexcept
{
  return catalog.table_sql.batch_create_table(catalog.tables, catalog.transaction, catalog.ddl, true);
}
} // namespace oceanbase::sql::command

int ObTableHelper::create_tables_(const ObString *ddl_stmt_str)
{
  const int code = check_inner_stat_();
  if (code != OB_SUCCESS) {
    return code;
  }
  auto *service = schema_service_->get_schema_service();
  if (service == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  using namespace oceanbase::sql::command;
  CreateSchemaCatalog catalog{*schema_service_, service->get_table_sql_service(), get_trans_(), new_tables_, ddl_stmt_str};
  return persist_create_schemas(catalog, new_tables_.count());
}

namespace oceanbase::sql::command
{
struct MockPublicationCatalog
{
  ObMultiVersionSchemaService &versions;
  ObSchemaGuardWrapper &guard;
  ObTableSqlService &tables;
  ObDDLSQLTransaction &transaction;
  const ObIArray<ObMockFKParentTableSchema *> &entries;
};

MockPublicationEntry prepare_mock_publication(MockPublicationCatalog &catalog, size_t slot) noexcept
{
  auto *mock = catalog.entries.at(slot);
  using Operation = MockPublicationOperation;
  if (mock == nullptr) {
    return {OB_SUCCESS, false, Operation::Unsupported};
  }
  int64_t version = OB_INVALID_VERSION;
  const int code = catalog.versions.gen_new_schema_version(version);
  if (code != OB_SUCCESS) {
    return {code, true, Operation::Unsupported};
  }
  mock->set_schema_version(version);
  switch (mock->get_operation_type()) {
    case MOCK_FK_PARENT_TABLE_OP_CREATE_TABLE_BY_ADD_FK_IN_CHILD_TBALE:
      return {OB_SUCCESS, true, Operation::Insert};
    case MOCK_FK_PARENT_TABLE_OP_UPDATE_SCHEMA_VERSION:
    case MOCK_FK_PARENT_TABLE_OP_ADD_COLUMN:
      return {OB_SUCCESS, true, Operation::Alter};
    case MOCK_FK_PARENT_TABLE_OP_REPLACED_BY_REAL_PREANT_TABLE:
      return {OB_SUCCESS, true, Operation::Replace};
    default:
      return {OB_SUCCESS, true, Operation::Unsupported};
  }
}

int32_t insert_published_mock(MockPublicationCatalog &catalog, size_t slot) noexcept
{
  return catalog.tables.add_mock_fk_parent_table(&catalog.transaction, *catalog.entries.at(slot), false);
}

int32_t alter_published_mock(MockPublicationCatalog &catalog, size_t slot) noexcept
{
  return catalog.tables.alter_mock_fk_parent_table(&catalog.transaction, *catalog.entries.at(slot));
}

MockPublicationChildren replace_published_mock(MockPublicationCatalog &catalog, size_t slot, uint64_t previous) noexcept
{
  const ObMockFKParentTableSchema *source = nullptr;
  int code = catalog.guard.get_mock_fk_parent_table_schema(previous, source);
  if (code != OB_SUCCESS || source == nullptr) {
    return {code, false, 0};
  }
  const auto &mock = *catalog.entries.at(slot);
  code = catalog.tables.replace_mock_fk_parent_table(&catalog.transaction, mock, source);
  return {code, true, static_cast<size_t>(mock.get_foreign_key_infos().count())};
}

MockPublicationVersionTarget read_mock_publication_child(
    MockPublicationCatalog &catalog, size_t slot, size_t child) noexcept
{
  const uint64_t table_id = catalog.entries.at(slot)->get_foreign_key_infos().at(child).child_table_id_;
  const ObTableSchema *table = nullptr;
  const int code = catalog.guard.get_table_schema(table_id, table);
  const bool present = code == OB_SUCCESS && table != nullptr;
  return {code, present, table_id, present && table->get_in_offline_ddl_white_list()};
}

int32_t refresh_mock_publication_version(MockPublicationCatalog &catalog, uint64_t id, bool offline_ddl_allowed) noexcept
{
  return catalog.tables.update_data_table_schema_version(catalog.transaction, id, offline_ddl_allowed);
}
} // namespace oceanbase::sql::command

int ObTableHelper::deal_with_mock_fk_parent_tables_(const uint64_t replace_mock_fk_parent_table_id)
{
  int ret = check_inner_stat_();
  ObSchemaService *service = nullptr;
  if (OB_FAIL(ret)) {
    return ret;
  } else if (OB_ISNULL(service = schema_service_->get_schema_service()) || new_tables_.empty()) {
    return OB_ERR_UNEXPECTED;
  }
  using namespace oceanbase::sql::command;
  MockPublicationCatalog catalog{*schema_service_, schema_guard_wrapper_, service->get_table_sql_service(),
      get_trans_(), new_mock_fk_parent_tables_};
  const auto result = publish_created_mock_parents(catalog, new_mock_fk_parent_tables_.count(),
      replace_mock_fk_parent_table_id != OB_INVALID_ID,
      replace_mock_fk_parent_table_id, new_tables_.at(0).get_table_id());
  switch (result.status) {
    case MockPublicationStatus::Valid:
      return OB_SUCCESS;
    case MockPublicationStatus::ServiceError:
      return result.code;
    case MockPublicationStatus::MissingSchema:
      return OB_ERR_UNEXPECTED;
    case MockPublicationStatus::Unsupported:
      return OB_NOT_SUPPORTED;
  }
  return OB_ERR_UNEXPECTED;
}

namespace oceanbase::sql::command
{
struct CreateTabletCatalog
{
  const ObIArray<ObTableSchema> &tables;
  ObTableCreator &creator;
  ObTableSqlService &table_sql;
  ObDDLSQLTransaction &transaction;
  const int64_t schema_version;
  ObArray<const ObTableSchema *> local;
  ObArray<bool> empty_majors;
  ObArray<uint64_t> ids;
};

CreateTabletFacts read_create_tablet_facts(const CreateTabletCatalog &catalog, size_t slot) noexcept
{
  const auto &table = catalog.tables.at(slot);
  return {table.has_tablet(), table.is_global_index_table()};
}

int32_t collect_create_local_tablet(CreateTabletCatalog &catalog, size_t slot) noexcept
{
  const int code = catalog.local.push_back(&catalog.tables.at(slot));
  return code == OB_SUCCESS ? catalog.empty_majors.push_back(true) : code;
}

int32_t queue_create_global_tablet(CreateTabletCatalog &catalog, size_t slot) noexcept
{
  return catalog.creator.add_create_tablets_of_table_arg(catalog.tables.at(slot), DATA_CURRENT_VERSION, true);
}

int32_t collect_create_origin_version(CreateTabletCatalog &catalog, size_t slot) noexcept
{
  return catalog.ids.push_back(catalog.tables.at(slot).get_table_id());
}

int32_t write_create_origin_versions(CreateTabletCatalog &catalog) noexcept
{
  return catalog.table_sql.batch_insert_ori_schema_version(catalog.transaction, catalog.ids, catalog.schema_version);
}

int32_t queue_create_local_tablets(CreateTabletCatalog &catalog) noexcept
{
  return catalog.creator.add_create_tablets_of_tables_arg(catalog.local, DATA_CURRENT_VERSION, catalog.empty_majors);
}

int32_t execute_create_tablets(CreateTabletCatalog &catalog) noexcept
{
  return catalog.creator.execute();
}
} // namespace oceanbase::sql::command

int ObTableHelper::create_tablets_()
{
  int ret = OB_SUCCESS;
  SCN frozen_scn;
  ObSchemaGetterGuard schema_guard;
  ObSchemaService *schema_service_impl = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service_impl = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn, &get_trans_()))) {
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (new_tables_.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTableCreator creator(frozen_scn, get_trans_());
    int64_t version = OB_INVALID_VERSION;
    if (OB_FAIL(creator.init(true /* need_tablet_cnt_check */))) {
    } else if (OB_FAIL(ddl_service_->get_last_schema_version(version))) {
    } else {
      using namespace oceanbase::sql::command;
      CreateTabletCatalog catalog{new_tables_, creator, schema_service_impl->get_table_sql_service(),
          get_trans_(), version, {}, {}, {}};
      ret = persist_create_tablets(catalog, new_tables_.count());
    }
  }
  RS_TRACE(create_tablets);
  return ret;
}

int ObTableHelper::create_schemas_(const ObString *ddl_stmt_str,
                                   const uint64_t replace_mock_fk_parent_table_id)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(create_tables_(ddl_stmt_str))) {
  } else if (OB_FAIL(deal_with_mock_fk_parent_tables_(replace_mock_fk_parent_table_id))) {
  }
  RS_TRACE(operate_schemas);
  return ret;
}


void ObTableHelper::adjust_create_if_not_exist_(int &ret, bool if_not_exist, bool &do_nothing)
{
  if (OB_ERR_TABLE_EXIST == ret) {
    //create table if not exist xx like (...)
    if (if_not_exist) {
      do_nothing = true;
      ret = OB_SUCCESS;
    }
  }
}

int ObTableHelper::create_table_checked_(const ObString &ddl_stmt_str,
                                        const uint64_t replace_mock_fk_parent_table_id)
{
  const int ret = check_inner_stat_();
  return OB_SUCCESS == ret ? inner_create_table_(&ddl_stmt_str, replace_mock_fk_parent_table_id) : ret;
}

int ObTableHelper::inner_create_table_(const ObString *ddl_stmt_str,
                                       const uint64_t replace_mock_fk_parent_table_id)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(create_schemas_(ddl_stmt_str,
                                     replace_mock_fk_parent_table_id))) {
  } else if (OB_FAIL(create_tablets_())) {
  }
  return ret;
}

int ObTableHelper::generate_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(generate_table_schema_())) {
  } else if (OB_FAIL(generate_aux_table_schemas_())) {
  } else if (OB_FAIL(gen_partition_object_and_tablet_ids_(new_tables_))) {
  } else if (OB_FAIL(generate_foreign_keys_())) {
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct CreateBaseCatalog
{
  ObTableHelper &helper;
  ObTableSchema &table;
  const ObIArray<ObConstraint> &constraints;
  ObIDGenerator ids;

  int prepare_partitions()
  {
    table.set_table_id(OB_MIN_USER_OBJECT_ID + 1);
    return helper.ddl_service_->try_format_partition_schema(table);
  }

  int admit_names()
  {
    return helper.admit_created_constraints_(table, constraints);
  }

  int reserve(size_t count)
  {
    return helper.gen_object_ids_(count, ids);
  }
};

int32_t prepare_create_base_partitions(CreateBaseCatalog &catalog) noexcept
{
  return catalog.prepare_partitions();
}

int32_t admit_create_base_constraints(CreateBaseCatalog &catalog) noexcept
{
  return catalog.admit_names();
}

int32_t reserve_create_base_ids(CreateBaseCatalog &catalog, size_t count) noexcept
{
  return catalog.reserve(count);
}

int32_t install_create_base_identity(CreateBaseCatalog &catalog) noexcept
{
  uint64_t id = OB_INVALID_ID;
  const int code = catalog.ids.next(id);
  if (code == OB_SUCCESS) {
    catalog.table.set_table_id(id);
  }
  return code;
}

int32_t install_create_base_constraint(CreateBaseCatalog &catalog, size_t slot) noexcept
{
  auto &constraint = const_cast<ObConstraint &>(catalog.constraints.at(slot));
  constraint.set_table_id(catalog.table.get_table_id());
  uint64_t id = OB_INVALID_ID;
  const int code = catalog.ids.next(id);
  if (code != OB_SUCCESS) {
    return code;
  }
  constraint.set_constraint_id(id);
  return catalog.table.add_constraint(constraint);
}
} // namespace oceanbase::sql::command

int ObTableHelper::inner_generate_table_schema_(const ObCreateTableArg &arg, ObTableSchema &new_table)
{
  if (const int code = check_inner_stat_(); code != OB_SUCCESS) {
    return code;
  }
  using namespace oceanbase::sql::command;
  CreateBaseCatalog catalog{*this, new_table, arg.constraint_list_, {}};
  const auto result = generate_create_base_schema(
      catalog, arg.schema_.get_table_id() != OB_INVALID_ID, arg.constraint_list_.count());
  if (result.explicit_identity) {
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "create table with id is");
    return OB_NOT_SUPPORTED;
  }
  return result.code;
}

namespace oceanbase::sql::command
{
struct GlobalIndexStorage
{
  ObIndexType global;
  ObIndexType local;
  CreateGlobalIndexFamily family;
};

static const GlobalIndexStorage *find_create_global_index_storage(ObIndexType type)
{
  using Family = CreateGlobalIndexFamily;
  static constexpr GlobalIndexStorage entries[] = {
      {INDEX_TYPE_NORMAL_GLOBAL, INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE, Family::Ordinary},
      {INDEX_TYPE_UNIQUE_GLOBAL, INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE, Family::Ordinary},
      {INDEX_TYPE_SPATIAL_GLOBAL, INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE, Family::Ordinary},
      {INDEX_TYPE_DOC_ID_ROWKEY_GLOBAL, INDEX_TYPE_DOC_ID_ROWKEY_GLOBAL_LOCAL_STORAGE, Family::FullText},
      {INDEX_TYPE_FTS_INDEX_GLOBAL, INDEX_TYPE_FTS_INDEX_GLOBAL_LOCAL_STORAGE, Family::FullText},
      {INDEX_TYPE_FTS_DOC_WORD_GLOBAL, INDEX_TYPE_FTS_DOC_WORD_GLOBAL_LOCAL_STORAGE, Family::FullText},
  };
  for (const auto &entry : entries) {
    if (entry.global == type) {
      return &entry;
    }
  }
  return nullptr;
}

struct CreateAuxiliaryCatalog
{
  ObTableHelper &helper;
  const ObCreateTableArg &argument;
  ObTableSchema &index;
  ObIndexBuilder &index_builder;
  ObIDGenerator ids;

  CreateAuxLobFacts lob_facts() const
  {
    if (helper.new_tables_.empty()) {
      return {OB_ERR_UNEXPECTED, false, false};
    }
    const auto &table = helper.new_tables_.at(0);
    return {OB_SUCCESS, table.has_lob_column(true), table.has_lob_aux_table()};
  }

  int reserve(size_t count)
  {
    ids.reset();
    return helper.gen_object_ids_(count, ids);
  }

  CreateAuxIndexFacts index_facts(size_t slot) const
  {
    const auto &arg = argument.index_arg_list_.at(slot);
    const auto *global = find_create_global_index_storage(arg.index_type_);
    return {global == nullptr ? CreateGlobalIndexFamily::Other : global->family,
        helper.new_tables_.at(0).is_partitioned_table(), arg.index_schema_.is_partitioned_table()};
  }

  int build_index(size_t slot, CreateAuxIndexLayout layout)
  {
    auto &arg = const_cast<obcall::ObCreateIndexArg &>(argument.index_arg_list_.at(slot));
    auto &table = helper.new_tables_.at(0);
    int ret = OB_SUCCESS;
    index.reset();
    if (layout == CreateAuxIndexLayout::BuildLocalStorage) {
      const auto *global = find_create_global_index_storage(arg.index_type_);
      if (global == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      arg.index_type_ = global->local;
    } else if (layout == CreateAuxIndexLayout::UseResolvedColumns) {
      ret = index.assign(arg.index_schema_);
    }
    ObSEArray<ObColumnSchemaV2 *, 1> generated;
    ObIAllocator *allocator = arg.index_schema_.get_allocator();
    uint64_t id = OB_INVALID_ID;
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(allocator)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObIndexBuilderUtil::adjust_expr_index_args(arg, table, *allocator, generated))) {
    } else if (OB_FAIL(index_builder.generate_schema(arg, table, false, false, index))) {
    } else if (OB_FAIL(ids.next(id))) {
    } else if (FALSE_IT(index.set_table_id(id))) {
    } else if (OB_FAIL(index.generate_origin_index_name())) {
    } else {
      ret = helper.new_tables_.push_back(index);
    }
    return ret;
  }

  int build_lob(bool from_index)
  {
    return helper.build_create_lob_pair_(ids, from_index);
  }
};

CreateAuxLobFacts read_create_aux_lob(const CreateAuxiliaryCatalog &catalog) noexcept
{
  return catalog.lob_facts();
}

int32_t reserve_create_aux_ids(CreateAuxiliaryCatalog &catalog, size_t count) noexcept
{
  return catalog.reserve(count);
}

CreateAuxIndexFacts read_create_aux_index(const CreateAuxiliaryCatalog &catalog, size_t slot) noexcept
{
  return catalog.index_facts(slot);
}

int32_t build_create_aux_index(CreateAuxiliaryCatalog &catalog, size_t slot, CreateAuxIndexLayout layout) noexcept
{
  return catalog.build_index(slot, layout);
}

int32_t build_create_aux_lob(CreateAuxiliaryCatalog &catalog, bool from_index) noexcept
{
  return catalog.build_lob(from_index);
}
} // namespace oceanbase::sql::command

int ObTableHelper::generate_create_auxiliaries_(const ObCreateTableArg &arg)
{
  int ret = check_inner_stat_();
  if (OB_SUCC(ret)) {
    HEAP_VAR(ObTableSchema, index) {
      using namespace oceanbase::sql::command;
      ObIndexBuilder builder(*ddl_service_);
      CreateAuxiliaryCatalog catalog{*this, arg, index, builder, {}};
      ret = generate_create_auxiliary_schemas(catalog, arg.index_arg_list_.size());
    }
  }
  return ret;
}

int ObTableHelper::build_create_lob_pair_(ObIDGenerator &ids, bool from_index)
{
  int ret = OB_SUCCESS;
  HEAP_VARS_2((ObTableSchema, meta), (ObTableSchema, piece)) {
    const auto &table = new_tables_.at(0);
    auto *schema_service = schema_service_->get_schema_service();
    ObLobMetaBuilder meta_builder(*ddl_service_);
    ObLobPieceBuilder piece_builder(*ddl_service_);
    uint64_t id = OB_INVALID_ID;
    if (OB_FAIL(ids.next(id))) {
    } else if (OB_FAIL(meta_builder.generate_aux_lob_meta_schema(schema_service, table, id, meta, from_index))) {
    } else if (OB_FAIL(ids.next(id))) {
    } else if (OB_FAIL(piece_builder.generate_aux_lob_piece_schema(schema_service, table, id, piece, from_index))) {
    } else if (OB_FAIL(new_tables_.push_back(meta))) {
    } else if (OB_FAIL(new_tables_.push_back(piece))) {
    } else {
      auto &data_table = new_tables_.at(0);
      data_table.set_aux_lob_meta_tid(meta.get_table_id());
      data_table.set_aux_lob_piece_tid(piece.get_table_id());
      if (from_index) {
        LOG_INFO("create lob aux tables for hybrid vector index",
            K(data_table.get_table_name_str()), K(meta.get_table_id()), K(piece.get_table_id()));
      }
    }
  }
  return ret;
}
