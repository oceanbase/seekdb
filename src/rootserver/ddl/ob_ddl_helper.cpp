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
#include "rootserver/ddl/ob_ddl_helper.h"
#include "rust/sql_command.h"
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "share/ob_debug_sync_point.h"
#include "share/schema/ob_multi_version_schema_service.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::rootserver;

ObDDLHelper::ObDDLHelper(
    ObMultiVersionSchemaService *schema_service, const char *ddl_type)
  : schema_service_(schema_service),
    ddl_service_(nullptr),
    sql_proxy_(nullptr),
    allocator_(),
    schema_guard_wrapper_(schema_service),
    ddl_type_(ddl_type),
    trans_(schema_service)
{}

int ObDDLHelper::init(ObDDLService &ddl_service)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(ddl_service_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard_wrapper_.init())) {
  } else {
    ddl_service_ = &ddl_service;
    sql_proxy_ = &ddl_service.get_sql_proxy();
  }
  return ret;
}

int ObDDLHelper::check_inner_stat_()
{
  return OB_ISNULL(ddl_service_) ? OB_NOT_INIT : OB_SUCCESS;
}

int ObDDLHelper::execute()
{
  int ret = OB_SUCCESS;
  int64_t schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(init_())) {
  } else if (OB_FAIL(schema_guard_wrapper_.get_local_schema_version(schema_version))) {
  } else if (OB_FAIL(trans_.start(sql_proxy_, schema_version))) {
  } else {
    if (OB_FAIL(check_schemas_())) {
    } else if (OB_FAIL(generate_schemas_())) {
    } else if (OB_FAIL(operate_schemas_())) {
    }
  }

  if (trans_.is_started()) {
    if (OB_SUCC(ret)) {
      DEBUG_SYNC(BEFORE_CREATE_TABLE_TRANS_COMMIT);
      if (THIS_WORKER.is_timeout_ts_valid() && THIS_WORKER.is_timeout()) {
        ret = OB_TIMEOUT;
      }
    }
    const int end_ret = trans_.end(OB_SUCC(ret));
    if (OB_SUCC(ret)) {
      ret = end_ret;
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(ddl_service_->publish_schema())) {
  }
  ret = construct_and_adjust_result_(ret);
  FORCE_PRINT_TRACE(THE_RS_TRACE, ddl_type_);
  return ret;
}

namespace oceanbase::sql::command
{
struct CreatedConstraintCatalog
{
  ObSchemaGuardWrapper &guard;
  const ObTableSchema &table;
  const ObIArray<ObConstraint> &constraints;
};

struct CopiedConstraintCatalog
{
  ObSchemaGuardWrapper &guard;
  const ObTableSchema &table;
  const ObString &table_name;
  ObIAllocator &allocator;
  ObIDGenerator &ids;
  ObString candidate;
};

static CatalogConstraintLookup lookup_constraint_name(
    ObSchemaGuardWrapper &guard, uint64_t database, const ObString &name)
{
  uint64_t id = OB_INVALID_ID;
  const int code = guard.get_constraint_id(database, name, id);
  return {code, id != OB_INVALID_ID};
}

bool created_constraint_name_is_empty(const CreatedConstraintCatalog &catalog, size_t slot) noexcept
{
  return catalog.constraints.at(slot).get_constraint_name_str().empty();
}

CatalogConstraintLookup lookup_created_constraint_name(CreatedConstraintCatalog &catalog, size_t slot) noexcept
{
  return lookup_constraint_name(
      catalog.guard, catalog.table.get_database_id(), catalog.constraints.at(slot).get_constraint_name_str());
}

int32_t generate_copied_constraint_name(CopiedConstraintCatalog &catalog, size_t slot) noexcept
{
  auto &constraint = *catalog.table.constraint_begin()[slot];
  constraint.set_table_id(catalog.table.get_table_id());
  return ObTableSchema::create_cons_name_automatically(
      catalog.candidate, catalog.table_name, catalog.allocator, constraint.get_constraint_type());
}

bool copied_constraint_matches_previous(const CopiedConstraintCatalog &catalog, size_t slot) noexcept
{
  return 0 == catalog.candidate.case_compare(catalog.table.constraint_begin()[slot]->get_constraint_name_str());
}

CatalogConstraintLookup lookup_copied_constraint_name(CopiedConstraintCatalog &catalog) noexcept
{
  return lookup_constraint_name(catalog.guard, catalog.table.get_database_id(), catalog.candidate);
}

int32_t apply_copied_constraint(CopiedConstraintCatalog &catalog, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  uint64_t id = OB_INVALID_ID;
  if (OB_FAIL(catalog.ids.next(id))) {
  } else {
    auto &constraint = *catalog.table.constraint_begin()[slot];
    constraint.set_constraint_name(catalog.candidate);
    constraint.set_name_generated_type(GENERATED_TYPE_SYSTEM);
    constraint.set_constraint_id(id);
  }
  return ret;
}
} // namespace oceanbase::sql::command

