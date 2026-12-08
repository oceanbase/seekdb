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
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"
#include "rootserver/ddl/ob_create_table_like_helper.h"
#include "rust/sql_command.h"
#include "share/ob_debug_sync_point.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "rootserver/ob_domain_index_builder_util.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::rootserver;


ObCreateTableLikeHelper::ObCreateTableLikeHelper(
    share::schema::ObMultiVersionSchemaService *schema_service,
    const obcall::ObCreateTableLikeArg &arg,
    obcall::ObCreateTableRes &res)
  : ObTableHelper(schema_service, "create table like"),
    arg_(arg),
    res_(res),
    orig_table_id_(common::OB_INVALID_ID),
    replace_mock_fk_parent_table_id_(common::OB_INVALID_ID)
{}

ObCreateTableLikeHelper::~ObCreateTableLikeHelper()
{
}


namespace oceanbase::sql::command
{
struct CreateLikeCatalog
{
  ActiveDdlDatabaseCatalog source_database;
  ActiveDdlDatabaseCatalog destination_database;
  const obcall::ObCreateTableLikeArg &argument;
  uint64_t &source_id;
  const ObTableSchema *&source;
};

ActiveDdlDatabaseCatalog &create_like_database_catalog(CreateLikeCatalog &catalog, CreateLikeSide side) noexcept
{
  return side == CreateLikeSide::Source ? catalog.source_database : catalog.destination_database;
}

CreateLikeTable lookup_create_like_table(CreateLikeCatalog &catalog, CreateLikeSide side, uint64_t database) noexcept
{
  const bool source = side == CreateLikeSide::Source;
  const auto &argument = catalog.argument;
  uint64_t destination_id = OB_INVALID_ID;
  auto &id = source ? catalog.source_id : destination_id;
  ObTableType type = MAX_TABLE_TYPE;
  int64_t version = OB_INVALID_VERSION;
  const int code = catalog.source_database.guard.get_table_id(database, argument.session_id_,
      source ? argument.origin_table_name_ : argument.new_table_name_, id, type, version);
  return {code, id != OB_INVALID_ID, id, version};
}

CreateLikeSource read_create_like_source(CreateLikeCatalog &catalog, uint64_t id) noexcept
{
  const int code = catalog.source_database.guard.get_table_schema(id, catalog.source);
  const auto *source = catalog.source;
  if (code != OB_SUCCESS || source == nullptr) {
    return {code, false, false, false, false};
  }
  return {code, true, source->is_in_recyclebin(), source->is_user_table() || source->is_sys_table(),
      is_inner_table(source->get_table_id())};
}
} // namespace oceanbase::sql::command

int ObCreateTableLikeHelper::check_schema_valid_(const ObTableSchema *&orig_table_schema, uint64_t &new_database_id)
{
  orig_table_schema = nullptr;
  new_database_id = OB_INVALID_ID;
  orig_table_id_ = OB_INVALID_ID;
  if (const int code = check_inner_stat_(); code != OB_SUCCESS) {
    return code;
  }
  using namespace oceanbase::sql::command;
  CreateLikeCatalog catalog{
      {schema_guard_wrapper_, arg_.origin_db_name_}, {schema_guard_wrapper_, arg_.new_db_name_},
      arg_, orig_table_id_, orig_table_schema};
  const auto result = admit_create_like(catalog, arg_.if_not_exist_);
  switch (result.status) {
    case CreateLikeStatus::Ready:
      new_database_id = result.database;
      return OB_SUCCESS;
    case CreateLikeStatus::ServiceError:
      return result.code;
    case CreateLikeStatus::MissingDatabase: {
      const auto &name = create_like_database_catalog(catalog, result.side).name;
      LOG_USER_ERROR(OB_ERR_BAD_DATABASE, name.length(), name.ptr());
      return OB_ERR_BAD_DATABASE;
    }
    case CreateLikeStatus::Recycled:
      return OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    case CreateLikeStatus::MissingSource: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg_.origin_db_name_), helper.convert(arg_.origin_table_name_));
      return OB_TABLE_NOT_EXIST;
    }
    case CreateLikeStatus::InconsistentSource:
      return OB_ERR_UNEXPECTED;
    case CreateLikeStatus::WrongSource: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(arg_.origin_db_name_), helper.convert(arg_.origin_table_name_),
          "BASE TABLE");
      return OB_ERR_WRONG_OBJECT;
    }
    case CreateLikeStatus::Occupied:
      if (result.has_existing) {
        res_.table_id_ = result.existing_id;
        res_.schema_version_ = result.existing_version;
      }
      return OB_ERR_TABLE_EXIST;
  }
  return OB_ERR_UNEXPECTED;
}

