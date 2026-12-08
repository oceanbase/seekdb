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
#include "share/schema/legacy_ddl.h"
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "share/ob_debug_sync_point.h"
#include "share/schema/ob_dependency_info.h"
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

namespace oceanbase::sql::command
{
struct SchemaChangeCatalog
{
  ObDDLHelper &helper;

  int check_ready() { return helper.check_inner_stat_(); }
  int initialize() { return helper.init_(); }

  SchemaChangeVersion local_schema_version()
  {
    int64_t version = OB_INVALID_VERSION;
    const int code = helper.schema_guard_wrapper_.get_local_schema_version(version);
    return {code, version};
  }

  int begin(int64_t version) { return helper.trans_.start(helper.sql_proxy_, version); }
  int check_schemas() { return helper.check_schemas_(); }
  int generate_schemas() { return helper.generate_schemas_(); }
  int write_schemas() { return helper.operate_schemas_(); }
  bool transaction_started() const { return helper.trans_.is_started(); }

  int before_commit()
  {
    DEBUG_SYNC(BEFORE_CREATE_TABLE_TRANS_COMMIT);
    return THIS_WORKER.is_timeout_ts_valid() && THIS_WORKER.is_timeout() ? OB_TIMEOUT : OB_SUCCESS;
  }

  int end(bool commit) { return helper.trans_.end(commit); }
  int publish() { return helper.ddl_service_->publish_schema(); }
  int adjust_result(int code) { return helper.construct_and_adjust_result_(code); }
};

int32_t check_schema_change_ready(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.check_ready();
}

int32_t initialize_schema_change(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.initialize();
}

SchemaChangeVersion read_schema_change_version(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.local_schema_version();
}

int32_t start_schema_change(SchemaChangeCatalog &catalog, int64_t version) noexcept
{
  return catalog.begin(version);
}

int32_t check_schema_change(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.check_schemas();
}

int32_t generate_schema_change(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.generate_schemas();
}

int32_t write_schema_change(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.write_schemas();
}

bool schema_change_started(const SchemaChangeCatalog &catalog) noexcept
{
  return catalog.transaction_started();
}

int32_t before_schema_change_commit(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.before_commit();
}

int32_t end_schema_change(SchemaChangeCatalog &catalog, bool commit) noexcept
{
  return catalog.end(commit);
}

int32_t publish_schema_change(SchemaChangeCatalog &catalog) noexcept
{
  return catalog.publish();
}

int32_t adjust_schema_change_result(SchemaChangeCatalog &catalog, int32_t code) noexcept
{
  return catalog.adjust_result(code);
}
} // namespace oceanbase::sql::command

int ObDDLHelper::execute()
{
  using namespace oceanbase::sql::command;
  SchemaChangeCatalog catalog{*this};
  const int ret = execute_serial_schema_change(catalog);
  FORCE_PRINT_TRACE(THE_RS_TRACE, ddl_type_);
  return ret;
}

namespace oceanbase::sql::command
{
struct SchemaDependencyCatalog
{
  ObSchemaGuardWrapper &guard;
  const obcall::ObCreateTableArg &request;
  ObArray<ObSchemaIdVersion> tables;
  ObArray<ObSchemaIdVersion> mocks;
  const ObMockFKParentTableSchema *replacement = nullptr;
};

SchemaDependencyEntry read_schema_dependency(const SchemaDependencyCatalog &catalog, size_t slot) noexcept
{
  const auto &entry = catalog.request.based_schema_object_infos_.at(slot);
  auto kind = SchemaDependencyKind::Unsupported;
  switch (entry.schema_type_) {
    case TABLE_SCHEMA: kind = SchemaDependencyKind::Table; break;
    case MOCK_FK_PARENT_TABLE_SCHEMA: kind = SchemaDependencyKind::MockParent; break;
    default: break;
  }
  return {kind, entry.schema_id_, entry.schema_version_};
}

ViewReferenceEntry read_view_reference(const SchemaDependencyCatalog &catalog, size_t slot) noexcept
{
  const auto &entry = catalog.request.dep_infos_.at(slot);
  const uint64_t id = entry.get_ref_obj_id();
  auto kind = ViewReferenceType::Unsupported;
  switch (entry.get_ref_obj_type()) {
    case ObObjectType::TABLE:
    case ObObjectType::VIEW:
      kind = ViewReferenceType::TableOrView;
      break;
    case ObObjectType::PROCEDURE:
    case ObObjectType::FUNCTION:
    case ObObjectType::PACKAGE:
    case ObObjectType::PACKAGE_BODY:
      kind = ViewReferenceType::RoutineOrPackage;
      break;
    default:
      break;
  }
  return {kind, id, is_inner_pl_object_id(id) || is_inner_pl_udt_id(id)};
}

SchemaDependencyBatch load_schema_dependency_versions(
    SchemaDependencyCatalog &catalog, SchemaDependencyKind kind, rust::Slice<const uint64_t> ids) noexcept
{
  ObArray<uint64_t> request;
  int ret = request.reserve(ids.size());
  if (OB_SUCC(ret)) {
    for (size_t slot = 0; OB_SUCC(ret) && slot < ids.size(); ++slot) {
      ret = request.push_back(ids[slot]);
    }
  }
  auto &versions = kind == SchemaDependencyKind::Table ? catalog.tables : catalog.mocks;
  versions.reuse();
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(versions.reserve(ids.size()))) {
  } else if (kind == SchemaDependencyKind::Table) {
    ret = catalog.guard.get_table_schema_versions(request, versions);
  } else {
    ret = catalog.guard.get_mock_fk_parent_table_schema_versions(request, versions);
  }
  return {ret, static_cast<size_t>(versions.count())};
}