int ObDDLHelper::admit_created_constraints_(const ObTableSchema &table, const ObIArray<ObConstraint> &constraints)
{
  using namespace oceanbase::sql::command;
  using Status = CatalogConstraintStatus;
  CreatedConstraintCatalog catalog{schema_guard_wrapper_, table, constraints};
  const auto result = admit_created_catalog_constraints(catalog, constraints.count(), table.is_mysql_tmp_table());
  switch (result.status) {
    case Status::Allowed:
      return OB_SUCCESS;
    case Status::ServiceError:
      return result.code;
    case Status::Duplicate: {
      const auto &name = constraints.at(result.slot).get_constraint_name_str();
      LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, name.length(), name.ptr());
      return OB_ERR_CONSTRAINT_NAME_DUPLICATE;
    }
    default:
      return OB_ERR_UNEXPECTED;
  }
}

int ObDDLHelper::bind_copied_constraints_(
    const ObTableSchema &table, const ObString &table_name, ObIDGenerator &ids)
{
  using namespace oceanbase::sql::command;
  CopiedConstraintCatalog catalog{schema_guard_wrapper_, table, table_name, allocator_, ids, {}};
  return bind_copied_catalog_constraints(catalog, table.get_constraint_count(), table.is_mysql_tmp_table());
}

int ObDDLHelper::gen_object_ids_(
    const int64_t object_cnt,
    share::ObIDGenerator &id_generator)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(object_cnt < 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (0 == object_cnt) {
    // skip
  } else {
    uint64_t max_object_id = OB_INVALID_ID;
    uint64_t min_object_id = OB_INVALID_ID;
    share::schema::ObSchemaService *schema_service_impl = NULL;
    if (OB_ISNULL(schema_service_)
        || OB_ISNULL(schema_service_impl = schema_service_->get_schema_service())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_service_impl->fetch_new_object_ids(object_cnt, max_object_id))) {
    } else if (OB_UNLIKELY(OB_INVALID_ID == max_object_id)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (0 >= (min_object_id = max_object_id - object_cnt + 1)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(id_generator.init(1 /*step*/, min_object_id, max_object_id))) {
    }
  }
  return ret;
}

int ObDDLHelper::gen_partition_object_and_tablet_ids_(
    ObIArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(ddl_service_->generate_object_id_for_partition_schemas(table_schemas))) {
  } else if (OB_FAIL(ddl_service_->generate_tables_tablet_id(table_schemas))) {
  }
  return ret;
}

int ObDDLHelper::check_database_legitimacy_(const ObString &database_name, uint64_t &database_id)
{
  int ret = OB_SUCCESS;
  const ObDatabaseSchema *database_schema = NULL;
  database_id = OB_INVALID_ID;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(schema_guard_wrapper_.get_database_id(database_name, database_id))) {
  } else if (OB_UNLIKELY(OB_INVALID_ID == database_id)) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
  } else if (OB_UNLIKELY(OB_RECYCLEBIN_SCHEMA_ID == database_id)) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(schema_guard_wrapper_.get_database_schema(database_id, database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
  } else if (OB_UNLIKELY(database_schema->is_in_recyclebin())) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  }
  return ret;
}

