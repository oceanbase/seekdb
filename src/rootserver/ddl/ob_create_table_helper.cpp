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
#include "rootserver/ddl/ob_create_table_helper.h"
#include "rust/sql_command.h"
#include "rootserver/ob_index_builder.h"
#include "rootserver/ob_lob_meta_builder.h"
#include "rootserver/ob_lob_piece_builder.h"
#include "rootserver/ob_table_creator.h"
#include "rootserver/freeze/ob_major_freeze_helper.h"
#include "sql/resolver/ddl/ob_index_builder_util.h"
#include "share/schema/ob_table_sql_service.h"
#include "query/vector/ob_vector_index_util.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::rootserver;

uint64_t ObCreateTableHelper::MockFKParentTableNameWrapper::hash() const
{
  uint64_t hash_ret = 0;
  common::ObCollationType cs_type = ObSchema::get_cs_type_with_cmp_mode(OB_ORIGIN_AND_INSENSITIVE);
  hash_ret = common::ObCharset::hash(cs_type, parent_database_, hash_ret);
  hash_ret = common::ObCharset::hash(cs_type, parent_table_, hash_ret);
  return hash_ret;
}

int ObCreateTableHelper::MockFKParentTableNameWrapper::hash(uint64_t &hash_val) const
{
  hash_val = hash();
  return OB_SUCCESS;
}

bool ObCreateTableHelper::MockFKParentTableNameWrapper::operator==(const MockFKParentTableNameWrapper &rv) const
{
  return 0 == parent_database_.case_compare(rv.parent_database_)
         && 0 == parent_table_.case_compare(rv.parent_table_);
}

ObCreateTableHelper::ObCreateTableHelper(
    share::schema::ObMultiVersionSchemaService *schema_service,
    const obcall::ObCreateTableArg &arg,
    obcall::ObCreateTableRes &res)
  : ObTableHelper(schema_service, "create table"),
    arg_(arg),
    res_(res),
    replace_mock_fk_parent_table_id_(common::OB_INVALID_ID),
    new_mock_fk_parent_table_map_()
{}

ObCreateTableHelper::~ObCreateTableHelper()
{
}

int ObCreateTableHelper::init_()
{
  int ret = OB_SUCCESS;
  DEBUG_SYNC(BEFOR_EXECUTE_CREATE_TABLE_WITH_FTS_INDEX);
  const int64_t BUCKET_NUM = 100;
  if (OB_FAIL(new_mock_fk_parent_table_map_.create(BUCKET_NUM, "MockFkPMap", "MockFkPMap"))) {
  }
  return ret;
}


int ObCreateTableHelper::check_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(prefetch_schemas_())) {
  } else if (OB_FAIL(schema_guard_wrapper_.get_mock_fk_parent_table_id(
                 arg_.schema_.get_database_id(), arg_.schema_.get_table_name(),
                 replace_mock_fk_parent_table_id_))) {
  } else if (OB_FAIL(check_ddl_conflict_())) {
  }
  return ret;
}