SchemaDependencyVersion read_schema_dependency_version(
    const SchemaDependencyCatalog &catalog, SchemaDependencyKind kind, size_t slot) noexcept
{
  const auto &versions = kind == SchemaDependencyKind::Table ? catalog.tables : catalog.mocks;
  const auto &row = versions.at(slot);
  return {row.get_schema_id(), row.get_schema_version()};
}

CreateForeignKeyParent read_create_foreign_key_parent(const SchemaDependencyCatalog &catalog, size_t slot) noexcept
{
  const auto &foreign_key = catalog.request.foreign_key_arg_list_.at(slot);
  return {foreign_key.parent_table_id_, foreign_key.is_parent_table_mock_};
}

ReplacedMockChildren load_replaced_mock_children(SchemaDependencyCatalog &catalog, uint64_t id) noexcept
{
  const int code = catalog.guard.get_mock_fk_parent_table_schema(id, catalog.replacement);
  const bool present = code == OB_SUCCESS && catalog.replacement != nullptr;
  const size_t count = present ? catalog.replacement->get_foreign_key_infos().count() : 0;
  return {code, present, count};
}

MockChildPresence read_replaced_mock_child(SchemaDependencyCatalog &catalog, size_t slot) noexcept
{
  const uint64_t id = catalog.replacement->get_foreign_key_infos().at(slot).child_table_id_;
  const ObTableSchema *table = nullptr;
  const int code = catalog.guard.get_table_schema(id, table);
  return {code, table != nullptr};
}

static int schema_dependency_code(SchemaDependencyResult result)
{
  switch (result.status) {
    case SchemaDependencyStatus::Valid:
      return OB_SUCCESS;
    case SchemaDependencyStatus::ServiceError:
      return result.code;
    case SchemaDependencyStatus::Allocation:
      return OB_ALLOCATE_MEMORY_FAILED;
    case SchemaDependencyStatus::Unsupported:
      return OB_NOT_SUPPORTED;
    case SchemaDependencyStatus::Conflict:
      return OB_ERR_PARALLEL_DDL_CONFLICT;
    case SchemaDependencyStatus::MissingMockParent:
      return OB_ERR_UNEXPECTED;
  }
  return OB_ERR_UNEXPECTED;
}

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

namespace oceanbase::sql::command
{
DdlDatabaseEntry lookup_active_ddl_database(ActiveDdlDatabaseCatalog &catalog) noexcept
{
  uint64_t id = OB_INVALID_ID;
  const int code = catalog.guard.get_database_id(catalog.name, id);
  return {code, id != OB_INVALID_ID, id, id == OB_RECYCLEBIN_SCHEMA_ID};
}

DdlDatabaseState read_active_ddl_database(ActiveDdlDatabaseCatalog &catalog, uint64_t id) noexcept
{
  const ObDatabaseSchema *schema = nullptr;
  const int code = catalog.guard.get_database_schema(id, schema);
  return {code, schema != nullptr, code == OB_SUCCESS && schema != nullptr && schema->is_in_recyclebin()};
}
} // namespace oceanbase::sql::command

int ObDDLHelper::check_database_legitimacy_(const ObString &database_name, uint64_t &database_id)
{
  database_id = OB_INVALID_ID;
  if (const int code = check_inner_stat_(); code != OB_SUCCESS) {
    return code;
  }
  using namespace oceanbase::sql::command;
  ActiveDdlDatabaseCatalog catalog{schema_guard_wrapper_, database_name};
  const auto result = resolve_active_ddl_database(catalog);
  switch (result.status) {
    case ActiveDdlDatabaseStatus::Found:
      database_id = result.id;
      return OB_SUCCESS;
    case ActiveDdlDatabaseStatus::ServiceError:
      return result.code;
    case ActiveDdlDatabaseStatus::Missing:
      LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
      return OB_ERR_BAD_DATABASE;
    case ActiveDdlDatabaseStatus::Recycled:
      return OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  }
  return OB_ERR_UNEXPECTED;
}

int ObDDLHelper::check_create_view_dependencies_(const obcall::ObCreateTableArg &arg)
{
  if (const int code = check_inner_stat_(); code != OB_SUCCESS) {
    return code;
  }
  using namespace oceanbase::sql::command;
  SchemaDependencyCatalog catalog{schema_guard_wrapper_, arg, {}, {}};
  return schema_dependency_code(check_create_view_dependencies(catalog, arg.based_schema_object_infos_.count(),
      arg.dep_infos_.count(), arg.schema_.get_max_dependency_version()));
}

int ObDDLHelper::check_create_table_dependencies_(const obcall::ObCreateTableArg &arg, uint64_t replacement_id)
{
  if (const int code = check_inner_stat_(); code != OB_SUCCESS) {
    return code;
  }
  using namespace oceanbase::sql::command;
  const auto &dependencies = arg.based_schema_object_infos_;
  SchemaDependencyCatalog catalog{schema_guard_wrapper_, arg, {}, {}};
  return schema_dependency_code(check_create_table_dependencies(catalog, dependencies.count(),
      arg.foreign_key_arg_list_.count(), replacement_id != OB_INVALID_ID, replacement_id));
}