int ObDDLHelper::check_based_schema_objects_(const common::ObIArray<share::schema::ObBasedSchemaObjectInfo> &based_schema_object_infos)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else {

    ObArray<uint64_t> parent_table_ids;
    ObArray<uint64_t> mock_fk_parent_table_ids;
    // check schema object infos are all existed.
    for (int64_t i = 0; OB_SUCC(ret) && (i < based_schema_object_infos.count()); ++i) {
      const ObBasedSchemaObjectInfo &info = based_schema_object_infos.at(i);
      if (MOCK_FK_PARENT_TABLE_SCHEMA == info.schema_type_) {
        if (!has_exist_in_array(mock_fk_parent_table_ids, info.schema_id_)
            && OB_FAIL(mock_fk_parent_table_ids.push_back(info.schema_id_))) {
        }
      } else if (TABLE_SCHEMA == info.schema_type_) {
        if (!has_exist_in_array(parent_table_ids, info.schema_id_)
            && OB_FAIL(parent_table_ids.push_back(info.schema_id_))) {
        }
      } else {
        ret = OB_NOT_SUPPORTED;
      }
    }// end for

    ObArray<ObSchemaIdVersion> parent_table_versions;
    if (OB_SUCC(ret) && parent_table_ids.count() > 0) {
      if (OB_FAIL(parent_table_versions.reserve(parent_table_ids.count()))) {
      } else if (OB_FAIL(schema_guard_wrapper_.get_table_schema_versions(
                 parent_table_ids, parent_table_versions))) {
      } else if (parent_table_ids.count() != parent_table_versions.count()) {
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
      }
    }

    ObArray<ObSchemaIdVersion> mock_fk_parent_table_versions;
    if (OB_SUCC(ret) && mock_fk_parent_table_ids.count() > 0) {
      if (OB_FAIL(mock_fk_parent_table_versions.reserve(mock_fk_parent_table_ids.count()))) {
      } else if (OB_FAIL(schema_guard_wrapper_.get_mock_fk_parent_table_schema_versions(
                 mock_fk_parent_table_ids, mock_fk_parent_table_versions))) {
      } else if (mock_fk_parent_table_ids.count() != mock_fk_parent_table_versions.count()) {
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
      }
    }

    for (int64_t i = 0; OB_SUCC(ret) && (i < based_schema_object_infos.count()); ++i) {
      const ObBasedSchemaObjectInfo &info = based_schema_object_infos.at(i);
      if (MOCK_FK_PARENT_TABLE_SCHEMA == info.schema_type_
          || TABLE_SCHEMA == info.schema_type_) {
        bool find = false;
        for (int64_t j = 0; OB_SUCC(ret) && !find && j < parent_table_versions.count(); j++) {
          const ObSchemaIdVersion &version = parent_table_versions.at(j);
          if (version.get_schema_id() == info.schema_id_) {
            find = true;
            if (version.get_schema_version() != info.schema_version_) {
              ret = OB_ERR_PARALLEL_DDL_CONFLICT;
            }
          }
        } // end for
        for (int64_t j = 0; OB_SUCC(ret) && !find && j < mock_fk_parent_table_versions.count(); j++) {
          const ObSchemaIdVersion &version = mock_fk_parent_table_versions.at(j);
          if (version.get_schema_id() == info.schema_id_) {
            find = true;
            if (version.get_schema_version() != info.schema_version_) {
              ret = OB_ERR_PARALLEL_DDL_CONFLICT;
            }
          }
        } // end for
        if (OB_SUCC(ret) && !find) {
          ret = OB_ERR_PARALLEL_DDL_CONFLICT;
        }
      }
    } // end for
  }
  return ret;
}