int ObCreateTableHelper::check_ddl_conflict_()
{
  int ret = OB_SUCCESS;
  const int64_t start_ts =  ObTimeUtility::current_time();
  if (OB_FAIL(check_inner_stat_())) {
  } else if (!arg_.is_need_check_based_schema_objects()) {
    // skip
  } else {
    // check schema object infos are all existed.
    for (int64_t i = 0; OB_SUCC(ret) && (i < arg_.based_schema_object_infos_.count()); ++i) {
      const ObBasedSchemaObjectInfo &info = arg_.based_schema_object_infos_.at(i);
      if (MOCK_FK_PARENT_TABLE_SCHEMA == info.schema_type_
          || TABLE_SCHEMA == info.schema_type_) {
        bool find = false;
        for (int64_t j = 0; OB_SUCC(ret) && !find && j < arg_.foreign_key_arg_list_.count(); j++) {
          const obcall::ObCreateForeignKeyArg &foreign_key_arg = arg_.foreign_key_arg_list_.at(j);
          if (MOCK_FK_PARENT_TABLE_SCHEMA == info.schema_type_
              && foreign_key_arg.is_parent_table_mock_
              && info.schema_id_ == foreign_key_arg.parent_table_id_) {
            find = true;
          } else if (TABLE_SCHEMA == info.schema_type_
                     && !foreign_key_arg.is_parent_table_mock_
                     && info.schema_id_ == foreign_key_arg.parent_table_id_) {
            find = true;
          }
        } // end for
        if (OB_SUCC(ret) && !find) {
          ret = OB_ERR_PARALLEL_DDL_CONFLICT;
        }
      }
    } // end for

    if (FAILEDx(check_based_schema_objects_(arg_.based_schema_object_infos_))) {
    }

    // for replace mock fk parent table:
    // 1. check child tables still exist.
    if (OB_SUCC(ret) && OB_INVALID_ID != replace_mock_fk_parent_table_id_) {
      const ObMockFKParentTableSchema *mock_fk_parent_table = NULL;
      if (OB_FAIL(schema_guard_wrapper_.get_mock_fk_parent_table_schema(
          replace_mock_fk_parent_table_id_, mock_fk_parent_table))) {
      } else if (OB_ISNULL(mock_fk_parent_table)) {
        ret = OB_ERR_UNEXPECTED;
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < mock_fk_parent_table->get_foreign_key_infos().count(); i++) {
        const ObForeignKeyInfo &foreign_key = mock_fk_parent_table->get_foreign_key_infos().at(i);
        const uint64_t child_table_id = foreign_key.child_table_id_;
        const ObTableSchema *child_table = NULL;
        if (OB_FAIL(schema_guard_wrapper_.get_table_schema(child_table_id, child_table))) {
        } else if (OB_ISNULL(child_table)) {
          ret = OB_ERR_PARALLEL_DDL_CONFLICT;
        }
      } // end for
    }

  }
  const int64_t cost_ts = ObTimeUtility::current_time() - start_ts;
  LOG_INFO("check ddl confict", KR(ret), K(cost_ts));
  return ret;
}

namespace oceanbase::sql::command
{
struct CreatePrefetchCatalog
{
  ObSchemaGuardWrapper &guard;
  const obcall::ObCreateTableArg &arg;
  obcall::ObCreateTableRes &result;

  const ObString &database_name(size_t slot) const
  {
    return slot == SIZE_MAX ? arg.db_name_ : arg.foreign_key_arg_list_.at(slot).parent_database_;
  }