namespace oceanbase::sql::command
{
struct CopyBaseCatalog
{
  ObCreateTableLikeHelper &helper;
  const ObTableSchema &source;
  ObTableSchema &staged;
  uint64_t database;
  ObIDGenerator ids;

  CopyBaseSchemaFacts clone_schema()
  {
    const auto count = static_cast<size_t>(source.get_constraint_count());
    using Kind = CopyBaseSourceKind;
    const Kind kind = source.is_user_table() ? Kind::UserTable
        : (source.is_sys_table() || source.is_vir_table()) ? Kind::SystemTable
        : source.is_sys_view() ? Kind::SystemView : Kind::Other;
    int ret = OB_SUCCESS;
    if (OB_FAIL(staged.assign(source))) {
    } else {
      ret = helper.ddl_service_->delete_unused_columns_and_redistribute_schema(
          source, false /* retain physical column IDs for copied indexes */, staged);
    }
    return {ret, count, kind};
  }

  int reserve_ids(size_t count)
  {
    return helper.gen_object_ids_(count, ids);
  }

  CopyBaseIdentity install_identity()
  {
    uint64_t id = OB_INVALID_ID;
    const int ret = ids.next(id);
    if (ret != OB_SUCCESS) {
      return {ret, false};
    }
    staged.set_table_id(id);
    staged.set_table_name(helper.arg_.new_table_name_);
    staged.set_database_id(database);
    staged.set_define_user_id(helper.arg_.define_user_id_);
    staged.reset_foreign_key_infos();
    staged.reset_trigger_list();
    return {OB_SUCCESS, staged.has_constraint()};
  }

  int copy_constraints()
  {
    return helper.bind_copied_constraints_(staged, helper.arg_.new_table_name_, ids);
  }

  void set_kind(CopyBaseTargetKind kind)
  {
    switch (kind) {
      case CopyBaseTargetKind::Keep:
        break;
      case CopyBaseTargetKind::UserTable:
        staged.set_table_type(USER_TABLE);
        break;
      case CopyBaseTargetKind::UserView:
        staged.set_table_type(USER_VIEW);
        break;
      case CopyBaseTargetKind::Temporary:
        staged.set_table_type(TMP_TABLE);
        staged.set_session_id(helper.arg_.session_id_);
        break;
    }
  }

  int publish()
  {
    return helper.new_tables_.push_back(staged);
  }
};

CopyBaseSchemaFacts clone_copy_base_schema(CopyBaseCatalog &catalog) noexcept
{
  return catalog.clone_schema();
}

int32_t reserve_copy_base_ids(CopyBaseCatalog &catalog, size_t count) noexcept
{
  return catalog.reserve_ids(count);
}

CopyBaseIdentity install_copy_base_identity(CopyBaseCatalog &catalog) noexcept
{
  return catalog.install_identity();
}

int32_t bind_copy_base_constraints(CopyBaseCatalog &catalog) noexcept
{
  return catalog.copy_constraints();
}

void set_copy_base_kind(CopyBaseCatalog &catalog, CopyBaseTargetKind kind) noexcept
{
  catalog.set_kind(kind);
}

int32_t publish_copy_base_schema(CopyBaseCatalog &catalog) noexcept
{
  return catalog.publish();
}
} // namespace oceanbase::sql::command