  ObString table_name(size_t slot) const
  {
    return slot == SIZE_MAX ? ObString(arg.schema_.get_table_name()) : arg.foreign_key_arg_list_.at(slot).parent_table_;
  }
};

PrefetchDatabaseId read_prefetch_database_id(CreatePrefetchCatalog &catalog, size_t slot) noexcept
{
  uint64_t database = OB_INVALID_ID;
  const int code = catalog.guard.get_database_id(catalog.database_name(slot), database);
  return {code, database != OB_INVALID_ID, database};
}

PrefetchDatabaseState read_prefetch_database_state(CreatePrefetchCatalog &catalog, uint64_t database) noexcept
{
  const ObDatabaseSchema *schema = nullptr;
  const int code = catalog.guard.get_database_schema(database, schema);
  return {code, schema != nullptr, schema != nullptr && schema->is_in_recyclebin()};
}

PrefetchTable read_prefetch_table(CreatePrefetchCatalog &catalog, size_t slot, uint64_t database) noexcept
{
  uint64_t id = OB_INVALID_ID;
  ObTableType type = MAX_TABLE_TYPE;
  int64_t version = OB_INVALID_VERSION;
  const int code = catalog.guard.get_table_id(
      database, catalog.arg.schema_.get_session_id(), catalog.table_name(slot), id, type, version);
  return {code, id != OB_INVALID_ID, id, version, id != OB_INVALID_ID && is_inner_table(id),
          is_mysql_tmp_table(type)};
}

PrefetchDatabaseId read_prefetch_mock_parent(CreatePrefetchCatalog &catalog, size_t slot, uint64_t database) noexcept
{
  uint64_t id = OB_INVALID_ID;
  const ObString &name = catalog.table_name(slot);
  const int ret = catalog.guard.get_mock_fk_parent_table_id(database, name, id);
  if (ret == OB_SUCCESS && id == OB_INVALID_ID) {
    LOG_INFO("mock fk parent table not exist", K(database), K(name));
  }
  return {ret, id != OB_INVALID_ID, id};
}

PrefetchParent read_prefetch_parent(const CreatePrefetchCatalog &catalog, size_t slot) noexcept
{
  const auto &key = catalog.arg.foreign_key_arg_list_.at(slot);
  return {0 == key.parent_database_.case_compare(catalog.arg.db_name_),
          0 == key.parent_table_.case_compare(catalog.arg.schema_.get_table_name()), key.is_parent_table_mock_};
}

void set_prefetch_child_database(CreatePrefetchCatalog &catalog, uint64_t database) noexcept
{
  (void) const_cast<ObTableSchema &>(catalog.arg.schema_).set_database_id(database);
}

void set_prefetch_existing_table(CreatePrefetchCatalog &catalog, uint64_t table, int64_t version) noexcept
{
  catalog.result.table_id_ = table;
  catalog.result.schema_version_ = version;
}

void set_prefetch_parent(
    CreatePrefetchCatalog &catalog, size_t slot, uint64_t database, bool has_table, uint64_t table) noexcept
{
  auto &key = const_cast<obcall::ObCreateForeignKeyArg &>(catalog.arg.foreign_key_arg_list_.at(slot));
  key.parent_database_id_ = database;
  key.parent_table_id_ = has_table ? table : OB_INVALID_ID;
}

static int apply_prefetch_result(const CreatePrefetchCatalog &catalog, const PrefetchResult &result)
{
  switch (result.status) {
    case PrefetchStatus::Ready:
      return OB_SUCCESS;
    case PrefetchStatus::ServiceError:
      return result.code;
    case PrefetchStatus::MissingDatabase: {
      const auto &name = catalog.database_name(result.slot);
      LOG_USER_ERROR(OB_ERR_BAD_DATABASE, name.length(), name.ptr());
      return OB_ERR_BAD_DATABASE;
    }
    case PrefetchStatus::InconsistentDatabase:
      return OB_ERR_UNEXPECTED;
    case PrefetchStatus::RecycledDatabase:
      return OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    case PrefetchStatus::TableExists:
      return OB_ERR_TABLE_EXIST;
    case PrefetchStatus::MissingParent: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(catalog.database_name(result.slot)),
                     helper.convert(catalog.table_name(result.slot)));
      return OB_TABLE_NOT_EXIST;
    }
    case PrefetchStatus::ConcurrentParent:
      return OB_ERR_PARALLEL_DDL_CONFLICT;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace oceanbase::sql::command

int ObCreateTableHelper::prefetch_schemas_()
{
  const int64_t start_ts = ObTimeUtility::current_time();
  int ret = check_inner_stat_();
  if (OB_SUCC(ret)) {
    oceanbase::sql::command::CreatePrefetchCatalog catalog{schema_guard_wrapper_, arg_, res_};
    const auto result = oceanbase::sql::command::prefetch_create_catalog(
        catalog, arg_.schema_.is_mysql_tmp_table(), arg_.is_inner_, arg_.foreign_key_arg_list_.count());
    ret = oceanbase::sql::command::apply_prefetch_result(catalog, result);
  }
  const int64_t cost_ts = ObTimeUtility::current_time() - start_ts;
  LOG_INFO("prefetch schemas", KR(ret), K(cost_ts));
  return ret;
}

int ObCreateTableHelper::generate_table_schema_()
{
  int ret = OB_SUCCESS;
  HEAP_VAR(ObTableSchema, new_table) {

    // to make try_format_partition_schema() passed
    if (OB_FAIL(new_table.assign(arg_.schema_))) {
    } else if (OB_FAIL(inner_generate_table_schema_(arg_, new_table))) {
    }

    if (FAILEDx(new_tables_.push_back(new_table))) {
    }
  } // end HEAP_VAR
  return ret;
}

int ObCreateTableHelper::generate_aux_table_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(new_tables_.count() <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(inner_generate_aux_table_schema_(arg_))) {
  } else if (OB_UNLIKELY(new_tables_.count() <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTableSchema &data_table = new_tables_.at(0);
    // After index processing (e.g., hybrid vec index), the data table may have gained
    // LOB columns that were not present when has_lob_column was checked in
    // inner_generate_aux_table_schema_. Check again and create LOB aux tables if needed.
    if (!data_table.has_lob_aux_table()
        && data_table.has_lob_column(true)) {
      HEAP_VARS_2((ObTableSchema, lob_meta_schema), (ObTableSchema, lob_piece_schema)) {
        ObLobMetaBuilder lob_meta_builder(*ddl_service_);
        ObLobPieceBuilder lob_piece_builder(*ddl_service_);
        ObIDGenerator id_generator;
        uint64_t object_id = OB_INVALID_ID;
        if (OB_FAIL(gen_object_ids_(2, id_generator))) {
        } else if (OB_FAIL(id_generator.next(object_id))) {
        } else if (OB_FAIL(lob_meta_builder.generate_aux_lob_meta_schema(
                     schema_service_->get_schema_service(), data_table, object_id,
                     lob_meta_schema, true))) {
        } else if (OB_FAIL(id_generator.next(object_id))) {
        } else if (OB_FAIL(lob_piece_builder.generate_aux_lob_piece_schema(
                     schema_service_->get_schema_service(), data_table, object_id,
                     lob_piece_schema, true))) {
        } else if (OB_FAIL(new_tables_.push_back(lob_meta_schema))) {
        } else if (OB_FAIL(new_tables_.push_back(lob_piece_schema))) {
        } else {
          data_table.set_aux_lob_meta_tid(lob_meta_schema.get_table_id());
          data_table.set_aux_lob_piece_tid(lob_piece_schema.get_table_id());
          LOG_INFO("create lob aux tables for hybrid vector index",
                   K(data_table.get_table_name_str()),
                   K(lob_meta_schema.get_table_id()),
                   K(lob_piece_schema.get_table_id()));
        }
      }
    }
  }
  return ret;
}

int ObCreateTableHelper::generate_foreign_keys_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(new_tables_.count() <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTableSchema &data_table = new_tables_.at(0);
    ObIDGenerator id_generator; // for foreign key
    const uint64_t object_cnt = arg_.foreign_key_arg_list_.count();
    if (OB_FAIL(gen_object_ids_(object_cnt, id_generator))) {
    }
    // genernate foreign keys
    for (int64_t i = 0; OB_SUCC(ret) && i < arg_.foreign_key_arg_list_.count(); i++) {
      const obcall::ObCreateForeignKeyArg &foreign_key_arg = arg_.foreign_key_arg_list_.at(i);
      const ObTableSchema *parent_table = nullptr;
      ObMockFKParentTableSchema *new_mock_fk_parent_table = nullptr;
      ObForeignKeyInfo foreign_key_info;
      bool prepare_mock = false;
      if (OB_FAIL(ObDDLService::admit_created_foreign_key(
          schema_guard_wrapper_, new_tables_, data_table, arg_, foreign_key_arg,
          foreign_key_info, parent_table, prepare_mock))) {
      } else if (prepare_mock && OB_FAIL(
          get_mock_fk_parent_table_info_(foreign_key_arg, foreign_key_info, new_mock_fk_parent_table))) {
      } else if (OB_FAIL(ObDDLService::bind_foreign_key_catalog_columns(
          foreign_key_arg, data_table, parent_table, new_mock_fk_parent_table, false, foreign_key_info))) {
      } else {
        foreign_key_info.update_action_ = foreign_key_arg.update_action_;
        foreign_key_info.delete_action_ = foreign_key_arg.delete_action_;
        foreign_key_info.foreign_key_name_ = foreign_key_arg.foreign_key_name_;
        foreign_key_info.enable_flag_ = foreign_key_arg.enable_flag_;
        foreign_key_info.validate_flag_ = foreign_key_arg.validate_flag_;
        foreign_key_info.rely_flag_ = foreign_key_arg.rely_flag_;
        foreign_key_info.is_parent_table_mock_ = foreign_key_arg.is_parent_table_mock_;
        foreign_key_info.name_generated_type_ = foreign_key_arg.name_generated_type_;

        if (OB_FAIL(id_generator.next(foreign_key_info.foreign_key_id_))) {
        } else if (OB_FAIL(data_table.add_foreign_key_info(foreign_key_info))) {
        } else if (prepare_mock) {
          ret = new_mock_fk_parent_table->add_foreign_key_info(foreign_key_info);
        }
      }
    } // end for

    FOREACH_X(iter, new_mock_fk_parent_table_map_, OB_SUCC(ret)) {
      ObMockFKParentTableSchema *&new_mock_fk_parent_table = iter->second;
      if (OB_ISNULL(new_mock_fk_parent_table)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(new_mock_fk_parent_tables_.push_back(new_mock_fk_parent_table))) {
      }
    } // end foreach

    // check & replace existed mock fk parent table with data table
    if (OB_SUCC(ret)) {
      ObMockFKParentTableSchema *new_mock_fk_parent_table = NULL;
      if (OB_FAIL(try_replace_mock_fk_parent_table_(replace_mock_fk_parent_table_id_, new_mock_fk_parent_table))) {
      } else if (OB_NOT_NULL(new_mock_fk_parent_table)
                 && OB_FAIL(new_mock_fk_parent_tables_.push_back(new_mock_fk_parent_table))) {
      }
    }
  }
  return ret;
}