int ObCreateTableLikeHelper::generate_table_schema_()
{
  int ret = OB_SUCCESS;
  const ObTableSchema *source = nullptr;
  uint64_t database = OB_INVALID_ID;
  if (OB_FAIL(check_schema_valid_(source, database))) {
  } else if (source == nullptr || database == OB_INVALID_ID) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    HEAP_VAR(ObTableSchema, staged) {
      using namespace oceanbase::sql::command;
      CopyBaseCatalog catalog{*this, *source, staged, database, {}};
      ret = clone_create_like_base_schema(catalog, arg_.table_type_ == TMP_TABLE);
    }
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct CopyAuxiliaryCatalog
{
  ObCreateTableLikeHelper &helper;
  ObTableSchema &index;
  ObIDGenerator ids;
  ObSEArray<ObAuxTableMetaInfo, 16> keys;
  ObSArray<ObTableSchema> shared;
  ObSArray<ObTableSchema> domains;
  ObSArray<ObTableSchema> components;
  const ObTableSchema *source = nullptr;

  const ObTableSchema &table() const
  {
    return helper.new_tables_.at(0);
  }

  CopyAuxiliaryCount load_indexes()
  {
    const int code = table().get_simple_index_infos(keys);
    return {code, static_cast<size_t>(keys.count())};
  }

  int reserve_ids(size_t count)
  {
    return helper.gen_object_ids_(count, ids);
  }

  CopyStoredIndex lookup_index(size_t slot)
  {
    index.reset();
    source = nullptr;
    const int code = helper.schema_guard_wrapper_.get_table_schema(keys.at(slot).table_id_, source);
    const bool present = code == OB_SUCCESS && source != nullptr;
    return {code, present, present && source->is_in_recyclebin(),
        present && source->get_index_status() == INDEX_STATUS_AVAILABLE};
  }

  CopyIndexRoleFacts prepare_index()
  {
    int ret = OB_SUCCESS;
    ObString old_name;
    ObString new_name;
    uint64_t index_id = OB_INVALID_ID;
    const uint64_t table_id = table().get_table_id();
    if (OB_FAIL(index.assign(*source))) {
    } else if (OB_FAIL(ObTableSchema::get_index_name(helper.allocator_, helper.orig_table_id_,
                   source->get_table_name_str(), old_name))) {
    } else if (OB_FAIL(ObTableSchema::build_index_table_name(helper.allocator_, table_id, old_name, new_name))) {
    } else if (OB_FAIL(ids.next(index_id))) {
    } else {
      index.set_table_id(index_id);
      index.set_data_table_id(table_id);
      index.set_table_name(new_name);
      index.set_database_id(table().get_database_id());
      index.set_index_status(INDEX_STATUS_AVAILABLE);
      const ObIndexType type = index.get_index_type();
      return {OB_SUCCESS,
          index.is_rowkey_doc_id() || index.is_doc_id_rowkey()
              || index.is_vec_rowkey_vid_type() || index.is_vec_vid_rowkey_type(),
          index.is_fts_index_aux() || index.is_multivalue_index_aux() || index.is_vec_domain_index(),
          is_fts_doc_word_aux(type) || is_vec_index_id_type(type)
              || is_vec_index_snapshot_data_type(type) || is_built_in_vec_ivf_index(type)};
    }
    return {ret, false, false, false};
  }

  int append(CopyAuxIndexRole role)
  {
    switch (role) {
      case CopyAuxIndexRole::Shared: return shared.push_back(index);
      case CopyAuxIndexRole::Domain: return domains.push_back(index);
      case CopyAuxIndexRole::Component: return components.push_back(index);
      case CopyAuxIndexRole::Ordinary: return helper.new_tables_.push_back(index);
    }
    return OB_ERR_UNEXPECTED;
  }

  int assemble()
  {
    const auto &schema = table();
    bool doc_id = false;
    bool vid = false;
    int ret = OB_SUCCESS;
    if (OB_FAIL(ObFtsIndexBuilderUtil::check_need_doc_id(schema, doc_id))) {
    } else if (OB_FAIL(ObVectorIndexUtil::check_need_vid(schema, vid))) {
    } else {
      ret = ObDomainIndexBuilderUtil::retrieve_complete_domain_index(shared, domains, components,
          helper.allocator_, schema.get_table_id(), helper.new_tables_, doc_id, vid);
    }
    return ret;
  }

  int build_lob()
  {
    return helper.build_create_lob_pair_(ids, false);
  }
};

CopyAuxiliaryCount load_copy_aux_indexes(CopyAuxiliaryCatalog &catalog) noexcept
{
  return catalog.load_indexes();
}

bool copy_schema_has_lob(const CopyAuxiliaryCatalog &catalog) noexcept
{
  return catalog.table().has_lob_column(true);
}

int32_t reserve_copy_aux_ids(CopyAuxiliaryCatalog &catalog, size_t count) noexcept
{
  return catalog.reserve_ids(count);
}

CopyStoredIndex lookup_copy_aux_index(CopyAuxiliaryCatalog &catalog, size_t slot) noexcept
{
  return catalog.lookup_index(slot);
}

CopyIndexRoleFacts prepare_copy_aux_index(CopyAuxiliaryCatalog &catalog) noexcept
{
  return catalog.prepare_index();
}

int32_t append_copy_aux_index(CopyAuxiliaryCatalog &catalog, CopyAuxIndexRole role) noexcept
{
  return catalog.append(role);
}

int32_t assemble_copy_domain_indexes(CopyAuxiliaryCatalog &catalog) noexcept
{
  return catalog.assemble();
}

int32_t build_copy_aux_lob(CopyAuxiliaryCatalog &catalog) noexcept
{
  return catalog.build_lob();
}
} // namespace oceanbase::sql::command