int ObCreateTableHelper::get_mock_fk_parent_table_info_(
    const obcall::ObCreateForeignKeyArg &foreign_key_arg,
    ObForeignKeyInfo &foreign_key_info,
    ObMockFKParentTableSchema *&new_mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  new_mock_fk_parent_table_schema = NULL;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(!foreign_key_arg.is_parent_table_mock_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObMockFKParentTableSchema *ori_mock_fk_parent_table_schema = NULL;
    if (OB_INVALID_ID != foreign_key_arg.parent_table_id_) {
      // mock fk parent table already exist
      if (OB_FAIL(schema_guard_wrapper_.get_mock_fk_parent_table_schema(
          foreign_key_arg.parent_table_id_, ori_mock_fk_parent_table_schema))) {
      } else if (OB_ISNULL(ori_mock_fk_parent_table_schema)) {
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
      }
    }

    if (OB_SUCC(ret)) {
      MockFKParentTableNameWrapper name_wrapper(foreign_key_arg.parent_database_,
                                                foreign_key_arg.parent_table_);
      int hash_ret = new_mock_fk_parent_table_map_.get_refactored(name_wrapper, new_mock_fk_parent_table_schema);
      if (OB_SUCCESS == hash_ret) {
        // skip
      } else if (OB_HASH_NOT_EXIST != hash_ret) {
        ret = hash_ret;
      } else {
        // 1. try init new mock fk parent table schema
        if (OB_FAIL(ObSchemaUtils::alloc_schema(allocator_, new_mock_fk_parent_table_schema))) {
        } else if (OB_INVALID_ID != foreign_key_arg.parent_table_id_) {
          // mock fk parent table already exist
          if (OB_ISNULL(ori_mock_fk_parent_table_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(new_mock_fk_parent_table_schema->assign(*ori_mock_fk_parent_table_schema))) {
          } else {
            (void) new_mock_fk_parent_table_schema->reset_column_array();
            (void) new_mock_fk_parent_table_schema->set_operation_type(
                   ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_UPDATE_SCHEMA_VERSION);
          }
        } else {
          // mock fk parent table not exist
          ObIDGenerator id_generator;
          const uint64_t object_cnt = 1;
          uint64_t object_id = OB_INVALID_ID;
          if (OB_FAIL(gen_object_ids_(object_cnt, id_generator))) {
          } else if (OB_FAIL(id_generator.next(object_id))) {
          } else if (OB_FAIL(new_mock_fk_parent_table_schema->set_mock_fk_parent_table_name(foreign_key_arg.parent_table_))) {
          } else {
            (void) (void)0;
            (void) new_mock_fk_parent_table_schema->set_database_id(foreign_key_arg.parent_database_id_);
            (void) new_mock_fk_parent_table_schema->set_mock_fk_parent_table_id(object_id);
            (void) new_mock_fk_parent_table_schema->set_operation_type(
                   ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_CREATE_TABLE_BY_ADD_FK_IN_CHILD_TBALE);
          }
        }

        if (FAILEDx(new_mock_fk_parent_table_map_.set_refactored(name_wrapper, new_mock_fk_parent_table_schema))) {
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (new_mock_fk_parent_table_schema == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = ddl_service_->bind_mock_parent_columns(foreign_key_arg, ori_mock_fk_parent_table_schema,
          false, foreign_key_info, *new_mock_fk_parent_table_schema);
    }
  }
  return ret;
}



int ObCreateTableHelper::operate_schemas_()
{
  return create_table_checked_(arg_.ddl_stmt_str_, replace_mock_fk_parent_table_id_);
}

int ObCreateTableHelper::construct_and_adjust_result_(int ret)
{
  if (FAILEDx(check_inner_stat_())) {
  } else if (OB_FAIL(ddl_service_->get_last_schema_version(res_.schema_version_))) {
  } else {
    res_.table_id_ = new_tables_.at(0).get_table_id();
  }
  if (OB_ERR_TABLE_EXIST == ret) {
    adjust_create_if_not_exist_(ret, arg_.if_not_exist_, res_.do_nothing_);
    const ObTableSchema &table = arg_.schema_;
    //create table xx if not exist (...)
    if (arg_.if_not_exist_) {
      LOG_INFO("table is exist, no need to create again",
               "database_id", table.get_database_id(),
               "table_name", table.get_table_name());
    } else {
      LOG_USER_ERROR(OB_ERR_TABLE_EXIST,
                     table.get_table_name_str().length(),
                     table.get_table_name_str().ptr());
    }
  }
  return ret;
}