int ObCreateTableLikeHelper::generate_aux_table_schemas_()
{
  int ret = check_inner_stat_();
  if (OB_FAIL(ret)) {
  } else if (new_tables_.empty()) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("table cnt not match", KR(ret), "table_cnt", new_tables_.count());
  } else {
    HEAP_VAR(ObTableSchema, index) {
      using namespace oceanbase::sql::command;
      CopyAuxiliaryCatalog catalog{*this, index, {}, {}, {}, {}, {}};
      const auto result = copy_create_auxiliary_schemas(catalog);
      ret = result.missing_index ? OB_ERR_UNEXPECTED : result.code;
    }
  }
  return ret;
}

int ObCreateTableLikeHelper::generate_foreign_keys_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(schema_guard_wrapper_.get_mock_fk_parent_table_id(
    new_tables_.at(0).get_database_id(), arg_.new_table_name_, replace_mock_fk_parent_table_id_))) {
  } else if (OB_INVALID_ID != replace_mock_fk_parent_table_id_) {
    ObMockFKParentTableSchema *new_mock_fk_parent_table = nullptr;
    if (OB_FAIL(try_replace_mock_fk_parent_table_(replace_mock_fk_parent_table_id_,
                                                  new_mock_fk_parent_table))) {
    } else if (OB_NOT_NULL(new_mock_fk_parent_table)
               && OB_FAIL(new_mock_fk_parent_tables_.push_back(new_mock_fk_parent_table))) {
    }
  }
  return ret;
}


int ObCreateTableLikeHelper::operate_schemas_()
{
  return create_table_checked_(arg_.ddl_stmt_str_, replace_mock_fk_parent_table_id_);
}


int ObCreateTableLikeHelper::construct_and_adjust_result_(int ret)
{
  if (FAILEDx(check_inner_stat_())) {
  } else if (OB_FAIL(ddl_service_->get_last_schema_version(res_.schema_version_))) {
  }
  if (OB_ERR_TABLE_EXIST == ret) {
    adjust_create_if_not_exist_(ret, arg_.if_not_exist_, res_.do_nothing_);
    if (arg_.if_not_exist_) {
      LOG_USER_NOTE(OB_ERR_TABLE_EXIST,
                    arg_.new_table_name_.length(), arg_.new_table_name_.ptr());
      LOG_INFO("table is exist, no need to create again", KR(ret), K_(arg));
    } else {
      LOG_USER_ERROR(OB_ERR_TABLE_EXIST, arg_.new_table_name_.length(), arg_.new_table_name_.ptr());
    }
  }
  return ret;
}
