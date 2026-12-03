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

#include "share/rc/ob_server_runtime.h"
#include <inttypes.h>
#include "rust/config.h"
#include "rust/sql_command.h"
#include <algorithm>
#include "rootserver/ob_dependency_ddl_helper.h"
#include "share/ob_sys_time_zone_util.h"

#include <optional>

#include "ob_ddl_service.h"
#include "rootserver/ob_runtime_ddl_service.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "query/vector/ob_vector_index_util.h"
#include "share/ob_ddl_common.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "sql/printer/ob_schema_printer.h"
#include "share/autoincrement/ob_i_tablet_autoincrement_admin.h"
#include "sql/resolver/ddl/ob_index_builder_util.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/syntax.h"
#include "sql/session/ob_local_session_var.h"
#include "sql/engine/cmd/ob_partition_executor_utils.h"
#include "share/ob_global_stat_proxy.h"
#include "rootserver/fork_table/ob_fork_table_util.h"
#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "sql/resolver/expr/ob_raw_expr_modify_column_name.h"
#include "rootserver/ob_ddl_service_launcher.h" // for ObDDLServiceLauncher
#include "rootserver/ddl_task/ob_sys_ddl_util.h" // ObSysDDLSchedulerUtil
#include "rootserver/ddl_task/ob_ddl_task_util.h"
#include "rootserver/ob_index_builder.h"
#include "rootserver/ob_ddl_sql_generator.h"
#include "rootserver/ob_local_management_service.h"
#include "rootserver/freeze/ob_major_freeze_helper.h"
#include "share/ob_timezone_mgr.h"
#include "rootserver/ob_table_creator.h"
#include "rootserver/ob_tablet_drop.h"
#include "ob_lob_meta_builder.h"
#include "ob_lob_piece_builder.h"
#include "storage/ddl/ob_ddl_lock.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/tablelock/ob_lock_inner_connection_util.h"
#include "storage/compaction/ob_compaction_schedule_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"
#include "rootserver/truncate_info/ob_truncate_info_service.h"
#include "share/truncate_info/ob_truncate_info_util.h"
#include "storage/tablet/ob_tablet_binding_helper.h"
#include "rootserver/ob_alter_table_constraint_checker.h"
#include "rootserver/ob_domain_index_builder_util.h"
#include "rootserver/ob_objpriv_mysql_ddl_service.h"
#include "share/tablet/ob_tablet_mapping_operator.h"
#include "share/ob_autoincrement_service.h"
#include "rootserver/ob_create_index_on_empty_table_helper.h"
#include "share/schema/ob_schema_guard_wrapper.h"  // relocated-definition owner
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_part_mgr_util.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "common/ob_timeout_ctx.h"
#include "share/ob_share_util.h"

namespace oceanbase
{
using namespace common;
using namespace share;
using namespace obcall;
using namespace storage;
using namespace wal;
using namespace transaction::tablelock;

namespace sql::command
{
struct IndexCatalogNames
{
  rootserver::ObDDLService &service;
  const schema::ObTableSchema &table;
  schema::ObSchemaGetterGuard &guard;

  IndexNameCatalogFact lookup(const ObString &candidate) const
  {
    bool present = false;
    const int ret = service.check_index_table_exist(table.get_database_id(), table.get_table_id(),
        candidate, guard, present);
    return {ret, present};
  }
};

IndexNameCatalogFact read_catalog_index_name(const IndexCatalogNames &names,
    rust::Slice<const uint8_t> candidate) noexcept
{
  return names.lookup(syntax_text(candidate));
}

struct PrimaryKeyExecutionCatalog
{
  const schema::ObTableSchema &original;
  schema::ObSchemaGetterGuard &guard;
};

PrimaryKeyCatalogBool read_execution_primary_vector_info(const PrimaryKeyExecutionCatalog &catalog) noexcept
{
  bool extra_info = false;
  const int ret = ObVectorIndexUtil::check_has_extra_info(catalog.original, catalog.guard, extra_info);
  return {ret, extra_info};
}

PrimaryForeignKeyFact read_execution_primary_foreign_key(const PrimaryKeyExecutionCatalog &catalog,
    size_t index) noexcept
{
  const auto &key = catalog.original.get_foreign_key_infos().at(index);
  return {key.parent_table_id_ == catalog.original.get_table_id(), static_cast<size_t>(key.child_column_ids_.count())};
}

PrimaryKeyCatalogBool read_execution_primary_child_rowkey(const PrimaryKeyExecutionCatalog &catalog,
    size_t foreign_key, size_t column) noexcept
{
  const auto &key = catalog.original.get_foreign_key_infos().at(foreign_key);
  const auto *child_column = catalog.original.get_column_schema(key.child_column_ids_.at(column));
  return child_column == nullptr ? PrimaryKeyCatalogBool{OB_ERR_UNEXPECTED, false}
                                 : PrimaryKeyCatalogBool{OB_SUCCESS, child_column->is_rowkey_column()};
}

struct PartitionIdentifierSchema
{
  const schema::ObPartitionSchema &schema;
};

int64_t read_identifier_leaves(const PartitionIdentifierSchema &source) noexcept
{
  const auto &schema = source.schema;
  if (schema.get_part_level() == schema::PARTITION_LEVEL_TWO
      && schema.get_partition_num() > 0 && schema.get_part_array() == nullptr) {
    return -1;
  }
  return schema.get_all_part_num();
}

struct PartitionIdentifierWriter
{
  schema::ObPartitionSchema &schema;
  schema::ObTableSchema *table;
  ObIDGenerator *ids;
  bool objects;
};

IdentifierChildren read_identifier_children(const PartitionIdentifierWriter &writer, int64_t parent) noexcept
{
  const auto *part = writer.schema.get_part_array()[parent];
  return part == nullptr ? IdentifierChildren{OB_ERR_UNEXPECTED, 0, false, 0}
      : IdentifierChildren{OB_SUCCESS, part->get_subpartition_num(),
                           part->get_subpart_array() != nullptr, part->get_part_id()};
}

int32_t assign_partition_identifier(PartitionIdentifierWriter &writer, IdentifierTarget target,
                                    int64_t parent, int64_t child) noexcept
{
  int ret = OB_SUCCESS;
  uint64_t id = OB_INVALID_ID;
  switch (target) {
    case IdentifierTarget::SchemaId:
      writer.table->set_tablet_id(writer.table->get_table_id());
      break;
    case IdentifierTarget::Table:
      if (OB_FAIL(writer.ids->next(id))) {
      } else {
        writer.table->set_tablet_id(id);
      }
      break;
    case IdentifierTarget::Parent: {
      auto *part = writer.schema.get_part_array()[parent];
      if (OB_ISNULL(part)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(writer.ids->next(id))) {
      } else if (writer.objects) {
        part->set_part_id(id);
      } else {
        part->set_tablet_id(id);
      }
      break;
    }
    case IdentifierTarget::Child: {
      auto *part = writer.schema.get_part_array()[parent];
      auto *subpart = part->get_subpart_array()[child];
      if (OB_ISNULL(subpart)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(writer.ids->next(id))) {
      } else if (writer.objects) {
        subpart->set_part_id(part->get_part_id());
        subpart->set_sub_part_id(id);
      } else {
        subpart->set_tablet_id(id);
      }
      break;
    }
  }
  return ret;
}

struct PartitionRemovalCatalog
{
  const schema::ObTableSchema &original;
  const schema::AlterTableSchema &requested;
};

CatalogRemovalForeignKey read_removal_foreign_key(const PartitionRemovalCatalog &catalog, size_t index) noexcept
{
  const auto &key = catalog.original.get_foreign_key_infos().at(index);
  const auto id = catalog.original.get_table_id();
  return {key.parent_table_id_ == id, key.child_table_id_ == id};
}

CatalogRemovalName read_removal_partition_name(const PartitionRemovalCatalog &catalog,
                                              bool requested, int64_t index) noexcept
{
  const auto &schema = requested ? static_cast<const schema::ObPartitionSchema &>(catalog.requested)
                                 : static_cast<const schema::ObPartitionSchema &>(catalog.original);
  const auto *parts = schema.get_part_array();
  const auto *part = parts == nullptr ? nullptr : parts[index];
  return part == nullptr ? CatalogRemovalName{OB_ERR_UNEXPECTED, {}}
                         : CatalogRemovalName{OB_SUCCESS, sql_bytes(part->get_part_name())};
}

struct PartitionAppendCatalog
{
  const schema::ObTableSchema &original;
  const schema::AlterTableSchema &increment;

  const schema::ObPartition *parent(bool proposed, int64_t slot) const noexcept
  {
    const auto *parts = proposed ? increment.get_part_array() : original.get_part_array();
    return parts == nullptr ? nullptr : parts[slot];
  }

  const schema::ObSubPartition *child(bool proposed, int64_t parent_slot, int64_t slot) const noexcept
  {
    const auto *part = parent(proposed, parent_slot);
    const auto *children = part == nullptr ? nullptr : part->get_subpart_array();
    return children == nullptr ? nullptr : children[slot];
  }

  const schema::ObBasePartition *bound(CatalogAppendGroup group, bool proposed, int64_t slot) const noexcept
  {
    return group.subpartition ? static_cast<const schema::ObBasePartition *>(
        child(proposed, proposed ? group.proposed : group.existing, slot)) : parent(proposed, slot);
  }
};

CatalogAppendParent read_append_parent(const PartitionAppendCatalog &catalog, bool proposed, int64_t slot) noexcept
{
  const auto *part = catalog.parent(proposed, slot);
  return part == nullptr ? CatalogAppendParent{OB_ERR_UNEXPECTED, {}, 0, false}
      : CatalogAppendParent{OB_SUCCESS, sql_bytes(part->get_part_name()), part->get_subpartition_num(),
                            part->get_subpart_array() != nullptr};
}

CatalogRemovalName read_append_child(const PartitionAppendCatalog &catalog, bool proposed, int64_t parent,
                                     int64_t slot) noexcept
{
  const auto *child = catalog.child(proposed, parent, slot);
  return child == nullptr ? CatalogRemovalName{OB_ERR_UNEXPECTED, {}}
                          : CatalogRemovalName{OB_SUCCESS, sql_bytes(child->get_part_name())};
}

CatalogAppendRangeResult compare_append_range(const PartitionAppendCatalog &catalog,
    CatalogAppendGroup group, bool previous_proposed, int64_t previous, int64_t next) noexcept
{
  const auto *left = catalog.bound(group, previous_proposed, previous);
  const auto *right = catalog.bound(group, true, next);
  if (left == nullptr || right == nullptr) {
    return {OB_ERR_UNEXPECTED, false};
  }
  return {OB_SUCCESS, ObPartitionExecutorUtils::check_range_partition_append(
      left->get_high_bound_val(), right->get_high_bound_val()) == OB_SUCCESS};
}

int32_t check_append_list(const PartitionAppendCatalog &catalog, CatalogAppendGroup group) noexcept
{
  if (group.subpartition) {
    const auto *left = catalog.parent(false, group.existing);
    const auto *right = catalog.parent(true, group.proposed);
    return left == nullptr || right == nullptr ? OB_ERR_UNEXPECTED
        : ObPartitionExecutorUtils::check_list_partition_append(*left, *right);
  }
  return ObPartitionExecutorUtils::check_list_partition_append(catalog.original, catalog.increment);
}

CatalogAppendIndex read_append_max_parent_index(const PartitionAppendCatalog &catalog) noexcept
{
  int64_t index = OB_INVALID_INDEX;
  const int ret = catalog.original.get_max_part_idx(index);
  return {ret, index};
}

CatalogAppendExistingParent read_append_existing_parent_indexes(const PartitionAppendCatalog &catalog,
                                                                 int64_t slot) noexcept
{
  const auto *part = catalog.parent(false, slot);
  if (part == nullptr) {
    return {OB_ERR_UNEXPECTED, 0, OB_INVALID_INDEX};
  }
  int64_t max_child = OB_INVALID_INDEX;
  const int ret = part->get_max_sub_part_idx(max_child);
  return {ret, part->get_part_id(), max_child};
}

CatalogAppendIndex read_append_proposed_child_index(const PartitionAppendCatalog &catalog,
                                                    int64_t parent, int64_t child) noexcept
{
  const auto *part = catalog.child(true, parent, child);
  return part == nullptr ? CatalogAppendIndex{OB_ERR_UNEXPECTED, OB_INVALID_INDEX}
                         : CatalogAppendIndex{OB_SUCCESS, part->get_sub_part_idx()};
}

struct SubpartitionRemovalCatalog
{
  const schema::ObTableSchema &original;
  const schema::ObPartition &requested;

  const schema::ObPartition *parent(size_t index) const noexcept
  {
    const auto *parts = original.get_part_array();
    return parts == nullptr ? nullptr : parts[index];
  }
};

CatalogRemovalName read_subpartition_removal_request(const SubpartitionRemovalCatalog &catalog, size_t index) noexcept
{
  const auto *children = catalog.requested.get_subpart_array();
  const auto *child = children == nullptr ? nullptr : children[index];
  return child == nullptr ? CatalogRemovalName{OB_ERR_UNEXPECTED, {}}
                          : CatalogRemovalName{OB_SUCCESS, sql_bytes(child->get_part_name())};
}

CatalogSubpartitionParent read_subpartition_removal_parent(const SubpartitionRemovalCatalog &catalog,
                                                           size_t index) noexcept
{
  const auto *part = catalog.parent(index);
  return part == nullptr ? CatalogSubpartitionParent{OB_ERR_UNEXPECTED, 0, 0, 0}
      : CatalogSubpartitionParent{OB_SUCCESS, part->get_part_id(),
          static_cast<size_t>(std::max(int64_t{0}, part->get_subpartition_num())), part->get_sub_part_num()};
}

CatalogRemovalName read_subpartition_removal_child(const SubpartitionRemovalCatalog &catalog,
                                                   size_t parent, size_t child) noexcept
{
  const auto *children = catalog.parent(parent)->get_subpart_array();
  const auto *part = children == nullptr ? nullptr : children[child];
  return part == nullptr ? CatalogRemovalName{OB_ERR_UNEXPECTED, {}}
                         : CatalogRemovalName{OB_SUCCESS, sql_bytes(part->get_part_name())};
}

struct LocalIndexPartitionCatalog
{
  const schema::ObSimpleTableSchemaV2 &data;
  const schema::ObSimpleTableSchemaV2 &index;
  schema::ObSimpleTableSchemaV2 &increment;
  // The selected objects remain valid until the mapper advances to the next target.
  const schema::ObPartition *data_parent = nullptr;
  const schema::ObPartition *index_parent = nullptr;
  const schema::ObSubPartition *data_child = nullptr;
  const schema::ObSubPartition *index_child = nullptr;
  schema::ObBasePartition *requested = nullptr;
};

PartitionNameCount local_index_partition_child_count(const LocalIndexPartitionCatalog &catalog, size_t parent) noexcept
{
  const auto *part = catalog.increment.get_part_array()[parent];
  if (part == nullptr || part->get_subpart_array() == nullptr) {
    return {OB_ERR_UNEXPECTED, 0};
  }
  return {OB_SUCCESS, static_cast<size_t>(std::max(int64_t{0}, part->get_subpartition_num()))};
}

static LocalIndexPartitionPair local_index_parent_facts(const schema::ObPartition &left,
    const schema::ObPartition &right, schema::ObPartitionFuncType type)
{
  return {OB_SUCCESS,
      left.get_sub_part_num() == right.get_sub_part_num()
          && left.get_sub_interval_start() == right.get_sub_interval_start()
          && left.get_sub_part_interval() == right.get_sub_part_interval(),
      schema::is_hash_like_part(type), left.get_part_idx() == right.get_part_idx()};
}

static LocalIndexPartitionPair local_index_child_facts(const schema::ObSubPartition &left,
    const schema::ObSubPartition &right, schema::ObPartitionFuncType type)
{
  return {OB_SUCCESS, true, schema::is_hash_like_part(type), left.get_sub_part_idx() == right.get_sub_part_idx()};
}

LocalIndexPartitionPair select_local_index_parent(LocalIndexPartitionCatalog &catalog,
    size_t parent, bool subpartition, size_t child) noexcept
{
  int ret = OB_SUCCESS;
  LocalIndexPartitionPair result{};
  const auto mode = schema::CHECK_PARTITION_MODE_NORMAL;
  auto *part = catalog.increment.get_part_array()[parent];
  if (OB_ISNULL(part)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    catalog.requested = subpartition ? static_cast<schema::ObBasePartition *>(part->get_subpart_array()[child])
                                     : static_cast<schema::ObBasePartition *>(part);
    int64_t position = 0;
    if (OB_ISNULL(catalog.requested)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (subpartition) {
      ret = catalog.data.get_subpartition_by_name(catalog.requested->get_part_name(),
                                                 catalog.data_parent, catalog.data_child);
    } else {
      ret = catalog.data.get_partition_by_name(catalog.requested->get_part_name(), catalog.data_parent);
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(catalog.data.get_partition_index_by_id(catalog.data_parent->get_part_id(), mode, position))) {
    } else if (OB_FAIL(catalog.index.get_partition_by_partition_index(position, mode, catalog.index_parent))) {
    } else if (OB_ISNULL(catalog.index_parent)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      result = local_index_parent_facts(*catalog.data_parent, *catalog.index_parent,
          catalog.index.get_part_option().get_part_func_type());
    }
  }
  result.code = ret;
  return result;
}

LocalIndexPartitionPair select_local_index_child(LocalIndexPartitionCatalog &catalog) noexcept
{
  int ret = OB_SUCCESS;
  LocalIndexPartitionPair result{};
  int64_t slot = 0;
  if (OB_FAIL(catalog.data_parent->get_normal_subpartition_index_by_id(catalog.data_child->get_sub_part_id(), slot))) {
  } else if (OB_FAIL(catalog.index_parent->get_normal_subpartition_by_subpartition_index(slot, catalog.index_child))) {
  } else if (OB_ISNULL(catalog.index_child)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    result = local_index_child_facts(*catalog.data_child, *catalog.index_child,
        catalog.index.get_sub_part_option().get_sub_part_func_type());
  }
  result.code = ret;
  return result;
}

LocalIndexPartitionEquality local_index_partition_values_match(const LocalIndexPartitionCatalog &catalog,
                                                               bool child) noexcept
{
  bool matched = false;
  const int ret = child ? schema::ObPartitionUtils::check_partition_value(*catalog.data_child, *catalog.index_child,
                              catalog.index.get_sub_part_option().get_sub_part_func_type(), matched)
                        : schema::ObPartitionUtils::check_partition_value(*catalog.data_parent, *catalog.index_parent,
                              catalog.index.get_part_option().get_part_func_type(), matched);
  return {ret, matched};
}

int32_t apply_local_index_partition_name(LocalIndexPartitionCatalog &catalog, bool child) noexcept
{
  return catalog.requested->set_part_name(child ? catalog.index_child->get_part_name()
                                               : catalog.index_parent->get_part_name());
}

struct CheckRefillCatalog
{
  const schema::ObTableSchema &requested;
  const schema::ObTableSchema &original;
};

static StoredCheckKind classify_stored_constraint(const schema::ObConstraint *constraint)
{
  if (constraint == nullptr) {
    return StoredCheckKind::Missing;
  }
  switch (constraint->get_constraint_type()) {
    case schema::CONSTRAINT_TYPE_CHECK: return StoredCheckKind::Check;
    case schema::CONSTRAINT_TYPE_NOT_NULL: return StoredCheckKind::NotNull;
    default: return StoredCheckKind::Other;
  }
}

StoredCheckFact read_stored_check(const CheckRefillCatalog &catalog, size_t slot) noexcept
{
  const auto *constraint = catalog.requested.constraint_begin()[slot];
  const auto kind = classify_stored_constraint(constraint);
  const auto count = constraint == nullptr ? 0 : constraint->get_column_cnt();
  const bool present = kind == StoredCheckKind::Check && count == 1
      && catalog.original.get_column_schema(*constraint->cst_col_begin()) != nullptr;
  return {kind, static_cast<size_t>(count), present};
}

static int prepare_stored_check(const ObString &text, ObRawExprFactory &factory, const ObSQLSessionInfo &session,
    ParsedSql &syntax, ObRawExpr *&expr, ObIArray<ObQualifiedName> &references)
{
  int ret = OB_SUCCESS;
  if (text.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObRawExprUtils::parse_bool_expr_node_from_str(text, factory.get_allocator(), syntax))) {
  } else if (syntax.statement() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = ObRawExprUtils::build_check_constraint_expr(factory, session, *syntax.statement(), syntax.source(),
                                                      expr, references);
  }
  return ret;
}

struct CheckRefillWriter
{
  const schema::ObTableSchema &requested;
  const schema::ObTableSchema &resolved;
  const schema::ObColumnSchemaV2 *new_column;
  ObRawExprFactory &factory;
  const ObSQLSessionInfo &session;
  ParsedSql syntax;
  ObArray<ObQualifiedName> references;
};

StoredCheckKind stored_check_kind(const CheckRefillWriter &writer, size_t slot) noexcept
{
  return classify_stored_constraint(writer.requested.constraint_begin()[slot]);
}

CheckReferenceCount read_stored_check_references(CheckRefillWriter &writer, size_t slot) noexcept
{
  writer.references.reset();
  writer.syntax = ParsedSql{};
  ObRawExpr *expr = nullptr;
  const int ret = prepare_stored_check(writer.requested.constraint_begin()[slot]->get_check_expr_str(),
      writer.factory, writer.session, writer.syntax, expr, writer.references);
  return {ret, static_cast<size_t>(writer.references.count())};
}

bool check_references_new_column(const CheckRefillWriter &writer) noexcept
{
  return 0 == writer.new_column->get_column_name_str().case_compare(writer.references.at(0).col_name_);
}

CheckCatalogColumn find_stored_check_column(const CheckRefillWriter &writer, size_t reference) noexcept
{
  const auto *column = writer.resolved.get_column_schema(writer.references.at(reference).col_name_);
  return column == nullptr ? CheckCatalogColumn{OB_ERR_BAD_FIELD_ERROR, 0}
      : CheckCatalogColumn{OB_SUCCESS, column->get_column_id()};
}

int32_t store_stored_check_ids(CheckRefillWriter &writer, size_t slot, rust::Slice<const uint64_t> ids) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<uint64_t, SEARRAY_INIT_NUM> columns;
  for (size_t i = 0; OB_SUCC(ret) && i < ids.size(); ++i) {
    OZ(columns.push_back(ids[i]));
  }
  OZ(writer.requested.constraint_begin_for_non_const_iter()[slot]->assign_column_ids(columns));
  return ret;
}

int32_t refill_stored_not_null(CheckRefillWriter &writer, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  auto *constraint = writer.requested.constraint_begin_for_non_const_iter()[slot];
  ObString name;
  if (OB_FAIL(constraint->get_not_null_column_name(name))) {
  } else if (const auto *column = writer.resolved.get_column_schema(name); column == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = constraint->assign_not_null_cst_column_id(column->get_column_id());
  }
  return ret;
}

struct CheckRenameCatalog
{
  const schema::ObTableSchema &table;
  const schema::ObColumnSchemaV2 &original;
  const ObIArray<ObQualifiedName> &references;
};

CheckRenameReference read_check_rename_reference(const CheckRenameCatalog &catalog, size_t slot) noexcept
{
  const auto &reference = catalog.references.at(slot);
  return {0 == catalog.original.get_column_name_str().case_compare(reference.col_name_),
      !reference.database_name_.empty() || !reference.tbl_name_.empty()};
}

int32_t bind_check_rename_column(const CheckRenameCatalog &catalog, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  const auto &reference = catalog.references.at(slot);
  const auto *column = catalog.table.get_column_schema(reference.col_name_);
  if (column == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObRawExprUtils::init_column_expr(*column, nullptr, *reference.ref_expr_))) {
  } else {
    reference.ref_expr_->set_ref_id(catalog.table.get_table_id(), column->get_column_id());
  }
  return ret;
}

static int rebuild_stored_check_expression(
    schema::ObMultiVersionSchemaService &schema_service,
    const schema::ObColumnSchemaV2 &orig_column,
    const schema::ObColumnSchemaV2 &alter_column,
    const schema::ObConstraint &cst,
    const schema::ObTableSchema &table_schema,
    const ObTimeZoneInfo &tz_info,
    ObIAllocator &allocator,
    ObString &new_check_expr_str,
    bool &need_modify_check_expr)
{
  int ret = OB_SUCCESS;
  ObRawExprFactory expr_factory(allocator);

  const ObServerRuntimeSchema *runtime_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  ObRawExpr *expr = NULL;
  ParsedSql syntax;
  ObArray<ObQualifiedName> columns;
  ObString orig_check_expr = cst.get_check_expr_str();
  SMART_VARS_3((ObSQLSessionInfo, default_session), (ObExecContext, exec_ctx, allocator),
               (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
    LinkExecCtxGuard link_guard(default_session, exec_ctx);
    exec_ctx.set_my_session(&default_session);
    exec_ctx.set_physical_plan_ctx(&phy_plan_ctx);
    if (OB_FAIL(default_session.init(0, &allocator))) {
    } else if (OB_FAIL(schema_service.get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
    } else if (OB_FAIL(default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
    } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
    } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
    } else if (orig_check_expr.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      char *new_check_expr_buf = NULL;
      int64_t outer_pos = 0;
      if (OB_ISNULL(new_check_expr_buf =
          static_cast<char *>(allocator.alloc(OB_MAX_SQL_LENGTH)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        char *new_check_expr_buf = NULL;
        int64_t outer_pos = 0;
        if (OB_ISNULL(new_check_expr_buf =
                      static_cast<char *>(allocator.alloc(OB_MAX_SQL_LENGTH)))) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          ObRawExprModifyColumnName modifyColumnName(
              alter_column.get_column_name_str(), orig_column.get_column_name_str());
          if (OB_FAIL(prepare_stored_check(orig_check_expr, expr_factory,
                                                         default_session, syntax, expr, columns))) {
          } else {
            const auto bound = bind_check_rename_references(
                {table_schema, orig_column, columns}, columns.count());
            ret = bound.code;
            need_modify_check_expr |= bound.renamed;
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(modifyColumnName.modifyColumnName(*expr))) {
          } else {
            SMART_VAR(char[OB_MAX_SQL_LENGTH], expr_str_buf) {
              MEMSET(expr_str_buf, 0, sizeof(expr_str_buf));
              int64_t inner_pos = 0;
              ObRawExprPrinter expr_printer(expr_str_buf, OB_MAX_SQL_LENGTH, &inner_pos, &schema_guard, &tz_info);
              if (OB_FAIL(expr_printer.do_print(expr, T_NONE_SCOPE, true))) {
              } else if (OB_FAIL(databuff_printf(new_check_expr_buf,
                                                 OB_MAX_SQL_LENGTH,
                                                 outer_pos,
                                                 "%.*s",
                                                 static_cast<int>(inner_pos),
                                                 expr_str_buf))) {
              }
            }
          }
          if (OB_SUCC(ret)) {
            new_check_expr_str.assign_ptr(new_check_expr_buf, static_cast<int32_t>(outer_pos));
          }
        }
      }
    }
    exec_ctx.set_physical_plan_ctx(NULL);
  }
  return ret;
}

struct CheckRenameWriter
{
  schema::ObMultiVersionSchemaService &schema_service;
  const schema::ObColumnSchemaV2 &original;
  const schema::ObColumnSchemaV2 &altered;
  schema::ObTableSchema &table;
  const schema::ObTableSchema &dropped;
  const ObTimeZoneInfo &tz_info;
  ObIAllocator &allocator;
  rootserver::ObDDLOperator *ddl_operator;
  ObMySQLTransaction *transaction;
  ObString text;
};

bool stored_check_has_expression(const CheckRenameWriter &writer, size_t slot) noexcept
{
  return !writer.table.constraint_begin()[slot]->get_check_expr_str().empty();
}

bool stored_check_matches_drop(const CheckRenameWriter &writer, size_t slot, size_t dropped) noexcept
{
  const auto &check = *writer.table.constraint_begin()[slot];
  const auto &drop = *writer.dropped.constraint_begin()[dropped];
  return 0 == drop.get_constraint_name_str().case_compare(check.get_constraint_name_str());
}

CheckRenameStatus rebuild_renamed_check(CheckRenameWriter &writer, size_t slot) noexcept
{
  bool renamed = false;
  const int ret = rebuild_stored_check_expression(writer.schema_service, writer.original, writer.altered,
      *writer.table.constraint_begin()[slot], writer.table, writer.tz_info, writer.allocator, writer.text, renamed);
  return {ret, renamed};
}

int32_t apply_renamed_check(CheckRenameWriter &writer, size_t slot) noexcept
{
  auto &check = *writer.table.constraint_begin_for_non_const_iter()[slot];
  const int ret = check.set_check_expr(writer.text);
  if (OB_SUCCESS == ret) {
    check.set_is_modify_check_expr(true);
  }
  return ret;
}

int32_t persist_renamed_check(const CheckRenameWriter &writer, size_t slot) noexcept
{
  return writer.ddl_operator->update_check_constraint_state(
      *writer.transaction, writer.table, *writer.table.constraint_begin()[slot]);
}
struct ColumnOrderReader
{
  const schema::ObTableSchema &table;
  const schema::AlterColumnSchema &altered;
  schema::ObColumnIterByPrevNextID columns;

  ColumnOrderReader(const schema::ObTableSchema &table, const schema::AlterColumnSchema &altered)
    : table(table), altered(altered), columns(table)
  {}
};

static ColumnRoutePlacement column_route_placement(const schema::AlterColumnSchema &altered)
{
  auto operation = ColumnRouteOperation::Other;
  switch (altered.alter_type_) {
    case schema::OB_DDL_ADD_COLUMN:
      operation = ColumnRouteOperation::Add;
      break;
    case schema::OB_DDL_CHANGE_COLUMN:
    case schema::OB_DDL_MODIFY_COLUMN:
      operation = ColumnRouteOperation::Move;
      break;
    default:
      break;
  }
  const auto &source = altered.get_origin_column_name();
  const auto &before = altered.get_next_column_name();
  const auto &after = altered.get_prev_column_name();
  return {operation, altered.is_first_, !before.empty(), !after.empty(),
          before == source, after == source};
}

ColumnRoutePosition read_next_column_position(ColumnOrderReader &reader) noexcept
{
  const schema::ObColumnSchemaV2 *column = nullptr;
  const int ret = reader.columns.next(column);
  if (ret == OB_ITER_END) {
    return {OB_SUCCESS, true, false, false, false, false};
  } else if (ret != OB_SUCCESS || column == nullptr) {
    return {ret == OB_SUCCESS ? OB_ERR_UNEXPECTED : ret, false, false, false, false, false};
  }
  const auto &name = column->get_column_name_str();
  return {ret, false, column->is_hidden() || column->is_shadow_column(),
          reader.altered.get_origin_column_name().case_compare(name) == 0,
          reader.altered.get_next_column_name().case_compare(name) == 0,
          reader.altered.get_prev_column_name().case_compare(name) == 0};
}

bool column_order_after_is_tail(const ColumnOrderReader &reader) noexcept
{
  const auto *column = reader.table.get_column_schema(reader.altered.get_prev_column_name());
  return column != nullptr && column->get_next_column_id() == BORDER_COLUMN_ID;
}

struct AlterColumnRouteReader
{
  ColumnOrderReader order;
  schema::ObSchemaGetterGuard &guard;
  const schema::ObColumnSchemaV2 &original;
  schema::AlterColumnSchema &altered;
  ObSEArray<schema::ObAuxTableMetaInfo, 16> vector_indexes;
  const schema::ObTableSchema *index = nullptr;
};

ColumnOrderReader &alter_route_order_reader(AlterColumnRouteReader &reader) noexcept
{
  return reader.order;
}

ColumnRouteBool read_alter_route_schema_rewrite(AlterColumnRouteReader &reader) noexcept
{
  bool rewrites = false;
  const int ret = reader.order.table.check_alter_column_is_offline(
      &reader.original, &reader.altered, reader.guard, rewrites);
  return {ret, rewrites};
}

ColumnRouteBool read_alter_route_has_vector(const AlterColumnRouteReader &reader) noexcept
{
  bool present = false;
  const int ret = reader.order.table.check_has_vec_domain_index(reader.guard, present);
  return {ret, present};
}

ColumnRouteIndexCount read_alter_route_index_count(AlterColumnRouteReader &reader) noexcept
{
  const int ret = reader.order.table.get_simple_index_infos(reader.vector_indexes);
  return {ret, static_cast<size_t>(reader.vector_indexes.count())};
}

ColumnRouteBool load_alter_route_vector_index(AlterColumnRouteReader &reader, size_t slot) noexcept
{
  reader.index = nullptr;
  const int ret = reader.guard.get_table_schema(reader.vector_indexes.at(slot).table_id_, reader.index);
  if (ret != OB_SUCCESS || reader.index == nullptr) {
    return {ret == OB_SUCCESS ? OB_ERR_UNEXPECTED : ret, false};
  }
  return {ret, reader.index->is_vec_delta_buffer_type()};
}

ColumnRouteVectorSize read_alter_route_vector_size(const AlterColumnRouteReader &reader) noexcept
{
  const auto &encoded = reader.index->get_index_params();
  if (encoded.empty()) {
    return {OB_ERR_UNEXPECTED, 0};
  }
  ObVectorIndexParam parameters;
  const int ret = ObVectorIndexUtil::parser_params_from_string(
      encoded, ObVectorIndexType::VIT_HNSW_INDEX, parameters);
  return {ret, ret == OB_SUCCESS ? parameters.extra_info_actual_size_ : 0};
}

static ColumnTaskOperation column_task_operation(schema::ObSchemaOperationType operation)
{
  switch (operation) {
    case schema::OB_DDL_ADD_COLUMN: return ColumnTaskOperation::Add;
    case schema::OB_DDL_DROP_COLUMN: return ColumnTaskOperation::Drop;
    case schema::OB_DDL_CHANGE_COLUMN: return ColumnTaskOperation::Change;
    case schema::OB_DDL_MODIFY_COLUMN: return ColumnTaskOperation::Modify;
    case schema::OB_DDL_ALTER_COLUMN: return ColumnTaskOperation::Alter;
    default: return ColumnTaskOperation::Unknown;
  }
}

struct AddColumnTaskReader
{
  ColumnOrderReader order;
  const schema::AlterTableSchema &actions;
};

ColumnTaskActionFact read_add_column_task_peer(const AddColumnTaskReader &reader, size_t slot) noexcept
{
  const auto *column = static_cast<const schema::AlterColumnSchema *>(reader.actions.column_begin()[slot]);
  if (column == nullptr) {
    return {OB_ERR_UNEXPECTED, ColumnTaskOperation::Unknown, false};
  }
  return {OB_SUCCESS, column_task_operation(column->alter_type_),
          schema::ObColumnNameHashWrapper(column->get_origin_column_name())
              == schema::ObColumnNameHashWrapper(reader.order.altered.get_column_name_str())};
}

ColumnOrderReader &add_column_task_order(AddColumnTaskReader &reader) noexcept
{
  return reader.order;
}

static ColumnTaskAddResult bind_add_column_task(const schema::ObTableSchema &table,
    const schema::AlterTableSchema &actions, const schema::AlterColumnSchema &column,
    ObAlterTableArg::AlterAlgorithm algorithm)
{
  AddColumnTaskReader reader{{table, column}, actions};
  const ColumnTaskAddFacts facts{algorithm == ObAlterTableArg::AlterAlgorithm::INSTANT,
      column.is_autoincrement_, column.is_primary_key_, column.has_not_null_constraint(),
      column.is_stored_generated_column(), table.get_column_schema(column.get_column_name()) != nullptr,
      static_cast<size_t>(actions.get_column_count())};
  return classify_add_column_task(reader, facts, column_route_placement(column));
}

struct ColumnTaskPreflightReader
{
  const schema::ObTableSchema &table;
  const ObAlterTableArg &argument;

  const schema::AlterColumnSchema *column(size_t slot) const
  {
    return static_cast<const schema::AlterColumnSchema *>(argument.alter_table_schema_.column_begin()[slot]);
  }
};

ColumnTaskActionFact read_column_task_action(const ColumnTaskPreflightReader &reader, size_t slot) noexcept
{
  const auto *column = reader.column(slot);
  return column == nullptr
      ? ColumnTaskActionFact{OB_ERR_UNEXPECTED, ColumnTaskOperation::Unknown, false}
      : ColumnTaskActionFact{OB_SUCCESS, column_task_operation(column->alter_type_), false};
}

ColumnTaskAddResult read_column_task_add(const ColumnTaskPreflightReader &reader, size_t slot) noexcept
{
  return bind_add_column_task(reader.table, reader.argument.alter_table_schema_,
      *reader.column(slot), reader.argument.alter_algorithm_);
}

static ColumnTaskDropFacts column_task_drop_facts(const schema::ObTableSchema &table,
                                                  const schema::ObColumnSchemaV2 *column)
{
  return column == nullptr
      ? ColumnTaskDropFacts{false, false, false, false}
      : ColumnTaskDropFacts{true, table.is_heap_organized_table() && column->is_heap_table_primary_key_column(),
            is_lob_storage(column->get_data_type()), column->is_autoincrement()};
}

ColumnTaskDropFacts read_column_task_drop(const ColumnTaskPreflightReader &reader, size_t slot) noexcept
{
  const auto &name = reader.column(slot)->get_origin_column_name();
  return column_task_drop_facts(reader.table, reader.table.get_column_schema(name));
}

bool read_column_task_drop_instant() noexcept
{
  return schema::check_can_drop_column_instant();
}

static ObDDLType column_task_type(ColumnTaskKind task)
{
  switch (task) {
    case ColumnTaskKind::Empty: return DDL_INVALID;
    case ColumnTaskKind::Normal: return DDL_NORMAL_TYPE;
    case ColumnTaskKind::AddOnline: return DDL_ADD_COLUMN_ONLINE;
    case ColumnTaskKind::AddInstant: return DDL_ADD_COLUMN_INSTANT;
    case ColumnTaskKind::CompoundInstant: return DDL_COMPOUND_INSTANT;
    case ColumnTaskKind::AddOffline: return DDL_ADD_COLUMN_OFFLINE;
    case ColumnTaskKind::Drop: return DDL_DROP_COLUMN;
    case ColumnTaskKind::ColumnRedefinition: return DDL_COLUMN_REDEFINITION;
    case ColumnTaskKind::TableRedefinition: return DDL_TABLE_REDEFINITION;
    case ColumnTaskKind::Modify: return DDL_MODIFY_COLUMN;
    case ColumnTaskKind::ModifyAutoincrement: return DDL_MODIFY_AUTO_INCREMENT;
    case ColumnTaskKind::AlterPartition: return DDL_ALTER_PARTITION_BY;
    default: return DDL_INVALID;
  }
}

static int apply_column_task_update(const ColumnTaskUpdate &update,
    const ObString &name, ColumnTaskState &state)
{
  switch (update.error) {
    case ColumnTaskError::None:
      state = update.state;
      return OB_SUCCESS;
    case ColumnTaskError::MissingDrop:
      LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, name.length(), name.ptr());
      return OB_ERR_CANT_DROP_FIELD_OR_KEY;
    case ColumnTaskError::DropHeapPrimaryKey:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping primary key columns in a heap table is");
      return OB_NOT_SUPPORTED;
    case ColumnTaskError::MissingRowkey:
      return OB_ERR_UNEXPECTED;
    case ColumnTaskError::MultiplePrimaryKeys: {
      const int ret = OB_ERR_MULTIPLE_PRI_KEY;
      LOG_WARN("multiple primary key defined", K(ret));
      return ret;
    }
    case ColumnTaskError::GeneratedAutoincrement:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "Changing the STORED status for generated columns");
      return OB_NOT_SUPPORTED;
    case ColumnTaskError::HeapAutoincrement:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "adding an autoincrement attribute to primary key column in a heap table is");
      return OB_NOT_SUPPORTED;
    case ColumnTaskError::MultipleAutoincrements:
      LOG_USER_ERROR(OB_ERR_WRONG_AUTO_KEY);
      return OB_ERR_WRONG_AUTO_KEY;
    default:
      return OB_ERR_UNEXPECTED;
  }
}

static int prepare_column_task_aggregation(const schema::ObTableSchema &table,
                                           ObAlterTableArg &argument, ColumnTaskState &state)
{
  const ColumnTaskPreflightReader reader{table, argument};
  const auto result = preflight_column_tasks(reader, argument.alter_table_schema_.get_column_count());
  state.task = result.task;
  if (result.force_inplace) {
    argument.alter_algorithm_ = ObAlterTableArg::AlterAlgorithm::INPLACE;
  }
  if (result.missing_drop) {
    const auto &name = reader.column(result.slot)->get_origin_column_name();
    LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, name.length(), name.ptr());
    return OB_ERR_CANT_DROP_FIELD_OR_KEY;
  }
  return result.invalid_operation ? OB_INVALID_ARGUMENT : result.code;
}

struct ColumnPromotionReader
{
  rootserver::ObDDLService &service;
  const schema::ObTableSchema &original;
  const ObAlterTableArg &argument;
  schema::ObSchemaGetterGuard &guard;
  schema::ObColumnIterByPrevNextID columns;
  ObSEArray<schema::ObAuxTableMetaInfo, 16> indexes;
  ObArray<uint64_t> drops;
  const schema::ObTableSchema *index = nullptr;

  const schema::AlterColumnSchema *action(size_t slot) const
  {
    return static_cast<const schema::AlterColumnSchema *>(argument.alter_table_schema_.column_begin()[slot]);
  }

  int check_service() const { return service.check_inner_stat(); }
  int load_dropped_columns() { return service.get_all_dropped_column_ids(argument, original, drops); }
};

int32_t check_column_promotion_service(const ColumnPromotionReader &reader) noexcept
{
  return reader.check_service();
}

ColumnRouteIndexCount load_column_promotion_indexes(ColumnPromotionReader &reader) noexcept
{
  const int ret = reader.original.get_simple_index_infos(reader.indexes);
  return {ret, static_cast<size_t>(reader.indexes.count())};
}

ColumnRouteIndexCount load_column_promotion_drops(ColumnPromotionReader &reader) noexcept
{
  const int ret = reader.load_dropped_columns();
  return {ret, static_cast<size_t>(reader.drops.count())};
}

int32_t select_column_promotion_index(ColumnPromotionReader &reader, size_t slot) noexcept
{
  reader.index = nullptr;
  const int ret = reader.guard.get_table_schema(reader.indexes.at(slot).table_id_, reader.index);
  if (ret != OB_SUCCESS) {
    return ret;
  } else if (reader.index == nullptr) {
    return OB_TABLE_NOT_EXIST;
  }
  return reader.index->is_in_recyclebin() ? OB_ERR_UNEXPECTED : OB_SUCCESS;
}

ColumnRouteBool read_column_promotion_index_drop(const ColumnPromotionReader &reader, size_t slot) noexcept
{
  bool found = false;
  const int ret = reader.index->has_column(reader.drops.at(slot), found);
  return {ret, found};
}

ColumnRouteBool read_column_promotion_stored(const ColumnPromotionReader &reader, size_t slot) noexcept
{
  const auto *column = reader.original.column_begin()[slot];
  return column == nullptr ? ColumnRouteBool{OB_ERR_UNEXPECTED, false}
                           : ColumnRouteBool{OB_SUCCESS, column->is_stored_generated_column()};
}

ColumnPromotionStoredAction read_column_promotion_stored_action(
    const ColumnPromotionReader &reader, size_t slot) noexcept
{
  const auto *column = reader.action(slot);
  return column == nullptr
      ? ColumnPromotionStoredAction{OB_ERR_UNEXPECTED, ColumnTaskOperation::Unknown, false}
      : ColumnPromotionStoredAction{OB_SUCCESS, column_task_operation(column->alter_type_),
            column->is_stored_generated_column()};
}

ColumnRouteBool read_column_promotion_partition_key(
    const ColumnPromotionReader &reader, size_t slot) noexcept
{
  const auto *column = reader.action(slot);
  if (column == nullptr) {
    return {OB_ERR_UNEXPECTED, false};
  }
  bool found = false;
  const int ret = reader.original.is_column_in_partition_key(column->get_column_id(), found);
  return {ret, found};
}

ColumnPromotionLob read_column_promotion_lob(ColumnPromotionReader &reader) noexcept
{
  const schema::ObColumnSchemaV2 *column = nullptr;
  const int ret = reader.columns.next(column);
  if (ret == OB_ITER_END) {
    return {OB_SUCCESS, true, false};
  } else if (ret != OB_SUCCESS || column == nullptr) {
    return {ret == OB_SUCCESS ? OB_ERR_UNEXPECTED : ret, false, false};
  }
  return {OB_SUCCESS, false, is_lob_storage(column->get_data_type())};
}

static PrimaryExecutionAction primary_execution_action(ObIndexArg::IndexActionType type)
{
  using Action = PrimaryExecutionAction;
  switch (type) {
    case ObIndexArg::ADD_PRIMARY_KEY:
      return Action::Add;
    case ObIndexArg::ALTER_PRIMARY_KEY:
      return Action::Replace;
    case ObIndexArg::DROP_PRIMARY_KEY:
      return Action::Drop;
    default:
      return Action::Other;
  }
}


static AlterTableTaskKind alter_table_task_kind(ObDDLType task)
{
  switch (task) {
    case DDL_INVALID: return AlterTableTaskKind::Empty;
    case DDL_NORMAL_TYPE: return AlterTableTaskKind::Normal;
    case DDL_ADD_COLUMN_ONLINE: return AlterTableTaskKind::AddOnline;
    case DDL_ADD_COLUMN_OFFLINE: return AlterTableTaskKind::AddOffline;
    case DDL_CREATE_PARTITIONED_LOCAL_INDEX: return AlterTableTaskKind::CreateLocalPartitionedIndex;
    case DDL_CREATE_INDEX: return AlterTableTaskKind::CreateIndex;
    case DDL_MODIFY_COLUMN: return AlterTableTaskKind::Modify;
    case DDL_ADD_PRIMARY_KEY: return AlterTableTaskKind::AddPrimary;
    case DDL_DROP_PRIMARY_KEY: return AlterTableTaskKind::DropPrimary;
    case DDL_ALTER_PRIMARY_KEY: return AlterTableTaskKind::ReplacePrimary;
    case DDL_CHANGE_COLUMN_NAME: return AlterTableTaskKind::ChangeColumnName;
    case DDL_CONVERT_TO_CHARACTER: return AlterTableTaskKind::ConvertCharacter;
    case DDL_ALTER_PARTITION_BY: return AlterTableTaskKind::PartitionBy;
    case DDL_ADD_COLUMN_INSTANT: return AlterTableTaskKind::AddInstant;
    case DDL_COMPOUND_INSTANT: return AlterTableTaskKind::CompoundInstant;
    case DDL_DROP_COLUMN: return AlterTableTaskKind::Drop;
    case DDL_DROP_COLUMN_INSTANT: return AlterTableTaskKind::DropInstant;
    case DDL_MODIFY_AUTO_INCREMENT: return AlterTableTaskKind::ModifyAutoincrement;
    case DDL_COLUMN_REDEFINITION: return AlterTableTaskKind::ColumnRedefinition;
    case DDL_TABLE_REDEFINITION: return AlterTableTaskKind::Redefinition;
    default:
      if (is_double_table_long_running_ddl(task)) {
        return AlterTableTaskKind::OtherDoubleTable;
      } else if (is_simple_table_long_running_ddl(task)) {
        return AlterTableTaskKind::OtherSingleTable;
      }
      return AlterTableTaskKind::OtherMetadata;
  }
}

static ObDDLType alter_table_task_type(AlterTableTaskKind task, ObDDLType catalog_task)
{
  switch (task) {
    case AlterTableTaskKind::Empty: return DDL_INVALID;
    case AlterTableTaskKind::Normal: return DDL_NORMAL_TYPE;
    case AlterTableTaskKind::AddOnline: return DDL_ADD_COLUMN_ONLINE;
    case AlterTableTaskKind::AddOffline: return DDL_ADD_COLUMN_OFFLINE;
    case AlterTableTaskKind::CreateLocalPartitionedIndex: return DDL_CREATE_PARTITIONED_LOCAL_INDEX;
    case AlterTableTaskKind::CreateIndex: return DDL_CREATE_INDEX;
    case AlterTableTaskKind::Modify: return DDL_MODIFY_COLUMN;
    case AlterTableTaskKind::AddPrimary: return DDL_ADD_PRIMARY_KEY;
    case AlterTableTaskKind::DropPrimary: return DDL_DROP_PRIMARY_KEY;
    case AlterTableTaskKind::ReplacePrimary: return DDL_ALTER_PRIMARY_KEY;
    case AlterTableTaskKind::ChangeColumnName: return DDL_CHANGE_COLUMN_NAME;
    case AlterTableTaskKind::ConvertCharacter: return DDL_CONVERT_TO_CHARACTER;
    case AlterTableTaskKind::PartitionBy: return DDL_ALTER_PARTITION_BY;
    case AlterTableTaskKind::AddInstant: return DDL_ADD_COLUMN_INSTANT;
    case AlterTableTaskKind::CompoundInstant: return DDL_COMPOUND_INSTANT;
    case AlterTableTaskKind::Drop: return DDL_DROP_COLUMN;
    case AlterTableTaskKind::DropInstant: return DDL_DROP_COLUMN_INSTANT;
    case AlterTableTaskKind::ModifyAutoincrement: return DDL_MODIFY_AUTO_INCREMENT;
    case AlterTableTaskKind::ColumnRedefinition: return DDL_COLUMN_REDEFINITION;
    case AlterTableTaskKind::Redefinition: return DDL_TABLE_REDEFINITION;
    default: return catalog_task;
  }
}

struct AlterIndexTaskReader
{
  rootserver::ObDDLService &service;
  const ObAlterTableArg &argument;
  const schema::ObTableSchema &original;
  const schema::ObTableSchema &table;
  schema::ObSchemaGetterGuard &guard;
  ObArenaAllocator heap_names{"HeapTblCheck", OB_MALLOC_NORMAL_BLOCK_SIZE};
  schema::ObSchemaGetterGuard heap_guard;
  ObString heap_index_name;

  const ObIndexArg *action(size_t slot) const { return argument.index_arg_list_.at(slot); }
};

AlterIndexActionFact read_alter_index_action(const AlterIndexTaskReader &reader, size_t slot) noexcept
{
  const auto *index = reader.action(slot);
  if (index == nullptr) {
    return {OB_INVALID_ARGUMENT, IndexTaskAction::OtherIndex, false};
  }
  switch (index->index_action_type_) {
    case ObIndexArg::ADD_INDEX:
      return {OB_SUCCESS, IndexTaskAction::Add, schema::is_fts_or_multivalue_index(
          static_cast<const ObCreateIndexArg *>(index)->index_type_)};
    case ObIndexArg::DROP_INDEX:
      return {OB_SUCCESS, IndexTaskAction::Drop, false};
    case ObIndexArg::RENAME_INDEX:
      return {OB_SUCCESS, IndexTaskAction::Rename, false};
    case ObIndexArg::REBUILD_INDEX:
    case ObIndexArg::ALTER_INDEX:
    case ObIndexArg::ALTER_INDEX_PARALLEL:
      return {OB_SUCCESS, IndexTaskAction::OtherIndex, false};
    case ObIndexArg::ADD_PRIMARY_KEY:
      return {OB_SUCCESS, IndexTaskAction::AddPrimary, false};
    case ObIndexArg::DROP_PRIMARY_KEY:
      return {OB_SUCCESS, IndexTaskAction::DropPrimary, false};
    case ObIndexArg::ALTER_PRIMARY_KEY:
      return {OB_SUCCESS, IndexTaskAction::ReplacePrimary, false};
    case ObIndexArg::DROP_FOREIGN_KEY:
      return {OB_SUCCESS, IndexTaskAction::DropForeignKey, false};
    default:
      return {OB_ERR_UNEXPECTED, IndexTaskAction::OtherIndex, false};
  }
}

ColumnRouteBool read_alter_index_drop_kind(AlterIndexTaskReader &reader, size_t slot) noexcept
{
  const auto &drop = *static_cast<const ObDropIndexArg *>(reader.action(slot));
  const schema::ObTableSchema *index = nullptr;
  const int ret = reader.service.get_index_schema_by_name(
      reader.argument.alter_table_schema_.get_table_id(), reader.table.get_database_id(), drop,
      reader.guard, index);
  if (ret != OB_SUCCESS || index == nullptr) {
    return {ret == OB_SUCCESS ? OB_TABLE_NOT_EXIST : ret, false};
  }
  return {OB_SUCCESS, index->is_fts_or_multivalue_index() || index->is_vec_index()};
}

bool alter_index_reuses_dropped_name(const AlterIndexTaskReader &reader, size_t drop_slot, size_t rename_slot) noexcept
{
  const auto &drop = *reader.action(drop_slot);
  const auto &rename = *static_cast<const ObRenameIndexArg *>(reader.action(rename_slot));
  return schema::ObIndexNameHashWrapper(drop.index_name_) == schema::ObIndexNameHashWrapper(rename.new_index_name_);
}

ColumnRouteIndexCount prepare_alter_heap_names(AlterIndexTaskReader &reader, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  (void)reader.heap_guard.reset();
  reader.heap_names.reset();
  reader.heap_index_name.reset();
  if (OB_FAIL(schema::ObTableSchema::build_index_table_name(reader.heap_names,
          reader.original.get_table_id(), reader.action(slot)->index_name_, reader.heap_index_name))) {
  } else if (OB_FAIL(reader.service.get_schema_service().get_runtime_schema_guard(reader.heap_guard))) {
  }
  return {ret, static_cast<size_t>(reader.original.get_simple_index_infos().count())};
}

HeapIndexNameMatches compare_alter_heap_names(AlterIndexTaskReader &reader, size_t action_slot,
    size_t index_slot) noexcept
{
  int ret = OB_SUCCESS;
  const auto &original = reader.original;
  const schema::ObTableSchema *index = nullptr;
  if (OB_FAIL(reader.heap_guard.get_table_schema(original.get_simple_index_infos().at(index_slot).table_id_, index))) {
    return {ret, false, false};
  } else if (index == nullptr) {
    return {OB_ERR_UNEXPECTED, false, false};
  } else if (index->get_index_type() != schema::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY) {
    return {OB_SUCCESS, false, false};
  }

  const schema::ObIndexSchemaHashWrapper existing(original.get_database_id(),
      original.get_table_id(), index->get_table_name_str());
  const auto *action = reader.action(action_slot);
  if (action->index_action_type_ != ObIndexArg::RENAME_INDEX) {
    const schema::ObIndexSchemaHashWrapper requested(original.get_database_id(),
        original.get_table_id(), reader.heap_index_name);
    return {OB_SUCCESS, false, requested == existing};
  }

  const auto &rename = *static_cast<const ObRenameIndexArg *>(action);
  ObString source;
  ObString destination;
  if (OB_FAIL(schema::ObTableSchema::build_index_table_name(reader.heap_names,
          original.get_table_id(), rename.origin_index_name_, source))) {
  } else if (OB_FAIL(schema::ObTableSchema::build_index_table_name(reader.heap_names,
          original.get_table_id(), rename.new_index_name_, destination))) {
  } else {
    const schema::ObIndexSchemaHashWrapper from(original.get_database_id(), index->get_data_table_id(), source);
    const schema::ObIndexSchemaHashWrapper to(original.get_database_id(), index->get_data_table_id(), destination);
    return {OB_SUCCESS, from == existing, to == existing};
  }
  return {ret, false, false};
}

PrimaryRoutingColumn read_alter_index_column(const AlterIndexTaskReader &reader, size_t slot) noexcept
{
  const auto *column = static_cast<const schema::AlterColumnSchema *>(
      reader.argument.alter_table_schema_.get_column_schema_by_idx(slot));
  return column == nullptr ? PrimaryRoutingColumn{false, false, false}
      : PrimaryRoutingColumn{true, column->alter_type_ == schema::OB_DDL_MODIFY_COLUMN, column->is_primary_key_};
}

static int apply_alter_index_tasks(const AlterIndexTaskReader &reader, const AlterIndexTaskResult &result,
    ObDDLType &task, bool &drops_and_adds)
{
  task = alter_table_task_type(result.task, task);
  drops_and_adds = result.drops_and_adds;
  switch (result.error) {
    case AlterIndexTaskError::None: return OB_SUCCESS;
    case AlterIndexTaskError::Catalog: return result.code;
    case AlterIndexTaskError::Allocation: return OB_ALLOCATE_MEMORY_FAILED;
    case AlterIndexTaskError::MultiplePrimaryKeys: return OB_ERR_MULTIPLE_PRI_KEY;
    case AlterIndexTaskError::HeapCatalog: return OB_NOT_SUPPORTED;
    case AlterIndexTaskError::ReusesSpecialName:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping an fts or multivalue index and renaming another index "
          "to the droped index name in a single ALTER TABLE statement");
      return OB_NOT_SUPPORTED;
    case AlterIndexTaskError::TooManySpecialIndexes:
      LOG_USER_ERROR(OB_NOT_SUPPORTED,
          "adding many fulltext or multivalue indexes at the same time is a high-risk operation, which is");
      return OB_OP_NOT_ALLOW;
    default: break;
  }

  const auto &action = *reader.action(result.slot);
  const char *name = ObIndexArg::to_type_str(action.index_action_type_);
  char message[number::ObNumber::MAX_PRINTABLE_SIZE] = {0};
  switch (result.error) {
    case AlterIndexTaskError::RenameFromReserved: {
      const auto &rename = static_cast<const ObRenameIndexArg &>(action);
      (void)snprintf(message, sizeof(message),
          "can't RENAME '%s'; RENAME from a column/key that is reserved by heap table is is",
          rename.origin_index_name_.ptr());
      break;
    }
    case AlterIndexTaskError::RenameToReserved:
      LOG_USER_ERROR(OB_NOT_SUPPORTED,
          "switch to another name; RENAME a column/key to a name that is reserved by heap table is");
      return OB_NOT_SUPPORTED;
    case AlterIndexTaskError::ReservedName:
      (void)snprintf(message, sizeof(message), "can't %s '%s'; %s with a name that is reserved by heap table is",
          name, action.index_name_.ptr(), name);
      break;
    case AlterIndexTaskError::OfflineWithIndex:
      (void)snprintf(message, sizeof(message), "%s and %s in single statment", reader.service.ddl_type_str(task), name);
      break;
    case AlterIndexTaskError::CompoundPrimary: {
      const auto previous = result.previous_slot < reader.argument.index_arg_list_.size()
          ? reader.action(result.previous_slot)->index_action_type_ : ObIndexArg::INVALID_ACTION;
      (void)snprintf(message, sizeof(message), "%s and %s in single statment", ObIndexArg::to_type_str(previous), name);
      break;
    }
    case AlterIndexTaskError::PrimaryOnHeap:
      (void)snprintf(message, sizeof(message), "%s in heap organized table", name);
      break;
    default: return OB_ERR_UNEXPECTED;
  }
  LOG_USER_ERROR(OB_NOT_SUPPORTED, message);
  return OB_NOT_SUPPORTED;
}

struct AlterTableTaskReader
{
  rootserver::ObDDLService &service;
  const schema::ObTableSchema &original;
  ObAlterTableArg &argument;
  schema::ObSchemaGetterGuard &guard;
  ObDDLType catalog_task;
  ConstraintTaskReader constraints{argument};

  ColumnRouteBool building_index()
  {
    bool found = false;
    const int ret = service.check_has_index_operation(guard, argument.alter_table_schema_.get_table_id(), found);
    return {ret, found};
  }

  ColumnRouteBool sparse_index()
  {
    bool found = false;
    const int ret = service.check_has_sparse_index(guard, argument.alter_table_schema_.get_table_id(), found);
    return {ret, found};
  }

  ColumnRouteBool changes_domain_index() const
  {
    bool found = false;
    const int ret = service.check_will_be_having_domain_index_operation(argument, found);
    return {ret, found};
  }

  ColumnRouteBool adding_constraint() const
  {
    bool found = false;
    const int ret = service.check_is_adding_constraint(argument.alter_table_schema_.get_table_id(), found);
    return {ret, found};
  }
};

AlterTaskConstraints read_alter_task_constraints(const ConstraintTaskReader &reader) noexcept
{
  using Action = AlterTaskConstraintAction;
  const auto &arg = reader.argument;
  Action action = Action::Unknown;
  switch (arg.alter_constraint_type_) {
    case ObAlterTableArg::ADD_CONSTRAINT: action = Action::Add; break;
    case ObAlterTableArg::ALTER_CONSTRAINT_STATE: action = Action::ChangeState; break;
    case ObAlterTableArg::DROP_CONSTRAINT: action = Action::Drop; break;
    default: break;
  }
  const auto &schema = arg.alter_table_schema_;
  return {action, arg.is_only_alter_column(),
      static_cast<size_t>(schema.get_constraint_count()), static_cast<size_t>(schema.get_column_count())};
}

AlterTaskConstraint read_alter_task_constraint(const ConstraintTaskReader &reader, size_t slot) noexcept
{
  const auto begin = reader.argument.alter_table_schema_.constraint_begin();
  const auto *constraint = begin == nullptr ? nullptr : begin[slot];
  if (constraint == nullptr || constraint->get_constraint_type() != schema::CONSTRAINT_TYPE_NOT_NULL) {
    return {constraint != nullptr, false, 0, false, 0, constraint != nullptr && constraint->get_need_validate_data()};
  }
  const auto count = static_cast<size_t>(constraint->get_column_cnt());
  const uint64_t id = count == 0 ? OB_INVALID_ID : *constraint->cst_col_begin();
  return {true, true, count, id != OB_INVALID_ID, id, constraint->get_need_validate_data()};
}

const ConstraintTaskReader &alter_task_constraint_reader(const AlterTableTaskReader &reader) noexcept
{
  return reader.constraints;
}

AlterConstraintColumn read_alter_constraint_column(const AlterTableTaskReader &reader, size_t slot) noexcept
{
  const auto begin = reader.argument.alter_table_schema_.column_begin();
  const auto *requested = begin == nullptr ? nullptr
      : static_cast<const schema::AlterColumnSchema *>(begin[slot]);
  if (requested == nullptr) {
    return {false, false, 0, false, false, false, false};
  }
  const auto *original = reader.original.get_column_schema(requested->get_column_id());
  if (original == nullptr) {
    return {true, false, 0, false, false, false, false};
  }
  return {true, true, original->get_column_id(),
      original->get_column_name_str() != requested->get_column_name_str(),
      requested->alter_type_ == schema::OB_DDL_MODIFY_COLUMN,
      ob_is_decimal_int_tc(original->get_data_type()),
      ob_is_number_or_decimal_int_tc(requested->get_data_type())};
}

AlterCharacterEncoding read_alter_character_encoding(const AlterTableTaskReader &reader) noexcept
{
  const auto &altered = reader.argument.alter_table_schema_;
  const auto collation = altered.get_collation_type();
  return {altered.get_charset_type(), collation != CS_TYPE_INVALID, collation, reader.original.get_collation_type()};
}

int32_t apply_alter_default_collation(AlterTableTaskReader &reader, int32_t charset) noexcept
{
  const auto type = static_cast<ObCharsetType>(charset);
  const auto collation = ObCharset::get_default_collation(type);
  reader.argument.alter_table_schema_.set_collation_type(collation);
  reader.argument.alter_table_schema_.set_charset_type(type);
  return collation;
}

bool valid_alter_character_collation(int32_t charset, int32_t collation) noexcept
{
  return ObCharset::is_valid_collation(static_cast<ObCharsetType>(charset), static_cast<ObCollationType>(collation));
}

AlterCharacterColumn read_alter_character_column(const AlterTableTaskReader &reader, size_t slot) noexcept
{
  const auto *column = reader.original.column_begin()[slot];
  return column == nullptr ? AlterCharacterColumn{false, 0, false}
      : AlterCharacterColumn{true, column->get_column_id(),
          ObDDLUtil::check_can_convert_character(column->get_meta_type(),
              column->is_domain_index_column(), column->is_string_lob()) != 0};
}

bool alter_character_column_in_foreign_key(const AlterTableTaskReader &reader, uint64_t id) noexcept
{
  return reader.original.is_column_in_foreign_key(id);
}

ColumnRouteBool alter_character_column_in_partition_key(const AlterTableTaskReader &reader, uint64_t id) noexcept
{
  bool member = false;
  const int ret = reader.original.is_column_in_partition_key(id, member);
  return {ret, member};
}

ColumnRouteBool read_alter_task_has_lob(const AlterTableTaskReader &reader) noexcept
{
  for (auto iter = reader.original.column_begin(); iter != reader.original.column_end(); ++iter) {
    const auto *column = *iter;
    if (column == nullptr) {
      return {OB_ERR_UNEXPECTED, false};
    } else if (is_lob_storage(column->get_data_type())) {
      return {OB_SUCCESS, true};
    }
  }
  return {OB_SUCCESS, false};
}

int32_t check_alter_task_foreign_keys(const AlterTableTaskReader &reader, AlterTableTaskKind task) noexcept
{
  return reader.service.check_fk_related_table_ddl(reader.original, alter_table_task_type(task, reader.catalog_task));
}

ColumnRouteBool read_alter_task_unused_columns(const AlterTableTaskReader &reader) noexcept
{
  ObArray<uint64_t> unused_column_ids;
  const int ret = reader.original.get_unused_column_ids(unused_column_ids);
  return {ret, !unused_column_ids.empty()};
}

ColumnRouteBool read_alter_task_building_index(AlterTableTaskReader &reader) noexcept
{
  return reader.building_index();
}

ColumnRouteBool read_alter_task_companion_drop(const AlterTableTaskReader &reader, size_t slot) noexcept
{
  const auto *action = static_cast<const schema::AlterColumnSchema *>(
      reader.argument.alter_table_schema_.column_begin()[slot]);
  if (action == nullptr) {
    return {OB_ERR_UNEXPECTED, false};
  }
  const auto *original = reader.original.get_column_schema(action->get_origin_column_name());
  return {OB_SUCCESS, action->alter_type_ == schema::OB_DDL_DROP_COLUMN
      && original != nullptr && original->is_multivalue_generated_array_column()};
}

ColumnRouteBool read_alter_task_sparse_index(AlterTableTaskReader &reader) noexcept
{
  return reader.sparse_index();
}

ColumnRouteBool read_alter_task_domain_index_change(const AlterTableTaskReader &reader) noexcept
{
  return reader.changes_domain_index();
}

ColumnRouteBool read_alter_task_adding_constraint(const AlterTableTaskReader &reader) noexcept
{
  return reader.adding_constraint();
}

bool read_alter_task_drop_and_add_index_enabled() noexcept
{
  return config::_enable_drop_and_add_index();
}

static int apply_alter_table_task(const AlterTableTaskReader &reader,
    const AlterTableTaskResult &result, ObDDLType &task)
{
  task = alter_table_task_type(result.task, task);
  const char *message = nullptr;
  int ret = OB_NOT_SUPPORTED;
  char diagnostic[number::ObNumber::MAX_PRINTABLE_SIZE] = {0};
  switch (result.error) {
    case AlterTableTaskError::None:
      return OB_SUCCESS;
    case AlterTableTaskError::Catalog:
      return result.code;
    case AlterTableTaskError::CollationMismatch: {
      const auto &altered = reader.argument.alter_table_schema_;
      const ObString charset = ObString::make_string(ObCharset::charset_name(altered.get_charset_type()));
      const ObString collation = ObString::make_string(ObCharset::collation_name(altered.get_collation_type()));
      LOG_USER_ERROR(OB_ERR_COLLATION_MISMATCH, collation.length(), collation.ptr(), charset.length(), charset.ptr());
      return OB_ERR_COLLATION_MISMATCH;
    }
    case AlterTableTaskError::ConflictingConstraint:
      (void)snprintf(diagnostic, sizeof(diagnostic), "%s and alter constraint in single statement",
          reader.service.ddl_type_str(task));
      message = diagnostic;
      break;
    case AlterTableTaskError::ForeignKeyEncoding:
      message = "Alter column charset or collation with foreign key";
      break;
    case AlterTableTaskError::ConflictingActions:
    case AlterTableTaskError::LobConflict:
      message = "There are several mutually exclusive DDL in single statement";
      break;
    case AlterTableTaskError::InstantDisabled:
      message = "drop column instant is";
      break;
    case AlterTableTaskError::ForceDisabled:
      message = "alter table force is";
      break;
    case AlterTableTaskError::OptionsConflict:
    case AlterTableTaskError::ForeignKeyConflict:
      (void)snprintf(diagnostic, sizeof(diagnostic), "%s and alter %s in single statment",
          reader.service.ddl_type_str(task), result.error == AlterTableTaskError::OptionsConflict ? "options" : "foreign key");
      message = diagnostic;
      break;
    case AlterTableTaskError::MultivalueCompanion:
      message = "user direct multivalue index generated budy column";
      break;
    case AlterTableTaskError::BuildingIndex:
      message = "The DDL cannot be run concurrently with creating index.";
      break;
    case AlterTableTaskError::ChangingDomainIndex:
      message = "The DDL cannot be run, as creating/dropping fulltext/multivalue/vector index.";
      LOG_ERROR("The DDL cannot be run, as creating/dropping fulltext/multivalue/vector index.", KR(ret));
      break;
    case AlterTableTaskError::SparseIndex:
      message = "Run this DDL operation on table with sparse vector index";
      break;
    case AlterTableTaskError::AddingConstraint:
      message = "The DDL cannot be run concurrently with adding constraint.";
      break;
    case AlterTableTaskError::DropAndAddIndexDisabled:
      ret = OB_OP_NOT_ALLOW;
      message = "Dropping and adding indexes at the same time is a high-risk operation, which is";
      break;
    default:
      return OB_ERR_UNEXPECTED;
  }
  LOG_USER_ERROR(OB_NOT_SUPPORTED, message);
  return ret;
}

struct OfflineAlterTransaction
{
  rootserver::ObDDLService &service;
  ObAlterTableArg &argument;
  ObAlterTableRes &result;
  const schema::ObTableSchema &original;
  schema::ObTableSchema &replacement;
  schema::ObSchemaGetterGuard &guard;
  rootserver::ObDDLOperator &ddl_operator;
  rootserver::ObDDLSQLTransaction &transaction;
  rootserver::ObDDLTaskRecord &task_record;
  uint64_t data_format_version;
  int64_t task_id;

  int apply(OfflineAlterStep step);
  int apply_constraints();
  int store_schema(bool associate_hidden);
  int guard_task_conflict();
  int submit_task(bool double_table);

  bool decreases_lob_threshold() const
  {
    return service.is_dec_table_lob_inrow_threshold(argument, argument.alter_table_schema_, &original);
  }
};

ColumnRouteBool read_offline_primary_key_action(const OfflineAlterTransaction &transaction, size_t slot) noexcept
{
  const auto *index = transaction.argument.index_arg_list_.at(slot);
  if (index == nullptr) {
    return {OB_INVALID_ARGUMENT, false};
  }
  return {OB_SUCCESS, primary_execution_action(index->index_action_type_) != PrimaryExecutionAction::Other};
}

ColumnRouteBool read_offline_not_null_validation(OfflineAlterTransaction &transaction) noexcept
{
  bool is_add_not_null_col = false;
  bool need_modify = false;
  const int ret = rootserver::ObAlterTableConstraintChecker::need_modify_not_null_constraint_validate(
      transaction.service, transaction.argument, is_add_not_null_col, need_modify);
  return {ret, need_modify};
}

bool read_offline_lob_threshold_decrease(const OfflineAlterTransaction &transaction) noexcept
{
  return transaction.decreases_lob_threshold();
}

int32_t apply_offline_alter_step(OfflineAlterTransaction &transaction, OfflineAlterStep step) noexcept
{
  return transaction.apply(step);
}

int OfflineAlterTransaction::apply(OfflineAlterStep step)
{
  auto &altered = argument.alter_table_schema_;
  switch (step) {
    case OfflineAlterStep::InvalidateDependencies:
      return rootserver::ObDependencyDDLHelper::modify_dep_obj_status(
          transaction, original.get_table_id(), ddl_operator, service.get_schema_service());
    case OfflineAlterStep::ApplyPrimaryKey:
      return service.alter_table_primary_key(argument, original, replacement, guard, ddl_operator,
          transaction, argument.allocator_, data_format_version);
    case OfflineAlterStep::ModifyNotNullValidation:
      return rootserver::ObAlterTableConstraintChecker::modify_not_null_constraint_validate(argument, altered);
    case OfflineAlterStep::MarkAutoincrement:
      replacement.set_in_offline_ddl_white_list(true);
      replacement.set_table_state_flag(schema::ObTableStateFlag::TABLE_STATE_OFFLINE_DDL);
      return OB_SUCCESS;
    case OfflineAlterStep::GuardForce:
      return service.check_enable_sys_table_ddl(original, schema::OB_DDL_DROP_COLUMN);
    case OfflineAlterStep::ApplyColumnChanges: {
      bool need_redistribute_column_id = false;
      const int ret = service.check_can_alter_column(altered, original);
      return ret != OB_SUCCESS ? ret : service.gen_alter_column_new_table_schema_offline(
          original, altered, replacement, argument, guard, need_redistribute_column_id);
    }
    case OfflineAlterStep::CreateHiddenTable:
    case OfflineAlterStep::CreateBoundHiddenTable:
      return service.create_user_hidden_table(original, replacement,
          step == OfflineAlterStep::CreateBoundHiddenTable, guard, guard, ddl_operator,
          transaction, argument.allocator_, data_format_version);
    case OfflineAlterStep::ApplyPartitionChanges:
      return service.alter_table_partition_by(argument, original, replacement, guard, ddl_operator,
          transaction, data_format_version);
    case OfflineAlterStep::ApplyConstraints:
      return apply_constraints();
    case OfflineAlterStep::ConvertCharacter:
      return service.convert_to_character(argument, original, replacement, guard, ddl_operator,
          transaction, data_format_version);
    case OfflineAlterStep::LowerLobThreshold:
      replacement.set_lob_inrow_threshold(altered.get_lob_inrow_threshold());
      return OB_SUCCESS;
    case OfflineAlterStep::StoreSchema:
    case OfflineAlterStep::StoreAssociatedSchema:
      return store_schema(step == OfflineAlterStep::StoreAssociatedSchema);
    case OfflineAlterStep::GuardConflictingTask:
      return guard_task_conflict();
    case OfflineAlterStep::SubmitSingleTableTask:
    case OfflineAlterStep::SubmitDoubleTableTask:
      return submit_task(step == OfflineAlterStep::SubmitDoubleTableTask);
    default:
      return OB_ERR_UNEXPECTED;
  }
}

int OfflineAlterTransaction::apply_constraints()
{
  int ret = OB_SUCCESS;
  const auto type = argument.alter_constraint_type_;
  HEAP_VAR(schema::AlterTableSchema, altered) {
    if (OB_FAIL(altered.assign(argument.alter_table_schema_))) {
    } else if (OB_FAIL(service.refill_column_id_array_for_constraint(type, replacement, guard, altered))) {
    } else if (OB_FAIL(service.alter_table_constraints(
        type, guard, original, altered, replacement, ddl_operator, transaction))) {
    }
  }
  return ret;
}

int OfflineAlterTransaction::store_schema(bool associate_hidden)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(replacement.sort_column_array_by_column_id())) {
  } else if (OB_FAIL(ddl_operator.update_table_attribute(replacement, transaction, schema::OB_DDL_ALTER_TABLE))) {
  } else {
    argument.alter_table_schema_.set_schema_version(replacement.get_schema_version());
    if (associate_hidden) {
      argument.alter_table_schema_.set_association_table_id(replacement.get_table_id());
    }
  }
  return ret;
}

int OfflineAlterTransaction::guard_task_conflict()
{
  bool conflict = false;
  const int ret = rootserver::ObDDLTaskRecordOperator::check_has_conflict_ddl(
      &service.get_sql_proxy(), original.get_table_id(), 0, result.ddl_type_, conflict);
  return ret == OB_SUCCESS && conflict ? OB_EAGAIN : ret;
}

int OfflineAlterTransaction::submit_task(bool double_table)
{
  rootserver::ObCreateDDLTaskParam param(result.ddl_type_, double_table ? &original : &replacement,
      double_table ? &replacement : nullptr, 0 /* object_id */, replacement.get_schema_version(),
      argument.parallelism_, &argument.allocator_, &argument, 0 /* parent_task_id */, task_id,
      double_table && result.ddl_need_retry_at_executor_);
  param.data_format_version_ = data_format_version;
  const int ret = rootserver::ObSysDDLSchedulerUtil::create_ddl_task(param, transaction, task_record);
  if (ret == OB_SUCCESS) {
    result.task_id_ = task_record.task_id_;
    result.ddl_need_retry_at_executor_ = task_record.ddl_need_retry_at_executor_;
  }
  return ret;
}


static OnlineConstraintAction online_constraint_action(ObAlterTableArg::AlterConstraintType type)
{
  switch (type) {
    case ObAlterTableArg::CONSTRAINT_NO_OPERATION: return OnlineConstraintAction::None;
    case ObAlterTableArg::ADD_CONSTRAINT: return OnlineConstraintAction::Add;
    case ObAlterTableArg::ALTER_CONSTRAINT_STATE: return OnlineConstraintAction::ChangeState;
    default: return OnlineConstraintAction::Other;
  }
}

static OnlinePartitionAction online_partition_action(const ObAlterTableArg &arg)
{
  switch (arg.alter_part_type_) {
    case ObAlterTableArg::ADD_PARTITION: return OnlinePartitionAction::Add;
    case ObAlterTableArg::DROP_PARTITION: return OnlinePartitionAction::Drop;
    case ObAlterTableArg::TRUNCATE_PARTITION: return OnlinePartitionAction::Truncate;
    case ObAlterTableArg::RENAME_PARTITION: return OnlinePartitionAction::Rename;
    case ObAlterTableArg::ADD_SUB_PARTITION: return OnlinePartitionAction::AddSub;
    case ObAlterTableArg::DROP_SUB_PARTITION: return OnlinePartitionAction::DropSub;
    case ObAlterTableArg::TRUNCATE_SUB_PARTITION: return OnlinePartitionAction::TruncateSub;
    case ObAlterTableArg::RENAME_SUB_PARTITION: return OnlinePartitionAction::RenameSub;
    default: return OnlinePartitionAction::Other;
  }
}

static schema::ObSchemaOperationType online_schema_operation(OnlinePartitionAction partition)
{
  switch (partition) {
    case OnlinePartitionAction::Truncate: return schema::OB_DDL_TRUNCATE_PARTITION;
    case OnlinePartitionAction::Rename: return schema::OB_DDL_RENAME_PARTITION;
    case OnlinePartitionAction::AddSub: return schema::OB_DDL_ADD_SUB_PARTITION;
    case OnlinePartitionAction::DropSub: return schema::OB_DDL_DROP_SUB_PARTITION;
    case OnlinePartitionAction::TruncateSub: return schema::OB_DDL_TRUNCATE_SUB_PARTITION;
    case OnlinePartitionAction::RenameSub: return schema::OB_DDL_RENAME_SUB_PARTITION;
    default: return schema::OB_DDL_ALTER_TABLE;
  }
}

static OnlineForeignKeyFacts online_foreign_key_facts(const ObAlterTableArg &arg)
{
  if (arg.foreign_key_arg_list_.count() != 1) {
    return {};
  }
  const auto &fk = arg.foreign_key_arg_list_.at(0);
  return {arg.foreign_key_checks_, fk.need_validate_data_, fk.validate_flag_,
      fk.is_modify_fk_state_, fk.is_modify_validate_flag_};
}

struct OnlineAlterValidation
{
  rootserver::ObDDLService &service;
  ObAlterTableArg &argument;
  ObAlterTableArg &original_argument;
  ObArenaAllocator &allocator;
};

OnlineNotNullPlan read_online_not_null_plan(OnlineAlterValidation &reader) noexcept
{
  bool added = false;
  bool existing = false;
  const int ret = rootserver::ObAlterTableConstraintChecker::need_modify_not_null_constraint_validate(
      reader.service, reader.argument, added, existing);
  return {ret, existing, added};
}

int32_t prepare_online_validation_step(OnlineAlterValidation &reader, OnlineAlterStep step) noexcept
{
  auto &argument = reader.argument;
  auto &schema = argument.alter_table_schema_;
  switch (step) {
    case OnlineAlterStep::SnapshotValidation:
      return rootserver::ObConstraintTask::deep_copy_table_arg(reader.allocator, argument, reader.original_argument);
    case OnlineAlterStep::DeferForeignKey:
      argument.ddl_stmt_str_ = ObString();
      argument.foreign_key_arg_list_.at(0).validate_flag_ = CST_FK_NO_VALIDATE;
      return OB_SUCCESS;
    case OnlineAlterStep::DeferNotNull: {
      argument.ddl_stmt_str_ = ObString();
      auto *constraint = *schema.constraint_begin_for_non_const_iter();
      constraint->set_validate_flag(CST_FK_NO_VALIDATE);
      constraint->set_is_modify_validate_flag(false);
      const uint64_t column_id = *constraint->cst_col_begin();
      schema::ObColumnSchemaV2 *column = nullptr;
      for (int64_t i = 0; i < schema.get_column_count(); ++i) {
        if (schema.get_column_schema_by_idx(i)->get_column_id() == column_id) {
          column = schema.get_column_schema_by_idx(i);
        }
      }
      if (column == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      column->del_column_flag(NOT_NULL_VALIDATE_FLAG);
      return OB_SUCCESS;
    }
    case OnlineAlterStep::HideNewNotNullColumns:
      for (int64_t i = 0; i < schema.get_column_count(); ++i) {
        auto *column = static_cast<schema::AlterColumnSchema *>(schema.get_column_schema_by_idx(i));
        if (column == nullptr) {
          return OB_ERR_UNEXPECTED;
        }
        if (column->alter_type_ == schema::OB_DDL_ADD_COLUMN) {
          column->set_is_hidden(true);
        }
      }
      return OB_SUCCESS;
    default: return OB_ERR_UNEXPECTED;
  }
}

struct OnlineAlterTransaction
{
  rootserver::ObDDLService &service;
  ObAlterTableArg &alter_table_arg;
  ObAlterTableArg &const_alter_table_arg;
  schema::AlterTableSchema &alter_table_schema;
  ObAlterTableRes &res;
  ObDDLType &ddl_type;
  const schema::ObTableSchema *orig_table_schema;
  schema::ObTableSchema &new_table_schema;
  schema::ObSchemaGetterGuard &schema_guard;
  rootserver::ObDDLOperator &ddl_operator;
  rootserver::ObDDLSQLTransaction &trans;
  ObIArray<rootserver::ObDDLTaskRecord> &ddl_tasks;
  ObArray<schema::ObMockFKParentTableSchema> &mock_fk_parent_table_schema_array;
  schema::ObMockFKParentTableSchema &mock_fk_parent_table_schema;
  uint64_t data_format_version;

  bool is_only_add_index_on_empty_table = false;
  int64_t new_fetched_snapshot = 0;
  ObArray<schema::ObTableSchema> global_idx_schema_array;
  ObSArray<std::pair<uint64_t, int64_t>> idx_schema_versions;
  ObArray<const schema::ObTableSchema*> orig_table_schemas;
  ObArray<schema::ObTableSchema*> new_table_schemas;
  ObArray<schema::AlterTableSchema*> inc_table_schemas;
  ObArray<schema::AlterTableSchema*> del_table_schemas;
  ObArenaAllocator allocator{"ModifyPart"};
  ObArray<bool> need_create_empty_majors;
  ObArray<const schema::ObTableSchema*> inc_table_schema_ptrs;
  ObArray<const schema::ObTableSchema*> del_table_schema_ptrs;

  ObArray<ObTabletID> task_inc_tablets;
  ObArray<ObTabletID> task_del_tablets;
  ConstraintTaskReader copied_constraints{const_alter_table_arg};
  const schema::ObTableSchema *validation_parent = nullptr;
  std::optional<rootserver::ObDDLTaskRecord> validation_task;
  ObTableLockOwnerID validation_owner;

  int apply(const OnlineAlterCommand &command);
  OnlineTaskSchemaVersion task_schema_version() const;
  int collect_index_tablets(bool increments);
  int submit_index_build(size_t slot, bool use_snapshot);
  int submit_index_drop(size_t slot);
  int prepare_validation_parent(uint64_t id);
  int create_validation_task(OnlineValidationKind kind, uint64_t id);
  int apply_validation_step(OnlineValidationStep step);
  int compare_progressive_columns(bool &needs_round) const;
  int lock_rename();
  int apply_partition_schema();
  int replace_mock_parent();
  int prepare_partition_tablets();
  int drop_partition_tablets();
  int create_partition_tablets(bool need_check_tablet_cnt);
  int cleanup_instant_drop();
};

OnlineAlterOptions read_online_runtime_options(const OnlineAlterTransaction &reader) noexcept
{
  const auto &arg = reader.alter_table_arg;
  const auto &schema = reader.alter_table_schema;
  return {arg.is_alter_options_, !schema.alter_option_bitset_.is_empty(), arg.need_progressive_merge(),
      ObDDLUtil::use_idempotent_mode(), !schema.get_foreign_key_infos().empty(), arg.has_rename_action(),
      schema.alter_option_bitset_.has_member(ObAlterTableArg::AUTO_INCREMENT),
      reader.new_table_schema.get_autoinc_column_id() != 0};
}

bool read_online_empty_index_fast_path(const OnlineAlterTransaction &reader) noexcept
{
  return reader.is_only_add_index_on_empty_table;
}

size_t read_online_copied_fk_count(const OnlineAlterTransaction &reader) noexcept
{
  return static_cast<size_t>(reader.const_alter_table_arg.foreign_key_arg_list_.count());
}

size_t read_online_index_task_count(const OnlineAlterTransaction &reader) noexcept
{
  return static_cast<size_t>(reader.alter_table_arg.index_arg_list_.size());
}

OnlineTaskIndexEntry read_online_index_task_action(const OnlineAlterTransaction &reader, size_t slot) noexcept
{
  using Action = OnlineTaskIndexAction;
  const auto *index = reader.alter_table_arg.index_arg_list_.at(slot);
  if (index == nullptr) {
    return {OB_INVALID_ARGUMENT, Action::Other};
  }
  switch (index->index_action_type_) {
    case ObIndexArg::ADD_INDEX: return {OB_SUCCESS, Action::Add};
    case ObIndexArg::REBUILD_INDEX: return {OB_SUCCESS, Action::Rebuild};
    case ObIndexArg::DROP_INDEX: return {OB_SUCCESS, Action::Drop};
    default: return {OB_SUCCESS, Action::Other};
  }
}

OnlineTaskIndexBuild read_online_index_task_build(const OnlineAlterTransaction &reader, size_t slot) noexcept
{
  const auto &index = *static_cast<const ObCreateIndexArg *>(reader.alter_table_arg.index_arg_list_.at(slot));
  return {index.index_type_ == schema::INDEX_TYPE_PRIMARY, schema::is_vec_index(index.index_type_),
      index.index_schema_.is_rowkey_doc_id()};
}

OnlineTaskSchemaVersion OnlineAlterTransaction::task_schema_version() const
{
  int64_t version = OB_INVALID_VERSION;
  const int ret = service.get_last_schema_version(version);
  return {ret, version};
}

OnlineTaskSchemaVersion read_online_task_schema_version(const OnlineAlterTransaction &reader) noexcept
{
  return reader.task_schema_version();
}

int32_t store_online_index_version(OnlineAlterTransaction &reader, size_t slot, int64_t version) noexcept
{
  const auto &index = *static_cast<const ObCreateIndexArg *>(reader.alter_table_arg.index_arg_list_.at(slot));
  return reader.ddl_operator.insert_ori_schema_version(reader.trans, index.index_schema_.get_table_id(), version);
}

int OnlineAlterTransaction::collect_index_tablets(bool increments)
{
  return increments
      ? service.get_tablets_with_table_id_(inc_table_schemas, new_table_schema.get_table_id(), task_inc_tablets)
      : service.get_tablets_with_table_id_(del_table_schemas, new_table_schema.get_table_id(), task_del_tablets);
}

int32_t collect_online_index_tablets(OnlineAlterTransaction &reader, bool increments) noexcept
{
  return reader.collect_index_tablets(increments);
}

bool online_indexes_applied_by_alter(const OnlineAlterTransaction &reader) noexcept
{
  return reader.alter_table_arg.is_alter_indexs_;
}

int32_t submit_online_index_build(OnlineAlterTransaction &reader, size_t slot, bool use_snapshot) noexcept
{
  return reader.submit_index_build(slot, use_snapshot);
}

int32_t submit_online_index_drop(OnlineAlterTransaction &reader, size_t slot) noexcept
{
  return reader.submit_index_drop(slot);
}

const ConstraintTaskReader &online_copied_constraints(const OnlineAlterTransaction &reader) noexcept
{
  return reader.copied_constraints;
}

OnlineTaskConstraintId record_online_constraint_response(OnlineAlterTransaction &reader) noexcept
{
  const auto begin = reader.alter_table_schema.constraint_begin();
  if (begin == nullptr || *begin == nullptr) {
    return {OB_ERR_UNEXPECTED, 0};
  }
  const uint64_t id = (*begin)->get_constraint_id();
  reader.res.constriant_id_ = id;
  reader.res.schema_version_ = reader.new_table_schema.get_schema_version();
  return {OB_SUCCESS, id};
}

OnlineNotNullPlan read_online_copied_not_null_plan(OnlineAlterTransaction &reader) noexcept
{
  bool added = false;
  bool existing = false;
  const int ret = rootserver::ObAlterTableConstraintChecker::need_modify_not_null_constraint_validate(
      reader.service, reader.const_alter_table_arg, added, existing);
  return {ret, existing, added};
}

void record_online_validation_version(OnlineAlterTransaction &reader) noexcept
{
  reader.res.schema_version_ = reader.new_table_schema.get_schema_version();
}

OnlineForeignKeyFacts read_online_copied_foreign_key(const OnlineAlterTransaction &reader) noexcept
{
  return online_foreign_key_facts(reader.const_alter_table_arg);
}

size_t read_online_foreign_key_object_count(const OnlineAlterTransaction &reader) noexcept
{
  return static_cast<size_t>(reader.alter_table_schema.get_foreign_key_infos().count());
}

OnlineForeignKeyObject match_online_foreign_key_object(const OnlineAlterTransaction &reader, size_t slot) noexcept
{
  const auto &requested = reader.const_alter_table_arg.foreign_key_arg_list_.at(0);
  const auto &stored = reader.alter_table_schema.get_foreign_key_infos().at(slot);
  return {requested.foreign_key_name_.compare(stored.foreign_key_name_) == 0,
      stored.foreign_key_id_ != OB_INVALID_ID, stored.foreign_key_id_,
      stored.parent_table_id_ != stored.child_table_id_, stored.parent_table_id_};
}

int32_t prepare_online_validation_parent(OnlineAlterTransaction &reader, uint64_t id) noexcept
{
  return reader.prepare_validation_parent(id);
}

int32_t create_online_validation_task(OnlineAlterTransaction &reader, OnlineValidationKind kind, uint64_t id) noexcept
{
  return reader.create_validation_task(kind, id);
}

int32_t apply_online_validation_step(OnlineAlterTransaction &reader, OnlineValidationStep step) noexcept
{
  return reader.apply_validation_step(step);
}

ColumnRouteBool compare_online_progressive_columns(const OnlineAlterTransaction &reader) noexcept
{
  bool needs_round = false;
  const int ret = reader.compare_progressive_columns(needs_round);
  return {ret, needs_round};
}

int32_t apply_online_alter_step(OnlineAlterTransaction &reader, const OnlineAlterCommand &command) noexcept
{
  return reader.apply(command);
}

int OnlineAlterTransaction::compare_progressive_columns(bool &needs_round) const
{
  return service.check_need_add_progressive_round(*orig_table_schema, alter_table_schema, needs_round);
}

int OnlineAlterTransaction::lock_rename()
{
  int ret = OB_SUCCESS;
  ObTableLockOwnerID owner_id;
  int64_t timeout_us = 0;
  if (OB_FAIL(service.get_lock_argument_for_rename_(alter_table_arg.lock_session_id_,
      alter_table_arg.lock_session_create_ts_, alter_table_arg.lock_priority_, timeout_us, owner_id))) {
  } else if (OB_FAIL(service.lock_table(trans, *orig_table_schema, owner_id, alter_table_arg.lock_priority_, timeout_us))) {
  }
  return ret;
}

int OnlineAlterTransaction::apply(const OnlineAlterCommand &command)
{
  using namespace rootserver;
  switch (command.step) {
    case OnlineAlterStep::IncreaseProgressiveRound:
      alter_table_arg.is_alter_options_ = true;
      alter_table_schema.set_progressive_merge_round(orig_table_schema->get_progressive_merge_round() + 1);
      return alter_table_schema.alter_option_bitset_.add_member(ObAlterTableArg::PROGRESSIVE_MERGE_ROUND);
    case OnlineAlterStep::InvalidateDependencies:
      return ObDependencyDDLHelper::modify_dep_obj_status(trans, orig_table_schema->get_table_id(),
          ddl_operator, service.get_schema_service());
    case OnlineAlterStep::CheckEmptyIndex:
      return service.check_is_only_add_index_on_empty_table(schema_guard, trans,
          alter_table_schema.get_origin_database_name(), new_table_schema, alter_table_arg,
          is_only_add_index_on_empty_table);
    case OnlineAlterStep::LockRename:
      return lock_rename();
    case OnlineAlterStep::ApplyColumns: {
      const int ret = service.check_can_alter_column(alter_table_schema, *orig_table_schema);
      return ret == OB_SUCCESS ? service.alter_table_column(*orig_table_schema, alter_table_schema,
          new_table_schema, alter_table_arg, schema_guard, ddl_operator, trans, &global_idx_schema_array) : ret;
    }
    case OnlineAlterStep::NormalizeAutoIncrement:
      new_table_schema.set_auto_increment(1);
      return OB_SUCCESS;
    case OnlineAlterStep::ApplyOptions:
      return ddl_operator.alter_table_options(schema_guard, new_table_schema, *orig_table_schema,
          command.flag, trans, &global_idx_schema_array, &idx_schema_versions);
    case OnlineAlterStep::BuildRenameDefense:
      return service.build_rw_defense_for_table_(new_table_schema, new_table_schema.get_schema_version(),
          idx_schema_versions, trans);
    case OnlineAlterStep::LockOptions:
      return ObDDLLock::lock_for_common_ddl_in_trans(*orig_table_schema, command.flag, trans);
    case OnlineAlterStep::ApplyForeignKeys:
      return service.alter_table_foreign_keys(*orig_table_schema, alter_table_schema, ddl_operator, trans);
    case OnlineAlterStep::RebuildRenameTriggers:
      return ObPLDDLService::rebuild_trigger_on_rename(schema_guard, new_table_schema, ddl_operator, trans);
    case OnlineAlterStep::ApplyIndexes:
      return service.alter_table_index(alter_table_arg, *orig_table_schema, new_table_schema,
          schema_guard, ddl_operator, trans, alter_table_arg.allocator_, data_format_version,
          is_only_add_index_on_empty_table, res, ddl_tasks, new_fetched_snapshot);
    case OnlineAlterStep::ApplyConstraints:
      return service.alter_table_constraints(alter_table_arg.alter_constraint_type_, schema_guard,
          *orig_table_schema, alter_table_schema, new_table_schema, ddl_operator, trans);
    case OnlineAlterStep::ApplyPartitionSchema:
      return apply_partition_schema();
    case OnlineAlterStep::UpdateAutoIncrement:
      return service.alter_table_auto_increment(*orig_table_schema, alter_table_schema, alter_table_arg,
          schema_guard, new_table_schema, ddl_operator, trans);
    case OnlineAlterStep::StoreSchema: {
      const auto operation = online_schema_operation(command.partition);
      return command.flag
          ? service.update_tables_attribute(new_table_schemas, ddl_operator, trans, operation, alter_table_arg.ddl_stmt_str_)
          : ddl_operator.update_table_attribute(new_table_schema, trans, operation, &alter_table_arg.ddl_stmt_str_);
    }
    case OnlineAlterStep::ReplaceMockForeignKeyParent:
      return replace_mock_parent();
    case OnlineAlterStep::StoreMockForeignKeyParents:
      return ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array);
    case OnlineAlterStep::PreparePartitionTablets:
      return prepare_partition_tablets();
    case OnlineAlterStep::DropPartitionTablets:
      return drop_partition_tablets();
    case OnlineAlterStep::CreatePartitionTablets:
      return create_partition_tablets(command.flag);
    case OnlineAlterStep::CleanupInstantDrop:
      return cleanup_instant_drop();
    default: return OB_ERR_UNEXPECTED;
  }
}

int OnlineAlterTransaction::apply_partition_schema()
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  if (OB_FAIL(service.update_global_index(alter_table_arg,
                                         *orig_table_schema,
                                         ddl_operator,
                                         trans,
                                         data_format_version,
                                         res,
                                         ddl_tasks))) {
  } else if (OB_FAIL(service.generate_tables_array(alter_table_arg,
                                           orig_table_schemas,
                                           new_table_schemas,
                                           inc_table_schemas,
                                           del_table_schemas,
                                           *orig_table_schema,
                                           new_table_schema,
                                           alter_table_schema,
                                           schema_guard,
                                           allocator))) {
  } else if (OB_FAIL(service.alter_tables_partitions(alter_table_arg,
                                             orig_table_schemas,
                                             new_table_schemas,
                                             inc_table_schemas,
                                             del_table_schemas,
                                             ddl_operator,
                                             schema_guard,
                                             trans))) {
  } else if (orig_table_schemas.count() != new_table_schemas.count()
             || inc_table_schemas.count() != orig_table_schemas.count()
             || del_table_schemas.count() != orig_table_schemas.count()
             || inc_table_schemas.count() <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else if (alter_table_arg.task_id_ > 0 && OB_FAIL(rootserver::ObDDLRetryTask::update_task_status_wait_child_task_finish(trans, alter_table_arg.task_id_))) {
  }
  return ret;
}

int OnlineAlterTransaction::replace_mock_parent()
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  const ObMockFKParentTableSchema *ori_mock_fk_parent_table_ptr = NULL;
  if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_name(new_table_schema.get_database_id(),
      new_table_schema.get_table_name_str(),
      ori_mock_fk_parent_table_ptr))) {
  } else if (OB_NOT_NULL(ori_mock_fk_parent_table_ptr)) {
    ObArray<ObAuxTableMetaInfo> simple_index_infos;
    ObArray<const share::schema::ObTableSchema*> unique_index_schemas;
    if (OB_FAIL(orig_table_schema->get_simple_index_infos(simple_index_infos))) {
    } else {
      const ObTableSchema *index_schema = NULL;
      for (int64_t j = 0; OB_SUCC(ret) && j < simple_index_infos.count(); ++j) {
        if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(j).table_id_, index_schema))) {
        } else if (OB_ISNULL(index_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (index_schema->is_unique_index() && OB_FAIL(unique_index_schemas.push_back(index_schema))) {
        }
      }
      if (OB_SUCC(ret)) {
        // alter table rename to mock fk parent table name with other actions is not supported
        // so we can use orig_table_schema to check and gen mock_fk_parent_table_for_replacing
        if (OB_FAIL(service.gen_mock_fk_parent_table_for_replacing_mock_fk_parent_table(
            schema_guard, ori_mock_fk_parent_table_ptr->get_mock_fk_parent_table_id(),
            *orig_table_schema, unique_index_schemas, mock_fk_parent_table_schema))) {
        } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(mock_fk_parent_table_schema))) {
        }
      }
    }
  }
  return ret;
}

int OnlineAlterTransaction::prepare_partition_tablets()
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  const bool need_create_empty_major_sstable = true;
  for (int i = 0; i < inc_table_schemas.count() && OB_SUCC(ret); i++) {
    const ObTableSchema *tmp_table_schema = inc_table_schemas.at(i);
    if (OB_ISNULL(tmp_table_schema) || OB_ISNULL(new_table_schemas.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (FALSE_IT(inc_table_schemas.at(i)->set_schema_version(new_table_schemas.at(i)->get_schema_version()))) {
    } else if (OB_FAIL(inc_table_schema_ptrs.push_back(tmp_table_schema))
      || OB_FAIL(need_create_empty_majors.push_back(need_create_empty_major_sstable))) {
    }
  }
  for (int i = 0; i < del_table_schemas.count() && OB_SUCC(ret); i++) {
    const ObTableSchema *tmp_table_schema = del_table_schemas.at(i);
    if (OB_ISNULL(tmp_table_schema) || OB_ISNULL(new_table_schemas.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (FALSE_IT(del_table_schemas.at(i)->set_schema_version(new_table_schemas.at(i)->get_schema_version()))) {
    } else if (OB_FAIL(del_table_schema_ptrs.push_back(tmp_table_schema))) {
    }
  }
  return ret;
}

int OnlineAlterTransaction::drop_partition_tablets()
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  int64_t new_schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(service.get_schema_service().gen_new_schema_version(new_schema_version))) {
  } else {
    ObTabletDrop tablet_drop(trans, new_schema_version);
    if (OB_FAIL(tablet_drop.init())) {
    } else if (OB_FAIL(tablet_drop.add_drop_tablets_of_table_arg(del_table_schema_ptrs))) {
    } else if (OB_FAIL(tablet_drop.execute())) {
    }
  }
  return ret;
}

int OnlineAlterTransaction::create_partition_tablets(bool need_check_tablet_cnt)
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  SCN frozen_scn;
  if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
  } else {
    ObTableCreator table_creator(frozen_scn,
                                 trans);
    const ObTableSchema *tmp_table_schema = inc_table_schema_ptrs.at(0);
    if (OB_ISNULL(tmp_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(table_creator.init(need_check_tablet_cnt))) {
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(table_creator.add_create_tablets_of_tables_arg(
            inc_table_schema_ptrs,
            data_format_version,
            need_create_empty_majors/*need_create_empty_majors*/))) {
    } else if (OB_FAIL(table_creator.execute())) {
    }
  }
  return ret;
}

int OnlineAlterTransaction::cleanup_instant_drop()
{
  using namespace rootserver;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  ObArray<uint64_t> drop_cols_id_arr;
  if (OB_FAIL(service.get_all_dropped_column_ids(alter_table_arg, *orig_table_schema, drop_cols_id_arr))) {
  } else if (OB_FAIL(service.drop_lob_caused_by_drop_column_online_if_need(alter_table_arg, *orig_table_schema,
      new_table_schema, alter_table_arg.allocator_, trans, ddl_tasks, res))) {
  } else if (OB_FAIL(service.drop_index_caused_by_drop_column_online(schema_guard, *orig_table_schema, drop_cols_id_arr,
      alter_table_arg.allocator_, ddl_operator, trans, ddl_tasks))) {
  }
  return ret;
}

int OnlineAlterTransaction::submit_index_build(size_t slot, bool use_snapshot)
{
  int ret = OB_SUCCESS;
  rootserver::ObIndexBuilder index_builder(service);
  auto &index = *static_cast<ObCreateIndexArg *>(alter_table_arg.index_arg_list_.at(slot));
  auto &index_schema = index.index_schema_;
  rootserver::ObDDLTaskRecord task_record;
  if (OB_FAIL(index_builder.submit_build_index_task(trans, index, orig_table_schema,
      &task_inc_tablets, &task_del_tablets, &index_schema, alter_table_arg.parallelism_, data_format_version,
      alter_table_arg.allocator_, task_record, use_snapshot ? new_fetched_snapshot : 0))) {
  } else if (OB_FAIL(ddl_tasks.push_back(task_record))) {
  } else {
    res.task_id_ = task_record.task_id_;
    res.ddl_need_retry_at_executor_ = task_record.ddl_need_retry_at_executor_;
    ObDDLRes ddl_res;
    ddl_res.schema_id_ = index_schema.get_schema_version();
    ddl_res.task_id_ = task_record.task_id_;
    ObAlterTableResArg arg(schema::TABLE_SCHEMA, index_schema.get_table_id(), index_schema.get_schema_version());
    if (OB_FAIL(res.res_arg_array_.push_back(arg))) {
    } else if (OB_FAIL(res.ddl_res_array_.push_back(ddl_res))) {
    }
  }
  return ret;
}

int OnlineAlterTransaction::submit_index_drop(size_t slot)
{
  // Explicit DROP INDEX is submitted during index application.
  auto *drop = static_cast<ObDropIndexArg *>(alter_table_arg.index_arg_list_.at(slot));
  return service.drop_index_to_scheduler_(trans, schema_guard, alter_table_arg.allocator_, *orig_table_schema,
      &task_inc_tablets, &task_del_tablets, drop, ddl_operator, res, ddl_tasks);
}

int OnlineAlterTransaction::prepare_validation_parent(uint64_t id)
{
  int ret = OB_SUCCESS;
  auto &based = const_alter_table_arg.based_schema_object_infos_;
  based.reset();
  if (OB_FAIL(schema_guard.get_table_schema(id, validation_parent))) {
  } else if (validation_parent == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(based.push_back(ObBasedSchemaObjectInfo(validation_parent->get_table_id(),
      schema::TABLE_SCHEMA, validation_parent->get_schema_version())))) {
  }
  return ret;
}

int OnlineAlterTransaction::create_validation_task(OnlineValidationKind kind, uint64_t id)
{
  ObDDLType type = DDL_INVALID;
  switch (kind) {
    case OnlineValidationKind::Check: type = DDL_CHECK_CONSTRAINT; break;
    case OnlineValidationKind::NotNull: type = DDL_ADD_NOT_NULL_COLUMN; break;
    case OnlineValidationKind::ForeignKey: type = DDL_FOREIGN_KEY_CONSTRAINT; break;
    default: return OB_ERR_UNEXPECTED;
  }
  if (kind != OnlineValidationKind::ForeignKey) {
    ddl_type = type;
  }
  rootserver::ObCreateDDLTaskParam param(type, &new_table_schema, nullptr, static_cast<int64_t>(id),
      new_table_schema.get_schema_version(), 0 /* parallelism */, &alter_table_arg.allocator_, &const_alter_table_arg);
  return rootserver::ObSysDDLSchedulerUtil::create_ddl_task(param, trans, validation_task.emplace());
}

int OnlineAlterTransaction::apply_validation_step(OnlineValidationStep step)
{
  switch (step) {
    case OnlineValidationStep::BindLockOwner:
      return validation_owner.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE, validation_task->task_id_);
    case OnlineValidationStep::LockParent:
      return ObDDLLock::lock_for_common_ddl(*validation_parent, validation_owner, trans);
    case OnlineValidationStep::LockChild:
      return ObDDLLock::lock_for_common_ddl(new_table_schema, validation_owner, trans);
    case OnlineValidationStep::RecordTask: {
      const int ret = ddl_tasks.push_back(*validation_task);
      if (ret == OB_SUCCESS) {
        res.task_id_ = validation_task->task_id_;
      }
      return ret;
    }
    default: return OB_ERR_UNEXPECTED;
  }
}

} // namespace sql::command

namespace rootserver
{

#define GRANT_SYS_ROLE_NUM 2       /* len of role array is 2 */
#define GRANT_ROLE_MIN_ROLE_NUM 3  /* min len of role array is 3 */

ObDDLService::ObDDLService()
  : inited_(false),
    sql_proxy_(NULL),
    schema_service_(NULL),
    snapshot_mgr_(NULL)
{
}

int ObDDLService::init(common::ObMySQLProxy &sql_proxy,
                       share::schema::ObMultiVersionSchemaService &schema_service,
                       ObSnapshotInfoManager &snapshot_mgr,
                       ObRuntimeDDLService &runtime_ddl_service)
{
  int ret = OB_SUCCESS;
  if (inited_) {
    ret = OB_INIT_TWICE;
  } else {
    sql_proxy_ = &sql_proxy;
    schema_service_ = &schema_service;
    snapshot_mgr_ = &snapshot_mgr;
    runtime_ddl_service_ = &runtime_ddl_service;
    inited_ = true;
  }
  return ret;
}

int ObDDLService::get_runtime_schema_guard_with_version_in_inner_table(ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = GCTX.schema_service_->get_runtime_schema_guard_with_version_in_inner_table(schema_guard);
  }
  return ret;
}

int ObDDLService::create_user_tables(
    const bool if_not_exist,
    const ObString &ddl_stmt_str,
    const ObErrorInfo &error_info,
    ObIArray<ObTableSchema> &table_schemas,
    const uint64_t last_replay_log_id,
    const ObIArray<ObDependencyInfo> *dep_infos,
    ObIArray<ObMockFKParentTableSchema> &mock_fk_parent_table_schema_array,
    int64_t &ddl_task_id)
{
  int ret = OB_SUCCESS;
  ddl_task_id = 0;
  RS_TRACE(create_user_tables_begin);
  if (OB_FAIL(check_inner_stat())) {
  } else if (table_schemas.count() < 1) {
    ret = OB_ERR_UNEXPECTED;
  }

  if (OB_FAIL(ret)) {
    //do nothing
  } else if (OB_FAIL(create_tables_in_trans(if_not_exist, ddl_stmt_str, error_info, table_schemas,
                                            last_replay_log_id, dep_infos, mock_fk_parent_table_schema_array,
                                            ddl_task_id))) {
  }
  RS_TRACE_EXT(create_user_tables_end, OB_ID(ret), ret);
  return ret;
}

int ObDDLService::create_inner_expr_index(ObMySQLTransaction &trans,
                                          const ObTableSchema &orig_table_schema,
                                          const uint64_t data_format_version,
                                          const obcall::ObCreateIndexArg &arg,
                                          const bool is_table_empty,
                                          ObTableSchema &new_table_schema,
                                          ObIArray<ObColumnSchemaV2*> &new_columns,
                                          ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_FAIL(check_table_exist(index_schema))) {
    if (OB_ERR_TABLE_EXIST != ret) {
    }
  } else {
    ObSchemaService *schema_service = schema_service_->get_schema_service();
    uint64_t new_table_id = index_schema.get_table_id();
    if (OB_UNLIKELY(NULL == schema_service)) {
      ret = OB_ERR_SYS;
    } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
    } else {
      index_schema.set_table_id(new_table_id);
    }
  }
  if (OB_SUCC(ret)) {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    bool is_add_hybrid_embedded_vec_column = false;
    const bool has_lob_in_origin_table = new_table_schema.has_lob_aux_table();
    bool is_add_lob = false;
    for (int64_t i = 0; OB_SUCC(ret) && i < new_columns.count(); ++i) {
      ObColumnSchemaV2 *new_column_schema = new_columns.at(i);
      if (OB_ISNULL(new_column_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ddl_operator.insert_single_column(
              trans, new_table_schema, *new_column_schema))) {
      } else if (new_column_schema->is_hybrid_embedded_vec_column()) {
        is_add_hybrid_embedded_vec_column = true;
      }
    }
    if (OB_SUCC(ret)) {
      if (!has_lob_in_origin_table && is_add_hybrid_embedded_vec_column &&
          OB_FAIL(ObDDLService::create_aux_lob_table_if_need(new_table_schema, schema_guard, ddl_operator, trans,
                                               true/*need_sync_schema_version*/, is_add_lob, is_add_hybrid_embedded_vec_column))) {
      }
    }
    if (OB_SUCC(ret)) {
      // For create index on table with data, generate ddl_stmt_str when index enables
      // For create index on empty table, generate ddl_stmt_str now
      const ObString *ddl_stmt_str = is_table_empty ? & arg.ddl_stmt_str_ : nullptr;
      if (OB_FAIL(ddl_operator.alter_table_options(schema_guard,
                                                   new_table_schema,
                                                   orig_table_schema,
                                                   false,
                                                   trans))) {
      } else if (OB_FAIL(ddl_operator.create_table(
              index_schema, trans, ddl_stmt_str, true, false))) {
      }
    }

		if (OB_SUCC(ret)) {
      int64_t last_schema_version = OB_INVALID_VERSION;
      if (OB_FAIL(get_last_schema_version(last_schema_version))) {
      } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(trans, index_schema.get_table_id(), last_schema_version))) {
      }
      if (OB_SUCC(ret) && index_schema.has_tablet()
          && OB_FAIL(create_index_tablet(index_schema, trans, schema_guard,
                                         true/*need_check_tablet_cnt*/, data_format_version, is_table_empty))) {
      }
    }
  }
  return ret;
}

int ObDDLService::create_global_index(
    ObMySQLTransaction &trans,
    const obcall::ObCreateIndexArg &arg,
    const share::schema::ObTableSchema &table_schema,
    const uint64_t data_format_version,
    const bool is_table_empty,
    share::schema::ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(sql::command::validate_heap_index_partition_coverage(table_schema, index_schema))) {
  } else if (OB_FAIL(create_index_table(arg, data_format_version, is_table_empty, index_schema, trans))) {
  }
  return ret;
}

int ObDDLService::create_global_inner_expr_index(
    ObMySQLTransaction &trans,
    const share::schema::ObTableSchema &orig_table_schema,
    const uint64_t data_format_version,
    const obcall::ObCreateIndexArg &arg,
    const bool is_table_empty,
    share::schema::ObTableSchema &new_table_schema,
    common::ObIArray<share::schema::ObColumnSchemaV2*> &new_columns,
    share::schema::ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(create_inner_expr_index(trans, orig_table_schema,
          data_format_version, arg, is_table_empty, new_table_schema, new_columns, index_schema))) {
  }
  return ret;
}

// create_index_table is used by create index
int ObDDLService::create_index_table(
  const obcall::ObCreateIndexArg &arg,
  const uint64_t data_format_version,
  const bool is_table_empty,
  ObTableSchema &table_schema,
  ObMySQLTransaction &sql_trans)
{
  int ret = OB_SUCCESS;
  uint64_t new_table_id = table_schema.get_table_id(); // You can specify the data table id to build an index
  
  ObSchemaService *schema_service = NULL;
  const ObDatabaseSchema *database_schema = NULL;
  ObSchemaGetterGuard schema_guard;

  if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(check_table_exist(table_schema))) {
    if (OB_ERR_TABLE_EXIST != ret) {
    }
  } else {
    schema_service = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_SYS;
      LOG_ERROR("schema_service must not null");
    } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
    } else {
      table_schema.set_table_id(new_table_id);
      if (OB_FAIL(schema_guard.get_database_schema( table_schema.get_database_id(), database_schema))) {
      } else if (OB_ISNULL(database_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!arg.is_inner_ && database_schema->is_in_recyclebin()) {
        ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
      } else {} // no more to do
    }
    if (OB_SUCC(ret)) {
      // For create index operation, generate ddl_stmt_str when index enables, but
      // for alter table add index operation or create index on empty table, keep generating ddl_stmt_str same as 3.x while generating index schema.
      const ObString *ddl_stmt_str = is_table_empty ? &arg.ddl_stmt_str_ : nullptr;
      if (OB_FAIL(create_index_table_in_trans(table_schema,
ddl_stmt_str, &sql_trans, schema_guard, true/*need_check_tablet_cnt*/, data_format_version, is_table_empty))) {
      }
    }
  }

  return ret;
}

int ObDDLService::check_create_with_db_id(ObDatabaseSchema &schema)
{
  int ret = OB_SUCCESS;
  const uint64_t db_id = schema.get_database_id();
  if (OB_INVALID_ID != db_id) {
    const bool enable_sys_table_ddl = ::oceanbase::config::enable_sys_table_ddl();
    char err_msg[number::ObNumber::MAX_PRINTABLE_SIZE];
    if (!enable_sys_table_ddl) { //Only when the configuration item switch is turned on can the internal table be created
      ret = OB_OP_NOT_ALLOW;
      (void)snprintf(err_msg, sizeof(err_msg),
               "%s", "create database with database_id");
    } else if (!is_inner_db(db_id)) {
      ret = OB_OP_NOT_ALLOW;
      (void)snprintf(err_msg, sizeof(err_msg),
               "%s %" PRIu64 "", "create inner db with invalid database_id: ", db_id);
    } else {
      schema.set_database_id(db_id);
    }
    if (OB_FAIL(ret)) {
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, err_msg);
    }
  }
  return ret;
}

static sql::command::IdentifierPlan identifier_plan(
    const ObPartitionSchema &schema, const ObTableSchema *table, bool children_only)
{
  using Level = sql::command::IdentifierPartitionLevel;
  auto level = Level::Invalid;
  switch (schema.get_part_level()) {
    case PARTITION_LEVEL_ZERO: level = Level::Table; break;
    case PARTITION_LEVEL_ONE: level = Level::Partition; break;
    case PARTITION_LEVEL_TWO: level = Level::Subpartition; break;
    default: break;
  }
  const sql::command::IdentifierFacts facts{
      level,
      is_inner_table(schema.get_table_id()),
      is_sys_table(schema.get_table_id()),
      table != nullptr && (table->is_vir_table() || table->is_view_table()),
      schema.get_partition_num(),
      schema.get_first_part_num(),
  };
  return sql::command::plan_partition_identifiers({schema}, facts, table == nullptr, children_only);
}

static int identifier_plan_error(sql::command::IdentifierStatus status)
{
  using Status = sql::command::IdentifierStatus;
  switch (status) {
    case Status::Valid: return OB_SUCCESS;
    case Status::InvalidLayout: return OB_ERR_UNEXPECTED;
    case Status::InvalidCount: return OB_INVALID_ARGUMENT;
  }
  return OB_ERR_UNEXPECTED;
}

static int apply_identifier_plan(ObPartitionSchema &schema, ObTableSchema *table,
                                 ObIDGenerator *ids, sql::command::IdentifierRoute route)
{
  const bool objects = table == nullptr;
  sql::command::PartitionIdentifierWriter writer{schema, table, ids, objects};
  const auto result = sql::command::apply_partition_identifiers(
      writer, route, objects, schema.get_partition_num(), schema.get_part_array() != nullptr);
  return result.code != OB_SUCCESS ? result.code : identifier_plan_error(result.status);
}

int ObDDLService::generate_object_id_for_partition_schemas(
    ObIArray<ObTableSchema> &partition_schemas)
{
  int ret = OB_SUCCESS;
  const bool gen_subpart_only = false;
  int64_t total_object_cnt = 0;

  for (int64_t i = 0; OB_SUCC(ret) && i < partition_schemas.count(); i++) {
    const ObTableSchema &partition_schema = partition_schemas.at(i);
    const auto plan = identifier_plan(partition_schema, nullptr, gen_subpart_only);
    if (OB_FAIL(identifier_plan_error(plan.status))) {
    } else {
      total_object_cnt += plan.count;
    }
  } // end for

  if (OB_SUCC(ret) && total_object_cnt > 0) {
    ObIDGenerator id_generator;
    ObObjectID max_object_id = OB_INVALID_ID;
    ObObjectID min_object_id = OB_INVALID_ID;
    
    if (OB_ISNULL(schema_service_) || OB_ISNULL(schema_service_->get_schema_service())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_service_->get_schema_service()
                       ->fetch_new_partition_ids(total_object_cnt, max_object_id))) {
    } else if (OB_UNLIKELY(0 >= (min_object_id = max_object_id - total_object_cnt + 1))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(id_generator.init(1/*step*/, min_object_id, max_object_id))) {
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < partition_schemas.count(); i++) {
      ObTableSchema &partition_schema = partition_schemas.at(i);
      if (OB_FAIL(generate_object_id_for_partition_schema(partition_schema, gen_subpart_only, &id_generator))) {
      }
    } // end for
  }
  return ret;
}

int ObDDLService::get_lock_argument_for_rename_(
    const uint32_t session_id,
    const int64_t session_create_ts,
    const ObTableLockPriority lock_priority,
    int64_t &timeout_us,
    ObTableLockOwnerID &owner_id)
{
  int ret = OB_SUCCESS;

  timeout_us = 0;
  owner_id.set_default();  // if lock_priority is disabled, just use default owner_id
  if (lock_priority != ObTableLockPriority::NORMAL) {
    timeout_us = (THIS_WORKER.is_timeout_ts_valid() ?
                  THIS_WORKER.get_timeout_remain() : config::rpc_timeout());
    // allow rename if the lock is hold by the same session.
    if (OB_FAIL(owner_id.convert_from_session_id(session_id,
          session_create_ts))) {
    }
  }
  return ret;
}

int ObDDLService::generate_object_id_for_partition_schema(
    ObPartitionSchema &partition_schema,
    const bool gen_subpart_only,
    ObIDGenerator *batch_id_generator)
{
  int ret = OB_SUCCESS;
  const auto plan = identifier_plan(partition_schema, nullptr, gen_subpart_only);
  if (OB_FAIL(identifier_plan_error(plan.status))) {
  } else if (plan.count == 0) {
  } else if (OB_ISNULL(partition_schema.get_part_array())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObIDGenerator temporary;
    if (batch_id_generator == nullptr) {
      ObObjectID max_object_id = OB_INVALID_ID;
      ObObjectID min_object_id = OB_INVALID_ID;
      if (OB_ISNULL(schema_service_) || OB_ISNULL(schema_service_->get_schema_service())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(schema_service_->get_schema_service()->fetch_new_partition_ids(plan.count, max_object_id))) {
      } else if (OB_UNLIKELY(0 >= (min_object_id = max_object_id - plan.count + 1))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(temporary.init(1, min_object_id, max_object_id))) {
      }
    }
    if (OB_SUCC(ret)) {
      ret = apply_identifier_plan(partition_schema, nullptr,
          batch_id_generator == nullptr ? &temporary : batch_id_generator, plan.route);
    }
  }
  return ret;
}

int ObDDLService::generate_tables_tablet_id(ObIArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  int64_t total_tablet_cnt = 0;
  ObIDGenerator tablet_id_generator;

  if (OB_ISNULL(schema_service_) || OB_ISNULL(schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
    const ObTableSchema &table_schema = table_schemas.at(i);
    const auto plan = identifier_plan(table_schema, &table_schema, false);
    if (OB_FAIL(identifier_plan_error(plan.status))) {
    } else {
      total_tablet_cnt += plan.count;
    }
  }

  if (OB_SUCC(ret) && total_tablet_cnt > 0) {
    uint64_t min_tablet_id = OB_INVALID_ID;
    uint64_t max_tablet_id = OB_INVALID_ID;
    if (OB_FAIL(schema_service_->get_schema_service()->fetch_new_tablet_ids(total_tablet_cnt, min_tablet_id))) {
    } else if (FALSE_IT(max_tablet_id = min_tablet_id + total_tablet_cnt - 1)) {
    } else if (OB_FAIL(tablet_id_generator.init(1/*step*/, min_tablet_id, max_tablet_id))) {
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
    ObTableSchema &table_schema = table_schemas.at(i);
    if (OB_FAIL(generate_tablet_id(table_schema, &tablet_id_generator))) {
    }
  }
  return ret;
}

int ObDDLService::generate_tablet_id(
    ObTableSchema &table_schema,
    ObIDGenerator *batch_id_generator)
{
  int ret = OB_SUCCESS;
  const auto plan = identifier_plan(table_schema, &table_schema, false);
  if (OB_FAIL(identifier_plan_error(plan.status))) {
  } else if (plan.count == 0) {
    ret = apply_identifier_plan(table_schema, &table_schema, nullptr, plan.route);
  } else {
    ObIDGenerator temporary;
    if (batch_id_generator == nullptr) {
      uint64_t min_tablet_id = OB_INVALID_ID;
      if (OB_ISNULL(schema_service_) || OB_ISNULL(schema_service_->get_schema_service())) {
        ret = OB_ERR_UNEXPECTED;
        LOG_ERROR("schema service is null", KR(ret), KP_(schema_service));
      } else if (OB_FAIL(schema_service_->get_schema_service()->fetch_new_tablet_ids(plan.count, min_tablet_id))) {
      } else if (OB_FAIL(temporary.init(1, min_tablet_id, min_tablet_id + plan.count - 1))) {
      }
    }
    if (OB_SUCC(ret)) {
      ret = apply_identifier_plan(table_schema, &table_schema,
          batch_id_generator == nullptr ? &temporary : batch_id_generator, plan.route);
    }
  }
  return ret;
}

// For create table
// 1. Add missing partition/subpartition schema.
// 2. Recalculate part_idx/subpart_idx.
int ObDDLService::try_format_partition_schema(ObPartitionSchema &partition_schema)
{
  return partition_schema.format_partition_layout();
}

int ObDDLService::get_uk_cst_id_for_self_ref(const ObIArray<ObTableSchema> &table_schemas,
                                             const ObCreateForeignKeyArg &foreign_key_arg,
                                             ObForeignKeyInfo &foreign_key_info)
{
  int ret = OB_SUCCESS;

  bool is_match = false;
  for (int64_t i = 1; OB_SUCC(ret) && !is_match && i < table_schemas.count(); ++i) {
    const ObTableSchema &index_table_schema = table_schemas.at(i);
    if (index_table_schema.get_data_table_id() != table_schemas.at(0).get_table_id()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (index_table_schema.is_unique_index()) {
      const ObColumnSchemaV2 *index_col = NULL;
      const ObIndexInfo &index_info = index_table_schema.get_index_info();
      ObSEArray<ObString, 8> uk_columns;
      for (int64_t j = 0; OB_SUCC(ret) && j < index_info.get_size(); ++j) {
        if (OB_ISNULL(index_col = index_table_schema.get_column_schema(index_info.get_column(j)->column_id_))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (index_col->is_hidden() || index_col->is_shadow_column()) { // do nothing
        } else if (OB_FAIL(uk_columns.push_back(index_col->get_column_name()))) {
        } else {} // do nothing
      }
      if (OB_SUCC(ret)) {
        const ObIArray<ObString> &parent_columns = foreign_key_arg.parent_columns_;
        if (OB_FAIL(sql::ObResolverUtils::check_match_columns(parent_columns, uk_columns, is_match))) {
        } else if (is_match) {
          foreign_key_info.fk_ref_type_ = foreign_key_arg.fk_ref_type_;
          foreign_key_info.ref_cst_id_ = index_table_schema.get_table_id();
        }
      }
    }
  }

  return ret;
}


int ObDDLService::get_index_cst_id_for_self_ref(const ObIArray<ObTableSchema> &table_schemas,
                                             const ObCreateForeignKeyArg &foreign_key_arg,
                                             ObForeignKeyInfo &foreign_key_info)
{
  int ret = OB_SUCCESS;

  bool is_match = false;

  /* 1.Check the prefix of self-referencing primary key */
  if (table_schemas.count() < 1) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!table_schemas.at(0).is_user_table()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObTableSchema& parent_table_schema = table_schemas.at(0);
    const ObRowkeyInfo &rowkey_info = parent_table_schema.get_rowkey_info();
    common::ObSEArray<ObString, 8> pk_columns;
    for (int64_t i = 0; OB_SUCC(ret) && i < rowkey_info.get_size(); ++i) {
      uint64_t column_id = 0;
      const ObColumnSchemaV2 *col_schema = NULL;
      if (OB_FAIL(rowkey_info.get_column_id(i, column_id))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (NULL == (col_schema = parent_table_schema.get_column_schema(column_id))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col_schema->is_hidden() || col_schema->is_shadow_column()) {
        // do nothing
      } else if(OB_FAIL(pk_columns.push_back(col_schema->get_column_name()))) {
      } else { } // do nothing
    }
    if (OB_SUCC(ret)) {
      const ObIArray<ObString> &parent_columns = foreign_key_arg.parent_columns_;
      if (OB_FAIL(sql::ObResolverUtils::check_partial_match_columns(parent_columns, pk_columns, is_match))) {
      } else if (is_match) {
        foreign_key_info.fk_ref_type_ = foreign_key_arg.fk_ref_type_;
        foreign_key_info.ref_cst_id_ = parent_table_schema.get_table_id();
      }
    }
  }

  /* 2.Check the prefix of the self-referencing unique key */
  for (int64_t i = 1; OB_SUCC(ret) && !is_match && i < table_schemas.count(); ++i) {
    const ObTableSchema &index_table_schema = table_schemas.at(i);
    const ObColumnSchemaV2 *index_col = NULL;
    const ObIndexInfo &index_info = index_table_schema.get_index_info();
    ObSEArray<ObString, 8> index_columns;
    if (index_table_schema.get_data_table_id() != table_schemas.at(0).get_table_id()) {
      ret = OB_INVALID_ARGUMENT;
    }
    for (int64_t j = 0; OB_SUCC(ret) && j < index_info.get_size(); ++j) {
      if (OB_ISNULL(index_info.get_column(j))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(index_col = index_table_schema.get_column_schema(index_info.get_column(j)->column_id_))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (index_col->is_hidden() || index_col->is_shadow_column()) { // do nothing
      } else if (OB_FAIL(index_columns.push_back(index_col->get_column_name()))) {
      } else {} // do nothing
    }
    if (OB_SUCC(ret)) {
      const ObIArray<ObString> &parent_columns = foreign_key_arg.parent_columns_;
      if (OB_FAIL(sql::ObResolverUtils::check_partial_match_columns(parent_columns, index_columns, is_match))) {
      } else if (is_match) {
        foreign_key_info.fk_ref_type_ = foreign_key_arg.fk_ref_type_;
        foreign_key_info.ref_cst_id_ = index_table_schema.get_table_id();
      }
    }
  }

  return ret;
}

// Check constraints and foreign key constraints are in separate namespaces.
// Check constraint names against check constraints and foreign key names against foreign keys.
int ObDDLService::check_constraint_name_is_exist(share::schema::ObSchemaGetterGuard &schema_guard,
                                                 const share::schema::ObTableSchema &table_schema,
                                                 const common::ObString &constraint_name,
                                                 const bool is_foreign_key, // this param is only effective in mysql mode
                                                 bool &is_constraint_name_exist)
{
  int ret = OB_SUCCESS;
  uint64_t constraint_id = OB_INVALID_ID;

  is_constraint_name_exist = false;

  {
    // check if fk name is exist
    if (is_foreign_key) {
      if (OB_FAIL(schema_guard.get_foreign_key_id(table_schema.get_database_id(),
                                                  constraint_name,
                                                  constraint_id))) {
      } else if (OB_INVALID_ID != constraint_id) {
        is_constraint_name_exist = true;
      }
    }
    // check if cst name is exist
    if (OB_SUCC(ret) && !is_constraint_name_exist && (!is_foreign_key)) {
      if (table_schema.is_mysql_tmp_table()) {
        // tmp table in mysql mode, do nothing
      } else if (OB_FAIL(schema_guard.get_constraint_id(table_schema.get_database_id(),
                                                        constraint_name,
                                                        constraint_id))) {
      } else if (OB_INVALID_ID != constraint_id) {
        is_constraint_name_exist = true;
      }
    }
  }

  return ret;
}

int ObDDLService::deal_with_cst_for_alter_table(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObTableSchema *orig_table_schema,
    obcall::ObAlterTableArg &alter_table_arg,
    ObMockFKParentTableSchema &mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  const ObTableSchema *table_schema = NULL;

  if (OB_ISNULL(orig_table_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_table_schema(
             alter_table_schema.get_origin_database_name(),
             alter_table_schema.get_origin_table_name(),
             false,
             table_schema))) {
  }
  // check check constraint info
  if (OB_FAIL(ret)) {
  } else if (alter_table_arg.alter_constraint_type_ == obcall::ObAlterTableArg::ADD_CONSTRAINT) {
    ObTableSchema::const_constraint_iterator iter = alter_table_schema.constraint_begin();
    for (; OB_SUCC(ret) && iter != alter_table_schema.constraint_end(); iter++) {
      if (OB_ISNULL(iter) || OB_ISNULL(*iter)) {
        ret = OB_ERR_UNEXPECTED;
      } else if ((*iter)->get_constraint_name_str().empty()) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        bool is_check_constraint_name_exist = true;
        if (OB_FAIL(check_constraint_name_is_exist(
                    schema_guard,
                    *table_schema,
                    (*iter)->get_constraint_name_str(),
                    false,
                    is_check_constraint_name_exist))) {
        } else if (is_check_constraint_name_exist) {
          ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
            LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, (*iter)->get_constraint_name_str().length(), (*iter)->get_constraint_name_str().ptr());
        }
      }
    }
  }

  // check foreign key info
  for (int64_t i = 0; OB_SUCC(ret) && i < alter_table_arg.foreign_key_arg_list_.count(); i++) {
    const ObCreateForeignKeyArg &foreign_key_arg = alter_table_arg.foreign_key_arg_list_.at(i);
    ObForeignKeyInfo foreign_key_info;
    // Check for duplicate foreign key constraint names
    if (foreign_key_arg.foreign_key_name_.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      bool is_foreign_key_name_exist = true;
      if (OB_FAIL(check_constraint_name_is_exist(schema_guard, *table_schema, foreign_key_arg.foreign_key_name_, true, is_foreign_key_name_exist))) {
      } else if (is_foreign_key_name_exist) {
        if (foreign_key_arg.is_modify_fk_state_) {
          // Check whether the constraint is a foreign key constraint
          uint64_t fk_constraint_id = OB_INVALID_ID;
          if (OB_FAIL(schema_guard.get_foreign_key_id(table_schema->get_database_id(),
                                                      foreign_key_arg.foreign_key_name_,
                                                      fk_constraint_id))) {
          } else if (OB_INVALID_ID != fk_constraint_id) {
            // There is a corresponding foreign key, do nothing
          } else {
            ret = OB_ERR_UNEXPECTED;
          }
        } else {
          ret = OB_ERR_DUP_KEY;
          LOG_USER_ERROR(OB_ERR_DUP_KEY, table_schema->get_table_name_str().length(),
                         table_schema->get_table_name_str().ptr());
        }
      }
    }
    // Check whether the foreign key constraint name is repeated end
    if (OB_SUCC(ret) && foreign_key_arg.is_modify_fk_state_) {
      bool is_found = false;
      const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema->get_foreign_key_infos();
      for (int64_t i = 0; !is_found && i < foreign_key_infos.count(); ++i) {
        if (0 == foreign_key_arg.foreign_key_name_.case_compare(foreign_key_infos.at(i).foreign_key_name_)) {
          is_found = true;
          foreign_key_info = foreign_key_infos.at(i);
          foreign_key_info.is_modify_fk_state_ = true;
          if (foreign_key_arg.is_modify_enable_flag_) {
            foreign_key_info.is_modify_enable_flag_ = true;
            foreign_key_info.enable_flag_ = foreign_key_arg.enable_flag_;
          }
          if (foreign_key_arg.is_modify_validate_flag_) {
            foreign_key_info.is_modify_validate_flag_ = true;
            foreign_key_info.validate_flag_ = foreign_key_arg.validate_flag_;
          }
          if (foreign_key_arg.is_modify_rely_flag_) {
            foreign_key_info.is_modify_rely_flag_ = true;
            foreign_key_info.rely_flag_ = foreign_key_arg.rely_flag_;
          }
        }
      }
      if (!is_found) {
        ret = OB_ERR_UNEXPECTED;
      }
      if (OB_SUCC(ret)) {
        if (foreign_key_info.child_table_id_ != foreign_key_info.parent_table_id_) {
          // If the reference table is itself, there is no need to update sync_versin_for_cascade_table
          if (OB_FAIL(alter_table_schema.add_depend_table_id(foreign_key_info.parent_table_id_))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(alter_table_schema.add_foreign_key_info(foreign_key_info))) {
        }
      }
    } else {
      const ObTableSchema *parent_schema = NULL;
      if (OB_SUCC(ret)) {
        // get parent table schema
        // Determine whether it is self-referential if ture, partition table schema is child table schema
        if (0 == foreign_key_arg.parent_table_.case_compare(alter_table_schema.get_origin_table_name())
              && 0 == foreign_key_arg.parent_database_.case_compare(alter_table_schema.get_origin_database_name())) {
          parent_schema = table_schema;
        } else if (OB_FAIL(schema_guard.get_table_schema(
                                                         foreign_key_arg.parent_database_,
                                                         foreign_key_arg.parent_table_,
                                                         false, parent_schema))) {
        }
      }
      if (OB_SUCC(ret)) {
        if (foreign_key_arg.is_parent_table_mock_) {
          if (OB_NOT_NULL(parent_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(gen_mock_fk_parent_table_for_create_fk(schema_guard, foreign_key_arg, NULL, foreign_key_info,
                             mock_fk_parent_table_schema))) {
          }
        } else if (OB_ISNULL(parent_schema)) {
          ret = OB_TABLE_NOT_EXIST;
        } else if (parent_schema->is_in_recyclebin()) {
          ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
        } else if (parent_schema->get_table_id() != table_schema->get_table_id()) {
          // If the reference table is itself, there is no need to update sync_versin_for_cascade_table
          if (OB_FAIL(alter_table_schema.add_depend_table_id(parent_schema->get_table_id()))) {
          }
        }
      }
      // get child column schema.
      if (OB_SUCC(ret)) {
        foreign_key_info.child_table_id_ = table_schema->get_table_id();
        foreign_key_info.parent_table_id_ = foreign_key_arg.is_parent_table_mock_ ? mock_fk_parent_table_schema.get_mock_fk_parent_table_id() : parent_schema->get_table_id();
        for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_arg.child_columns_.count(); j++) {
          const ObString &column_name = foreign_key_arg.child_columns_.at(j);
          const ObColumnSchemaV2 *column_schema = table_schema->get_column_schema(column_name);
          if (OB_ISNULL(column_schema)) {
            ret = OB_ERR_COLUMN_NOT_FOUND;
          } else if (OB_FAIL(foreign_key_info.child_column_ids_.push_back(column_schema->get_column_id()))) {
          }
        }
      }
      // get parent column schema.
      if (OB_SUCC(ret) && !foreign_key_arg.is_parent_table_mock_) {
        for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_arg.parent_columns_.count(); j++) {
          const ObString &column_name = foreign_key_arg.parent_columns_.at(j);
          const ObColumnSchemaV2 *column_schema = parent_schema->get_column_schema(column_name);
          if (OB_ISNULL(column_schema)) {
            ret = OB_ERR_COLUMN_NOT_FOUND;
          } else if (OB_FAIL(foreign_key_info.parent_column_ids_.push_back(column_schema->get_column_id()))) {
          }
        }
      }
      // get reference option and foreign key name.
      if (OB_SUCC(ret)) {
        foreign_key_info.update_action_ = foreign_key_arg.update_action_;
        foreign_key_info.delete_action_ = foreign_key_arg.delete_action_;
        foreign_key_info.foreign_key_name_ = foreign_key_arg.foreign_key_name_;
        foreign_key_info.enable_flag_ = foreign_key_arg.enable_flag_;
        foreign_key_info.validate_flag_ = foreign_key_arg.validate_flag_;
        foreign_key_info.rely_flag_ = foreign_key_arg.rely_flag_;
        foreign_key_info.fk_ref_type_ = foreign_key_arg.fk_ref_type_;
        foreign_key_info.ref_cst_id_ = foreign_key_arg.ref_cst_id_;
        foreign_key_info.is_parent_table_mock_ = foreign_key_arg.is_parent_table_mock_;
        foreign_key_info.name_generated_type_ = foreign_key_arg.name_generated_type_;
      }
      // add foreign key info.
      if (OB_SUCC(ret)) {
        ObSchemaService *schema_service = schema_service_->get_schema_service();
        if (OB_FAIL(schema_service->fetch_new_constraint_id(foreign_key_info.foreign_key_id_))) {
        } else if (OB_FAIL(alter_table_schema.add_foreign_key_info(foreign_key_info))) {
        }
      }
    }
  } // for


  return ret;
}

int ObDDLService::check_cst_name_dup_for_rename_table_mysql(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const share::schema::ObTableSchema *from_table_schema,
    const uint64_t to_database_id)
{
  int ret = OB_SUCCESS;

  if (from_table_schema->get_database_id() != to_database_id) {
    // check if constraint/foreign key name is exist when rename table to another database in mysql mode
    ObTableSchema tmp_schema;
    bool is_constraint_name_exist = true;
    tmp_schema.set_table_id(from_table_schema->get_table_id());
    
    tmp_schema.set_table_type(from_table_schema->get_table_type());
    tmp_schema.set_database_id(to_database_id);
    // for check constraint
    ObTableSchema::const_constraint_iterator iter = from_table_schema->constraint_begin();
    for (;OB_SUCC(ret) && iter != from_table_schema->constraint_end(); ++iter) {
      if (OB_FAIL(check_constraint_name_is_exist(schema_guard, tmp_schema, (*iter)->get_constraint_name_str(), false, is_constraint_name_exist))) {
      } else if (is_constraint_name_exist) {
        ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, (*iter)->get_constraint_name_str().length(), (*iter)->get_constraint_name_str().ptr());
      }
    }
    // for foreign key constraint
    if (OB_SUCC(ret)) {
      const common::ObIArray<ObForeignKeyInfo>& foreign_keys = from_table_schema->get_foreign_key_infos();
      for (int i = 0; OB_SUCC(ret) && i < foreign_keys.count(); ++i) {
        if (OB_FAIL(check_constraint_name_is_exist(
                    schema_guard, tmp_schema, foreign_keys.at(i).foreign_key_name_, true, is_constraint_name_exist))) {
        } else if (is_constraint_name_exist) {
          ret = OB_ERR_DUP_KEY;
          LOG_USER_ERROR(OB_ERR_DUP_KEY, foreign_keys.at(i).foreign_key_name_.length(), foreign_keys.at(i).foreign_key_name_.ptr());
        }
      }
    }
  }

  return ret;
}


int ObDDLService::check_table_exist(ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    bool is_table_name_exist = false;
    bool is_table_id_exist = false;
    const int64_t table_schema_version = OB_INVALID_VERSION; // get the latest local schema_guard
    if (OB_FAIL(schema_service_->check_table_exist(
                table_schema.get_database_id(),
                table_schema.get_table_name_str(),
                table_schema.is_index_table(),
                table_schema_version,
                is_table_name_exist))) {
    } else if (OB_INVALID_ID != table_schema.get_table_id()
               && OB_FAIL(schema_service_->check_table_exist(
                          table_schema.get_table_id(),
                          table_schema_version,
                          is_table_id_exist))) {
    } else if (is_table_name_exist || is_table_id_exist) {
      ret = OB_ERR_TABLE_EXIST;
    }
  }
  return ret;
}

int ObDDLService::check_inner_stat() const
{
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(schema_service_) || OB_ISNULL(sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(runtime_ddl_service_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLService::print_view_expanded_definition(
    const ObTableSchema &table_schema,
    ObString &ddl_stmt_str,
    common::ObIAllocator &allocator,
    ObSchemaGetterGuard &schema_guard,
    bool if_not_exist)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_VARCHAR_LENGTH;
  int64_t pos = 0;

  const ObDatabaseSchema *database_schema = NULL;
  
  const int64_t database_id = table_schema.get_database_id();

  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(schema_guard.get_database_schema( database_id, database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
        "CREATE%s VIEW `%s`.`%s` AS %.*s",
        if_not_exist ? " OR REPLACE" : "",
        database_schema->get_database_name(),
        table_schema.get_table_name(),
        table_schema.get_view_schema().get_view_definition_str().length(),
        table_schema.get_view_schema().get_view_definition_str().ptr()))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, ";"))) {
  } else {
   ddl_stmt_str.assign_ptr(buf, static_cast<int32_t>(pos));
  }
  return ret;
}

int ObDDLService::get_obj_privs_ora(const uint64_t obj_id,
                                    const uint64_t obj_type,
                                    ObSchemaGetterGuard &schema_guard,
                                    ObIArray<ObObjPriv> &obj_privs) {
  int ret = OB_SUCCESS;
  ObArray<const ObObjPriv*> obj_privs_pointer;
  if (OB_FAIL(schema_guard.get_obj_priv_with_obj_id(obj_id,
                                                    obj_type,
                                                    obj_privs_pointer,
                                                    true))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < obj_privs_pointer.count(); ++i) {
      if (OB_ISNULL(obj_privs_pointer.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if(OB_FAIL(obj_privs.push_back(*(obj_privs_pointer.at(i))))) {
      }
    }
  }

  return ret;
}

int ObDDLService::create_tablets_in_trans_(ObIArray<ObTableSchema> &table_schemas,
                                           ObDDLOperator &ddl_operator,
                                           ObMySQLTransaction &trans,
                                           ObSchemaGetterGuard &schema_guard,
                                           const uint64_t data_format_version,
                                           const share::ObForkTableInfo &fork_table_info)
{
  int ret = OB_SUCCESS;
  SCN frozen_scn;
  share::schema::ObTableSchema *first_table = nullptr;
  bool need_create_empty_major = true;
  ObArray<share::ObForkTableInfo> fork_table_infos;
  if (table_schemas.count() <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    first_table = &table_schemas.at(0);
  }

  if (OB_FAIL(ret)) {
  } else {
    OB_ASSERT(first_table != nullptr);
    if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
    } else {
      ObTableCreator table_creator(frozen_scn, trans);

      if (fork_table_info.is_valid()) {
        common::ObArray<uint64_t> dest_table_ids;
        for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); ++i) {
          const uint64_t table_id = table_schemas.at(i).get_table_id();
          if (OB_FAIL(dest_table_ids.push_back(table_id))) {
          }
        }
        if (OB_SUCC(ret)) {
          // sort dest_table_ids to ensure the order of src_table_ids is the same as dest_table_ids
          std::sort(dest_table_ids.begin(), dest_table_ids.end());
          if (OB_FAIL(table_creator.init_with_fork_table_info(fork_table_info, dest_table_ids, schema_guard,
                                                              true /*need_tablet_cnt_check*/))) {
          } else {
            need_create_empty_major = false;
          }
        }
      } else if (OB_FAIL(table_creator.init(true /*need_tablet_cnt_check*/))) {
      }

      ObArray<const ObTableSchema *> schemas;
      ObArray<bool> need_create_empty_majors;
      int64_t last_schema_version = OB_INVALID_VERSION;
      for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
        const share::schema::ObTableSchema &this_table = table_schemas.at(i);
        const int64_t table_id = this_table.get_table_id();
        if (!this_table.has_tablet()) {
        } else if (!this_table.is_global_index_table()) {
          if (OB_FAIL(schemas.push_back(&this_table)) ||
              OB_FAIL(need_create_empty_majors.push_back(need_create_empty_major))) {
          }
        } else {
          if (OB_FAIL(table_creator.add_create_tablets_of_table_arg(
                  this_table, data_format_version, need_create_empty_major /*need_create_empty_major_sstable*/,
                  &schema_guard))) {
          }
        }
        if (OB_SUCC(ret)) {
          if (OB_INVALID_VERSION == last_schema_version && OB_FAIL(get_last_schema_version(last_schema_version))) {
          } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(trans, table_id, last_schema_version))) {
          }
        }
      }

      if (OB_FAIL(ret)) {
      } else if (schemas.count() <= 0) {
        // virtual tablet and view skip
      } else if (OB_FAIL(table_creator.add_create_tablets_of_tables_arg(schemas, data_format_version,
                                                                        need_create_empty_majors, &schema_guard))) {
      } else if (OB_FAIL(table_creator.execute())) {
      }
    }
  }
  return ret;
}

int ObDDLService::create_tables_in_trans(const bool if_not_exist,
                                         const ObString &ddl_stmt_str,
                                         const ObErrorInfo &error_info,
                                         ObIArray<ObTableSchema> &table_schemas,
                                         const uint64_t last_replay_log_id,
                                         const ObIArray<ObDependencyInfo> *dep_infos,
                                         ObIArray<ObMockFKParentTableSchema> &mock_fk_parent_table_schema_array,
                                         int64_t &ddl_task_id)
{
  int ret = OB_SUCCESS;
  const uint64_t data_format_version = DATA_CURRENT_VERSION;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);
  RS_TRACE(create_tables_in_trans_begin);

  DEBUG_SYNC(BEFOR_EXECUTE_CREATE_TABLE_WITH_FTS_INDEX);

  if (OB_FAIL(check_inner_stat())) {
  } else if (table_schemas.count() < 1) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_INVALID_ID == last_replay_log_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObSchemaGetterGuard schema_guard;
    
    share::schema::ObTableSchema *first_table = &table_schemas.at(0);
    uint64_t data_table_id = first_table->get_table_id();
    ObArray<ObObjPriv> orig_obj_privs_ora;
    const ObTableSchema *old_view_schema = NULL;

    int64_t refreshed_schema_version = 0;
    ddl_task_id = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    }
    if (OB_SUCC(ret)) {
      ObString tmp_ddl_stmt_str = ddl_stmt_str;
      if (table_schemas.count() > 0) {
        const ObTableSchema &table_schema = table_schemas.at(0);
        if (table_schema.is_view_table()) {
          if (OB_FAIL(print_view_expanded_definition(
              table_schema,
              tmp_ddl_stmt_str,
              allocator,
              schema_guard,
              if_not_exist))) {
          }
        }
        //create or replace view xxx
        if (OB_FAIL(ret)) {
        } else if (table_schema.is_view_table() && if_not_exist) {
          const ObString &view_name = table_schema.get_table_name();
          if (OB_FAIL(schema_guard.get_table_schema(
                                                    table_schema.get_database_id(),
                                                    view_name,
                                                    false, //is index
                                                    old_view_schema))) {
          } else if (OB_ISNULL(old_view_schema)) {
            ret = OB_SUCCESS;
          } else {
              // no need to store obj privs
            if (OB_FAIL(get_obj_privs_ora(
                                                 old_view_schema->get_table_id(),
                                                 static_cast<uint64_t>(ObObjectType::TABLE),
                                                 schema_guard,
                                                 orig_obj_privs_ora))) {
            }

            if (OB_FAIL(ret)) {
            } else if (OB_FAIL(ObPLDDLService::drop_trigger_in_drop_table(trans,
                                                                          ddl_operator,
                                                                          schema_guard,
                                                                          *old_view_schema,
                                                                          false))) {
              // Drop triggers when replacing a view, and do not move them to the recycle bin.
            } else if (OB_FAIL(ddl_operator.drop_table(*old_view_schema, trans))) {
            }
          }
        }
      }
      RS_TRACE(operator_create_table_begin);

      // Fill index/lob table for system table
      if (OB_SUCC(ret)
          && ObSysTableChecker::is_sys_table_has_index(data_table_id)) {
        if (OB_FAIL(ObSysTableChecker::append_sys_table_index_schemas(
                    data_table_id, table_schemas))) {
        } else {
          first_table = &table_schemas.at(0);
        }
      }

      if (OB_SUCC(ret) && is_system_table(data_table_id)) {
        HEAP_VARS_2((ObTableSchema, lob_meta_schema), (ObTableSchema, lob_piece_schema)) {
          if (OB_FAIL(add_sys_table_lob_aux(data_table_id, lob_meta_schema, lob_piece_schema))) {
          } else if (OB_FAIL(table_schemas.push_back(lob_meta_schema))) {
          } else if (OB_FAIL(table_schemas.push_back(lob_piece_schema))) {
          } else {
            first_table = &table_schemas.at(0);
          }
        }
      }

      for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
        ObTableSchema &table_schema = table_schemas.at(i);
        if (OB_FAIL(ObFtsIndexBuilderUtil::try_load_and_lock_dictionary_tables(table_schema, trans))) {
        } else if (OB_FAIL(ddl_operator.create_table(table_schema,
                                                     trans,
                                                     0 == i ? &tmp_ddl_stmt_str : NULL,
                                                     i == table_schemas.count() - 1))) {
        } else if (table_schema.is_view_table() && dep_infos != nullptr && 0 == i) {
          for (int64_t i = 0 ; OB_SUCC(ret) && i < dep_infos->count(); ++i) {
            ObDependencyInfo dep;
            if (OB_FAIL(dep.assign(dep_infos->at(i)))) {
            } else {
              
              dep.set_dep_obj_id(table_schema.get_table_id());
              dep.set_dep_obj_owner_id(table_schema.get_table_id());
              dep.set_schema_version(table_schema.get_schema_version());
              OZ (dep.insert_schema_object_dependency(trans));
            }
          }
        }
      }

      // add error info for create force view
      if (OB_SUCC(ret) && 1 == table_schemas.count() && first_table->is_user_view()) {
        if (OB_LIKELY(ERROR_STATUS_HAS_ERROR != error_info.get_error_status())) {
          /* do nothing */
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      if (FAILEDx(ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array))) {
      }

      if (OB_SUCC(ret) && OB_FAIL(create_tablets_in_trans_(
          table_schemas, ddl_operator, trans, schema_guard, data_format_version))) {
      }
      RS_TRACE(operator_create_table_end);
    }
    DEBUG_SYNC(BEFORE_CREATE_TABLE_TRANS_COMMIT);
    if (OB_SUCC(ret)
        && THIS_WORKER.is_timeout_ts_valid()
        && THIS_WORKER.is_timeout()) {
      ret = OB_TIMEOUT;
    }
    if (OB_SUCC(ret)) {
      ret = OB_E(EventTable::EN_CREATE_TABLE_TRANS_END_FAIL) OB_SUCCESS;
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    RS_TRACE(public_schema_begin);
    if (OB_SUCC(ret)) {
      DEBUG_SYNC(CREATE_TABLE_BEFORE_PUBLISH_SCHEMA);
      if (OB_FAIL(publish_schema())) {
      } else {
        RS_TRACE(public_schema_end);
      }
    }
  }
  RS_TRACE(create_tables_in_trans_end);
  return ret;
}

// Create table information is written to the internal table within a transaction.
// If sql_trans is NULL, it need to create a transaction inside the function.
int ObDDLService::create_index_table_in_trans(
    ObTableSchema &table_schema,
    const ObString *ddl_stmt_str,
    ObMySQLTransaction *sql_trans,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const bool need_check_tablet_cnt,
    const uint64_t data_format_version,
    const bool is_table_empty)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    
    int64_t refreshed_schema_version = 0;
    ObDDLSQLTransaction tmp_trans(schema_service_);
    ObMySQLTransaction &trans = OB_ISNULL(sql_trans) ? tmp_trans : *sql_trans;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(sql_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("failed to start trans", KR(ret), K(refreshed_schema_version));
    } else if (OB_FAIL(ddl_operator.create_table(table_schema,
                                                 trans,
                                                 ddl_stmt_str))) {
    } else {
      LOG_INFO("succeed to insert table schema in schema tables",
          K(table_schema.get_database_id()),
          K(table_schema.get_table_id()),
          K(table_schema.get_table_name()));
    }
    if (OB_SUCC(ret)) {
      int64_t last_schema_version = OB_INVALID_VERSION;
      if (OB_FAIL(get_last_schema_version(last_schema_version))) {
      } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(trans, table_schema.get_table_id(), last_schema_version))) {
      }
    }
    if (OB_SUCC(ret) && table_schema.has_tablet()) {
      if (OB_FAIL(create_index_tablet(table_schema, trans, schema_guard,
                                     need_check_tablet_cnt, data_format_version,
                                     is_table_empty))) {
      }
    }
    if (OB_ISNULL(sql_trans) && trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  return ret;
}

int ObDDLService::set_new_table_options(
    const obcall::ObAlterTableArg &alter_table_arg,
    const share::schema::AlterTableSchema &alter_table_schema,
    share::schema::ObTableSchema &new_table_schema,
    const share::schema::ObTableSchema &orig_table_schema,
    share::schema::ObSchemaGetterGuard &schema_guard,
    bool &need_update_index_table)
{
  int ret = OB_SUCCESS;
  if (alter_table_schema.alter_option_bitset_.has_member(obcall::ObAlterTableArg::PROGRESSIVE_MERGE_ROUND)
      && alter_table_schema.get_progressive_merge_round() <= orig_table_schema.get_progressive_merge_round()) {
    ret = OB_OP_NOT_ALLOW;
    LOG_USER_ERROR(OB_OP_NOT_ALLOW, "target progressive merge round cannot be smaller or equal to current version");
  } else if (OB_FAIL(set_raw_table_options(
          alter_table_schema, new_table_schema, schema_guard, need_update_index_table))) {
  } else {
    bool alter_collation = alter_table_schema.alter_option_bitset_.has_member(
                           obcall::ObAlterTableArg::COLLATION_TYPE);
    bool alter_charset = alter_table_schema.alter_option_bitset_.has_member(
                         obcall::ObAlterTableArg::CHARSET_TYPE);
    if (OB_SUCC(ret) && (alter_collation || alter_charset)) {
      ObCharsetType charset_type = alter_table_schema.get_charset_type();
      ObCollationType collation_type = alter_table_schema.get_collation_type();
      if (alter_collation && alter_charset) {
        if (!ObCharset::is_valid_collation(charset_type, collation_type)) {
          ret = OB_ERR_COLLATION_MISMATCH;
          const char *cs_name = ObCharset::charset_name(charset_type);
          const char *coll_name = ObCharset::collation_name(collation_type);
          ObString charset = ObString::make_string(cs_name);
          ObString collation = ObString::make_string(coll_name);
          LOG_USER_ERROR(OB_ERR_COLLATION_MISMATCH, collation.length(), collation.ptr(),
                           charset.length(), charset.ptr());
        } else {
          new_table_schema.set_collation_type(collation_type);
          new_table_schema.set_charset_type(charset_type);
        }
      } else if (alter_collation) {
        new_table_schema.set_collation_type(collation_type);
        new_table_schema.set_charset_type(ObCharset::charset_type_by_coll(collation_type));
      } else if (alter_charset) {
        new_table_schema.set_collation_type(ObCharset::get_default_collation(charset_type));
        new_table_schema.set_charset_type(charset_type);
      }
    }
  }
  return ret;
}

//set new table options to new table schema
int ObDDLService::set_raw_table_options(
    const AlterTableSchema &alter_table_schema,
    ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    bool &need_update_index_table)
{
  int ret = OB_SUCCESS;
  //replace alter options
  need_update_index_table = false;
  
  for (int32_t i = ObAlterTableArg::AUTO_INCREMENT;
       OB_SUCC(ret) && i < ObAlterTableArg::MAX_OPTION; ++i) {
    if (alter_table_schema.alter_option_bitset_.has_member(i)) {
      switch (i) {
        case ObAlterTableArg::TABLE_DOP: {
          new_table_schema.set_dop(alter_table_schema.get_dop());
          break;
        }
        case ObAlterTableArg::AUTO_INCREMENT: {
          new_table_schema.set_auto_increment(alter_table_schema.get_auto_increment());
          break;
        }
        case ObAlterTableArg::BLOCK_SIZE: {
          need_update_index_table = true;
          new_table_schema.set_block_size(alter_table_schema.get_block_size());
          break;
        }
        case ObAlterTableArg::CHARSET_TYPE: {
          new_table_schema.set_charset_type(alter_table_schema.get_charset_type());
          break;
        }
        case ObAlterTableArg::COLLATION_TYPE: {
          new_table_schema.set_collation_type(alter_table_schema.get_collation_type());
          break;
        }
        case ObAlterTableArg::STORE_FORMAT: {
          new_table_schema.set_row_store_type(alter_table_schema.get_row_store_type());
          new_table_schema.set_store_format(alter_table_schema.get_store_format());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::COMPRESS_METHOD: {
          ret = new_table_schema.set_compress_func_name(alter_table_schema.get_compress_func_name());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::COMMENT: {
          ret = new_table_schema.set_comment(alter_table_schema.get_comment_str());
          break;
        }
        case ObAlterTableArg::TABLET_SIZE: {
          new_table_schema.set_tablet_size(alter_table_schema.get_tablet_size());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::PCTFREE: {
          new_table_schema.set_pctfree(alter_table_schema.get_pctfree());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::PROGRESSIVE_MERGE_NUM: {
          need_update_index_table = true;
          new_table_schema.set_progressive_merge_num(alter_table_schema.get_progressive_merge_num());
          break;
        }
        case ObAlterTableArg::PROGRESSIVE_MERGE_ROUND: {
          need_update_index_table = true;
          new_table_schema.set_progressive_merge_round(alter_table_schema.get_progressive_merge_round());
          break;
        }
        case ObAlterTableArg::TABLE_NAME: {
          //check table rename
          const ObString &new_table_name = alter_table_schema.get_table_name_str();
          const ObString &origin_table_name = alter_table_schema.get_origin_table_name();
          const ObString &new_database_name = alter_table_schema.get_database_name();
          const ObString &origin_database_name = alter_table_schema.get_origin_database_name();
          ObNameCaseMode mode = OB_NAME_CASE_INVALID;

          const ObTableSchema *orig_table_schema = NULL;
          if (OB_FAIL(schema_guard.get_table_schema(
                                                    origin_database_name,
                                                    origin_table_name,
                                                    false,
                                                    orig_table_schema))) {
          } else if (NULL == orig_table_schema) {
            ret = OB_ERR_TABLE_EXIST;
          } else if (OB_FAIL(schema_guard.get_runtime_name_case_mode(mode))) {
          } else {
            //TODO rename database_name need to update all index table @hualong
            ObString database_name;
              // mysql mode
              if (!new_database_name.empty() && !ObCharset::case_mode_equal(mode, new_database_name, origin_database_name)) {
                database_name = new_database_name;
              } else {
                database_name = origin_database_name;
              }
            ObString table_name;
            uint64_t database_id = OB_INVALID_ID;
              // mysql mode
              if (!new_table_name.empty() && !ObCharset::case_mode_equal(mode, new_table_name, origin_table_name)) {
                table_name = new_table_name;
              } else {
                table_name = origin_table_name;
              }
            if (OB_FAIL(schema_guard.get_database_id(database_name, database_id))) {
            } else if (database_name != origin_database_name || table_name != origin_table_name) {
              if (OB_UNLIKELY(OB_RECYCLEBIN_SCHEMA_ID == database_id
                  || OB_PUBLIC_SCHEMA_ID == database_id)) {
                ret = OB_OP_NOT_ALLOW;
              } else {
                const ObTableSchema *tmp_schema = NULL;
                bool is_index = false;
                if (OB_FAIL(schema_guard.get_table_schema( database_name, table_name, is_index, tmp_schema))) {
                } else if (OB_ISNULL(tmp_schema)) {
                  LOG_INFO("table not exist, can rename to new table name", K(new_table_name));
                } else {
                  ret = OB_ERR_TABLE_EXIST;
                  LOG_USER_ERROR(OB_ERR_TABLE_EXIST, table_name.length(), table_name.ptr());
                }
              }
            }
            if (OB_SUCC(ret)) {
              if (OB_FAIL(new_table_schema.set_table_name(table_name))) {
              } else {
                need_update_index_table = true;
                new_table_schema.set_database_id(database_id);
              }
            }
            if (OB_SUCC(ret)
                && OB_FAIL(check_cst_name_dup_for_rename_table_mysql(
                           schema_guard, orig_table_schema, new_table_schema.get_database_id()))) {
            }
          }
          break;
        }
        case ObAlterTableArg::SEQUENCE_COLUMN_ID: {
          //TODO
          break;
        }
        case ObAlterTableArg::READ_ONLY: {
          new_table_schema.set_read_only(alter_table_schema.is_read_only());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::SESSION_ID: {
          bool is_index = false;
          const ObString &table_name = new_table_schema.get_table_name_str();
          const uint64_t database_id = new_table_schema.get_database_id();
          
          const ObTableSchema *found_table_schema = NULL;
          if (0 == new_table_schema.get_session_id()
              || alter_table_schema.get_session_id() == new_table_schema.get_session_id()) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            // bug18197606, In the process of querying or building a table,
            // another session creates a table with the same name,
            // Modify the first two can lead to the same name table and session_id = 0;
            // It is necessary to check whether there is a normal table with session_id = 0
            // in the last step of querying the table creation. If it is error CTAS will be rolled back.
            uint64_t  org_session_id = schema_guard.get_session_id();
            schema_guard.set_session_id(alter_table_schema.get_session_id());
            if (OB_FAIL(schema_guard.get_table_schema(
                                                      database_id,
                                                      table_name,
                                                      is_index,
                                                      found_table_schema))) {
            } else if (OB_NOT_NULL(found_table_schema)) {
              ret = OB_ERR_TABLE_EXIST;
              LOG_USER_ERROR(OB_ERR_TABLE_EXIST, table_name.length(), table_name.ptr());
            } else {
              new_table_schema.set_session_id(alter_table_schema.get_session_id());
            }
            schema_guard.set_session_id(org_session_id);
          }
          break;
        }
        case ObAlterTableArg::ENABLE_ROW_MOVEMENT: {
          new_table_schema.set_enable_row_movement(alter_table_schema.is_enable_row_movement());
          break;
        }
        case ObAlterTableArg::TABLE_MODE: {

          new_table_schema.set_table_mode(alter_table_schema.get_table_mode());
          need_update_index_table = true;
          break;
        }
        case ObAlterTableArg::INCREMENT_CACHE_SIZE : {
          new_table_schema.set_auto_increment_cache_size(
            alter_table_schema.get_auto_increment_cache_size());
          break;
        }
        case ObAlterTableArg::LOB_INROW_THRESHOLD: {
          if (OB_FAIL(ObVectorIndexUtil::check_ivf_lob_inrow_threshold(
              alter_table_schema.get_origin_database_name(),
              alter_table_schema.get_origin_table_name(),
              schema_guard,
              alter_table_schema.get_lob_inrow_threshold()))) {
          } else {
            new_table_schema.set_lob_inrow_threshold(alter_table_schema.get_lob_inrow_threshold());
            need_update_index_table = true;
          }
          break;
        }
        case ObAlterTableArg::SEMISTRUCT_ENCODING_TYPE: {
          new_table_schema.set_semistruct_encoding_type(alter_table_schema.get_semistruct_encoding_type());
          break;
        }
        default: {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("Unknown option!", K(i));
        }
      }
    }
  }
  return ret;
}

int ObDDLService::assign_generated_index_name(ObCreateIndexArg &create_index_arg,
                                      const ObTableSchema &origin_table_schema,
                                      const sql::command::IndexNameHistory &history,
                                      ObSchemaGetterGuard &schema_guard,
                                      ObArenaAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (create_index_arg.index_columns_.count() < 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObString &first_column = create_index_arg.index_columns_.at(0).column_name_;
    const sql::command::IndexCatalogNames names{*this, origin_table_schema, schema_guard};
    const auto result = sql::command::select_catalog_index_name(names, history, sql::sql_bytes(first_column),
        number::ObNumber::MAX_PRINTABLE_SIZE - 1);
    if (result.code != OB_SUCCESS) {
      ret = result.code;
    } else if (OB_FAIL(sql::ObDDLResolver::report_index_name_error(result.status, first_column))) {
    } else {
      ret = ob_write_string(allocator, sql::syntax_text(result.name), create_index_arg.index_name_);
    }
  }
  return ret;
}

static int report_index_name_conflict(sql::command::IndexAlterNameResult result,
    const ObString &source, const ObString &target, const ObString &table)
{
  using Status = sql::command::IndexNameConflict;
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case Status::Ok:
      return OB_SUCCESS;
    case Status::DuplicateTarget:
      LOG_USER_ERROR(OB_ERR_KEY_NAME_DUPLICATE, target.length(), target.ptr());
      return OB_ERR_KEY_NAME_DUPLICATE;
    case Status::MissingOrigin:
      LOG_USER_ERROR(OB_ERR_KEY_DOES_NOT_EXISTS, source.length(), source.ptr(), table.length(), table.ptr());
      return OB_ERR_KEY_DOES_NOT_EXISTS;
    case Status::RepeatedDrop:
      LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, source.length(), source.ptr());
      return OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    case Status::VisibilityChanged: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(source), "visible attribute", "updated");
      return OB_ERR_WRONG_OBJECT;
    }
    case Status::RepeatedVisibility:
      LOG_USER_ERROR(OB_ERR_ALTER_TABLE_ALTER_DUPLICATED_INDEX, source.length(), source.ptr());
      return OB_ERR_ALTER_TABLE_ALTER_DUPLICATED_INDEX;
    case Status::AlreadyRecorded:
      return OB_HASH_EXIST;
    case Status::Capacity:
      return OB_HASH_FULL;
  }
  return OB_ERR_UNEXPECTED;
}

int ObDDLService::check_index_table_exist(const uint64_t database_id,
                                          const uint64_t table_id,
                                          const ObString &index_name,
                                          ObSchemaGetterGuard &schema_guard,
                                          bool &is_exist)
{
  int ret = OB_SUCCESS;
  is_exist = false;
  ObString index_table_name;
  const ObTableSchema *index_schema = NULL;
  bool is_index = true;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);
  if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                                                    table_id,
                                                    index_name,
                                                    index_table_name))) {
  } else if (OB_FAIL(schema_guard.get_table_schema(
                                                  database_id,
                                                  index_table_name,
                                                  is_index,
                                                  index_schema))) {
  } else if (NULL != index_schema) {
    is_exist = true;
  }
  allocator.clear();
  return ret;
}

int ObDDLService::check_hidden_index_exist(
    const uint64_t database_id,
    const ObTableSchema &hidden_table_schema,
    const ObString &index_name,
    ObSchemaGetterGuard &schema_guard,
    bool &is_exist)
{
  int ret = OB_SUCCESS;

  is_exist = false;
  ObArray<const ObSimpleTableSchemaV2 *> table_schemas;
    // is mysql mode, just check index_name exists in hidden_table_schema
    if (OB_FAIL(schema_guard.get_index_schemas_with_data_table_id(hidden_table_schema.get_table_id(), table_schemas))) {
    }

  // check if the index name exist in index_schemas array
  if (OB_SUCC(ret)) {
    ObString tmp_index_name;
    ObSchemaNameComparator column_name_cmp;
    for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count() && !is_exist; ++i) {
      const ObSimpleTableSchemaV2 *table_schema = table_schemas.at(i);
      if (OB_ISNULL(table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (table_schema->is_index_table() && OB_FAIL(table_schema->get_index_name(tmp_index_name))) {
      } else {
        is_exist = 0 == column_name_cmp.compare(tmp_index_name, index_name);
      }
    }
  }
  return ret;
}

// Used for alter table xxx drop primary key.
// reset origin rowkey info and add heap table hidden pk column.
int ObDDLService::drop_primary_key(
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  // step1: clear origin primary key.
  const ObRowkeyInfo &rowkey_info = new_table_schema.get_rowkey_info();
  for (int64_t i = 0; OB_SUCC(ret) && i < rowkey_info.get_size(); i++) {
    const ObRowkeyColumn *rowkey_column = rowkey_info.get_column(i);
    ObColumnSchemaV2 *col = nullptr;
    if (OB_ISNULL(col = new_table_schema.get_column_schema(rowkey_column->column_id_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_HIDDEN_SESSION_ID_COLUMN_ID == col->get_column_id()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "Dropping primary key of global temporary table");
    } else {
      col->set_rowkey_position(0);
    }
  }
  if (OB_SUCC(ret)) {
    // step2: set table pk mode and origanization mode.
    new_table_schema.set_table_pk_mode(ObTablePKMode::TPKM_TABLET_SEQ_PK);
    new_table_schema.set_table_pk_exists_mode(ObTablePrimaryKeyExistsMode::TOM_TABLE_WITHOUT_PK);
    // step3: add hidden pk column.
    new_table_schema.reset_rowkey_info();
    int32_t rowkey_position = 1;
    ObColumnSchemaV2 hidden_pk;
    hidden_pk.reset();
    hidden_pk.set_column_id(OB_HIDDEN_PK_INCREMENT_COLUMN_ID);
    hidden_pk.set_data_type(ObUInt64Type);
    hidden_pk.set_nullable(false);
    hidden_pk.set_is_hidden(true);
    hidden_pk.set_charset_type(CHARSET_BINARY);
    hidden_pk.set_collation_type(CS_TYPE_BINARY);
    if (OB_FAIL(hidden_pk.set_column_name(OB_HIDDEN_PK_INCREMENT_COLUMN_NAME))) {
    } else {
      hidden_pk.set_rowkey_position(rowkey_position);
      if (OB_FAIL(new_table_schema.add_column(hidden_pk))) {
      }
    }
  }
  return ret;
}

int ObDDLService::add_primary_key(const ObIArray<ObString> &pk_column_names, ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  // step1: clear origin primary key
  ObTableSchema::const_column_iterator tmp_begin = new_table_schema.column_begin();
  ObTableSchema::const_column_iterator tmp_end = new_table_schema.column_end();
  ObColumnSchemaV2 *del_hidden_pk_column = nullptr;
  for (; OB_SUCC(ret) && tmp_begin != tmp_end; tmp_begin++) {
    ObColumnSchemaV2 *col = (*tmp_begin);
    if (OB_ISNULL(col)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_HIDDEN_PK_INCREMENT_COLUMN_ID == col->get_column_id()) {
      del_hidden_pk_column = col;
    } else if (OB_HIDDEN_SESSION_ID_COLUMN_ID == col->get_column_id()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "Adding primary key to global temporary table");
    } else {
      col->set_rowkey_position(0);
    }
    new_table_schema.set_table_pk_mode(ObTablePKMode::TPKM_OLD_NO_PK);
    new_table_schema.set_table_pk_exists_mode(ObTablePrimaryKeyExistsMode::TOM_TABLE_WITH_PK);
  }

  if (OB_SUCC(ret) && nullptr != del_hidden_pk_column) {
    // delete hidden primary key
    if (OB_FAIL(new_table_schema.delete_column(del_hidden_pk_column->get_column_name_str()))) {
    }
  }

  if (OB_SUCC(ret)) {
    // step2: set new primary key rowkey_position
    int64_t rowkey_position = 1;
    new_table_schema.reset_rowkey_info();
    for (int64_t i = 0; OB_SUCC(ret) && i < pk_column_names.count(); i++) {
      ObColumnSchemaV2 *col_schema = nullptr;
      const ObString &col_name = pk_column_names.at(i);
      if (OB_ISNULL(col_schema = new_table_schema.get_column_schema(col_name))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        col_schema->set_rowkey_position(rowkey_position++);
        col_schema->set_nullable(false);
        if (OB_FAIL(new_table_schema.set_rowkey_info(*col_schema))) {
        }
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
    }
  }
  return ret;
}

int ObDDLService::check_is_change_column_order(
    const ObTableSchema &table_schema,
    const AlterColumnSchema &alter_column_schema,
    bool &is_change_column_order) const
{
  using namespace sql::command;
  ColumnOrderReader reader(table_schema, alter_column_schema);
  const auto result = check_alter_column_order(
      reader, column_route_placement(alter_column_schema), is_change_column_order);
  is_change_column_order = result.value;
  return result.code;
}

int ObDDLService::check_alter_column_is_offline(
    const ObTableSchema &orig_table_schema,
    ObSchemaGetterGuard &schema_guard,
    const ObColumnSchemaV2 &orig_column_schema,
    AlterColumnSchema &alter_column_schema,
    bool &is_offline) const
{
  using namespace sql::command;
  AlterColumnRouteReader reader{{orig_table_schema, alter_column_schema},
      schema_guard, orig_column_schema, alter_column_schema, {}};
  const ColumnRouteFacts facts{
      orig_table_schema.is_heap_organized_table(), orig_column_schema.is_heap_table_primary_key_column(),
      alter_column_schema.is_primary_key_, orig_table_schema.is_table_without_pk(),
      alter_column_schema.is_nullable(), orig_column_schema.is_rowkey_column(),
      orig_column_schema.get_data_length(), alter_column_schema.get_data_length()};
  const auto result = select_alter_column_route(
      reader, column_route_placement(alter_column_schema), facts, is_offline);
  is_offline = result.offline;
  if (result.heap_primary_key_error) {
    LOG_USER_ERROR(OB_NOT_SUPPORTED,
        "performing offline DDL operations on primary key columns or changing primary key columns to be NOT NULL in a heap table is");
    return OB_NOT_SUPPORTED;
  }
  return result.code;
}

int ObDDLService::check_alter_unused_column(const ObSchemaOperationType &operation_type,
                                            const ObColumnSchemaV2 *orig_column_schema)
{
  int ret = OB_SUCCESS;
  if (nullptr == orig_column_schema) {
    // not unused column, do nothing.
  } else if (OB_UNLIKELY(orig_column_schema->is_unused())) {
    const ObString &column_name = orig_column_schema->get_column_name_str();
    switch (operation_type) {
      case OB_DDL_ADD_COLUMN: {
        ret = OB_ERR_COLUMN_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, column_name.length(), column_name.ptr());
        break;
      }
      default: {
        ret = OB_WRONG_COLUMN_NAME;
        LOG_USER_ERROR(OB_WRONG_COLUMN_NAME, column_name.length(), column_name.ptr());
        break;
      }
    }
  }
  return ret;
}

int is_list_part_val_changed(const ObBasePartition &orig_part, const ObBasePartition &new_part)
{
  int ret = OB_SUCCESS;
  if (!orig_part.is_valid() || !new_part.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObIArray<common::ObNewRow>* orig_list_values = &(orig_part.get_list_row_values());
    const ObIArray<common::ObNewRow>* new_list_values   = &(new_part.get_list_row_values());
    if (OB_ISNULL(orig_list_values) && OB_ISNULL(new_list_values)) {
      /* both empty, skip */
    } else if ((OB_ISNULL(orig_list_values) ^ OB_ISNULL(new_list_values))
             ||(orig_list_values->count() != new_list_values->count())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (int64_t i = 0; i < orig_list_values->count() && OB_SUCC(ret); i++) {
        if (orig_list_values->at(i) == new_list_values->at(i)) {
        } else {
          ret = OB_ERR_PARTITION_CONST_DOMAIN_ERROR;
        }
      }
    }
  }
  return ret;
}

int ObDDLService::check_alter_table_column(obcall::ObAlterTableArg &alter_table_arg,
                                           const ObTableSchema &orig_table_schema,
                                           ObSchemaGetterGuard &schema_guard,
                                           ObDDLType &ddl_type,
                                           bool &ddl_need_retry_at_executor)
{
  using namespace sql::command;
  int ret = OB_SUCCESS;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  AlterColumnSchema *alter_column_schema = NULL;
  ColumnTaskState tasks{ColumnTaskKind::Empty, false, 0};
  ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
  ddl_need_retry_at_executor = false;
  const obcall::ObAlterTableArg::AlterAlgorithm &algorithm = alter_table_arg.alter_algorithm_;

  ret = prepare_column_task_aggregation(orig_table_schema, alter_table_arg, tasks);
  for (; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
    if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_alter_unused_column(alter_column_schema->alter_type_,
        orig_table_schema.get_column_schema(alter_column_schema->get_column_name())))) {
    } else {
      const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
      const ObColumnSchemaV2 *orig_column_schema = orig_table_schema.get_column_schema(orig_column_name);
      const ObSchemaOperationType op_type = alter_column_schema->alter_type_;
      switch (op_type) {
        case OB_DDL_ADD_COLUMN: {
          const auto add = bind_add_column_task(
              orig_table_schema, alter_table_schema, *alter_column_schema, algorithm);
          ret = add.code;
          if (OB_SUCC(ret)) {
            ret = apply_column_task_update(merge_column_task_add(tasks, add.kind), orig_column_name, tasks);
          }
          break;
        }
        case OB_DDL_DROP_COLUMN: {
          const auto drop = column_task_drop_facts(orig_table_schema, orig_column_schema);
          ret = apply_column_task_update(merge_column_task_drop(tasks, drop), orig_column_name, tasks);
          break;
        }
        case OB_DDL_CHANGE_COLUMN:
        case OB_DDL_MODIFY_COLUMN: {
          bool is_offline = false;

          if (OB_ISNULL(orig_column_schema)) {
            ret = OB_ERR_BAD_FIELD_ERROR;
            LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, orig_column_name.length(), orig_column_name.ptr(),
                orig_table_schema.get_table_name_str().length(), orig_table_schema.get_table_name_str().ptr());
          }

          // check is partition list val changed
          if (OB_SUCC(ret)) {
            bool is_partition_key = orig_column_schema->is_part_key_column();
            bool is_sub_partition_key = orig_column_schema->is_subpart_key_column();
            if (!is_partition_key && !is_sub_partition_key) {
            } else if (!ob_is_integer_type(orig_column_schema->get_data_type())
                      || !ob_is_integer_type(alter_column_schema->get_data_type())) {
            } else if (orig_column_schema->get_data_type() != alter_column_schema->get_data_type()) {
              if (orig_table_schema.get_partition_num() != alter_table_schema.get_partition_num()) {
                ret = OB_ERR_UNEXPECTED;
              }
              for (int64_t i = 0; i < orig_table_schema.get_partition_num() && OB_SUCC(ret); i++) {
                const ObPartition *orig_part = orig_table_schema.get_part_array()[i];
                const ObPartition *new_part  = alter_table_schema.get_part_array()[i];
                if (OB_ISNULL(orig_part) || OB_ISNULL(new_part)) {
                  ret = OB_ERR_UNEXPECTED;
                } else if (is_partition_key && OB_FAIL(is_list_part_val_changed(*orig_part, *new_part))) {
                } else if (is_sub_partition_key) {
                  if (orig_part->get_sub_part_num() != new_part->get_sub_part_num()) {
                    ret = OB_ERR_UNEXPECTED;
                  }
                  for (int64_t j = 0; OB_SUCC(ret) && j < orig_part->get_sub_part_num(); j++) {
                    ObSubPartition *orig_sub_part = orig_part->get_subpart_array()[j];
                    ObSubPartition *new_sub_part  = new_part->get_subpart_array()[j];
                    if (OB_ISNULL(orig_sub_part) || OB_ISNULL(new_sub_part)) {
                      ret = OB_ERR_UNEXPECTED;
                    } else if (OB_FAIL(is_list_part_val_changed(*orig_sub_part, *new_sub_part))) {
                    }
                  }
                }
              }
            }
          }

          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(fill_column_collation(alter_table_schema.get_sql_mode(),
                                            orig_table_schema,
                                            allocator,
                                            *alter_column_schema))) {
          } else if (OB_FAIL(check_alter_column_is_offline(
                         orig_table_schema, schema_guard, *orig_column_schema, *alter_column_schema, is_offline))) {
          } else {
            const ColumnTaskModifyFacts facts{
                is_offline, alter_column_schema->is_primary_key_, orig_table_schema.get_rowkey_column_num() > 0,
                orig_table_schema.is_table_with_pk(),
                alter_column_schema->is_autoincrement() && !orig_column_schema->is_autoincrement(),
                orig_column_schema->is_generated_column(), orig_table_schema.get_autoinc_column_id() != 0,
                orig_table_schema.is_heap_organized_table() && orig_column_schema->is_heap_table_primary_key_column(),
                orig_column_schema->is_nullable()};
            ret = apply_column_task_update(merge_column_task_modify(tasks, column_task_operation(op_type), facts),
                                           orig_column_name, tasks);
          }
          break;
        }
        case OB_DDL_ALTER_COLUMN: {
          ret = apply_column_task_update(merge_column_task_metadata(tasks), orig_column_name, tasks);
          break;
        }
        default: {
          ret = OB_INVALID_ARGUMENT;
          LOG_WARN("unhandled operator type!", K_(alter_column_schema->alter_type));
          break;
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    ColumnPromotionReader reader{*this, orig_table_schema, alter_table_arg, schema_guard,
        schema::ObColumnIterByPrevNextID(orig_table_schema), {}, {}};
    const ColumnTaskPromotionFacts facts{static_cast<size_t>(orig_table_schema.get_column_count()),
        static_cast<size_t>(alter_table_schema.get_column_count()), tasks.lob_drops};
    const auto result = promote_column_task(reader, tasks.task, facts);
    tasks.task = result.task;
    if (result.force_inplace) {
      alter_table_arg.alter_algorithm_ = ObAlterTableArg::AlterAlgorithm::INPLACE;
    }
    ret = result.code;
  }
  ddl_type = column_task_type(tasks.task);
  ddl_need_retry_at_executor = tasks.retry_at_executor;
  return ret;
}

int ObDDLService::check_alter_table_index(const obcall::ObAlterTableArg &alter_table_arg,
                                          const ObTableSchema &orig_table_schema,
                                          ObDDLType &ddl_type,
                                          share::schema::ObSchemaGetterGuard &schema_guard,
                                          bool &has_drop_and_add_index)
{
  using namespace sql::command;
  int ret = OB_SUCCESS;
  has_drop_and_add_index = false;
  const auto &altered = alter_table_arg.alter_table_schema_;
  const ObTableSchema *table = nullptr;
  if (OB_FAIL(schema_guard.get_table_schema(altered.get_table_id(), table))) {
  } else if (table == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const size_t columns = alter_table_arg.is_alter_columns_ && altered.column_begin() != altered.column_end()
        ? static_cast<size_t>(altered.get_column_count()) : 0;
    AlterIndexTaskReader reader{*this, alter_table_arg, orig_table_schema, *table, schema_guard};
    const auto result = route_alter_index_tasks(reader, alter_table_task_kind(ddl_type),
        static_cast<size_t>(alter_table_arg.index_arg_list_.size()), columns, orig_table_schema.is_heap_organized_table());
    ret = apply_alter_index_tasks(reader, result, ddl_type, has_drop_and_add_index);
  }
  return ret;
}

int ObDDLService::gen_alter_partition_new_table_schema_offline(
    obcall::ObAlterTableArg &alter_table_arg,
    const AlterTableSchema & alter_table_schema,
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  bool has_drop_column_instant = false;
  if (OB_FAIL(new_table_schema.assign(orig_table_schema))) {
  } else if (OB_FAIL(new_table_schema.assign_partition_schema(alter_table_schema))) {
  } else {
    new_table_schema.reset_column_info();
    new_table_schema.reset_column_part_key_info();

    ObTableSchema::const_column_iterator tmp_begin = alter_table_schema.column_begin();
    ObTableSchema::const_column_iterator tmp_end = alter_table_schema.column_end();
    for (; OB_SUCC(ret) && tmp_begin != tmp_end; tmp_begin++) {
      ObColumnSchemaV2 *col = (*tmp_begin);
      if (OB_ISNULL(col)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col->is_unused()) {
        // by pass unused column.
        has_drop_column_instant = true;
      } else if (OB_FAIL(new_table_schema.add_column(*col))) {
      }
    }
  }
  if (OB_SUCC(ret) && has_drop_column_instant) {
    if (OB_FAIL(redistribute_column_ids(new_table_schema))) {
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(delete_domain_index_columns_and_redistribute_schema(orig_table_schema, new_table_schema))) {
  }
  return ret;
}

int ObDDLService::alter_table_partition_by(
    obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans,
    const uint64_t data_format_version)
{
  int ret = OB_SUCCESS;
  const bool bind_tablets = false;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  OZ (gen_alter_partition_new_table_schema_offline(
      alter_table_arg, alter_table_schema, orig_table_schema, new_table_schema));
  OZ (create_user_hidden_table(orig_table_schema,
                              new_table_schema,
                              bind_tablets,
                              schema_guard,
                              schema_guard,
                              ddl_operator,
                              trans,
                              alter_table_arg.allocator_,
                              data_format_version));
  return ret;
}

// convert character set for ObBasePartition, inluding high_bound_val and list_row_values.
int ObDDLService::convert_to_character_for_partition(
    const ObCollationType &to_collation,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  const ObPartitionLevel part_level = new_table_schema.get_part_level();
  const ObPartitionFuncType part_func_type = new_table_schema.get_part_option().get_part_func_type();
  const ObPartitionFuncType subpart_func_type = new_table_schema.get_sub_part_option().get_sub_part_func_type();
  if (PARTITION_LEVEL_MAX <= part_level) {
    ret = OB_INVALID_ARGUMENT;
  } else if (PARTITION_LEVEL_ZERO == part_level) {
    // non-partitioned, do nothing.
  } else {
    const int64_t part_num = new_table_schema.get_partition_num();
    ObPartition **part_array = new_table_schema.get_part_array();
    if (OB_ISNULL(part_array)) {
      ret = OB_ERR_UNEXPECTED;
    }
    // for the first-level part.
    for (int64_t i = 0; OB_SUCC(ret) && i < part_num; i++) {
      ObPartition *partition = part_array[i];
      if (OB_ISNULL(partition)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (PARTITION_FUNC_TYPE_RANGE_COLUMNS == part_func_type
        && OB_FAIL(partition->convert_character_for_range_columns_part(to_collation, new_table_schema, new_table_schema.get_partition_key_info()))) {
      } else if (PARTITION_FUNC_TYPE_LIST_COLUMNS == part_func_type
        && OB_FAIL(partition->convert_character_for_list_columns_part(to_collation, new_table_schema, new_table_schema.get_partition_key_info()))) {
      } else if (PARTITION_LEVEL_TWO == part_level) {
        // for the second-level part.
        const int64_t subpart_num = partition->get_subpartition_num();
        ObSubPartition **subpart_array = partition->get_subpart_array();
        if (OB_ISNULL(subpart_array)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (subpart_num < 1) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          for (int64_t j = 0; OB_SUCC(ret) && j < subpart_num; j++) {
            ObSubPartition *subpart = subpart_array[j];
            if (OB_ISNULL(subpart)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (PARTITION_FUNC_TYPE_RANGE_COLUMNS == subpart_func_type
              && OB_FAIL(subpart->convert_character_for_range_columns_part(to_collation, new_table_schema, new_table_schema.get_subpartition_key_info()))) {
            } else if (PARTITION_FUNC_TYPE_LIST_COLUMNS == subpart_func_type
              && OB_FAIL(subpart->convert_character_for_list_columns_part(to_collation, new_table_schema, new_table_schema.get_subpartition_key_info()))) {
            }
          }
        }
      }
    }
  }
  // for def subpartition array.
  if (OB_SUCC(ret) && new_table_schema.has_sub_part_template_def()) {
    ObSubPartition **def_subpart_array = new_table_schema.get_def_subpart_array();
    const int64_t def_subpart_num = new_table_schema.get_def_sub_part_num();
    if (OB_ISNULL(def_subpart_array)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ObSubPartition *subpart_info = nullptr;
      for (int64_t i = 0; OB_SUCC(ret) && i < def_subpart_num; i++) {
        if (OB_ISNULL(subpart_info = def_subpart_array[i])) {
          ret = OB_ERR_UNEXPECTED;
        } else if (PARTITION_FUNC_TYPE_RANGE_COLUMNS == subpart_func_type
          && OB_FAIL(subpart_info->convert_character_for_range_columns_part(to_collation, new_table_schema, new_table_schema.get_subpartition_key_info()))) {
        } else if (PARTITION_FUNC_TYPE_LIST_COLUMNS == subpart_func_type
          && OB_FAIL(subpart_info->convert_character_for_list_columns_part(to_collation, new_table_schema, new_table_schema.get_subpartition_key_info()))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::convert_to_character(
    obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans,
    const uint64_t data_format_version)
{
  int ret = OB_SUCCESS;
  const bool bind_tablets = false;
  bool can_convert = false;
  const ObSQLMode sql_mode = alter_table_arg.alter_table_schema_.get_sql_mode();

  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  ObCollationType collation_type = alter_table_schema.get_collation_type();
  new_table_schema.set_collation_type(collation_type);
  new_table_schema.set_charset_type(ObCharset::charset_type_by_coll(collation_type));
  ObColumnIterByPrevNextID iter(orig_table_schema);
    while (OB_SUCC(ret)) {
      const ObColumnSchemaV2 *orig_col = nullptr;
      if (OB_FAIL(iter.next(orig_col))) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
          break;
        } else {
        }
      } else if (OB_ISNULL(orig_col)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (ObDDLUtil::check_can_convert_character(orig_col->get_meta_type(), orig_col->is_domain_index_column(), orig_col->is_string_lob())) {
        ObColumnSchemaV2 *col = new_table_schema.get_column_schema(orig_col->get_column_name());
        if (OB_ISNULL(col)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          col->set_collation_type(collation_type);
          col->set_charset_type(ObCharset::charset_type_by_coll(collation_type));
          if (OB_FAIL(fill_column_collation(sql_mode,
                                            new_table_schema,
                                            alter_table_arg.allocator_,
                                            *col))) {
          }
        }
      }
    }
    // convert character set for partition.
    if (OB_SUCC(ret)) {
      if (OB_FAIL(convert_to_character_for_partition(collation_type, new_table_schema))) {
      }
    }
    OZ (create_user_hidden_table(orig_table_schema,
                                new_table_schema,
                                bind_tablets,
                                schema_guard,
                                schema_guard,
                                ddl_operator,
                                trans,
                                alter_table_arg.allocator_,
                                data_format_version));
  return ret;
}

static int report_primary_execution_check(
    const sql::command::PrimaryExecutionCheck &check,
    const sql::command::PrimaryExecutionFacts &facts)
{
  using Diagnostic = sql::command::PrimaryChangeDiagnostic;
  if (check.code != OB_SUCCESS) {
    return check.code;
  }
  switch (check.diagnostic) {
    case Diagnostic::Allowed:
      return OB_SUCCESS;
    case Diagnostic::IndexLimit: {
      const int ret = OB_ERR_TOO_MANY_KEYS;
      LOG_USER_ERROR(OB_ERR_TOO_MANY_KEYS, OB_MAX_INDEX_PER_TABLE);
      LOG_WARN("too many index or index aux for table!",
               "index_count", facts.indexes, K(OB_MAX_INDEX_PER_TABLE),
               "index_aux_count", facts.auxiliary_tables, K(OB_MAX_AUX_TABLE_PER_MAIN_TABLE));
      return ret;
    }
    case Diagnostic::AlreadyExists:
      return OB_ERR_MULTIPLE_PRI_KEY;
    case Diagnostic::MissingPrimary: {
      const ObString name = "PRIMAY";
      LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, name.length(), name.ptr());
      return OB_ERR_CANT_DROP_FIELD_OR_KEY;
    }
    case Diagnostic::ImplicitPartitionKey:
      return OB_ERR_FIELD_NOT_FOUND_PART;
    case Diagnostic::VectorExtraInfo:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping primary key when table has HNSW index with extra info is");
      return OB_NOT_SUPPORTED;
    case Diagnostic::ForeignKey:
      LOG_USER_ERROR(OB_ERR_ATLER_TABLE_ILLEGAL_FK);
      return OB_ERR_ATLER_TABLE_ILLEGAL_FK;
    default:
      return OB_ERR_UNEXPECTED;
  }
}

int ObDDLService::alter_table_primary_key(obcall::ObAlterTableArg &alter_table_arg,
                                          const ObTableSchema &origin_table_schema,
                                          ObTableSchema &new_table_schema,
                                          ObSchemaGetterGuard &schema_guard,
                                          ObDDLOperator &ddl_operator,
                                          ObMySQLTransaction &trans,
                                          common::ObArenaAllocator &allocator,
                                          const uint64_t data_format_version)
{
  using Action = sql::command::PrimaryExecutionAction;
  int ret = OB_SUCCESS;
  const int64_t index_count = new_table_schema.get_index_count();
  const int64_t index_aux_count = new_table_schema.get_index_tid_count();
  const sql::command::PrimaryKeyExecutionCatalog catalog{origin_table_schema, schema_guard};
  const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
  for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.size(); ++i) {
    const ObIndexArg *index_arg = index_arg_list.at(i);
    if (OB_ISNULL(index_arg)) {
      ret = OB_INVALID_ARGUMENT;
      break;
    }
    const auto type = index_arg->index_action_type_;
    if (type == ObIndexArg::ADD_INDEX) {
      continue;
    }
    const auto action = sql::command::primary_execution_action(type);
    if (action == Action::Other) {
      ret = OB_NOT_SUPPORTED;
      break;
    }

    const sql::command::PrimaryExecutionFacts facts{
        new_table_schema.is_table_with_pk(), new_table_schema.is_table_without_pk(),
        origin_table_schema.is_table_without_pk(),
        origin_table_schema.get_part_option().get_part_func_type() == share::schema::PARTITION_FUNC_TYPE_KEY_IMPLICIT,
        index_count, OB_MAX_INDEX_PER_TABLE, index_aux_count, OB_MAX_AUX_TABLE_PER_MAIN_TABLE,
        static_cast<size_t>(origin_table_schema.get_foreign_key_infos().count())};
    if (OB_FAIL(report_primary_execution_check(
        sql::command::validate_primary_key_execution(action, facts, catalog), facts))) {
    } else {
      ObSArray<ObString> index_columns;
      if (action != Action::Drop) {
        const auto &columns = static_cast<const ObCreateIndexArg *>(index_arg)->index_columns_;
        for (int64_t j = 0; OB_SUCC(ret) && j < columns.count(); ++j) {
          ret = index_columns.push_back(columns.at(j).column_name_);
        }
      }
      if (OB_SUCC(ret)) {
        using Plan = sql::command::PrimaryApplicationPlan;
        const auto plan = sql::command::plan_primary_key_application(action, index_columns.count(),
            OB_USER_MAX_ROWKEY_COLUMN_NUMBER, alter_table_arg.is_alter_columns_);
        switch (plan) {
          case Plan::Drop:
            ret = drop_primary_key(new_table_schema);
            break;
          case Plan::Set:
          case Plan::SetDuringRedefinition:
            ret = add_primary_key(index_columns, new_table_schema);
            break;
          case Plan::TooManyMembers:
            ret = OB_ERR_TOO_MANY_ROWKEY_COLUMNS;
            LOG_USER_ERROR(OB_ERR_TOO_MANY_ROWKEY_COLUMNS, OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
            break;
          default:
            ret = OB_INVALID_ARGUMENT;
            break;
        }
        if (OB_SUCC(ret) && plan != Plan::SetDuringRedefinition) {
          ObString index_name("");
          ret = create_user_hidden_table(origin_table_schema, new_table_schema, false, schema_guard,
              schema_guard, ddl_operator, trans, allocator, data_format_version, index_name);
        }
      }
    }
  }
  return ret;
}

int ObDDLService::drop_constraint_caused_by_drop_column(
    const obcall::ObAlterTableArg &alter_table_arg,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
  if (OB_SUCC(ret)) {
    if (OB_FAIL(check_can_alter_table_constraints(obcall::ObAlterTableArg::DROP_CONSTRAINT, schema_guard, orig_table_schema, alter_table_schema))) {
    } else if (OB_FAIL(ddl_operator.drop_table_constraints(orig_table_schema, alter_table_schema, new_table_schema, trans))) {
    }
  }
  return ret;
}

int ObDDLService::drop_index_caused_by_drop_column_online(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const share::schema::ObTableSchema &origin_table_schema,
    const common::ObIArray<uint64_t> &drop_cols_id_arr,
    common::ObIAllocator &allocator,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    common::ObIArray<ObDDLTaskRecord> &ddl_task_records)
{
  int ret = OB_SUCCESS;

  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  
  const ObDatabaseSchema *database_schema = nullptr;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(drop_cols_id_arr.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (origin_table_schema.is_tmp_table()) {
    ret = OB_OP_NOT_ALLOW;
    char err_msg[OB_MAX_ERROR_MSG_LEN] = {0};
    (void)snprintf(err_msg, sizeof(err_msg), "drop column on temporary table is");
    LOG_USER_ERROR(OB_OP_NOT_ALLOW, err_msg);
  } else if (OB_FAIL(schema_guard.get_database_schema( origin_table_schema.get_database_id(), database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(database_schema->is_in_recyclebin())) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(origin_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); i++) {
      const ObTableSchema *index_schema = nullptr;
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_schema))) {
      } else if (OB_ISNULL(index_schema)) {
        ret = OB_TABLE_NOT_EXIST;
      } else if (OB_UNLIKELY(index_schema->is_in_recyclebin())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObString index_name;
        bool has_this_col = false;
        FOREACH_CNT_X(each_col_id, drop_cols_id_arr, OB_SUCC(ret) && !has_this_col) {
          if (OB_FAIL(index_schema->has_column(*each_col_id, has_this_col))) {
          } else if (!has_this_col) {
          } else if (has_this_col) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(index_schema->get_index_name(index_name))) {
          } else {
            ObDDLTaskRecord drop_index_task_record;
            obcall::ObDropIndexArg drop_index_arg;
            
            
            drop_index_arg.index_table_id_    = index_schema->get_table_id();
            drop_index_arg.session_id_        = schema_guard.get_session_id();
            drop_index_arg.index_name_        = index_name;
            drop_index_arg.table_name_        = origin_table_schema.get_table_name();
            drop_index_arg.database_name_     = database_schema->get_database_name_str();
            drop_index_arg.index_action_type_ = obcall::ObIndexArg::DROP_INDEX;
            // drop_index_arg.ddl_stmt_str_      = // empty.
            drop_index_arg.is_add_to_scheduler_ = false;
            drop_index_arg.is_hidden_         = origin_table_schema.is_user_hidden_table();
            drop_index_arg.is_in_recyclebin_  = index_schema->is_in_recyclebin();
            drop_index_arg.is_inner_          = true;
            obcall::ObAlterTableRes ddl_res;
            if (OB_FAIL(drop_index_to_scheduler_(trans, schema_guard, allocator, origin_table_schema,
                                                 nullptr/*inc_tablet_ids*/, nullptr/*del_tablet_ids*/,
                                                 &drop_index_arg, ddl_operator,
                                                 ddl_res, ddl_task_records))) {
            }
          }
        }
      }
    }
  }

  return ret;
}

int ObDDLService::drop_lob_caused_by_drop_column_online_if_need(
    const obcall::ObAlterTableArg &alter_table_arg,
    const share::schema::ObTableSchema &origin_table_schema,
    const share::schema::ObTableSchema &new_table_schema,
    common::ObIAllocator &allocator,
    common::ObMySQLTransaction &trans,
    common::ObIArray<ObDDLTaskRecord> &ddl_task_records,
    obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  uint64_t data_format_version = 0;
  // To check whether there is any lob column before and after this drop column operation,
  // If so, a drop lob tablet task will be created to remove lob meta/piece tablet.
  const bool has_lob_column_before = origin_table_schema.has_lob_column(true/*ignore_unused_column*/);
  const bool has_lob_column_after = new_table_schema.has_lob_column(true/*ignore_unused_column*/);
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (has_lob_column_before && !has_lob_column_after) {
    ObDDLTaskRecord task_record;
    if (OB_FAIL(submit_drop_lob_task_(trans, new_table_schema, alter_table_arg, allocator, task_record))) {
    } else if (OB_FAIL(ddl_task_records.push_back(task_record))) {
    } else {
      // for wait ddl finish.
      res.task_id_ = task_record.task_id_;
    }
  }
  return ret;
}

int ObDDLService::get_all_dropped_column_ids(
    const obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    common::ObIArray<uint64_t> &drop_cols_id_arr,
    int64_t *new_tbl_visible_cols_cnt_after_alter,
    int64_t *last_drop_column_id)
{
  int ret = OB_SUCCESS;
  ObArray<uint64_t> visible_column_ids;
  // 1.Unused columns should be excluded from the actual column count, otherwise table will allow to drop all columns
  // 2.invisible and hidden(include hidden pk) column will be excluded from the actual column count,
  if (OB_FAIL(orig_table_schema.get_user_visible_column_ids(visible_column_ids))) {
  }
  int64_t columns_cnt_in_new_table_after_alter = visible_column_ids.count();
  ObTableSchema::const_column_iterator it = nullptr;
  AlterColumnSchema *alter_column_schema = nullptr;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  for (it = alter_table_schema.column_begin(); OB_SUCC(ret) && it != alter_table_schema.column_end(); it++) {
    if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (alter_column_schema->is_user_visible_column()
                && OB_DDL_ADD_COLUMN == alter_column_schema->alter_type_) {
      columns_cnt_in_new_table_after_alter++;
    } else if (OB_DDL_DROP_COLUMN == alter_column_schema->alter_type_) {
      const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
      const ObColumnSchemaV2 *orig_column_schema = orig_table_schema.get_column_schema(orig_column_name);
      if (OB_ISNULL(orig_column_schema)) {
        ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
        LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, orig_column_name.length(), orig_column_name.ptr());
      } else if (OB_FAIL(drop_cols_id_arr.push_back(orig_column_schema->get_column_id()))) {
      } else {
        if (orig_column_schema->is_user_visible_column()) {
          columns_cnt_in_new_table_after_alter--;
        }
        if (nullptr != last_drop_column_id) {
          *last_drop_column_id = orig_column_schema->get_column_id();
        }
      }
    } else {/* do nothing. */}
  }
  if (OB_SUCC(ret) && nullptr != new_tbl_visible_cols_cnt_after_alter) {
    *new_tbl_visible_cols_cnt_after_alter = columns_cnt_in_new_table_after_alter;
  }
  return ret;
}

int ObDDLService::check_can_drop_column(
    const ObString &orig_column_name,
    const ObColumnSchemaV2 *orig_column_schema,
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &new_table_schema,
    const int64_t new_tbl_visible_cols_cnt_after_alter,
    const int64_t last_drop_column_id,
    ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  int64_t column_count = new_tbl_visible_cols_cnt_after_alter;
  bool is_last_drop_column = false;
  if (OB_ISNULL(orig_column_schema) || OB_ISNULL(new_table_schema.get_column_schema(orig_column_name))) {
    ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
    LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, orig_column_name.length(), orig_column_name.ptr());
  } else if (FALSE_IT(is_last_drop_column = (last_drop_column_id == orig_column_schema->get_column_id()) ? true : false)) {
  } else if (orig_column_schema->has_generated_column_deps()) {
    bool has_func_idx_col_deps = false;

    if (OB_FAIL(orig_table_schema.check_functional_index_columns_depend(*orig_column_schema, schema_guard, has_func_idx_col_deps))) {
    } else if (!has_func_idx_col_deps) {
      ret = OB_ERR_DEPENDENT_BY_GENERATED_COLUMN;
      LOG_USER_ERROR(OB_ERR_DEPENDENT_BY_GENERATED_COLUMN, orig_column_name.length(), orig_column_name.ptr());
    } else {
      ret = OB_ERR_DEPENDENT_BY_FUNCTIONAL_INDEX;
      LOG_USER_ERROR(OB_ERR_DEPENDENT_BY_FUNCTIONAL_INDEX, orig_column_name.length(), orig_column_name.ptr());
    }
  } else if (OB_FAIL(check_is_drop_partition_key(orig_table_schema, *orig_column_schema, schema_guard))) {
  } else if (is_last_drop_column && column_count < ObTableSchema::MIN_COLUMN_COUNT) {
    ret = OB_CANT_REMOVE_ALL_FIELDS;
    LOG_USER_ERROR(OB_CANT_REMOVE_ALL_FIELDS);
  } else if (orig_column_schema->is_rowkey_column()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "drop rowkey column is");
  }
  return ret;
}

int ObDDLService::check_is_drop_partition_key(
    const share::schema::ObTableSchema &orig_table_schema,
    const ObColumnSchemaV2 &to_drop_column,
    ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  bool is_tbl_partition_key = false;
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  
  const uint64_t to_drop_column_id = to_drop_column.get_column_id();
  const ObPartitionOption &part_option = orig_table_schema.get_part_option();
  const ObString &part_func_str = part_option.get_part_func_expr_str();
  if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else if (!part_func_str.empty()/*nonempty means user-defined part key*/ && OB_FAIL(orig_table_schema.is_tbl_partition_key(to_drop_column_id, is_tbl_partition_key))) {
  } else {
    // to check whether the column is the partition key of the global index.
    for (int64_t idx = 0; OB_SUCC(ret) && !is_tbl_partition_key && idx < simple_index_infos.count(); idx++) {
      const ObTableSchema *index_schema = nullptr;
      const uint64_t index_tid = simple_index_infos.at(idx).table_id_;
      if (OB_FAIL(schema_guard.get_table_schema( index_tid, index_schema))) {
      } else if (OB_ISNULL(index_schema)) {
        ret = OB_TABLE_NOT_EXIST;
      } else if (index_schema->is_global_index_table()) {
        const ObPartitionOption &part_option = index_schema->get_part_option();
        const ObString &part_func_str = part_option.get_part_func_expr_str();
        if (!part_func_str.empty()/*nonempty means user-defined part key*/
            && OB_FAIL(index_schema->is_tbl_partition_key(to_drop_column_id, is_tbl_partition_key))) {
        }
      }
    }
  }
  if (OB_SUCC(ret) && is_tbl_partition_key) {
    ret = OB_ERR_DEPENDENT_BY_PARTITION_FUNC;
    LOG_USER_ERROR(OB_ERR_DEPENDENT_BY_PARTITION_FUNC,
                  to_drop_column.get_column_name_str().length(),
                  to_drop_column.get_column_name_str().ptr());
  }
  return ret;
}

// to check whether the dropped column is related to constraint, and check can drop the column.
int ObDDLService::check_drop_column_with_drop_constraint(
    const obcall::ObAlterTableArg &alter_table_arg,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &orig_table_schema,
    const common::ObIArray<uint64_t> &drop_cols_id_arr)
{
  int ret = OB_SUCCESS;

  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  const ObAlterTableArg::AlterConstraintType type = alter_table_arg.alter_constraint_type_;
  if (OB_FAIL(check_can_alter_table_constraints(type, schema_guard, orig_table_schema, alter_table_schema))) {
  } else {
    FOREACH_CNT_X(dropped_col, drop_cols_id_arr, OB_SUCC(ret)) {
      for (ObTableSchema::const_constraint_iterator iter = orig_table_schema.constraint_begin(); OB_SUCC(ret) &&
        iter != orig_table_schema.constraint_end(); iter++) {
        if (CONSTRAINT_TYPE_CHECK != (*iter)->get_constraint_type()) {
        } else if (0 == (*iter)->get_column_cnt()) {
        } else {
          const ObString &cst_name = (*iter)->get_constraint_name_str();
          for (ObConstraint::const_cst_col_iterator cst_col_iter = (*iter)->cst_col_begin();
            OB_SUCC(ret) && (cst_col_iter != (*iter)->cst_col_end()); ++cst_col_iter) {
            if (*cst_col_iter == *dropped_col) {
              // the dropped column is related to check constraint.
              const ObString &dropped_column_name = orig_table_schema.get_column_schema(*dropped_col)->get_column_name_str();
              ObConstraint* const* res = std::find_if(alter_table_schema.constraint_begin(), alter_table_schema.constraint_end(), [&cst_name](const ObConstraint* cst)
                             { return 0 == cst_name.case_compare(cst->get_constraint_name_str()); });
              if (alter_table_schema.constraint_end() == res) {
                  ret = OB_ERR_DROP_COL_REFERENCED_MULTI_COLS_CONSTRAINT;
                  LOG_USER_ERROR(OB_ERR_DROP_COL_REFERENCED_MULTI_COLS_CONSTRAINT,
                                 cst_name.length(), cst_name.ptr(), dropped_column_name.length(),
                                 dropped_column_name.ptr());
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

// To be compatible with Mysql 5.6 and 8.0, follwing behavior on child table are allowed on OB 4.0:
// 1. drop foreign key non-related columns and drop any foreign key in single stmt;
// 2. drop the foreign key and its' some/all related columns in single stmt.
// 3. drop foreign key at the same time when dropping fk-related column is checked by ObAlterTableArg.
// Notice that, drop fk related column on parent table has been processed in phase ddl resolver.
// Here, only need to report OB_ERR_ALTER_COLUMN_FK if drop foreign key related columns without drop the fk.
int ObDDLService::check_drop_column_with_drop_foreign_key(
    const obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    const common::ObIArray<uint64_t> &drop_cols_id_arr)
{
  int ret = OB_SUCCESS;
  FOREACH_CNT_X(dropped_col, drop_cols_id_arr, OB_SUCC(ret)) {
    // 1. to iter all foreign keys related to the dropped column.
    const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema.get_foreign_key_infos();
    for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      const ObForeignKeyInfo &fk_info = foreign_key_infos.at(i);
      const ObString &curr_fk_name = fk_info.foreign_key_name_;
      if (fk_info.child_table_id_ == orig_table_schema.get_table_id()) {
        bool is_drop_child_col = false;
        FOREACH_CNT_X(col_id, fk_info.child_column_ids_, OB_SUCC(ret) && !is_drop_child_col) {
          if (*dropped_col == *col_id) {
            is_drop_child_col = true;
          }
        }
        if (is_drop_child_col) {
          // 2. to check whether to drop the related foreign key.
          bool is_drop_curr_fk = false;
          const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
          for (int64_t i = 0; OB_SUCC(ret) && !is_drop_curr_fk && i < index_arg_list.size(); ++i) {
            ObIndexArg *index_arg = const_cast<ObIndexArg *>(index_arg_list.at(i));
            if (OB_ISNULL(index_arg)) {
              ret = OB_INVALID_ARGUMENT;
            } else if (ObIndexArg::DROP_FOREIGN_KEY != index_arg->index_action_type_) {
              ret = OB_INVALID_ARGUMENT;
            } else {
              const ObDropForeignKeyArg *drop_foreign_key_arg = static_cast<ObDropForeignKeyArg *>(index_arg);
              if (0 == curr_fk_name.case_compare(drop_foreign_key_arg->foreign_key_name_)) {
                is_drop_curr_fk = true;
              }
            }
          }
          // 3. drop child column of fk, but the fk is not dropped, should report error.
          if (OB_FAIL(ret)) {
          } else if (!is_drop_curr_fk) {
            const ObString &column_name = orig_table_schema.get_column_schema(*dropped_col)->get_column_name_str();
            ret = OB_ERR_ALTER_COLUMN_FK;
            LOG_USER_ERROR(OB_ERR_ALTER_COLUMN_FK, column_name.length(), column_name.ptr());
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::delete_column_from_schema(obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObSchemaGetterGuard schema_guard;
    AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
    
    const ObString &orig_database_name = alter_table_schema.get_origin_database_name();
    const ObString &orig_table_name = alter_table_schema.get_origin_table_name();
    ObTableSchema new_table_schema;
    const ObTableSchema *orig_table_schema = nullptr;
    const ObServerRuntimeSchema *runtime_schema = nullptr;
    schema_guard.set_session_id(alter_table_arg.session_id_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);

    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
    } else if (OB_ISNULL(runtime_schema)) {
      ret =  OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_table_schema(
        orig_database_name,
        orig_table_name,
        false,  // is_index
        orig_table_schema))) {
    } else if (OB_ISNULL(orig_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(new_table_schema.assign(*orig_table_schema))) {
    } else {
      ObDDLSQLTransaction trans(schema_service_);
      int64_t refreshed_schema_version = 0;
      new_table_schema.set_in_offline_ddl_white_list(true);
      if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (OB_FAIL(drop_constraint_caused_by_drop_column(alter_table_arg, schema_guard, *orig_table_schema, new_table_schema, ddl_operator, trans))) {
      } else if (OB_FAIL(delete_column_from_schema_in_trans(alter_table_schema, schema_guard, *orig_table_schema, new_table_schema,
          ddl_operator, trans))) {
      } else {
        ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
        if (OB_FAIL(ddl_operator.update_table_attribute(new_table_schema,
                                                        trans,
                                                        operation_type,
                                                        &alter_table_arg.ddl_stmt_str_))) {
        }
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(delete_auto_increment_attribute(orig_table_schema, new_table_schema, alter_table_schema))) {
        } else if (OB_FAIL(publish_schema())) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::delete_column_from_schema_in_trans(
    const AlterTableSchema &alter_table_schema,
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  int64_t new_schema_version = OB_INVALID_VERSION;
  ObTableSchema::const_column_iterator it = nullptr;
  AlterColumnSchema *alter_column_schema = nullptr;
  for (it = alter_table_schema.column_begin(); OB_SUCC(ret) && it != alter_table_schema.column_end(); it++) {
    if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      
      const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
      const ObColumnSchemaV2 *orig_column_schema = orig_table_schema.get_column_schema(orig_column_name);
      if (OB_ISNULL(orig_column_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ddl_operator.update_prev_id_for_delete_column(orig_table_schema,
          new_table_schema, *orig_column_schema, trans))) {
      } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else if (OB_FAIL(ddl_operator.delete_single_column(trans, new_schema_version, new_table_schema, orig_column_name))) {
      } else {
        LOG_INFO("delete column from schema", K(orig_column_name));
      }
    }
  }
  return ret;
}

int ObDDLService::delete_auto_increment_attribute(
    const ObTableSchema *orig_table_schema,
    ObTableSchema &new_table_schema,
    AlterTableSchema &alter_table_schema)
{
  int ret = OB_SUCCESS;
  
  uint64_t table_id  = new_table_schema.get_table_id();
  uint64_t part_num  = new_table_schema.get_all_part_num();
  // drop auto-increment attr in drop column
  ObAutoincrementService &autoinc_service = ObAutoincrementService::get_instance();
  if (0 != orig_table_schema->get_autoinc_column_id()
      && 0 == new_table_schema.get_autoinc_column_id()) {
    LOG_INFO("begin to clear local auto-increment cache",
        K(table_id), K(part_num),
        K(orig_table_schema->get_autoinc_column_id()));
    if (OB_FAIL(autoinc_service.clear_autoinc_cache(table_id,
        orig_table_schema->get_autoinc_column_id()))) {
    }
  }
  // sync sync_value(auto_increment)
  uint64_t auto_increment = alter_table_schema.get_auto_increment();
  if (OB_SUCC(ret)) {
    if (new_table_schema.get_autoinc_column_id() > 0 && auto_increment > 0) {
      LOG_INFO("begin to sync auto_increment",
          K(table_id), K(part_num), K(auto_increment));
      if (OB_FAIL(autoinc_service.sync_auto_increment(
          new_table_schema,
          0 == auto_increment ? 0 : auto_increment - 1))) {
      }
    }
  }
  return ret;
}

// rename and remap all index tables.
int ObDDLService::remap_index_tablets_to_new_indexs(
    obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObSArray<ObTableSchema> &table_schemas,
    common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  int64_t new_schema_version = OB_INVALID_VERSION;
  
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObSEArray<ObAuxTableMetaInfo, 16>simple_index_infos;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      const ObTableSchema *index_table_schema = nullptr;
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        ret = OB_TABLE_NOT_EXIST;
      } else {
        ObString new_index_table_name;
        HEAP_VAR(ObTableSchema, new_index_table_schema) {
          if (OB_FAIL(new_index_table_schema.assign(*index_table_schema))) {
          } else if (OB_FAIL(gen_new_index_table_name(index_table_schema->get_table_name_str(),
                                                      orig_table_schema.get_table_id(),
                                                      hidden_table_schema.get_table_id(),
                                                      alter_table_arg.allocator_,
                                                      new_index_table_name))) {
          } else {
            uint64_t new_index_tid = OB_INVALID_ID;
            const ObString *ddl_stmt_str = nullptr;
            const bool need_sync_schema_version = true;
            const bool is_truncate_table = false;
            if (OB_FAIL(schema_service->fetch_new_table_id(new_index_tid))) {
            } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
            } else {
              new_index_table_schema.set_table_id(new_index_tid);
              new_index_table_schema.set_data_table_id(hidden_table_schema.get_table_id());
              new_index_table_schema.set_table_name(new_index_table_name);
              new_index_table_schema.set_schema_version(new_schema_version);
              new_index_table_schema.set_tablet_id(index_table_schema->get_tablet_id());
              new_index_table_schema.set_in_offline_ddl_white_list(true);
              new_index_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_NORMAL);
              if (OB_FAIL(schema_service->get_table_sql_service().create_table(new_index_table_schema,
                                                                               trans,
                                                                               ddl_stmt_str,
                                                                               need_sync_schema_version,
                                                                               is_truncate_table))) {
              } else if (OB_FAIL(table_schemas.push_back(new_index_table_schema))) {
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

// remap and rename index tables, and then take effect.
int ObDDLService::swap_orig_and_hidden_table_state(
    obcall::ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    ObSArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    HEAP_VARS_2((ObTableSchema, new_orig_table_schema),
                (ObTableSchema, new_hidden_table_schema)) {
      ObSEArray<ObAuxTableMetaInfo, 16> orig_simple_index_infos;
      if (OB_FAIL(new_orig_table_schema.assign(orig_table_schema))
                || OB_FAIL(new_hidden_table_schema.assign(hidden_table_schema))) {
      } else if (OB_FAIL(orig_table_schema.get_simple_index_infos(
                 orig_simple_index_infos))) {
      } else {
        // if the original table is a parent table, after swap the status of the two tables
        // need to rename the original fk name to the newly generated hidden fk name , and then
        // rename the newly generated hidden fk name to the original fk name on the child table
        if (orig_table_schema.is_parent_table()) {
          if (OB_FAIL(swap_all_child_table_fk_name(orig_table_schema,
                                                   hidden_table_schema,
                                                   schema_guard,
                                                   trans,
                                                   alter_table_arg.allocator_))) {
          }
        }
        if (OB_SUCC(ret) && alter_table_arg.need_rebuild_trigger_) {
          if (OB_FAIL(ObPLDDLService::rebuild_triggers_on_hidden_table(orig_table_schema,
                                                                       hidden_table_schema,
                                                                       schema_guard,
                                                                       ddl_operator,
                                                                       trans))) {
          }
        }

        if (OB_SUCC(ret)) {
          ObTableSchema tmp_schema;
          for (int64_t i = 0; OB_SUCC(ret) && i < orig_simple_index_infos.count(); i++) {
            tmp_schema.reset();
            const ObTableSchema *orig_index_table_schema = nullptr;
            if (OB_FAIL(schema_guard.get_table_schema(
                        orig_simple_index_infos.at(i).table_id_, orig_index_table_schema))) {
            } else if (OB_ISNULL(orig_index_table_schema)) {
              ret = OB_TABLE_NOT_EXIST;
            } else if (OB_FAIL(tmp_schema.assign(*orig_index_table_schema))) {
            } else {
              tmp_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
              if (OB_FAIL(table_schemas.push_back(tmp_schema))) {
              }
            }
          }
          if (OB_SUCC(ret)) {
            new_orig_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
            new_hidden_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_OFFLINE_DDL);
            new_orig_table_schema.set_table_name(hidden_table_schema.get_table_name_str());
            new_hidden_table_schema.set_table_name(orig_table_schema.get_table_name_str());
            if (OB_FAIL(table_schemas.push_back(new_orig_table_schema))
                || OB_FAIL(table_schemas.push_back(new_hidden_table_schema))) {
            }
          }
        }
        for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
          const ObString *ddl_stmt_str = nullptr;
          ObTableSchema &tmp_schema = table_schemas.at(i);
          ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
          tmp_schema.set_in_offline_ddl_white_list(true);
          if (tmp_schema.get_table_id() == orig_table_schema.get_table_id()) {
            ddl_stmt_str = &alter_table_arg.ddl_stmt_str_;
          }
          if (OB_FAIL(ddl_operator.update_table_attribute(tmp_schema,
                                                          trans,
                                                          operation_type,
                                                          ddl_stmt_str))) {
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::remap_index_tablets_and_take_effect(
    obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  ObSArray<uint64_t> index_ids;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObSArray<ObTableSchema> table_schemas;
    ObSchemaGetterGuard schema_guard;
    const ObTableSchema *orig_table_schema = nullptr;
    const ObTableSchema *hidden_table_schema = nullptr;
    schema_guard.set_session_id(alter_table_arg.session_id_);
    int64_t refreshed_schema_version = 0;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,
                                                        schema_guard,
                                                        orig_table_schema,
                                                        hidden_table_schema))) {
    } else if (OB_FAIL(remap_index_tablets_to_new_indexs(alter_table_arg,
                                                          *orig_table_schema,
                                                          *hidden_table_schema,
                                                          schema_guard,
                                                          table_schemas,
                                                          trans))) {
    } else if (OB_FAIL(swap_orig_and_hidden_table_state(alter_table_arg,
                                                        *orig_table_schema,
                                                        *hidden_table_schema,
                                                        schema_guard,
                                                        ddl_operator,
                                                        trans,
                                                        table_schemas))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(publish_schema())) {
  }
  return ret;
}

int ObDDLService::switch_index_name_and_status_for_vec_index_table(obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;


  const int64_t old_index_id = alter_table_arg.table_id_;
  const int64_t new_index_id = alter_table_arg.hidden_table_id_;
  
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  if (OB_FAIL(check_inner_stat())) {
  } else if (old_index_id == OB_INVALID_ID || new_index_id == OB_INVALID_ID) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    const ObTableSchema *old_table_schema = NULL;
    const ObTableSchema *new_table_schema = NULL;
    ObSchemaGetterGuard schema_guard;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    schema_guard.set_session_id(alter_table_arg.session_id_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( old_index_id, old_table_schema))) {
    } else if (OB_ISNULL(old_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!old_table_schema->is_vec_index() || !old_table_schema->is_vec_domain_index()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_table_schema( new_index_id, new_table_schema))) {
    } else if (OB_ISNULL(new_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!new_table_schema->is_vec_index() || !new_table_schema->is_vec_domain_index()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (old_table_schema->get_database_id() != new_table_schema->get_database_id()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (old_table_schema->get_data_table_id() != new_table_schema->get_data_table_id()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const int64_t database_id = old_table_schema->get_database_id();
      const int64_t data_table_id = old_table_schema->get_data_table_id();
      const bool is_index = true;
      ObString old_domain_index_name = old_table_schema->get_table_name_str();
      ObString new_domain_index_name = new_table_schema->get_table_name_str();
      ObArray<ObString> new_table_names;
      ObArray<ObString> old_table_names;
      const int64_t unused_id = 1;    // not set OB_INVALID_ID for sava check
      const int64_t EXPECTED_HNSW_UPDATE_TABLE_CNT = 7;    // 3 old index table + 3 new index table + 1 data data
      const int64_t EXPECTED_IVFFLAT_UPDATE_TABLE_CNT = 7;    // 3 old index table + 3 new index table + 1 data data
      const int64_t EXPECTED_IVFSQ8_UPDATE_TABLE_CNT = 9;    // 4 old index table + 4 new index table + 1 data data
      const int64_t EXPECTED_IVFPQ_UPDATE_TABLE_CNT = 9;    // 4 old index table + 4 new index table + 1 data data
      int64_t update_table_cnt = 0;
      const ObIndexType index_type = old_table_schema->get_index_type();
      if (share::schema::is_vec_hnsw_index(index_type)) {
        update_table_cnt = EXPECTED_HNSW_UPDATE_TABLE_CNT;
      } else if (share::schema::is_vec_ivfflat_index(index_type)) {
        update_table_cnt = EXPECTED_IVFFLAT_UPDATE_TABLE_CNT;
      } else if (share::schema::is_vec_ivfsq8_index(index_type)) {
        update_table_cnt = EXPECTED_IVFSQ8_UPDATE_TABLE_CNT;
      } else if (share::schema::is_vec_ivfpq_index(index_type)) {
        update_table_cnt = EXPECTED_IVFPQ_UPDATE_TABLE_CNT;
      }
      SMART_VAR(ObSArray<ObTableSchema>, table_schemas) {
        if (OB_FAIL(ObVectorIndexUtil::generate_switch_index_names(old_domain_index_name,
                                                                   new_domain_index_name,
                                                                   index_type,
                                                                   allocator,
                                                                   old_table_names,
                                                                   new_table_names))) {
        } else if (OB_FAIL(ObVectorIndexUtil::update_index_tables_status(database_id,
                                                                         old_table_names,
                                                                         new_table_names,
                                                                         ddl_operator,
                                                                         schema_guard,
                                                                         trans,
                                                                         table_schemas))) {
        } else if (OB_FAIL(ObVectorIndexUtil::update_index_tables_attributes(database_id,
                                                                             data_table_id,
                                                                             update_table_cnt,
                                                                             old_table_names,
                                                                             new_table_names,
                                                                             ddl_operator,
                                                                             schema_guard,
                                                                             trans,
                                                                             table_schemas))) {
        }
      } // end smart_var table_schemas
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(publish_schema())) {
  }
  return ret;
}

int ObDDLService::update_autoinc_schema(obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObSchemaGetterGuard schema_guard;
    AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
    
    uint64_t table_id = alter_table_schema.get_table_id();
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);
    ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
    const ObTableSchema *curr_table_schema;
    ObTableSchema new_table_schema;
    int64_t refreshed_schema_version = 0;
    ObAutoincrementService &auto_inc_service = ObAutoincrementService::get_instance();

    if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( table_id, curr_table_schema))) {
    } else if (OB_ISNULL(curr_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_UNLIKELY(curr_table_schema->get_table_state_flag() != ObTableStateFlag::TABLE_STATE_OFFLINE_DDL)) {
      ret = OB_NO_NEED_UPDATE;
    } else if (OB_FAIL(new_table_schema.assign(*curr_table_schema))) {
    } else {
      ObTableSchema::const_column_iterator iter = alter_table_schema.column_begin();
      ObTableSchema::const_column_iterator iter_end = alter_table_schema.column_end();
      AlterColumnSchema *alter_column_schema = nullptr;
      ObColumnSchemaV2 *new_column_schema = nullptr;
      int64_t alter_column_num = 0;
      new_table_schema.set_in_offline_ddl_white_list(true);
      new_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_NORMAL);
      for(; OB_SUCC(ret) && iter != iter_end; iter++) {
        if (alter_column_num != 0 || OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*iter))) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
          const ObColumnSchemaV2 *curr_column_schema = curr_table_schema->get_column_schema(orig_column_name);
          const bool need_del_stat = false;
          new_column_schema = new_table_schema.get_column_schema(orig_column_name);
          if (OB_ISNULL(new_column_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_ISNULL(curr_column_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            new_column_schema->set_autoincrement(alter_column_schema->is_autoincrement());
            new_column_schema->set_nullable(alter_column_schema->is_nullable());
            new_table_schema.set_auto_increment(alter_table_schema.get_auto_increment());
            new_table_schema.set_autoinc_column_id(alter_column_schema->get_column_id());

            // we need clear inner autoinc when add autoinc attribute bug/53305960
            if (new_column_schema->is_autoincrement() && !curr_column_schema->is_autoincrement()) {
              if (OB_FAIL(ddl_operator.try_reinit_autoinc_row(new_table_schema, trans))) {
              }
            }
            if (FAILEDx(ddl_operator.update_single_column(trans,
                                                          *curr_table_schema,
                                                          new_table_schema,
                                                          *new_column_schema,
                                                          need_del_stat))) {
            }
          }
          alter_column_num++;
        }
      }

      if (OB_SUCC(ret)) {
        const bool is_commit = alter_column_num == 1;
        if (OB_FAIL(ddl_operator.update_table_attribute(new_table_schema,
                                                        trans,
                                                        operation_type,
                                                        is_commit ? &alter_table_arg.ddl_stmt_str_ : nullptr))) {
        }
      }

      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(publish_schema())) {
      }
    }
  }
  if (OB_NO_NEED_UPDATE == ret) {
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObDDLService::lock_partitions(ObMySQLTransaction &trans,
                                  const ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  ObTabletIDArray tablet_ids;
  
  const int64_t table_id = table_schema.get_table_id();
  // skip those type table for lock table
  if (!table_schema.has_tablet()
      || table_schema.is_aux_table()
      || table_schema.is_sys_table()) {
  } else if (OB_FAIL(table_schema.get_tablet_ids(tablet_ids))) {
  } else if (OB_FAIL(lock_tablets(trans, table_id, tablet_ids))) {
  }
  return ret;
}

int ObDDLService::lock_tablets(ObMySQLTransaction &trans,
                               const int64_t table_id,
                               const ObTabletIDArray &tablet_ids)
{
  int ret = OB_SUCCESS;
  const int64_t timeout = 0;

  common::sqlclient::ObISQLConnection *conn = trans.get_connection();
  if (OB_ISNULL(conn)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    LOG_INFO("lock tablet", KR(ret), K(tablet_ids), K(table_id), KP(conn));
    if (OB_FAIL(ObInnerConnectionLockUtil::lock_tablet(table_id,
                                                          tablet_ids,
                                                          EXCLUSIVE,
                                                          timeout,
                                                          conn))) {
    }
  }
  return ret;
}

int ObDDLService::lock_table(ObMySQLTransaction &trans,
                             const ObSimpleTableSchemaV2 &table_schema,
                             const ObTableLockOwnerID owner_id,
                             const ObTableLockPriority lock_priority,
                             const int64_t timeout_us)
{
  int ret = OB_SUCCESS;

  const uint64_t table_id = table_schema.get_table_id();
  
  common::sqlclient::ObISQLConnection *conn = trans.get_connection();
  // skip those type table for lock table
  if (!table_schema.has_tablet()
      || table_schema.is_aux_table()
      || table_schema.is_sys_table()) {
  } else if (OB_ISNULL(conn)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    LOG_INFO("lock table", KR(ret), K(table_id), K(owner_id),
             K(lock_priority), K(timeout_us), KP(conn));
    if (OB_FAIL(ObInnerConnectionLockUtil::lock_table(table_id,
                                                      EXCLUSIVE,
                                                      timeout_us,
                                                      conn,
                                                      owner_id,
                                                      lock_priority))) {
    }
  }
  return ret;
}

// this interface only used for drop and purge database
int ObDDLService::lock_tables_of_database_for_drop(
                  const ObDatabaseSchema &database_schema,
                  ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  
  const uint64_t database_id = database_schema.get_database_id();
  ObArray<const ObSimpleTableSchemaV2*> table_schemas;
  if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schemas_in_database(database_id,
                                                                table_schemas))) {
  } else {
    const ObSimpleTableSchemaV2 *table_schema = NULL;
    for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
      table_schema = table_schemas.at(i);
      if (OB_ISNULL(table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!table_schema->check_can_do_ddl()) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(lock_table(trans, *table_schema))) {
      }
    }
  }
  return ret;
}

int ObDDLService::check_aux_index_schema_exist(const obcall::ObCreateIndexArg &arg,
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema *data_schema,
    bool &is_exist,
    const ObTableSchema *&index_schema)
{
  int ret = OB_SUCCESS;
  is_exist = false;
  index_schema = nullptr;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  ObIndexType index_type = arg.index_type_;
  ObString index_table_name;
  if (!arg.is_valid() ||
      OB_ISNULL(data_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                                                           data_schema->get_table_id(),
                                                           arg.index_name_,
                                                           index_table_name))) {
  } else if (share::schema::is_fts_or_multivalue_index(index_type)
             || share::schema::is_vec_index(index_type)) {
    const uint64_t database_id = data_schema->get_database_id();
    if (OB_FAIL(schema_guard.get_table_schema(
                                              database_id,
                                              index_table_name,
                                              true/*is_index*/,
                                              index_schema,
                                              arg.is_offline_rebuild_/*with_hidden_flag*/,
                                              true/*is_built_in_index*/))) {
    }

    if (OB_SUCC(ret) && OB_ISNULL(index_schema)) {
      if (OB_FAIL(schema_guard.get_table_schema(
                                                database_id,
                                                index_table_name,
                                                true/*is_index*/,
                                                index_schema,
                                                arg.is_offline_rebuild_/*with_hidden_flag*/,
                                                false/*is_built_in_index*/))) {
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_NOT_NULL(index_schema)) {
      if (index_schema->get_index_type() == index_type) {
        is_exist = true;
        LOG_INFO("fts index aux table already exist, no need to generate",
            K(index_table_name), K(index_schema->get_index_type()), K(index_type));
      } else {
        ret = OB_ERR_KEY_NAME_DUPLICATE;
      }
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLService::generate_aux_index_schema_(ObSchemaGetterGuard &schema_guard,
    ObCreateIndexArg &create_index_arg,
    ObTableSchema &nonconst_data_schema,
    const ObTableSchema *data_schema,
    ObIArray<ObColumnSchemaV2*> &gen_columns,
    ObDDLSQLTransaction &trans,
    const uint64_t data_format_version,
    ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;
  if (!create_index_arg.is_valid() ||
      OB_ISNULL(data_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObIndexBuilder index_builder(*this);
    const bool global_index_without_column_info = true;
    bool need_alter_data_table_lob_inrow_threshold = false;
    if (create_index_arg.is_rebuild_index_) {
      if (OB_FAIL(ObVectorIndexUtil::generate_index_schema_from_exist_table(trans,
                                                                            schema_guard,
                                                                            *this,
                                                                            create_index_arg,
                                                                            *data_schema,
                                                                            index_schema))) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (!create_index_arg.is_rebuild_index_ &&
               OB_FAIL(index_builder.generate_schema(create_index_arg,
                                              nonconst_data_schema,
                                              global_index_without_column_info,
                                              true/*generate_id*/,
                                              index_schema))) {
    } else if (ObVectorIndexUtil::should_set_max_lob_inrow_threshold_for_async_index(
                   nonconst_data_schema, index_schema.get_index_type(), index_schema.get_index_params())
               && FALSE_IT(nonconst_data_schema.set_lob_inrow_threshold(OB_MAX_LOB_INROW_THRESHOLD_FOR_VEC_ASYNC_INDEX))) {
    } else if (FALSE_IT(need_alter_data_table_lob_inrow_threshold =
                   nonconst_data_schema.get_lob_inrow_threshold() != data_schema->get_lob_inrow_threshold())) {
    } else if (create_index_arg.is_offline_rebuild_){
      index_schema.set_in_offline_ddl_white_list(true);
      nonconst_data_schema.set_in_offline_ddl_white_list(true);
    }
    // create empty major for table 3,4
    if (OB_FAIL(ret)) {
    } else if (index_schema.is_vec_delta_buffer_type() || index_schema.is_hybrid_vec_index_log_type() || index_schema.is_vec_index_id_type()) {
      index_schema.set_index_status(INDEX_STATUS_AVAILABLE);
    }
    // for post-create hybrid vector index
    if (OB_FAIL(ret)) {
    } else if (gen_columns.empty()) {
      // do nothing, skip
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      bool is_add_hybrid_embedded_vec_column = false;
      const bool has_lob_in_origin_table = data_schema->has_lob_aux_table();
      bool is_add_lob = false;
      for (int64_t i = 0; OB_SUCC(ret) && i < gen_columns.count(); ++i) {
        ObColumnSchemaV2 *new_column_schema = gen_columns.at(i);
        if (OB_ISNULL(new_column_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (new_column_schema->is_hybrid_embedded_vec_column()) {
          is_add_hybrid_embedded_vec_column = true;
        }
      }
      if (!has_lob_in_origin_table && is_add_hybrid_embedded_vec_column &&
          OB_FAIL(create_aux_lob_table_if_need(nonconst_data_schema, schema_guard, ddl_operator, trans,
                                               true/*need_sync_schema_version*/, is_add_lob, is_add_hybrid_embedded_vec_column))) {
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(sql::command::validate_heap_index_partition_coverage(nonconst_data_schema, index_schema))) {
    } else if (gen_columns.empty() && need_alter_data_table_lob_inrow_threshold) {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.alter_table_options(schema_guard,
                                                   nonconst_data_schema,
                                                   *data_schema,
                                                   false,
                                                   trans))) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (gen_columns.empty()) {
      if (OB_FAIL(create_index_table(create_index_arg,
                                     data_format_version,
                                     false, /*is_table_empty*/
                                     index_schema,
                                     trans))) {
      }
    } else {
      if (OB_FAIL(create_inner_expr_index(trans,
                                          *data_schema,
                                          data_format_version,
                                          create_index_arg,
                                          false, /*is_table_empty*/
                                          nonconst_data_schema,
                                          gen_columns,
                                          index_schema))) {
      }
    }
  }
  return ret;
}

int ObDDLService::create_aux_index_task_(
    const ObTableSchema *data_schema,
    const ObTableSchema *idx_schema,
    ObCreateIndexArg &create_index_arg,
    ObArenaAllocator &allocator,
    const int64_t parent_task_id,
    const uint64_t data_format_version,
    ObDDLSQLTransaction &trans,
    ObDDLTaskRecord &task_record,
    const int64_t snapshot_version)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(data_schema) ||
      OB_ISNULL(idx_schema) ||
      OB_ISNULL(GCTX.sql_proxy_) ||
      !create_index_arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    bool need_partitioned = idx_schema->is_storage_local_index_table() &&
                            idx_schema->is_partitioned_table();
    ObCreateDDLTaskParam param(need_partitioned ? ObDDLType::DDL_CREATE_PARTITIONED_LOCAL_INDEX : ObDDLType::DDL_CREATE_INDEX,
                               data_schema,
                               idx_schema,
                               0/*object_id*/,
                               idx_schema->get_schema_version(),
                               create_index_arg.parallelism_,
                               &allocator,
                               &create_index_arg,
                               parent_task_id);
    param.data_format_version_ = data_format_version;
    param.ddl_need_retry_at_executor_ = (share::schema::is_rowkey_doc_aux(create_index_arg.index_type_) || share::schema::is_vec_rowkey_vid_type(create_index_arg.index_type_))
                                        && !create_index_arg.is_offline_rebuild_;
    param.new_snapshot_version_ = snapshot_version;
    if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
      if (OB_ENTRY_EXIST == ret) {
        trans.reset_last_error();
        ret = OB_SUCCESS;
      } else {
      }
    }
  }
  return ret;
}

int ObDDLService::create_aux_index(
    const obcall::ObCreateAuxIndexArg &arg,
    obcall::ObCreateAuxIndexRes &result)
{
  int ret = OB_SUCCESS;
  
  const uint64_t data_table_id = arg.data_table_id_;
  int64_t index_status = ObIndexStatus::INDEX_STATUS_NOT_FOUND;
  ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
  SMART_VARS_2((obcall::ObCreateIndexArg, create_index_arg),
               (ObTableSchema, nonconst_data_schema)) {
    ObDDLSQLTransaction trans(&get_schema_service());
    int64_t refreshed_schema_version = 0;
    const uint64_t data_format_version = DATA_CURRENT_VERSION;
    bool schema_already_exist = false;
    uint64_t index_table_id = OB_INVALID_ID;
    ObSchemaGetterGuard schema_guard;
    const ObTableSchema *data_schema = nullptr;
    const ObTableSchema *idx_schema = nullptr;
    ObSEArray<ObColumnSchemaV2 *, 1> gen_columns;
    ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
    ObDDLTaskRecord task_record;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);

    if (!arg.is_valid()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(&get_sql_proxy(),
                                   refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(
                                                     data_table_id,
                                                     data_schema))) {
    } else if (OB_ISNULL(data_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(nonconst_data_schema.assign(*data_schema))) {
    } else if (OB_FAIL(create_index_arg.assign(arg.create_index_arg_))) {
    } else if (share::schema::is_fts_index(create_index_arg.index_type_)
      && OB_FAIL(ObFtsIndexBuilderUtil::adjust_fts_args(create_index_arg,
                                                        nonconst_data_schema,
                                                        allocator,
                                                        gen_columns))) {
    } else if (share::schema::is_multivalue_index_aux(create_index_arg.index_type_) /* only multivalue index 3rd table run here */
      && OB_FAIL(ObMulValueIndexBuilderUtil::adjust_mulvalue_index_args(create_index_arg,
                                                                        nonconst_data_schema,
                                                                        allocator,
                                                                        gen_columns))) {
    } else if (!create_index_arg.is_rebuild_index_
              && (ObIndexBuilderUtil::is_do_create_dense_vec_index(create_index_arg.index_type_) || is_vec_spiv_index_aux(create_index_arg.index_type_))
              && OB_FAIL(ObVecIndexBuilderUtil::adjust_vec_args(create_index_arg,
                                                                nonconst_data_schema,
                                                                allocator,
                                                                gen_columns))) {
    } else if (!(share::schema::is_fts_index(create_index_arg.index_type_) ||
                share::schema::is_multivalue_index_aux(create_index_arg.index_type_) ||
                share::schema::is_vec_index(create_index_arg.index_type_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_aux_index_schema_exist(arg.create_index_arg_,
                                                     schema_guard,
                                                     data_schema,
                                                     schema_already_exist,
                                                     idx_schema))) {
    } else if (schema_already_exist) {
      if (OB_ISNULL(idx_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (FALSE_IT(index_table_id = idx_schema->get_table_id())) {
      } else if (FALSE_IT(index_status = idx_schema->get_index_status())) {
      } else if (ObIndexStatus::INDEX_STATUS_AVAILABLE == index_status) {
      // 1. index schema exists && index available, fetch index table id
        result.schema_generated_ = true;
        result.aux_table_id_ = index_table_id;
        result.ddl_task_id_ = OB_INVALID_ID; // no need to wait task
      } else if (idx_schema->is_vec_delta_buffer_type() || idx_schema->is_hybrid_vec_index_log_type() || idx_schema->is_vec_index_id_type()) {
        ret = OB_ERR_UNEXPECTED;
      } else { // 2. index schema exists && not available, create ddl task
        result.schema_generated_ = true;
        result.aux_table_id_ = index_table_id;
        bool need_new_snapshot = idx_schema->is_rowkey_doc_id() || idx_schema->is_vec_rowkey_vid_type();
        if (OB_FAIL(create_aux_index_task_(data_schema,
                                           idx_schema,
                                           create_index_arg,
                                           allocator,
                                           arg.task_id_/*parent fts*/,
                                           data_format_version,
                                           trans,
                                           task_record,
                                           need_new_snapshot ? arg.snapshot_version_ : 0))) {
        } else if (FALSE_IT(result.ddl_task_id_ = task_record.task_id_)) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(arg.task_id_, *idx_schema, result.aux_table_id_, result.ddl_task_id_, ObDDLUpdateParentTaskIDType::UPDATE_CREATE_INDEX_ID, allocator, trans))) {
      }
    } else { // 3. index scheme not exist, generate schema && create ddl task
      ObTableSchema index_schema;
      if (OB_FAIL(generate_aux_index_schema_(schema_guard,
                                             create_index_arg,
                                             nonconst_data_schema,
                                             data_schema,
                                             gen_columns,
                                             trans,
                                             data_format_version,
                                             index_schema))) {
      } else if (FALSE_IT(result.schema_generated_ = true)) {
      } else if (FALSE_IT(result.aux_table_id_ = index_schema.get_table_id())) {
      } else if (index_schema.is_vec_delta_buffer_type() || index_schema.is_hybrid_vec_index_log_type() || index_schema.is_vec_index_id_type()) {
        // no need to create ddl task
        result.ddl_task_id_ = OB_INVALID_ID;
      } else if (OB_FAIL(create_aux_index_task_(data_schema,
                                                &index_schema,
                                                create_index_arg,
                                                allocator,
                                                arg.task_id_ /*parent fts*/,
                                                data_format_version,
                                                trans,
                                                task_record))) {
      } else if (FALSE_IT(result.ddl_task_id_ = task_record.task_id_)) {
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(arg.task_id_, index_schema, result.aux_table_id_, result.ddl_task_id_, ObDDLUpdateParentTaskIDType::UPDATE_CREATE_INDEX_ID, allocator, trans))) {
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      } else if (OB_INVALID_ID == result.ddl_task_id_) { // no need to schedule
      } else {
        DEBUG_SYNC(CREATE_AUX_INDEX_TABLE);
        if (OB_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
        }
      }
    }
  }
  LOG_INFO("finish create aux index", K(ret), K(arg), K(result), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  return ret;
}

int ObDDLService::lock_tables_in_recyclebin(const ObDatabaseSchema &database_schema,
                                            ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  ObArray<ObRecycleObject> recycle_objs;
  ObSchemaService *schema_service = nullptr;
  
  const uint64_t database_id = database_schema.get_database_id();
  if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->fetch_recycle_objects_of_db(database_id,
                                                                 trans,
                                                                 recycle_objs))) {
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < recycle_objs.count(); ++i) {
      const ObRecycleObject &recycle_obj = recycle_objs.at(i);
      const ObSimpleTableSchemaV2* table_schema = NULL;
      if (OB_FAIL(schema_guard.get_simple_table_schema(
          recycle_obj.get_table_id(), table_schema))) {
      } else if (OB_ISNULL(table_schema)) {
        ret = OB_TABLE_NOT_EXIST;
        ObCStringHelper helper;
        LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database_schema.get_database_name_str()),
                       helper.convert(recycle_obj.get_object_name()));
      } else if (OB_FAIL(lock_table(trans, *table_schema))) {
      }
    }
  }
  return ret;
}


int ObDDLService::create_index_tablet(const ObTableSchema &index_schema,
                                      ObMySQLTransaction &trans,
                                      share::schema::ObSchemaGetterGuard &schema_guard,
                                      const bool need_check_tablet_cnt,
                                      const uint64_t data_format_version,
                                      const bool is_table_empty)
{
  int ret = OB_SUCCESS;
  
  SCN frozen_scn;
  if (OB_FAIL(check_inner_stat())) {
  } else if (!index_schema.is_index_table() || data_format_version <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
  } else if (is_table_empty && OB_FAIL(ObCreateIndexOnEmptyTableHelper::get_major_frozen_scn( frozen_scn))) {
    // we will create empty major when create index on empty table, so we need to get timestamp as major version to make sure data in the index table is consistent with the data table.
  } else {
    int64_t start_usec = ObTimeUtility::current_time();
    ObTableCreator table_creator(
                   frozen_scn,
                   trans);
    const uint64_t data_table_id = index_schema.get_data_table_id();
    const ObTableSchema *data_table_schema = NULL;
    const bool is_vec_create_empty_major = index_schema.is_vec_delta_buffer_type() || index_schema.is_hybrid_vec_index_log_type() || index_schema.is_vec_index_id_type();

    if (OB_FAIL(table_creator.init(need_check_tablet_cnt))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( data_table_id, data_table_schema))) {
    } else if (OB_ISNULL(data_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    }
    if (OB_FAIL(ret)) {
    } else if (index_schema.is_index_local_storage()) {
      ObSEArray<const share::schema::ObTableSchema*, 1> schemas;
      ObSEArray<bool, 1> need_create_empty_majors;
      if (OB_FAIL(schema_guard.get_table_schema( data_table_id, data_table_schema))) {
      } else if (OB_ISNULL(data_table_schema)) {
        ret = OB_TABLE_NOT_EXIST;
      } else if (OB_FAIL(schemas.push_back(&index_schema))
        || OB_FAIL(need_create_empty_majors.push_back(is_table_empty || is_vec_create_empty_major))) {
      } else if (OB_FAIL(table_creator.add_create_tablets_of_local_aux_tables_arg(
              schemas,
              data_table_schema,
              data_format_version,
              need_create_empty_majors /* add_index, need_create_empty_major_sstable*/))) {
      }
    } else {
      if (OB_FAIL(table_creator.add_create_tablets_of_table_arg(
            index_schema,
            data_format_version,
            is_table_empty /*need_create_empty_major_sstable*/))) {
      }
    }

    // execute create tablet
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(table_creator.execute())) {
    }

    int64_t cost_usec = ObTimeUtility::current_time() - start_usec;
    LOG_INFO("create table partitions cost: ", K(cost_usec));
  }
  return ret;
}

int ObDDLService::check_index_on_foreign_key(const ObTableSchema *index_table_schema,
                                             const common::ObIArray<ObForeignKeyInfo> &foreign_key_infos,
                                             bool &have_index)
{
  int ret = OB_SUCCESS;
  have_index = false;
  if (foreign_key_infos.count() <= 0) {
  } else if (OB_ISNULL(index_table_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const uint64_t index_table_id = index_table_schema->get_table_id();
    for (int64_t i = 0;  OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      if (foreign_key_infos.at(i).ref_cst_id_ == index_table_id) {
        have_index = true;
        break;
      }
    }
  }
  return ret;
}

int ObDDLService::alter_table_index(obcall::ObAlterTableArg &alter_table_arg,
                                    const ObTableSchema &origin_table_schema,
                                    ObTableSchema &new_table_schema,
                                    ObSchemaGetterGuard &schema_guard,
                                    ObDDLOperator &ddl_operator,
                                    ObDDLSQLTransaction &trans,
                                    ObArenaAllocator &allocator,
                                    const uint64_t data_format_version,
                                    const bool is_only_add_index_on_empty_table,
                                    obcall::ObAlterTableRes &res,
                                    ObIArray<ObDDLTaskRecord> &ddl_tasks,
                                    int64_t &new_fetched_snapshot)
{
  int ret = OB_SUCCESS;
  ObIndexBuilder index_builder(*this);
  ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
  common::ObArray<const ObForeignKeyInfo *> drop_parent_table_mock_foreign_key_infos_array;
  ObIArray<obcall::ObDDLRes> &ddl_res_array = res.ddl_res_array_;
  new_fetched_snapshot = 0;
  int64_t max_schema_version = 0;
  auto history = sql::command::new_index_name_history(OB_MAX_COLUMN_NUMBER);
  const sql::command::IndexCatalogNames catalog{*this, origin_table_schema, schema_guard};
  const ObString &table_name = origin_table_schema.get_table_name_str();
  for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.size(); ++i) {
    ObIndexArg *index_arg = index_arg_list.at(i);
    int64_t index_count = new_table_schema.get_index_count();
    int64_t index_aux_count = new_table_schema.get_index_tid_count();
    if (OB_ISNULL(index_arg)) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      if (index_arg->index_action_type_ == ObIndexArg::ADD_INDEX) {
        ObCreateIndexArg *create_index_arg = static_cast<ObCreateIndexArg *>(index_arg);
        const bool is_check_fts_index_conflict = !create_index_arg->is_inner_ && share::schema::is_fts_or_multivalue_index(create_index_arg->index_type_);
        if (is_check_fts_index_conflict && OB_FAIL(check_fts_index_conflict( origin_table_schema.get_table_id()))) {
          if (OB_EAGAIN != ret) {
          }
        } else if (OB_MAX_AUX_TABLE_PER_MAIN_TABLE <= index_aux_count || OB_MAX_INDEX_PER_TABLE <= index_count) {
          ret = OB_ERR_TOO_MANY_KEYS;
          LOG_USER_ERROR(OB_ERR_TOO_MANY_KEYS, OB_MAX_INDEX_PER_TABLE);
          LOG_WARN("too many index or index aux for table!",
                   K(index_count), K(OB_MAX_INDEX_PER_TABLE), K(index_aux_count), K(OB_MAX_AUX_TABLE_PER_MAIN_TABLE));
        }
        if (!new_table_schema.is_partitioned_table()
            && !create_index_arg->index_schema_.is_partitioned_table()) {
          if (INDEX_TYPE_NORMAL_GLOBAL == create_index_arg->index_type_) {
            create_index_arg->index_type_ = INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE;
          } else if (INDEX_TYPE_UNIQUE_GLOBAL == create_index_arg->index_type_) {
            create_index_arg->index_type_ = INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE;
          } else if (INDEX_TYPE_SPATIAL_GLOBAL == create_index_arg->index_type_) {
            create_index_arg->index_type_ = INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE;
          }
        }
        if (OB_SUCC(ret)) {
          if (create_index_arg->index_type_ == INDEX_TYPE_PRIMARY) {
            if (new_table_schema.get_rowkey_column_num() > 0) {
              if (new_table_schema.is_table_without_pk()) {
                ret = OB_NOT_SUPPORTED;
              } else {
                ret = OB_ERR_MULTIPLE_PRI_KEY;
              }
            }
            continue;
          }
        }
        if (OB_FAIL(ret)) {
        } else if (create_index_arg->index_name_.empty()) {
          ret = assign_generated_index_name(*create_index_arg, new_table_schema, *history, schema_guard, allocator);
        } else {
          const ObString &name = create_index_arg->index_name_;
          ret = report_index_name_conflict(sql::command::check_index_add_name(catalog, *history, sql::sql_bytes(name)),
              name, name, table_name);
        }
        if (OB_SUCC(ret)) {
          HEAP_VARS_3((ObTableSchema, index_schema),
                      (obcall::ObCreateIndexArg, my_arg),
                      (obcall::ObCreateIndexArg, tmp_arg)){
            ObArray<ObColumnSchemaV2*> gen_columns;
            bool global_storage = INDEX_TYPE_NORMAL_GLOBAL == create_index_arg->index_type_
                                  || INDEX_TYPE_UNIQUE_GLOBAL == create_index_arg->index_type_
                                  || INDEX_TYPE_SPATIAL_GLOBAL == create_index_arg->index_type_;
            if (global_storage) {
              if (OB_FAIL(ret)) {
              } else if (OB_FAIL(index_schema.assign(create_index_arg->index_schema_))) {
              }
            }
            bool global_index_without_column_info = !create_index_arg->index_schema_.is_partitioned_table();

            common::ObDocIDType doc_id_type = ObDocIDType::INVALID;
            if (OB_FAIL(ret)) {
            } else if (OB_FAIL(ObFtsIndexBuilderUtil::determine_docid_type(origin_table_schema, doc_id_type))) {
            }

            const bool need_rowkey_doc = (doc_id_type == ObDocIDType::TABLET_SEQUENCE);
            bool rowkey_doc_exist = false;
            bool is_generate_rowkey_doc = false;
            if (OB_FAIL(ret)) {
            } else if (OB_FAIL(my_arg.assign(*create_index_arg))) {
            } else if (need_rowkey_doc && share::schema::is_fts_or_multivalue_index(my_arg.index_type_)) {
              if (OB_FAIL(ObFtsIndexBuilderUtil::check_fts_aux_index_schema_exist(new_table_schema,
                                                                                  my_arg,
                                                                                  INDEX_TYPE_ROWKEY_DOC_ID_LOCAL,
                                                                                  schema_guard,
                                                                                  *this,
                                                                                  allocator,
                                                                                  rowkey_doc_exist))) {
              } else if (!rowkey_doc_exist) {
                // 1. generate rowkey doc schema if not exist
                // 2. otherwise generate fts index aux schema
                my_arg.index_type_ = INDEX_TYPE_ROWKEY_DOC_ID_LOCAL;
                is_generate_rowkey_doc = true;
              }
            }

            if (OB_FAIL(ret)) {
            } else if (share::schema::is_fts_index(my_arg.index_type_) &&
                OB_FAIL(ObFtsIndexBuilderUtil::generate_fts_aux_index_name(my_arg, &allocator))) {
            } else if (is_only_add_index_on_empty_table && FALSE_IT(my_arg.index_option_.index_status_ = INDEX_STATUS_AVAILABLE)) {
            } else if (OB_FAIL(ObIndexBuilderUtil::adjust_expr_index_args(
                    my_arg, new_table_schema, allocator, gen_columns))) {
            } else if (is_generate_rowkey_doc &&
                       OB_FAIL(ObDDLLock::lock_table_in_trans(new_table_schema, transaction::tablelock::EXCLUSIVE, trans))) {
            } else if (OB_FAIL(index_builder.generate_schema(my_arg,
                                                             new_table_schema,
                                                             global_index_without_column_info,
                                                             true, /*generate_id*/
                                                             index_schema))) {
            } else if (OB_FAIL(ddl_operator.alter_table_create_index(new_table_schema,
                                                                    gen_columns,
                                                                    index_schema,
                                                                    trans))) {
            } else if (is_only_add_index_on_empty_table
                       && FALSE_IT(max_schema_version = std::max(max_schema_version, index_schema.get_schema_version()))) {
            } else {
              // The index data is stored separately from the main table,
              // the partition needs to be built, and insert ori_schema_version in the outer insert
              if (index_schema.has_tablet()
                  && OB_FAIL(create_index_tablet(index_schema, trans, schema_guard, true/*need_check_tablet_cnt*/, data_format_version, is_only_add_index_on_empty_table))) {
              }

              if (OB_SUCC(ret) && is_generate_rowkey_doc) {
                if (OB_FAIL(ObDDLTaskUtil::write_defensive_and_obtain_snapshot(trans,
                                                                           new_table_schema,
                                                                           index_schema,
                                                                           get_schema_service().get_schema_service(),
                                                                           new_fetched_snapshot))) {
                }
              }

              if (OB_SUCC(ret)) {
                const ObString &name = create_index_arg->index_name_;
                if (OB_FAIL(create_index_arg->index_schema_.assign(index_schema))) {
                } else {
                  ret = report_index_name_conflict(sql::command::record_index_add_name(*history, sql::sql_bytes(name)),
                      name, name, table_name);
                }
              }
            }
          }
        }
      } else if (ObIndexArg::DROP_INDEX == index_arg->index_action_type_) {
        ObDropIndexArg *drop_index_arg = static_cast<ObDropIndexArg *>(index_arg);
        const ObString &index_name = drop_index_arg->index_name_;
        ret = report_index_name_conflict(sql::command::prepare_index_drop_name(*history, sql::sql_bytes(index_name)),
            index_name, index_name, table_name);
        if (OB_SUCC(ret)) {
          const ObTableSchema *index_table_schema = nullptr;
          bool have_index = false;
          const common::ObIArray<ObForeignKeyInfo> &foreign_key_infos = origin_table_schema.get_foreign_key_infos();
          if (OB_FAIL(get_index_schema_by_name(
              origin_table_schema.get_table_id(),
              origin_table_schema.get_database_id(),
              *drop_index_arg,
              schema_guard,
              index_table_schema))) {
          } else if (OB_ISNULL(index_table_schema)) {
            ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
            LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, drop_index_arg->index_name_.length(), drop_index_arg->index_name_.ptr());
          } else if (index_table_schema->is_in_recyclebin()) {
            ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
          } else if (OB_FAIL(check_index_on_foreign_key(index_table_schema,
                                                        foreign_key_infos,
                                                        have_index))) {
          } else if (have_index) {
            if (index_table_schema->is_unique_index()) {
              ret = OB_ERR_ATLER_TABLE_ILLEGAL_FK;
            } else {
              ObString index_name;
              if (OB_FAIL(ObTableSchema::get_index_name(allocator,
                index_table_schema->get_data_table_id(),
                index_table_schema->get_table_name_str(),
                index_name))) {
              } else {
                ret = OB_ERR_ATLER_TABLE_ILLEGAL_FK_DROP_INDEX;
                LOG_USER_ERROR(OB_ERR_ATLER_TABLE_ILLEGAL_FK_DROP_INDEX, index_name.length(), index_name.ptr());
              }
            }
          } else if (!drop_index_arg->is_inner_ && index_table_schema->is_unavailable_index()) {
            ret = OB_NOT_SUPPORTED;
            LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping a building index is");
          } else if (drop_index_arg->is_add_to_scheduler_) {
            if (OB_FAIL(drop_index_to_scheduler_(trans, schema_guard, alter_table_arg.allocator_, origin_table_schema,
                                                 nullptr /*inc_tablet_ids*/, nullptr /*del_tablet_ids*/, drop_index_arg,
                                                 ddl_operator, res, ddl_tasks))) {
            }
          } else {
            if (OB_FAIL(ddl_operator.alter_table_drop_index(
                index_table_schema,
                new_table_schema,
                trans))) {
            }
          }
        }
      } else if (index_arg->index_action_type_ == ObIndexArg::ALTER_INDEX) {
        ObAlterIndexArg *alter_index_arg = static_cast<ObAlterIndexArg *>(index_arg);
        const ObString &index_name = alter_index_arg->index_name_;
        const auto name = sql::sql_bytes(index_name);
        ret = report_index_name_conflict(sql::command::check_index_visibility_name(catalog, *history, name),
            index_name, index_name, table_name);
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(ddl_operator.alter_table_alter_index(
                      origin_table_schema.get_table_id(),
                      origin_table_schema.get_database_id(),
                      *alter_index_arg,
                      trans))) {
        } else {
          ret = report_index_name_conflict(sql::command::record_index_visibility_name(*history, name),
              index_name, index_name, table_name);
        }
      } else if (ObIndexArg::DROP_FOREIGN_KEY == index_arg->index_action_type_) {
        ObDropForeignKeyArg *drop_foreign_key_arg = static_cast<ObDropForeignKeyArg *>(index_arg);
        const ObForeignKeyInfo *parent_table_mock_foreign_key_info = NULL;
        if (OB_FAIL(ddl_operator.alter_table_drop_foreign_key(origin_table_schema, *drop_foreign_key_arg, trans, parent_table_mock_foreign_key_info,
            origin_table_schema.get_in_offline_ddl_white_list()))) {
        } else if (NULL != parent_table_mock_foreign_key_info) {
          if (OB_FAIL(drop_parent_table_mock_foreign_key_infos_array.push_back(parent_table_mock_foreign_key_info))) {
          }
        }
      } else if (ObIndexArg::ALTER_INDEX_PARALLEL == index_arg->index_action_type_) {
        ObAlterIndexParallelArg *alter_index_parallel_arg =
          static_cast<ObAlterIndexParallelArg *>(index_arg);
        bool is_exist = false;
        if (OB_FAIL(check_index_table_exist(origin_table_schema.get_database_id(),
                                    origin_table_schema.get_table_id(),
                                    alter_index_parallel_arg->index_name_,
                                    schema_guard,
                                    is_exist))) {

        } else if (!is_exist) {
          ret = OB_ERR_KEY_DOES_NOT_EXISTS;
          const ObString &index_name = alter_index_parallel_arg->index_name_;
          const ObString &data_table_name = origin_table_schema.get_table_name_str();
          LOG_USER_ERROR(OB_ERR_KEY_DOES_NOT_EXISTS, index_name.length(), index_name.ptr(),
                         data_table_name.length(), data_table_name.ptr());
        } else if (OB_FAIL(ddl_operator.alter_index_table_parallel(
                   origin_table_schema.get_table_id(),
                   origin_table_schema.get_database_id(),
                   *alter_index_parallel_arg,
                   trans))) {
        }
      } else if (ObIndexArg::RENAME_INDEX == index_arg->index_action_type_) {
        ObRenameIndexArg *rename_index_arg = static_cast<ObRenameIndexArg *>(index_arg);
        const ObString &ori_index_name = rename_index_arg->origin_index_name_;
        const ObString &new_index_name = rename_index_arg->new_index_name_;
        const auto source = sql::sql_bytes(ori_index_name);
        const auto target = sql::sql_bytes(new_index_name);

        DEBUG_SYNC(BEFORE_RENAME_INDEX);

        if (OB_FAIL(report_index_name_conflict(
            sql::command::check_index_rename_names(catalog, *history, source, target),
            ori_index_name, new_index_name, table_name))) {
        } else if (OB_FAIL(ObVectorIndexUtil::check_rename_rebuild_confilt(schema_guard, trans, *this, origin_table_schema, ori_index_name))) {
        } else {
          SMART_VAR(ObTableSchema, new_index_schema) {
            if (OB_FAIL(ddl_operator.alter_table_rename_index(
                        origin_table_schema.get_table_id(),
                        origin_table_schema.get_database_id(),
                        *rename_index_arg,
                        nullptr /* new_index_status */,
                        false, /* is_in_deleting */
                        trans,
                        new_index_schema))) {
            }
          }
        }

        if (OB_SUCC(ret)) {
          ret = report_index_name_conflict(sql::command::record_index_rename_names(*history, source, target),
              ori_index_name, new_index_name, table_name);
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  if (OB_SUCC(ret) && is_only_add_index_on_empty_table
                   && OB_FAIL(ObTabletBindingHelper::build_single_table_write_defensive(new_table_schema,
                                                                                        max_schema_version,
                                                                                        trans))) {
  }
  if (OB_SUCC(ret) && !drop_parent_table_mock_foreign_key_infos_array.empty()) {
    ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
    ObArray<const ObMockFKParentTableSchema*> mock_fk_parent_table_schema_ptr_array;
    ObSchemaService *schema_service = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(prepare_gen_mock_fk_parent_tables_for_drop_fks(
        schema_guard,
        drop_parent_table_mock_foreign_key_infos_array,
        mock_fk_parent_table_schema_ptr_array,
        mock_fk_parent_table_schema_array))) {
    } else if (OB_FAIL(gen_mock_fk_parent_tables_for_drop_fks(
               schema_guard, mock_fk_parent_table_schema_ptr_array, mock_fk_parent_table_schema_array))) {
    } else if (OB_FAIL(ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array))) {
    }
  }
  return ret;
}

// MockFKParentTable begin

int ObDDLService::gen_mock_fk_parent_table_for_create_fk(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObCreateForeignKeyArg &foreign_key_arg,
    const ObMockFKParentTableSchema *tmp_mock_fk_parent_table_ptr,
    ObForeignKeyInfo &foreign_key_info,
    ObMockFKParentTableSchema &mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  if (!foreign_key_arg.is_parent_table_mock_) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    mock_fk_parent_table_schema.reset();
    const ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL;
    const ObDatabaseSchema *db_schema = NULL;
    if (OB_FAIL(schema_guard.get_database_schema(
                foreign_key_arg.parent_database_, db_schema))) {
    } else if (NULL == db_schema) {
      ret = OB_ERR_BAD_DATABASE;
      LOG_USER_ERROR(OB_ERR_BAD_DATABASE, foreign_key_arg.parent_database_.length(), foreign_key_arg.parent_database_.ptr());
    } else if (OB_INVALID_ID == db_schema->get_database_id()) {
      ret = OB_ERR_BAD_DATABASE;
    } else if (db_schema->is_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_name(db_schema->get_database_id(),
               foreign_key_arg.parent_table_,
               mock_fk_parent_table_ptr))) {
    } else if (NULL != tmp_mock_fk_parent_table_ptr && NULL != mock_fk_parent_table_ptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (NULL != tmp_mock_fk_parent_table_ptr) {
      mock_fk_parent_table_ptr = tmp_mock_fk_parent_table_ptr;
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(mock_fk_parent_table_ptr)) { // mock_fk_parent_table is not exist, need to add a new one
      uint64_t mock_fk_parent_table_id = OB_INVALID_ID;
      ObSchemaService *schema_service = schema_service_->get_schema_service();
      if (OB_ISNULL(schema_service)) {
        ret = OB_ERR_SYS;
        LOG_ERROR("schema_service must not null", K(ret));
      } else if (OB_FAIL(schema_service->fetch_new_table_id(mock_fk_parent_table_id))) {
      } else {
        mock_fk_parent_table_schema.set_operation_type(ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_CREATE_TABLE_BY_ADD_FK_IN_CHILD_TBALE);
        
        mock_fk_parent_table_schema.set_database_id(db_schema->get_database_id());
        mock_fk_parent_table_schema.set_mock_fk_parent_table_id(mock_fk_parent_table_id);
        mock_fk_parent_table_schema.set_mock_fk_parent_table_name(foreign_key_arg.parent_table_);
        uint64_t column_id = OB_INVALID_ID;
        uint64_t max_used_column_id = 0;
        bool is_column_exist = false;
        for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_arg.parent_columns_.count(); ++j) {
          mock_fk_parent_table_schema.get_column_id_by_column_name(foreign_key_arg.parent_columns_.at(j), column_id, is_column_exist);
          if (is_column_exist) {
            ret = OB_ERR_COLUMN_DUPLICATE;
            LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, foreign_key_arg.parent_columns_.at(j).length(), foreign_key_arg.parent_columns_.at(j).ptr());
          } else if (OB_FAIL(mock_fk_parent_table_schema.add_column_info_to_column_array(std::make_pair(++max_used_column_id, foreign_key_arg.parent_columns_.at(j))))) {
            LOG_WARN("fail to add_column_info_to_column_array for mock_fk_parent_table_schema", K(max_used_column_id), K(foreign_key_arg.parent_columns_.at(j)));
          } else if (OB_FAIL(foreign_key_info.parent_column_ids_.push_back(max_used_column_id))) {
          }
        }
      }
    } else { // mock_fk_parent_table is already exist, need to add new columns or update schema version
      bool is_alter_table = (NULL == tmp_mock_fk_parent_table_ptr);
      mock_fk_parent_table_schema.assign(*mock_fk_parent_table_ptr);
      if (is_alter_table) {
        mock_fk_parent_table_schema.reset_column_array();
      }
      uint64_t max_used_column_id = mock_fk_parent_table_ptr->get_column_array().at(mock_fk_parent_table_ptr->get_column_array().count() - 1).first;
      bool is_column_exist = false;
      uint64_t column_id = OB_INVALID_ID;
      for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_arg.parent_columns_.count(); ++j) {
        mock_fk_parent_table_ptr->get_column_id_by_column_name(foreign_key_arg.parent_columns_.at(j), column_id, is_column_exist);
        if (is_column_exist) {
          if (OB_FAIL(foreign_key_info.parent_column_ids_.push_back(column_id))) {
          }
        } else if (!is_column_exist) {
          if (OB_FAIL(mock_fk_parent_table_schema.add_column_info_to_column_array(std::make_pair(++max_used_column_id, foreign_key_arg.parent_columns_.at(j))))) {
            LOG_WARN("fail to add_column_info_to_column_array for mock_fk_parent_table_schema", K(max_used_column_id), K(foreign_key_arg.parent_columns_.at(j)));
          } else if (OB_FAIL(foreign_key_info.parent_column_ids_.push_back(max_used_column_id))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        if (is_alter_table) { // alter table add fk
          if (mock_fk_parent_table_schema.get_column_array().empty()) {
            mock_fk_parent_table_schema.set_operation_type(ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_UPDATE_SCHEMA_VERSION);
          } else {
            mock_fk_parent_table_schema.set_operation_type(ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_ADD_COLUMN);
          }
        } else { // create table add fk
          mock_fk_parent_table_schema.set_operation_type(ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_CREATE_TABLE_BY_ADD_FK_IN_CHILD_TBALE);
        }
      }
    }
  }
  return ret;
}

int ObDDLService::prepare_gen_mock_fk_parent_tables_for_drop_fks(
      share::schema::ObSchemaGetterGuard &schema_guard,
      const ObIArray<const ObForeignKeyInfo*> &foreign_key_info_array,
      ObIArray<const ObMockFKParentTableSchema*> &mock_fk_parent_table_schema_ptr_array,
      ObIArray<ObMockFKParentTableSchema> &mock_fk_parent_table_schema_array)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; i < foreign_key_info_array.count(); ++i) {
    const ObForeignKeyInfo* foreign_key_info = foreign_key_info_array.at(i);
    if (OB_ISNULL(foreign_key_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!foreign_key_info->is_parent_table_mock_) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      bool is_in_array = false;
      for (int64_t j = 0; OB_SUCC(ret) && !is_in_array && j < mock_fk_parent_table_schema_array.count(); ++j) {
        if (mock_fk_parent_table_schema_array.at(j).get_mock_fk_parent_table_id() == foreign_key_info->parent_table_id_) {
          is_in_array = true;
          if (OB_FAIL(mock_fk_parent_table_schema_array.at(j).add_foreign_key_info(*foreign_key_info))) {
          }
        }
      }
      if (OB_SUCC(ret) && !is_in_array) {
        ObMockFKParentTableSchema mock_fk_parent_table_schema;
        const ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL;
        if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_id(foreign_key_info->parent_table_id_, mock_fk_parent_table_ptr))) {
        } else if (OB_ISNULL(mock_fk_parent_table_ptr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(mock_fk_parent_table_schema.assign(*mock_fk_parent_table_ptr))) {
        } else if (FALSE_IT(mock_fk_parent_table_schema.reset_column_array())){
        } else if (FALSE_IT(mock_fk_parent_table_schema.reset_foreign_key_infos())) {
        } else if (OB_FAIL(mock_fk_parent_table_schema.add_foreign_key_info(*foreign_key_info))) {
        } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(mock_fk_parent_table_schema))) {
        } else if (OB_FAIL(mock_fk_parent_table_schema_ptr_array.push_back(mock_fk_parent_table_ptr))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::gen_mock_fk_parent_tables_for_drop_fks(
    share::schema::ObSchemaGetterGuard &schema_guard,
    ObIArray<const ObMockFKParentTableSchema*> &mock_fk_parent_table_schema_ptr_array,
    ObIArray<ObMockFKParentTableSchema> &mock_fk_parent_table_schema_array)
{
  int ret = OB_SUCCESS;
  if (mock_fk_parent_table_schema_ptr_array.count() != mock_fk_parent_table_schema_array.count()) {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_SUCC(ret) && !mock_fk_parent_table_schema_array.empty()) {
    for (int64_t i = 0; OB_SUCC(ret) && i < mock_fk_parent_table_schema_array.count(); ++i) {
      ObMockFKParentTableSchema &tmp_mock_fk_parent_table_schema = mock_fk_parent_table_schema_array.at(i);
      const ObMockFKParentTableSchema *orig_mock_fk_parent_table_ptr = mock_fk_parent_table_schema_ptr_array.at(i);
      ObArray<ObForeignKeyInfo> foreign_key_infos_to_be_deleted;
      if (OB_FAIL(foreign_key_infos_to_be_deleted.assign(tmp_mock_fk_parent_table_schema.get_foreign_key_infos()))) {
      } else {
        tmp_mock_fk_parent_table_schema.reset_foreign_key_infos();
      }
      for (int64_t j = 0; OB_SUCC(ret) && j < orig_mock_fk_parent_table_ptr->get_foreign_key_infos().count(); ++j) {
        bool is_to_be_remained = true;
        for (int64_t k = 0; is_to_be_remained && k < foreign_key_infos_to_be_deleted.count(); ++k) {
          if (orig_mock_fk_parent_table_ptr->get_foreign_key_infos().at(j).foreign_key_id_ == foreign_key_infos_to_be_deleted.at(k).foreign_key_id_) {
            is_to_be_remained = false;
          }
        }
        if (is_to_be_remained) {
          if (OB_FAIL(tmp_mock_fk_parent_table_schema.add_foreign_key_info(
                      orig_mock_fk_parent_table_ptr->get_foreign_key_infos().at(j)))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(tmp_mock_fk_parent_table_schema.reconstruct_column_array_by_foreign_key_infos(orig_mock_fk_parent_table_ptr))) {
        } else if (tmp_mock_fk_parent_table_schema.get_column_array().count()
                       == orig_mock_fk_parent_table_ptr->get_column_array().count()) {
          // If all columns in mock_fk_parent_table_schema are still referenced by other fk, only update schema version
          tmp_mock_fk_parent_table_schema.set_operation_type(MOCK_FK_PARENT_TABLE_OP_UPDATE_SCHEMA_VERSION);
        } else if (tmp_mock_fk_parent_table_schema.get_column_array().count() == 0) {
          // If all columns in mock_fk_parent_table_schema will be dropped, drop this mock_fk_parent_table
          if (OB_FAIL(tmp_mock_fk_parent_table_schema.set_column_array(orig_mock_fk_parent_table_ptr->get_column_array()))) {
          } else {
            tmp_mock_fk_parent_table_schema.set_operation_type(MOCK_FK_PARENT_TABLE_OP_DROP_TABLE);
          }
        } else {
          // If part of columns in mock_fk_parent_table_schema will be dropped, drop columns in this mock_fk_parent_table
          tmp_mock_fk_parent_table_schema.set_operation_type(MOCK_FK_PARENT_TABLE_OP_DROP_COLUMN);
          ObMockFKParentTableColumnArray columns_to_be_remained;
          if (OB_FAIL(columns_to_be_remained.assign(tmp_mock_fk_parent_table_schema.get_column_array()))) {
          } else {
            tmp_mock_fk_parent_table_schema.reset_column_array();
          }
          for (int64_t i = 0; OB_SUCC(ret) && i < orig_mock_fk_parent_table_ptr->get_column_array().count(); ++i) {
            bool is_col_to_be_deleted = true;
            for (int64_t j = 0; is_col_to_be_deleted && j < columns_to_be_remained.count(); ++j) {
              if (orig_mock_fk_parent_table_ptr->get_column_array().at(i).first == columns_to_be_remained.at(j).first) {
                is_col_to_be_deleted = false;
              }
            }
            if (is_col_to_be_deleted) {
              if (OB_FAIL(tmp_mock_fk_parent_table_schema.add_column_info_to_column_array(
                  std::make_pair(orig_mock_fk_parent_table_ptr->get_column_array().at(i).first,
                                 orig_mock_fk_parent_table_ptr->get_column_array().at(i).second)))) {
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::gen_mock_fk_parent_table_for_drop_table(
    share::schema::ObSchemaService *schema_service,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const obcall::ObDropTableArg &drop_table_arg,
    const DropTableIdHashSet &drop_table_set,
    const ObIArray<ObForeignKeyInfo> &foreign_key_infos,
    const ObForeignKeyInfo &violated_foreign_key_info,
    const ObTableSchema *table_schema,
    ObMockFKParentTableSchema &mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  const ObTableSchema *child_table_schema = NULL;
  if (OB_FAIL(schema_guard.get_table_schema( violated_foreign_key_info.child_table_id_, child_table_schema))) {
  } else if (OB_ISNULL(child_table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (drop_table_arg.foreign_key_checks_) {
    ret = OB_ERR_TABLE_IS_REFERENCED;
    LOG_USER_ERROR(OB_ERR_TABLE_IS_REFERENCED,
                   table_schema->get_table_name_str().length(), table_schema->get_table_name_str().ptr(),
                   violated_foreign_key_info.foreign_key_name_.length(), violated_foreign_key_info.foreign_key_name_.ptr(),
                   child_table_schema->get_table_name_str().length(), child_table_schema->get_table_name_str().ptr());
  } else if (!drop_table_arg.foreign_key_checks_) {
    ret = OB_SUCCESS;
    uint64_t mock_fk_parent_table_id = OB_INVALID_ID;
    if (drop_table_arg.tables_.count() > 1) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "drop fk parent table and more tables in one sql");
    } else if (child_table_schema->get_database_id() != table_schema->get_database_id()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "drop fk parent table which has child tables in different database");
    } else if (OB_FAIL(schema_service->fetch_new_table_id(mock_fk_parent_table_id))) {
    } else {
      // mock_fk_parent_table_ptr = &mock_fk_parent_table_schema;
      
      mock_fk_parent_table_schema.set_database_id(table_schema->get_database_id());
      mock_fk_parent_table_schema.set_mock_fk_parent_table_id(mock_fk_parent_table_id);
      mock_fk_parent_table_schema.set_mock_fk_parent_table_name(table_schema->get_table_name_str());
    }
    if (OB_SUCC(ret)) {
      for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); ++i) {
        ObForeignKeyInfo tmp_foreign_key_info = foreign_key_infos.at(i);
        if (OB_HASH_EXIST == drop_table_set.exist_refactored(tmp_foreign_key_info.child_table_id_)) {
          // do-nothing.
          // child table will be dropped in the same drop table SQL. multiple transactions update the schema, but the schema cache is not refreshed.
        } else if (tmp_foreign_key_info.child_table_id_ == tmp_foreign_key_info.parent_table_id_) {
          // do nothing, self referenced fk should be dropped.
        } else if (table_schema->get_table_id() != violated_foreign_key_info.child_table_id_) {
          // The difference of foreign_key_info between orig_parent_table and mock_fk_parent_table is only parent_table_id.
          // parent_column_ids are all the same.
          const int64_t invalid_cst_id = 0;
          tmp_foreign_key_info.set_parent_table_id(mock_fk_parent_table_schema.get_mock_fk_parent_table_id());
          tmp_foreign_key_info.set_is_parent_table_mock(true);
          tmp_foreign_key_info.set_fk_ref_type(FK_REF_TYPE_INVALID);
          tmp_foreign_key_info.set_ref_cst_id(invalid_cst_id);
          if (OB_FAIL(mock_fk_parent_table_schema.add_foreign_key_info(tmp_foreign_key_info))) {
          } else {
            // add column info of foreign_key_infos to mock_fk_parent_table_schema info
            for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_infos.at(i).parent_column_ids_.count(); ++j) {
              const ObColumnSchemaV2 * parent_column_schema = NULL;
              if (OB_ISNULL(parent_column_schema = table_schema->get_column_schema(foreign_key_infos.at(i).parent_column_ids_.at(j)))){
                ret = OB_ERR_UNEXPECTED;
              } else {
                bool is_existed = false;
                // check if column info is in mock_fk_parent_table_schema already
                for (int64_t k = 0; !is_existed && k < mock_fk_parent_table_schema.get_column_array().count(); ++k) {
                  if (parent_column_schema->get_column_id() == mock_fk_parent_table_schema.get_column_array().at(k).first
                      && 0 == parent_column_schema->get_column_name_str().compare(mock_fk_parent_table_schema.get_column_array().at(k).second)) {
                    is_existed = true;
                  }
                }
                if (!is_existed) {
                  if (OB_FAIL(mock_fk_parent_table_schema.add_column_info_to_column_array(std::make_pair(parent_column_schema->get_column_id(), parent_column_schema->get_column_name_str())))) {
                  }
                }
              }
            }
          }
        } else {
          // This fk is only a self reference fk, do nothing
        }
      }
    }
  }
  return ret;
}

int ObDDLService::check_fk_columns_type_for_replacing_mock_fk_parent_table(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &real_parent_table_schema,
    const ObMockFKParentTableSchema *&mock_parent_table_schema)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(mock_parent_table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (OB_ISNULL(mock_parent_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(WARN, "mock_parent_table_schema is null", K(ret));
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < mock_parent_table_schema->get_foreign_key_infos().count(); ++i) {
        const ObTableSchema *child_table_schema = NULL;
        const ObForeignKeyInfo &fk_info = mock_parent_table_schema->get_foreign_key_infos().at(i);
        if (OB_FAIL(schema_guard.get_table_schema( fk_info.child_table_id_, child_table_schema))) {
        } else if (OB_ISNULL(child_table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          // prepare params for check_foreign_key_columns_type
          ObArray<ObString> child_columns;
          ObArray<ObString> parent_columns;
          bool is_column_exist = false;
          for (int64_t j = 0; OB_SUCC(ret) && j < fk_info.child_column_ids_.count(); ++j) {
            ObString child_column_name;
            const ObColumnSchemaV2 *child_col = child_table_schema->get_column_schema(fk_info.child_column_ids_.at(j));
            if (OB_ISNULL(child_col)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(child_columns.push_back(child_col->get_column_name_str()))) {
            }
          }
          for (int64_t j = 0; OB_SUCC(ret) && j < fk_info.parent_column_ids_.count(); ++j) {
            ObString parent_column_name;
            mock_parent_table_schema->get_column_name_by_column_id(fk_info.parent_column_ids_.at(j), parent_column_name, is_column_exist);
            if (!is_column_exist) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(parent_columns.push_back(parent_column_name))) {
            }
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(ObResolverUtils::check_foreign_key_columns_type(
              *child_table_schema,
              real_parent_table_schema,
              child_columns,
              parent_columns,
              NULL))) {
            ret = OB_ERR_CANNOT_ADD_FOREIGN;
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::get_uk_cst_id_for_replacing_mock_fk_parent_table(
    const ObIArray<const share::schema::ObTableSchema*> &index_table_schemas,
    share::schema::ObForeignKeyInfo &foreign_key_info)
{
  int ret = OB_SUCCESS;
  bool is_match = false;
  for (int64_t i = 0; OB_SUCC(ret) && !is_match && i < index_table_schemas.count(); ++i) {
    const ObTableSchema *index_table_schema = index_table_schemas.at(i);
    if (index_table_schema->is_unique_index()) {
      const ObColumnSchemaV2 *index_col = NULL;
      const ObIndexInfo &index_info = index_table_schema->get_index_info();
      ObArray<uint64_t> uk_columns;
      for (int64_t j = 0; OB_SUCC(ret) && j < index_info.get_size(); ++j) {
        if (OB_ISNULL(index_col = index_table_schema->get_column_schema(index_info.get_column(j)->column_id_))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (index_col->is_hidden() || index_col->is_shadow_column()) { // do nothing
        } else if (OB_FAIL(uk_columns.push_back(index_info.get_column(j)->column_id_))) {
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(sql::ObResolverUtils::check_match_columns(foreign_key_info.parent_column_ids_, uk_columns, is_match))) {
        } else if (is_match) {
          foreign_key_info.fk_ref_type_ = FK_REF_TYPE_UNIQUE_KEY;
          foreign_key_info.ref_cst_id_ = index_table_schema->get_table_id();
        }
      }
    }
  }
  return ret;
}

// replace mock fk parent table with real fk parent table
int ObDDLService::gen_mock_fk_parent_table_for_replacing_mock_fk_parent_table(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const uint64_t drop_mock_fk_parent_table_id,
    const share::schema::ObTableSchema &real_parent_table,
    const ObIArray<const share::schema::ObTableSchema*> &uk_index_schemas,
    ObMockFKParentTableSchema &mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  const ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL;
  if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_id(drop_mock_fk_parent_table_id,
      mock_fk_parent_table_ptr))) {
  } else if (OB_ISNULL(mock_fk_parent_table_ptr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(mock_fk_parent_table_schema.assign(*mock_fk_parent_table_ptr))) {
  } else if (FALSE_IT(mock_fk_parent_table_schema.set_operation_type(share::schema::ObMockFKParentTableOperationType::MOCK_FK_PARENT_TABLE_OP_REPLACED_BY_REAL_PREANT_TABLE))) {
  } else if (OB_FAIL(check_fk_columns_type_for_replacing_mock_fk_parent_table(schema_guard, real_parent_table, mock_fk_parent_table_ptr))) {
  } else {
    const ObIArray<ObForeignKeyInfo> &ori_mock_fk_infos_array = mock_fk_parent_table_ptr->get_foreign_key_infos();
    // modify the parent column id of fk, make it fit with real parent table
    // mock_column_id -> column_name -> real_column_id
    bool is_column_exist = false;
    for (int64_t i = 0; OB_SUCC(ret) && i < ori_mock_fk_infos_array.count(); ++i) {
      mock_fk_parent_table_schema.get_foreign_key_infos().at(i).parent_column_ids_.reuse();
      mock_fk_parent_table_schema.get_foreign_key_infos().at(i).fk_ref_type_ = FK_REF_TYPE_INVALID;
      mock_fk_parent_table_schema.get_foreign_key_infos().at(i).is_parent_table_mock_ = false;
      mock_fk_parent_table_schema.get_foreign_key_infos().at(i).parent_table_id_ = real_parent_table.get_table_id();
      for (int64_t j = 0;  OB_SUCC(ret) && j < ori_mock_fk_infos_array.at(i).parent_column_ids_.count(); ++j) {
        uint64_t mock_parent_table_column_id = ori_mock_fk_infos_array.at(i).parent_column_ids_.at(j);
        ObString column_name;
        mock_fk_parent_table_ptr->get_column_name_by_column_id(mock_parent_table_column_id, column_name, is_column_exist);
        if (!is_column_exist) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const ObColumnSchemaV2 *col_schema = NULL;
          if (OB_ISNULL(col_schema = real_parent_table.get_column_schema(column_name))) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(mock_fk_parent_table_schema.get_foreign_key_infos().at(i).parent_column_ids_.push_back(col_schema->get_column_id()))) {
          }
        }
      }
      // check and mofidy ref cst type and ref cst id of fk
      const ObRowkeyInfo &rowkey_info = real_parent_table.get_rowkey_info();
      common::ObArray<uint64_t> pk_column_ids;
      for (int64_t i = 0; OB_SUCC(ret) && i < rowkey_info.get_size(); ++i) {
        uint64_t column_id = 0;
        const ObColumnSchemaV2 *col_schema = NULL;
        if (OB_FAIL(rowkey_info.get_column_id(i, column_id))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_ISNULL(col_schema = real_parent_table.get_column_schema(column_id))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (col_schema->is_hidden() || col_schema->is_shadow_column()) {
          // do nothing
        } else if(OB_FAIL(pk_column_ids.push_back(col_schema->get_column_id()))) {
        }
      }
      bool is_match = false;
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(sql::ObResolverUtils::check_match_columns(pk_column_ids, mock_fk_parent_table_schema.get_foreign_key_infos().at(i).parent_column_ids_, is_match))) {
      } else if (is_match) {
        mock_fk_parent_table_schema.get_foreign_key_infos().at(i).fk_ref_type_ = FK_REF_TYPE_PRIMARY_KEY;
      } else { // pk is not match, check if uk match
        if (OB_FAIL(get_uk_cst_id_for_replacing_mock_fk_parent_table(
            uk_index_schemas, mock_fk_parent_table_schema.get_foreign_key_infos().at(i)))) {
        } else if (FK_REF_TYPE_INVALID == mock_fk_parent_table_schema.get_foreign_key_infos().at(i).fk_ref_type_) {
          ret = OB_ERR_CANNOT_ADD_FOREIGN;
        }
      }
    }
  }

  return ret;
}

// MockFKParentTable end

int ObDDLService::get_index_schema_by_name(
    const uint64_t data_table_id,
    const uint64_t database_id,
    const ObDropIndexArg &drop_index_arg,
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema *&index_table_schema)
{
  int ret = OB_SUCCESS;
  index_table_schema = nullptr;
  ObString index_table_name;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  
  const ObString &index_name = drop_index_arg.index_name_;
  index_table_schema = nullptr;

  //build index name and get index schema
  if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                                                    data_table_id,
                                                    index_name,
                                                    index_table_name))) {
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(schema_guard.get_table_schema(
                                              database_id,
                                              index_table_name,
                                              true /* is_index */,
                                              index_table_schema))) {
    } else if (nullptr == index_table_schema) {
      ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
      LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, index_name.length(), index_name.ptr());
    } else if (data_table_id != index_table_schema->get_data_table_id()) {
      ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
      LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, index_name.length(), index_name.ptr());
      index_table_schema = nullptr;
    } else if (index_table_schema->is_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    }
  }
  return ret;
}

int ObDDLService::get_valid_index_schema_by_id_for_drop_index_(
    const uint64_t data_table_id,
    const ObDropIndexArg &drop_index_arg,
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema *&index_table_schema)
{
  int ret = OB_SUCCESS;
  
  // drop_index_arg.index_name_ is specified by user. drop_index_arg.index_name_ may be
  // not matched with drop_index_arg.index_table_id_. For example: Drop FTS index need
  // to drop all built-in FTS index tables. One index_name correspond to multiple index
  // tables. So, index_name may be not matched with index_table_id
  const uint64_t table_id = drop_index_arg.index_table_id_;
  const ObString index_name = drop_index_arg.index_name_;
  index_table_schema = nullptr;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id || !drop_index_arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_table_schema( table_id, index_table_schema))) {
  } else if (nullptr == index_table_schema) {
    ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
    LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, index_name.length(), index_name.ptr());
  } else if (index_table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  }
  return ret;
}

// To avoid ddl hung when drop and add index with same index-name in single stmt,
// should rename dropping index firstly, and then push it into ddl scheduler queue.
int ObDDLService::rename_dropping_index_name(
    const share::schema::ObTableSchema &orig_index_schema,
    const bool is_inner_and_domain_index,
    const ObDropIndexArg &drop_index_arg,
    ObSchemaGetterGuard &schema_guard,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    common::ObIArray<share::schema::ObTableSchema> &new_index_schemas)
{
  int ret = OB_SUCCESS;
  int nwrite = 0;
  const int64_t buf_size = number::ObNumber::MAX_PRINTABLE_SIZE;
  char buf[buf_size] = {0};
  ObString index_name = drop_index_arg.index_name_;
  bool need_rename = true;
  // When dropping fts index, one index_name corresponds to multiple index tables. We can not decide
  // right index table by index_name. To handle multiple FTS built-in index tables, inner DDL task
  // will drop these built-in index tables by drop_index_arg.index_table_id_.
  const ObTableSchema *index_table_schema = nullptr;
  
  const uint64_t data_table_id = orig_index_schema.get_data_table_id();
  const uint64_t database_id = orig_index_schema.get_database_id();

  if (!is_inner_and_domain_index) {
    if (OB_FAIL(get_index_schema_by_name(data_table_id, database_id, drop_index_arg,
                                         schema_guard, index_table_schema))) {
    }
  } else if (OB_FAIL(get_valid_index_schema_by_id_for_drop_index_(data_table_id, drop_index_arg, schema_guard,
          index_table_schema))) {
  } else if (OB_ISNULL(index_table_schema)) {
    // FTS or multi-value index and inner rpc, if its table schema does not exist, just skip rename and return success.
    need_rename = false;
  } else {
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
    ObString cur_index_name;
    if (OB_FAIL(index_table_schema->get_index_name(cur_index_name))) {
    } else if (0 != index_name.case_compare(cur_index_name)) {
      // FTS index and inner rpc, it has been renamed, just skip rename and return success.
      need_rename = false;
    }
  }
  if (OB_FAIL(ret) || !need_rename) {
  } else if (OB_ISNULL(index_table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if ((!drop_index_arg.is_inner_ || drop_index_arg.is_parent_task_dropping_fts_index_) && index_table_schema->is_fts_index_aux()) {
    // This task is the parent task of drop fts index, no need to rename.
    if (OB_FAIL(get_dropping_domain_index_invisiable_aux_table_schema(data_table_id,
       index_table_schema->get_table_id(), true, index_table_schema->get_table_name_str(), schema_guard, ddl_operator,
       trans, new_index_schemas))) {
    } else if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
    }
  } else if ((!drop_index_arg.is_inner_ || drop_index_arg.is_parent_task_dropping_multivalue_index_) && index_table_schema->is_multivalue_index_aux()) {
    if (OB_FAIL(get_dropping_domain_index_invisiable_aux_table_schema(data_table_id,
       index_table_schema->get_table_id(), false, index_table_schema->get_table_name_str(), schema_guard, ddl_operator,
       trans, new_index_schemas))) {
    } else if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
    }
  } else if ((!drop_index_arg.is_inner_ || drop_index_arg.is_parent_task_dropping_spiv_index_) && index_table_schema->is_vec_spiv_index_aux()) {
    if (OB_FAIL(get_dropping_domain_index_invisiable_aux_table_schema(data_table_id,
       index_table_schema->get_table_id(), false, index_table_schema->get_table_name_str(), schema_guard, ddl_operator,
       trans, new_index_schemas))) {
    } else if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
    }
  } else if ((!drop_index_arg.is_inner_ || drop_index_arg.is_vec_inner_drop_) && index_table_schema->is_vec_domain_index()) {
    // This task is the parent task of drop vec index, no need to rename.
    if (OB_FAIL(ObVectorIndexUtil::get_dropping_vec_index_invisiable_table_schema(*index_table_schema, data_table_id,
        drop_index_arg.is_vec_inner_drop_, schema_guard, ddl_operator, trans, new_index_schemas))) {
    } else if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
    }
  } else if ((nwrite = snprintf(buf, buf_size, "%s:%" PRId64,
    "SYS_DELETING_INDEX", ObTimeUtility::current_time())) >= buf_size || nwrite < 0) {
    ret = common::OB_BUF_NOT_ENOUGH;
  } else {
    SMART_VAR(ObTableSchema, new_index_schema) {
      const bool is_in_deleting = true;
      const ObIndexStatus new_index_status = INDEX_STATUS_UNAVAILABLE;
      ObString new_index_name = ObString::make_string(buf);
      obcall::ObRenameIndexArg rename_index_arg;
      
      rename_index_arg.origin_index_name_ = index_name;
      rename_index_arg.new_index_name_    = new_index_name;
      if (drop_index_arg.is_hidden_) {
        new_index_schema.set_in_offline_ddl_white_list(true);
      }
      if (OB_INVALID_ID != drop_index_arg.index_table_id_) {
        if (OB_FAIL(ddl_operator.alter_table_rename_index_with_origin_index_name(index_table_schema->get_table_id(),
                                                          new_index_name,
                                                          new_index_status,
                                                          is_in_deleting,
                                                          trans,
                                                          new_index_schema))) {
        }
      } else if (OB_FAIL(ddl_operator.alter_table_rename_index(data_table_id,
                                                               database_id,
                                                               rename_index_arg,
                                                               &new_index_status,
                                                               is_in_deleting,
                                                               trans,
                                                               new_index_schema))) {
      }
      if (FAILEDx(new_index_schemas.push_back(new_index_schema))) {
      }
    }
  }
  return ret;
}

int ObDDLService::get_dropping_domain_index_invisiable_aux_table_schema(const uint64_t data_table_id,
    const uint64_t index_table_id,
    const bool is_fts_index,
    const ObString &index_name,
    share::schema::ObSchemaGetterGuard &schema_guard,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    common::ObIArray<share::schema::ObTableSchema> &new_aux_schemas)
{
  int ret = OB_SUCCESS;
  const share::schema::ObTableSchema *data_table_schema = nullptr;
  ObSEArray<const ObSimpleTableSchemaV2 *, OB_MAX_AUX_TABLE_PER_MAIN_TABLE> indexs;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id
        || OB_INVALID_ID == index_table_id
        || index_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_table_schema( data_table_id, data_table_schema))) {
  } else if (OB_ISNULL(data_table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    SMART_VAR(ObTableSchema, new_aux_schema) {
      const ObIArray<share::schema::ObAuxTableMetaInfo> &indexs = data_table_schema->get_simple_index_infos();
      const share::schema::ObTableSchema *doc_word_schema = nullptr;
      const share::schema::ObTableSchema *rowkey_doc_schema = nullptr;
      const share::schema::ObTableSchema *doc_rowkey_schema = nullptr;
      for (int64_t i = 0; OB_SUCC(ret) && i < indexs.count(); ++i) {
        const share::schema::ObAuxTableMetaInfo &info = indexs.at(i);
        if (share::schema::is_rowkey_doc_aux(info.index_type_)) {
          if (OB_FAIL(schema_guard.get_table_schema( info.table_id_, rowkey_doc_schema))) {
          } else if (OB_ISNULL(rowkey_doc_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(new_aux_schemas.push_back(*rowkey_doc_schema))) {
          }
        } else if (share::schema::is_doc_rowkey_aux(info.index_type_)) {
          if (OB_FAIL(schema_guard.get_table_schema( info.table_id_, doc_rowkey_schema))) {
          } else if (OB_ISNULL(doc_rowkey_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(new_aux_schemas.push_back(*doc_rowkey_schema))) {
          }
        } else if (is_fts_index && share::schema::is_fts_doc_word_aux(info.index_type_)){
          if (OB_FAIL(schema_guard.get_table_schema( info.table_id_, doc_word_schema))) {
          } else if (OB_ISNULL(doc_word_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            int nwrite = 0;
            const int64_t buf_size = OB_MAX_TABLE_NAME_BUF_LENGTH;
            char buf[buf_size] = {0};
            if (OB_FAIL(databuff_printf(buf, buf_size, "%.*s_fts_doc_word", index_name.length(), index_name.ptr()))) {
            } else if (0 == doc_word_schema->get_table_name_str().case_compare(buf)) {
              if (OB_FAIL(new_aux_schemas.push_back(*doc_word_schema))) {
              }
            }
          }
        }
      }
    }
    STORAGE_FTS_LOG(INFO, "get dropping fts aux table name", K(ret), K(data_table_id), K(index_table_id));
  }
  return ret;
}

int ObDDLService::generate_tmp_idx_schemas(
                  const ObTableSchema &new_table_schema,
                  ObIArray<ObTableSchema> &idx_schemas,
                  ObSchemaGetterGuard &schema_guard) {
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  if (OB_FAIL(new_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      const ObTableSchema *index_table_schema = NULL;
      if (OB_FAIL(schema_guard.get_table_schema(
          simple_index_infos.at(i).table_id_, index_table_schema))) {
        RS_LOG(WARN, "get_table_schema failed", K(ret),
               "table id", simple_index_infos.at(i).table_id_);
      } else if (OB_ISNULL(index_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
        RS_LOG(WARN, "table schema should not be null", K(ret));
      } else {
        if (OB_FAIL(idx_schemas.push_back(*index_table_schema))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::fill_column_collation(
    const ObSQLMode sql_mode,
    const ObTableSchema &table_schema,
    common::ObIAllocator &allocator,
    ObColumnSchemaV2 &column_schema)
{
  int ret = OB_SUCCESS;
  ObObjTypeClass col_tc = column_schema.get_data_type_class();
  ObCollationType collation_type = table_schema.get_collation_type();
  ObCharsetType charset_type = table_schema.get_charset_type();
  const ObCollationType cur_extended_type_info_collation = ObCharset::get_system_collation();

  if (ObStringTC == col_tc) {
    if (OB_FAIL(ObDDLResolver::check_and_fill_column_charset_info(
                column_schema, charset_type, collation_type))) {
    } else if (OB_FAIL(ObDDLResolver::check_string_column_length(
                       column_schema, false))) {
    }
  } else if (ob_is_text_tc(column_schema.get_data_type())) {
    if (OB_FAIL(ObDDLResolver::check_and_fill_column_charset_info(
        column_schema, table_schema.get_charset_type(), table_schema.get_collation_type()))) {
    } else if (OB_FAIL(ObDDLResolver::check_text_column_length_and_promote(column_schema,
                       table_schema.get_table_id(), true))) {
    }
  } else if (ObEnumSetTC == col_tc) {
    int32_t length = 0;
    if (OB_FAIL(ObDDLResolver::check_and_fill_column_charset_info(column_schema, charset_type, collation_type))) {
    } else if (OB_FAIL(ObResolverUtils::check_extended_type_info(
                allocator,
                column_schema.get_extended_type_info(),
                cur_extended_type_info_collation,
                column_schema.get_column_name_str(),
                column_schema.get_data_type(),
                column_schema.get_collation_type(),
                sql_mode, length))) {
    } else {
      column_schema.set_data_length(length);
    }
  } else if (ObCollectionSQLTC == col_tc && !column_schema.is_nullable()) {
    ret = OB_ER_INVALID_USE_OF_NULL;
  }
  return ret;
}

int ObDDLService::resolve_orig_default_value(ObColumnSchemaV2 &alter_column_schema,
    const ObTimeZoneInfoWrap &tz_info_wrap, ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  const ObObj &cur_default_value = alter_column_schema.get_cur_default_value();
  if (!cur_default_value.is_null()) {
    if (OB_FAIL(alter_column_schema.set_orig_default_value(cur_default_value))) {
    }
  } else if (alter_column_schema.is_nullable()) {
    ObObj null_obj;
    null_obj.set_null();
    if (OB_FAIL(alter_column_schema.set_orig_default_value(null_obj))) {
    }
  } else {
    ObObj default_value;
    default_value.set_type(alter_column_schema.get_data_type());
    if (OB_FAIL(default_value.build_not_strict_default_value(alter_column_schema.get_accuracy().get_precision(), alter_column_schema.get_collation_type()))) {
    } else if (OB_FAIL(alter_column_schema.set_orig_default_value(default_value))) {
    }
  }
  if (OB_SUCC(ret)) {
    ObObj orig_default_value = alter_column_schema.get_orig_default_value();
    if (IS_DEFAULT_NOW_OBJ(orig_default_value) || alter_column_schema.is_default_expr_v2_column()) {
      if (OB_FAIL(ObDDLResolver::calc_default_value(alter_column_schema,
                                                    orig_default_value,
                                                    tz_info_wrap,
                                                    allocator))) {
      } else if (!alter_column_schema.is_nullable() && orig_default_value.is_null()) {
        ObObj default_value;
        default_value.set_type(alter_column_schema.get_data_type());
        if (OB_FAIL(default_value.build_not_strict_default_value(alter_column_schema.get_accuracy().get_precision(), alter_column_schema.get_collation_type()))) {
        } else if (OB_FAIL(alter_column_schema.set_orig_default_value(default_value))) {
        }
      } else if (OB_FAIL(alter_column_schema.set_orig_default_value(orig_default_value))) {
      }
    }
  }
  return ret;
}

int ObDDLService::resolve_timestamp_column(AlterColumnSchema *alter_column_schema,
                                            ObTableSchema &new_table_schema,
                                            ObColumnSchemaV2 &new_column_schema,
                                            const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                            ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(alter_column_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ObTimestampType != new_column_schema.get_data_type()
      || (OB_DDL_ADD_COLUMN == alter_column_schema->alter_type_
          && new_column_schema.is_generated_column())
      || new_column_schema.is_generated_column()
      == alter_column_schema->check_timestamp_column_order_) {
    //nothing to do
  } else {
    bool is_first_timestamp = false;
    const ObColumnSchemaV2 *col = nullptr;
    // use ObColumnIterByPrevNextID to ignore unused column
    ObColumnIterByPrevNextID iter(new_table_schema);
    bool found = false;
    while (OB_SUCC(ret) && !found) {
      if (OB_FAIL(iter.next(col))) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
          break;
        } else {
        }
      } else if (OB_ISNULL(col)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        if (ObTimestampType == col->get_data_type()) {
          if (ObColumnNameHashWrapper(col->get_column_name_str())
              == ObColumnNameHashWrapper(new_column_schema.get_column_name_str())) {
            is_first_timestamp = true;
          }
          found = true;
        }
      }
    }
    if (OB_SUCC(ret) && !found) {
      // 1.add new column will add to the end of table schema
      // 2.new table schema not contain new column now
      if (OB_DDL_ADD_COLUMN == alter_column_schema->alter_type_
          && ObTimestampType == new_column_schema.get_data_type()) {
        is_first_timestamp = true;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_DDL_ALTER_COLUMN == alter_column_schema->alter_type_) {
        //drop default or set default
        //mysql seem like set default now will couse a parser error;
        if (is_first_timestamp && alter_column_schema->is_drop_default_) {
          //new_column_schema is orig_column_schema;
          //if default value is now(), on update current timestamp is false;
          if (!new_column_schema.is_nullable()
              && !IS_DEFAULT_NOW_OBJ(new_column_schema.get_cur_default_value())) {
            new_column_schema.set_on_update_current_timestamp(true);
          } else {
            //do nothing
          }
        }
      } else {
        bool is_set_default = alter_column_schema->is_set_default_;
        bool is_set_null = alter_column_schema->is_set_nullable_;
        if (is_first_timestamp
            && !is_set_null
            && !is_set_default
            && !new_column_schema.is_on_update_current_timestamp()) {
          new_column_schema.set_nullable(false);
          new_column_schema.get_cur_default_value().set_ext(
              ObActionFlag::OP_DEFAULT_NOW_FLAG);
          new_column_schema.set_on_update_current_timestamp(true);
        } else if (!is_set_null) {
          new_column_schema.set_nullable(false);
          if (!is_set_default) {
            if (alter_column_schema->is_no_zero_date_) {
              ret = OB_INVALID_DEFAULT;
              LOG_USER_ERROR(OB_INVALID_DEFAULT, alter_column_schema->get_column_name_str().length(),
                             alter_column_schema->get_column_name_str().ptr());
            } else {
              int64_t zero_date = ObTimeConverter::ZERO_DATETIME;
              ObTimeConverter::round_datetime(alter_column_schema->get_data_scale(), zero_date);
              new_column_schema.get_cur_default_value().set_timestamp(zero_date);
            }
          } else if (new_column_schema.get_cur_default_value().is_null()) {
            ret = OB_INVALID_DEFAULT;
            LOG_USER_ERROR(OB_INVALID_DEFAULT, new_column_schema.get_column_name_str().length(),
                           new_column_schema.get_column_name_str().ptr());
          }
        } else {
          new_column_schema.set_nullable(true);
          if (!is_set_default) {
            new_column_schema.get_cur_default_value().set_null();
          }
        }
        if(OB_SUCC(ret)
           && OB_DDL_ADD_COLUMN == alter_column_schema->alter_type_) {
          ObObj cur_default_value = new_column_schema.get_cur_default_value();
          if (IS_DEFAULT_NOW_OBJ(cur_default_value) || alter_column_schema->is_default_expr_v2_column()) {
            if (OB_FAIL(ObDDLResolver::calc_default_value(*alter_column_schema,
                                                          cur_default_value,
                                                          tz_info_wrap,
                                                          allocator))) {
            }
          }
          if (OB_SUCC(ret)) {
            if (OB_FAIL(alter_column_schema->set_orig_default_value(cur_default_value))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::deal_default_value_padding(ObColumnSchemaV2 &column_schema, ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObString str;
  if (column_schema.get_orig_default_value().is_null()
      || column_schema.get_data_type() != ObCharType
      || column_schema.get_collation_type() != CS_TYPE_BINARY) {
    //nothing to do;
  } else if (OB_FAIL(column_schema.get_orig_default_value().get_string(str))) {
  } else {
    int64_t strlen = ObCharset::strlen_char(column_schema.get_collation_type(),
                                            str.ptr(), str.length());
    if (strlen >= column_schema.get_data_length()) {
      //nothing to do
      //check_default_value_length will check length;
    } else {
      char* ptr = NULL;
      int64_t real_size = str.length() + column_schema.get_data_length() - strlen;
      if (NULL == (ptr = static_cast<char *>(allocator.alloc(real_size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(ptr, str.ptr(), str.length());
        memset(ptr + str.length(), OB_PADDING_BINARY, column_schema.get_data_length() - strlen);
        ObString new_string(real_size, ptr);
        ObObj new_default_value;
        new_default_value.set_binary(new_string);
        if (OB_FAIL(column_schema.set_orig_default_value(new_default_value))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::pre_check_orig_column_schema(
    const AlterColumnSchema &alter_column_schema,
    const ObTableSchema &origin_table_schema,
    common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set)
{
  int ret = OB_SUCCESS;
  const ObString &orig_column_name = alter_column_schema.get_origin_column_name();
  const ObColumnSchemaV2 *orig_column_schema = origin_table_schema.get_column_schema(orig_column_name);
  const ObColumnSchemaV2 *column_schema_from_old_table_schema = origin_table_schema.get_column_schema(orig_column_name);
  ObColumnNameHashWrapper orig_column_key(orig_column_name);

  if (NULL == column_schema_from_old_table_schema) {
    ret = OB_ERR_BAD_FIELD_ERROR;
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, orig_column_name.length(), orig_column_name.ptr(),
                    origin_table_schema.get_table_name_str().length(),
                    origin_table_schema.get_table_name_str().ptr());
  } else if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
    //column that has been modified, can't not modify again
    ret = OB_ERR_BAD_FIELD_ERROR;
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR,
                    orig_column_name.length(), orig_column_name.ptr(),
                    origin_table_schema.get_table_name_str().length(),
                    origin_table_schema.get_table_name_str().ptr());
  } else if (OB_FAIL(check_generated_column_modify_authority(*orig_column_schema, alter_column_schema))) {
  }
  return ret;
}

int ObDDLService::check_generated_column_modify_authority(
    const ObColumnSchemaV2 &old_column_schema, const AlterColumnSchema &alter_column_schema)
{
  int ret = OB_SUCCESS;
  if (old_column_schema.is_generated_column() && alter_column_schema.is_generated_column()) {
    if ((old_column_schema.is_virtual_generated_column() && alter_column_schema.is_virtual_generated_column())
     || (old_column_schema.is_stored_generated_column() && alter_column_schema.is_stored_generated_column())) {
      ObString old_def;
      ObString alter_def;
      if (OB_FAIL(old_column_schema.get_cur_default_value().get_string(old_def))) {
      } else if (OB_FAIL(alter_column_schema.get_cur_default_value().get_string(alter_def))) {
      } else if (!ObCharset::case_insensitive_equal(old_def, alter_def)) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "Modify generated column definition");
      }
    } else {
      ret = OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN;
      LOG_USER_ERROR(OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN, "Changing the STORED status");
    }
  } else if (old_column_schema.is_generated_column() || alter_column_schema.is_generated_column()) {
    ret = OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN;
    LOG_USER_ERROR(OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN, "Changing the STORED status");
  }
  return ret;
}

int ObDDLService::update_generated_column_schema(
    const AlterColumnSchema &alter_column_schema,
    const ObColumnSchemaV2 &orig_column_schema,
    const ObTableSchema &origin_table_schema,
    const ObTimeZoneInfoWrap &tz_info_wrap,
    const share::ObLocalSessionVar *local_session_var,
    ObTableSchema &new_table_schema,
    const bool need_update_default_value,
    const bool need_update_session_var,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans)
{
  int ret = OB_SUCCESS;
  ObTableSchema::const_column_iterator col_iter = new_table_schema.column_begin();
  ObTableSchema::const_column_iterator col_end = new_table_schema.column_end();
  ObColumnSchemaV2 *column = nullptr;
  const bool need_del_stats = false;
  bool for_view = false;
  if (OB_ISNULL(tz_info_wrap.get_time_zone_info())) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (; OB_SUCC(ret) && col_iter != col_end; col_iter++) {
    if (OB_ISNULL(column = *col_iter)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (column->has_cascaded_column_id(orig_column_schema.get_column_id())) {
      ObColumnSchemaV2 new_generated_column_schema;
      if (OB_FAIL(new_generated_column_schema.assign(*column))) {
      } else if (need_update_session_var
                 && OB_FAIL(modify_generated_column_local_vars(new_generated_column_schema,
                                                              orig_column_schema.get_column_name_str(),
                                                              orig_column_schema.get_data_type(),
                                                              alter_column_schema,
                                                              new_table_schema,
                                                              local_session_var))) {
      } else if (need_update_default_value
                 && OB_FAIL(modify_generated_column_default_value(new_generated_column_schema,
                                                              const_cast<ObString&>(orig_column_schema.get_column_name_str()),
                                                               alter_column_schema.get_column_name_str(),
                                                               new_table_schema,
                                                               *tz_info_wrap.get_time_zone_info()))) {
      } else if (OB_FAIL(new_table_schema.alter_column(new_generated_column_schema,
                        ObTableSchema::CHECK_MODE_ONLINE,
                        for_view))) {
      } else if (OB_NOT_NULL(ddl_operator) && OB_NOT_NULL(trans)) {
        if (OB_FAIL(ddl_operator->update_single_column(*trans,
                                                       origin_table_schema,
                                                       new_table_schema,
                                                       new_generated_column_schema,
                                                       need_del_stats))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::modify_generated_column_default_value(ObColumnSchemaV2 &generated_column,
                                                         common::ObString &column_name,
                                                         const ObString &new_column_name,
                                                         const ObTableSchema &table_schema,
                                                         const ObTimeZoneInfo &tz_info)
{
  int ret = OB_SUCCESS;
  if (generated_column.is_generated_column()) {
    ObString col_def;
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
    ObRawExprFactory expr_factory(allocator);
    SMART_VARS_3((ObSQLSessionInfo, default_session), (ObExecContext, exec_ctx, allocator),
                (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
      LinkExecCtxGuard link_guard(default_session, exec_ctx);
      
      const ObServerRuntimeSchema *runtime_schema = NULL;
      ObSchemaGetterGuard schema_guard;
      ObRawExpr *expr = NULL;

      if (OB_FAIL(default_session.init(0, &allocator))) {
      } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
      } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
      } else if (OB_FAIL(generated_column.get_cur_default_value().get_string(col_def))) {
      } else if (FALSE_IT(exec_ctx.set_physical_plan_ctx(&phy_plan_ctx))) {
      } else if (FALSE_IT(exec_ctx.set_my_session(&default_session))) {
      } else if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(NULL,
                                                                     col_def,
                                                                     expr_factory,
                                                                     default_session,
                                                                     table_schema,
                                                                     expr))) {
      }
      if (OB_SUCC(ret)) {
        ObRawExprModifyColumnName modifyColumnName(new_column_name, column_name);
        if (OB_FAIL(modifyColumnName.modifyColumnName(*expr))) {
        } else {
          SMART_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], expr_str_buf) {
            MEMSET(expr_str_buf, 0, sizeof(expr_str_buf));
            ObString expr_def;
            int64_t pos = 0;
            ObObj default_value;
            ObRawExprPrinter expr_printer(expr_str_buf, OB_MAX_DEFAULT_VALUE_LENGTH, &pos, &schema_guard, &tz_info);
            if (OB_FAIL(expr_printer.do_print(expr, T_NONE_SCOPE, true))) {
            } else if (FALSE_IT(expr_def.assign_ptr(expr_str_buf, static_cast<int32_t>(pos)))) {
            } else if (FALSE_IT(default_value.set_varchar(expr_def))) {
            } else if (OB_FAIL(generated_column.set_cur_default_value(
                           default_value,
                           generated_column.is_default_expr_v2_column()))) {
            } else if (OB_FAIL(generated_column.set_orig_default_value(default_value))) {
            }
          }
        }
      }
      exec_ctx.set_physical_plan_ctx(NULL);
    }
  }
  return ret;
}

int ObDDLService::modify_generated_column_local_vars(ObColumnSchemaV2 &generated_column,
                                                    const common::ObString &column_name,
                                                    const ObObjType origin_type,
                                                    const AlterColumnSchema &new_column_schema,
                                                    const ObTableSchema &table_schema,
                                                    const share::ObLocalSessionVar *local_session_var) {
  int ret = OB_SUCCESS;
  if (generated_column.is_generated_column()
      && origin_type != new_column_schema.get_data_type()) {
    ObString col_def;
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
    ObRawExprFactory expr_factory(allocator);
    SMART_VARS_3((ObSQLSessionInfo, default_session), (ObExecContext, exec_ctx, allocator),
                 (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
      LinkExecCtxGuard link_guard(default_session, exec_ctx);
      
      const ObServerRuntimeSchema *runtime_schema = NULL;
      ObSchemaGetterGuard schema_guard;
      ObRawExpr *expr = NULL;
      if (OB_FAIL(default_session.init(0, &allocator))) {
      } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
      } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
      } else if (NULL != local_session_var
                 && OB_FAIL(sql::ObLocalSessionVarHelper::update_session_vars_with_local(*local_session_var, default_session))) {
      } else if (FALSE_IT(exec_ctx.set_physical_plan_ctx(&phy_plan_ctx))) {
      } else if (FALSE_IT(exec_ctx.set_my_session(&default_session))) {
      } else if (OB_FAIL(generated_column.get_cur_default_value().get_string(col_def))) {
      } else if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(NULL,
                                                                     col_def,
                                                                     expr_factory,
                                                                     default_session,
                                                                     table_schema,
                                                                     expr))) {
      }
      if (OB_SUCC(ret)) {
        ObRawExpr *expr_with_implicit_cast = NULL;
        ObRawExprResType dst_type;
        dst_type.set_meta(generated_column.get_meta_type());
        dst_type.set_accuracy(generated_column.get_accuracy());
        dst_type.set_collation_level(CS_LEVEL_IMPLICIT);
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(ObRawExprUtils::erase_operand_implicit_cast(expr, expr))) {
        } else if (OB_ISNULL(expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(modify_depend_column_type(expr, column_name, new_column_schema,
                                                     default_session))) {
        } else if (OB_FAIL(expr->formalize_with_local_vars(&default_session,
                                                          local_session_var,
                                                          OB_INVALID_INDEX_INT64))) {
        } else if (OB_FAIL(ObRawExprUtils::try_add_cast_expr_above(&expr_factory, &default_session,
                           *expr, dst_type, expr_with_implicit_cast))) {
        } else if (OB_ISNULL(expr_with_implicit_cast)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(expr_with_implicit_cast->formalize_with_local_vars(&default_session,
                                                                              local_session_var,
                                                                              OB_INVALID_INDEX_INT64))) {
        } else if (OB_FAIL(ObRawExprUtils::extract_local_vars_for_gencol(expr_with_implicit_cast,
                                                                         &default_session,
                                                                         generated_column))) {
        }
      }
      exec_ctx.set_physical_plan_ctx(NULL);
    }
  }
  return ret;
}

int ObDDLService::modify_depend_column_type(sql::ObRawExpr *expr,
                                            const ObString &column_name,
                                            const AlterColumnSchema &column_schema,
                                            ObSQLSessionInfo &session) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (expr->has_flag(IS_COLUMN)) {
    ObColumnRefRawExpr *column_expr = static_cast<ObColumnRefRawExpr *>(expr);
    if (ObColumnNameHashWrapper(column_expr->get_column_name()) == ObColumnNameHashWrapper(column_name)) {
      column_expr->set_data_type(column_schema.get_data_type());
      column_expr->set_lob_column(is_lob_storage(column_schema.get_data_type()));
      if (ob_is_string_type(column_schema.get_data_type())
        || ob_is_enumset_tc(column_schema.get_data_type())
        || ob_is_json_tc(column_schema.get_data_type())
        || ob_is_geometry_tc(column_schema.get_data_type())) {
        column_expr->set_collation_type(column_schema.get_collation_type());
        column_expr->set_collation_level(CS_LEVEL_IMPLICIT);
      } else {
        column_expr->set_collation_type(CS_TYPE_BINARY);
        column_expr->set_collation_level(CS_LEVEL_NUMERIC);
      }
      if (OB_SUCC(ret)) {
        column_expr->set_accuracy(column_schema.get_accuracy());
        if (column_schema.is_decimal_int()) {
          ObObjMeta data_meta = column_schema.get_meta_type();
          data_meta.set_scale(column_schema.get_accuracy().get_scale());
          column_expr->set_meta_type(data_meta);
        }
        if (OB_FAIL(column_expr->extract_info())) {
        }
      }
      if (OB_SUCC(ret) && (column_schema.is_enum_or_set() || column_schema.is_collection())) {
        if (OB_FAIL(ObRawExprUtils::init_column_expr_subschema(
                            column_schema, &session, *column_expr))) {
        }
      }
    }
  } else if (expr->has_flag(CNT_COLUMN)) {
    for (int64_t i = 0; OB_SUCC(ret) && i < expr->get_param_count(); ++i) {
      if (OB_FAIL(SMART_CALL(modify_depend_column_type(expr->get_param_expr(i), column_name,
                                                       column_schema, session)))) {
      }
    }
  }
  return ret;
}

int ObDDLService::modify_part_func_expr(const share::schema::ObTableSchema &orig_table_schema,
                                        const share::schema::ObColumnSchemaV2 &orig_column_schema,
                                        const share::schema::AlterColumnSchema &alter_column_schema,
                                        share::schema::ObTableSchema &new_table_schema,
                                        const common::ObTimeZoneInfo &tz_info,
                                        common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  bool is_partition_key = false;
  if (OB_FAIL(orig_table_schema.is_tbl_partition_key(orig_column_schema,
                                                     is_partition_key))) {
  } else if (is_partition_key) {
    if (share::schema::PARTITION_FUNC_TYPE_KEY_IMPLICIT != orig_table_schema.get_part_option().get_part_func_type()
        && orig_table_schema.get_part_option().get_part_func_expr_str().empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(modify_part_func_expr(orig_column_schema.get_column_name_str(),
                                             alter_column_schema.get_column_name_str(),
                                             new_table_schema, tz_info, allocator))) {
    }
  }

  return ret;
}

int ObDDLService::modify_part_func_expr(
    const ObString &orig_column_name,
    const ObString &alter_column_name,
    share::schema::ObTableSchema &table_schema,
    const common::ObTimeZoneInfo &tz_info,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;

  if (!table_schema.is_partitioned_table()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (share::schema::PARTITION_FUNC_TYPE_KEY_IMPLICIT != table_schema.get_part_option().get_part_func_type()
          && table_schema.get_part_option().get_part_func_expr_str().empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (PARTITION_LEVEL_ZERO == table_schema.get_part_level()
             || PARTITION_LEVEL_ONE == table_schema.get_part_level()) {
    if (OB_FAIL(modify_func_expr_column_name(
                orig_column_name, alter_column_name, table_schema, tz_info, allocator, false))) {
    }
  } else if (PARTITION_LEVEL_TWO == table_schema.get_part_level()) {
    if (OB_FAIL(modify_func_expr_column_name(
        orig_column_name, alter_column_name, table_schema, tz_info, allocator, false))) {
    } else if (OB_FAIL(modify_func_expr_column_name(
               orig_column_name, alter_column_name, table_schema, tz_info, allocator, true))) {
    }
  }
  return ret;
}

int ObDDLService::modify_func_expr_column_name(
    const ObString &orig_column_name,
    const ObString &alter_column_name,
    ObTableSchema &table_schema,
    const ObTimeZoneInfo &tz_info,
    common::ObIAllocator &allocator,
    bool is_sub_part)
{
  int ret = OB_SUCCESS;
  ObRawExprFactory expr_factory(allocator);
  
  const ObServerRuntimeSchema *runtime_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  ObRawExpr *expr = NULL;
  ObArray<ObQualifiedName> columns;
  const ObColumnSchemaV2 *col_schema = NULL;
  ObPartitionOption &part_option = table_schema.get_part_option();
  ObSubPartitionOption &sub_part_option = table_schema.get_sub_part_option();
  ObString orig_part_expr;
  ObArray<ObString> expr_strs;

  SMART_VARS_3((ObSQLSessionInfo, default_session), (ObExecContext, exec_ctx, allocator),
               (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
    LinkExecCtxGuard link_guard(default_session, exec_ctx);
    exec_ctx.set_my_session(&default_session);
    exec_ctx.set_physical_plan_ctx(&phy_plan_ctx);
    if (!is_sub_part) {
      orig_part_expr = part_option.get_part_func_expr_str();
    } else {
      orig_part_expr = sub_part_option.get_part_func_expr_str();
    }
    if (OB_FAIL(ret)) {
    } else if (part_option.get_part_func_type()
               == share::schema::PARTITION_FUNC_TYPE_KEY_IMPLICIT) {
      // partition by key(), no part func expr need to change
      // do nothing
    } else if (OB_FAIL(default_session.init(0, &allocator))) {
    } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
    } else if (OB_FAIL(
                 default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
    } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
    } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
    } else if (orig_part_expr.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(split_on(orig_part_expr, ',', expr_strs))) {
    } else {
      char *new_part_func_expr_buf = NULL;
      int64_t outer_pos = 0;
      if (OB_ISNULL(new_part_func_expr_buf =
                    static_cast<char *>(allocator.alloc(OB_MAX_SQL_LENGTH)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        ObRawExprModifyColumnName modifyColumnName(
            alter_column_name, orig_column_name);
        for (int64_t i = 0; OB_SUCC(ret) && i < expr_strs.count(); ++i) {
          expr = NULL;
          columns.reset();
          if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(
                      expr_strs.at(i), expr_factory, default_session,
                      expr, columns, &table_schema, NULL,
                      NULL, sql::ObResolverUtils::DISABLE_CHECK, false))) {
          }
          for (int64_t i = 0; OB_SUCC(ret) && i <columns.count(); i++) {
            const ObQualifiedName &q_name = columns.at(i);
            if (OB_UNLIKELY(!q_name.database_name_.empty()
                            || OB_UNLIKELY(!q_name.tbl_name_.empty()))) {
              ret = OB_ERR_UNEXPECTED;
              LOG_WARN("invaild generated_column column name", K(q_name));
            } else if (OB_ISNULL(col_schema = table_schema.get_column_schema(q_name.col_name_))) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(ObRawExprUtils::init_column_expr(*col_schema, NULL, *q_name.ref_expr_))) {
            } else {
              q_name.ref_expr_->set_ref_id(table_schema.get_table_id(), col_schema->get_column_id());
            }
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(modifyColumnName.modifyColumnName(*expr))) {
          } else {
            SMART_VAR(char[OB_MAX_SQL_LENGTH], expr_str_buf) {
              MEMSET(expr_str_buf, 0, sizeof(expr_str_buf));
              int64_t inner_pos = 0;
              ObRawExprPrinter expr_printer(expr_str_buf, OB_MAX_SQL_LENGTH, &inner_pos, &schema_guard, &tz_info);
              if (OB_FAIL(expr_printer.do_print(expr, T_NONE_SCOPE, true))) {
              } else if (0 == i
                         && OB_FAIL(databuff_printf(new_part_func_expr_buf,
                                                    OB_MAX_SQL_LENGTH,
                                                    outer_pos,
                                                    "%.*s",
                                                    static_cast<int>(inner_pos),
                                                    expr_str_buf))) {
              } else if (0 != i
                         && OB_FAIL(databuff_printf(new_part_func_expr_buf,
                                                    OB_MAX_SQL_LENGTH,
                                                    outer_pos,
                                                    ", %.*s",
                                                    static_cast<int>(inner_pos),
                                                    expr_str_buf))) {
              }
            }
          }
        }
        if (OB_SUCC(ret)) {
          ObString new_part_func_expr_str;
          if (FALSE_IT(new_part_func_expr_str.assign_ptr(
                      new_part_func_expr_buf, static_cast<int32_t>(outer_pos)))) {
          } else if (!is_sub_part && OB_FAIL(part_option.set_part_expr(new_part_func_expr_str))) {
          } else if (is_sub_part && OB_FAIL(sub_part_option.set_part_expr(new_part_func_expr_str))) {
          }
        }
      }
    }
    exec_ctx.set_physical_plan_ctx(NULL);
  }

  return ret;
}

int ObDDLService::modify_part_func_expr_for_global_index(
    const share::schema::ObColumnSchemaV2 &orig_column,
    const share::schema::ObColumnSchemaV2 &alter_column,
    share::schema::ObTableSchema &new_table_schema,
    const common::ObTimeZoneInfo &tz_info,
    common::ObIAllocator &allocator,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans,
    ObIArray<ObTableSchema> *global_idx_schema_array/*=NULL*/)
{
  int ret = OB_SUCCESS;
  const bool update_inner_table = nullptr != ddl_operator && nullptr != trans;
  ObSchemaGetterGuard schema_guard;
  
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;

  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(new_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    const ObTableSchema *index_schema = NULL;
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_schema))) {
      } else if (OB_ISNULL(index_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (index_schema->is_in_recyclebin()) {
        ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
      } else if (index_schema->is_global_index_table()
                 && index_schema->is_partitioned_table()) {
        const ObColumnSchemaV2 *origin_column_schema =
              index_schema->get_column_schema(orig_column.get_column_id());
        if (OB_ISNULL(origin_column_schema)) {
          // skip, this column is not in global index
        } else if (origin_column_schema->is_tbl_part_key_column()) {
          ObTableSchema new_index_schema;
          if (OB_FAIL(new_index_schema.assign(*index_schema))) {
          } else if (OB_FAIL(modify_part_func_expr(origin_column_schema->get_column_name_str(),
                      alter_column.get_column_name_str(), new_index_schema, tz_info, allocator))) {
          } else if (update_inner_table && OB_FAIL(ddl_operator->update_partition_option(*trans, new_index_schema))) {
          } else if (nullptr != global_idx_schema_array && OB_FAIL(global_idx_schema_array->push_back(new_index_schema))) {
          }
        }
      } else {
        // skip
      }
    } // end of for
  } // end of else
  return ret;
}

int ObDDLService::modify_constraint_check_expr(
    const share::schema::ObColumnSchemaV2 &orig_column,
    const share::schema::ObColumnSchemaV2 &alter_column,
    share::schema::ObTableSchema &table_schema,
    obcall::ObAlterTableArg &alter_table_arg,
    const common::ObTimeZoneInfo &tz_info,
    common::ObIAllocator &allocator,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans)
{
  const auto &drop_schema = alter_table_arg.alter_table_schema_;
  const auto drop_count = alter_table_arg.alter_constraint_type_ == obcall::ObAlterTableArg::DROP_CONSTRAINT
      ? drop_schema.get_constraint_count() : 0;
  sql::command::CheckRenameWriter writer{*schema_service_, orig_column, alter_column, table_schema,
      drop_schema, tz_info, allocator, ddl_operator, trans, {}};
  return sql::command::rewrite_renamed_checks(writer, table_schema.get_constraint_count(),
      drop_count, ddl_operator != nullptr && trans != nullptr);
}

// Refill column id for a not-null constraint that references a newly-added column.
// Case: alter table table_name add column_name not null.
int ObDDLService::refill_columns_id_for_not_null_constraint(
    const share::schema::ObTableSchema &alter_table_schema,
    const share::schema::ObColumnSchemaV2 &alter_column_schema)
{
  int ret = OB_SUCCESS;
  ObTableSchema::constraint_iterator target_cst_iter = nullptr;
  if (alter_column_schema.has_not_null_constraint()) {
    ObTableSchema::constraint_iterator cst_iter = alter_table_schema.constraint_begin_for_non_const_iter();
    for (; NULL == target_cst_iter && OB_SUCC(ret) &&
          cst_iter != alter_table_schema.constraint_end_for_non_const_iter();
          cst_iter++) {
      if (OB_ISNULL(*cst_iter)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (CONSTRAINT_TYPE_NOT_NULL == (*cst_iter)->get_constraint_type()) {
        ObString cst_col_name;
        if (OB_FAIL((*cst_iter)->get_not_null_column_name(cst_col_name))) {
        } else if (alter_column_schema.get_column_name_str().length() == cst_col_name.length()
            && 0 == alter_column_schema.get_column_name_str().compare(cst_col_name)) {
          target_cst_iter = cst_iter;
        }
        LOG_DEBUG("alter table add column not null", K((*cst_iter)->get_check_expr_str()), K(cst_col_name),
        K(alter_column_schema.get_column_name_str()));
      }
    }
    ObSEArray<uint64_t, 1> column_id_array;
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(target_cst_iter)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column_id_array.push_back(alter_column_schema.get_column_id()))) {
    } else if (OB_FAIL((*target_cst_iter)->assign_column_ids(column_id_array))) {
    }
  }
  return ret;
}

// column_id_array is invalid if newly-added check constraint is referenced to
// newly-added column, due to invalid column id in resolver phase.
// Case: alter table table_name add column_name constraint check(column_name < 10) check(column_name > 0).
int ObDDLService::refill_columns_id_for_check_constraint(
    const share::schema::ObTableSchema &orig_table_schema,
    const share::schema::ObTableSchema &alter_table_schema,
    const share::schema::ObColumnSchemaV2 &alter_column_schema,
    common::ObIAllocator &allocator)
{
  const auto plan = sql::command::plan_new_column_checks(
      {alter_table_schema, orig_table_schema}, alter_table_schema.get_constraint_count());
  int ret = plan.code;
  if (OB_SUCC(ret) && !plan.slots.empty()) {
    ObRawExprFactory expr_factory(allocator);
    
    const ObServerRuntimeSchema *runtime_schema = nullptr;
    ObSchemaGetterGuard schema_guard;
    SMART_VARS_3((sql::ObSQLSessionInfo, default_session), (ObExecContext, exec_ctx, allocator),
                 (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
      LinkExecCtxGuard link_guard(default_session, exec_ctx);
      exec_ctx.set_my_session(&default_session);
      exec_ctx.set_physical_plan_ctx(&phy_plan_ctx);
      if (OB_FAIL(default_session.init(0, &allocator))) {
      } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
      } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
      } else {
        sql::command::CheckRefillWriter writer{alter_table_schema, orig_table_schema,
            &alter_column_schema, expr_factory, default_session, {}, {}};
        ret = sql::command::refill_new_column_checks(writer, {plan.slots.data(), plan.slots.size()},
                                                     alter_column_schema.get_column_id());
      }
      exec_ctx.set_physical_plan_ctx(NULL);
    }
  }
  return ret;
}

int ObDDLService::refill_column_id_array_for_constraint(
    const ObAlterTableArg::AlterConstraintType op_type,
    const ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    AlterTableSchema &alter_table_schema)
{
  int ret = OB_SUCCESS;
  if (obcall::ObAlterTableArg::ADD_CONSTRAINT == op_type) {
    ObArenaAllocator allocator;
    ObRawExprFactory expr_factory(allocator);
    
    const ObServerRuntimeSchema *runtime_schema = nullptr;
    SMART_VAR(ObSQLSessionInfo, default_session) {
      if (OB_FAIL(default_session.init(0, &allocator))) {
      } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(default_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(default_session.load_all_sys_vars(schema_guard))) {
      } else if (OB_FAIL(default_session.load_default_configs_in_pc())) {
      } else {
        sql::command::CheckRefillWriter writer{alter_table_schema, new_table_schema, nullptr,
            expr_factory, default_session, {}, {}};
        ret = sql::command::refill_table_checks(writer, alter_table_schema.get_constraint_count());
      }
    }
  }
  return ret;
}

int ObDDLService::check_can_alter_column_type(
    const share::schema::ObColumnSchemaV2 &src_column,
    const share::schema::ObColumnSchemaV2 &dst_column,
    const share::schema::ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  bool is_change_column_type = false;
  bool is_in_index = false;
  bool has_generated_depend = src_column.has_generated_column_deps();
  if (OB_FAIL(check_is_change_column_type(src_column, dst_column, is_change_column_type))) {
  } else if (is_change_column_type) {
    if (OB_FAIL(check_column_in_index(src_column.get_column_id(), table_schema, is_in_index))) {
    } else if (is_in_index || has_generated_depend) {
      // is_in_index==true means : src_column is 'the index column' or 'index create by user'.
      const common::ObObjMeta &src_meta = src_column.get_meta_type();
      const common::ObObjMeta &dst_meta = dst_column.get_meta_type();
      // in mysql mode
      if (common::is_match_alter_integer_column_online_ddl_rules(src_meta, dst_meta)) {
          // support online ddl with index, generated column depended:
          // smaller integer -> big integer in mysql mode in version 4.2.2
      } else if (common::is_match_alter_string_column_online_ddl_rules(src_meta, dst_meta, src_column.get_data_length(), dst_column.get_data_length())) {
        // generated column type change of: varchar <-> tinytext; varbinary <-> tinyblob; smaller lob -> larger lob; (4.3.0.0)
      } else {
        ret = OB_NOT_SUPPORTED;
      }
    }
  }
  return ret;
}

int ObDDLService::check_is_change_column_type(
    const share::schema::ObColumnSchemaV2 &src_column,
    const share::schema::ObColumnSchemaV2 &dst_column,
    bool &is_change_column_type)
{
  int ret = OB_SUCCESS;
  is_change_column_type = src_column.get_data_type() != dst_column.get_data_type();
  LOG_INFO("check is change column type", K(is_change_column_type), K(src_column), K(dst_column));
  return ret;
}

int ObDDLService::check_column_in_index(
    const uint64_t column_id,
    const share::schema::ObTableSchema &table_schema,
    bool &is_in_index)
{
  int ret = OB_SUCCESS;
  
  ObSchemaGetterGuard schema_guard;
  ObArray<ObColDesc> column_ids;
  is_in_index = false;
  if (OB_UNLIKELY(!table_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(table_schema.get_rowkey_column_ids(column_ids))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < column_ids.count() && !is_in_index; ++i) {
      if (column_id == column_ids.at(i).col_id_) {
        is_in_index = true;
        LOG_WARN("column in data table rowkey columns", K(column_id));
      }
    }
    if (OB_SUCC(ret) && !is_in_index) {
      ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
      if (OB_FAIL(table_schema.get_simple_index_infos(simple_index_infos))) {
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count() && !is_in_index; ++i) {
        const ObTableSchema *index_table_schema = NULL;
        if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
        } else if (OB_ISNULL(index_table_schema)) {
          ret = OB_TABLE_NOT_EXIST;
        } else {
          column_ids.reuse();
          if (OB_FAIL(index_table_schema->get_column_ids(column_ids))) {
          }
          for (int64_t j = 0; OB_SUCC(ret) && !is_in_index && j < column_ids.count(); ++j) {
            const ObColumnSchemaV2 *column_schema = NULL;
            if (column_id == column_ids.at(j).col_id_) {
              is_in_index = true;
            } else if (column_ids.at(j).col_id_ > common::OB_MIN_SHADOW_COLUMN_ID) {
              // table schema get column_schema by shadow_column_id, the result is nullptr;
            } else if (OB_ISNULL(column_schema = table_schema.get_column_schema(column_ids.at(j).col_id_))) {
              ret = OB_SCHEMA_ERROR;
            } else if (column_schema->is_generated_column()) {
              ObArray<uint64_t> ref_column_ids;
              if (OB_FAIL(column_schema->get_cascaded_column_ids(ref_column_ids))) {
              } else {
                /*
                  If the column (namely A) is depended by a generated column, and users build an index on the generated column.
                  We consider the column (A) is in index.
                */
                is_in_index = has_exist_in_array(ref_column_ids, column_id);
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::fill_new_column_attributes(
    const AlterColumnSchema &alter_column_schema,
    ObColumnSchemaV2 &new_column_schema)
{
  int ret = OB_SUCCESS;
  int64_t new_schema_version = OB_INVALID_VERSION;
  
  if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
  } else {
    new_column_schema.set_column_name(alter_column_schema.get_column_name_str());
    new_column_schema.set_charset_type(alter_column_schema.get_charset_type());
    new_column_schema.set_collation_type(alter_column_schema.get_collation_type());
    new_column_schema.set_data_type(alter_column_schema.get_data_type());
    new_column_schema.set_data_length(alter_column_schema.get_data_length());
    new_column_schema.set_data_precision(alter_column_schema.get_data_precision());
    new_column_schema.set_data_scale(alter_column_schema.get_data_scale());
    {
      new_column_schema.set_cur_default_value(
          alter_column_schema.get_cur_default_value(),
          alter_column_schema.is_default_expr_v2_column());
    }
    new_column_schema.set_zero_fill(alter_column_schema.is_zero_fill());
    new_column_schema.set_is_hidden(alter_column_schema.is_hidden());
    new_column_schema.set_nullable(alter_column_schema.is_nullable());
    new_column_schema.set_autoincrement(alter_column_schema.is_autoincrement());
    new_column_schema.set_column_flags(alter_column_schema.get_column_flags());
    new_column_schema.set_comment(alter_column_schema.get_comment_str());
    new_column_schema.set_schema_version(new_schema_version);
    new_column_schema.set_on_update_current_timestamp(
        alter_column_schema.is_on_update_current_timestamp());
    new_column_schema.set_extended_type_info(alter_column_schema.get_extended_type_info());
    new_column_schema.set_srs_id(alter_column_schema.get_srs_id());
    new_column_schema.set_skip_index_attr(alter_column_schema.get_skip_index_attr().get_packed_value());
    new_column_schema.set_lob_chunk_size(alter_column_schema.get_lob_chunk_size());
    if (OB_FAIL(new_column_schema.get_local_session_var().deep_copy(alter_column_schema.get_local_session_var()))) {
    }
  }
  return ret;
}

int ObDDLService::alter_shadow_column_for_index(
    const ObArray<ObTableSchema> &idx_schema_array,
    const AlterColumnSchema *alter_column_schema,
    const ObColumnSchemaV2 &new_column_schema,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  bool need_del_stats = false;
  if (OB_ISNULL(alter_column_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!new_column_schema.is_rowkey_column()) {
    // column is not rowkey column, need not update
  } else {
    const ObColumnSchemaV2 *origin_shadow_column_schema = nullptr;
    for (int64_t i = 0; OB_SUCC(ret) && i < idx_schema_array.count(); ++i) {
      const ObTableSchema& idx_table_schema = idx_schema_array.at(i);
      if (idx_table_schema.get_shadow_rowkey_column_num() > 0) {
        const ObColumnSchemaV2 *origin_shadow_column_schema = nullptr;
        if (OB_ISNULL(origin_shadow_column_schema = idx_table_schema.get_column_schema(alter_column_schema->get_column_id() + common::OB_MIN_SHADOW_COLUMN_ID))) {
          ret = OB_ENTRY_NOT_EXIST;
        } else if (!origin_shadow_column_schema->is_rowkey_column()) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          SMART_VAR(ObColumnSchemaV2, new_aux_column_schema) {
            new_aux_column_schema.reset();
            if (OB_FAIL(new_aux_column_schema.assign(*origin_shadow_column_schema))){
            } else if (OB_FAIL(fill_new_column_attributes(*alter_column_schema, new_aux_column_schema))) {
            } else if (FALSE_IT(new_aux_column_schema.set_autoincrement(false))) {
              // shadow column of index table should not be auto_increment
            } else if (OB_FAIL(ObIndexBuilderUtil::set_shadow_column_info(origin_shadow_column_schema->get_column_name(), origin_shadow_column_schema->get_column_id(), new_aux_column_schema))) {
            } else if (OB_FAIL(ddl_operator.update_single_column(trans,
                      idx_table_schema,
                      idx_table_schema,
                      new_aux_column_schema,
                      need_del_stats))) {
            } else if (OB_FAIL(ddl_operator.sync_aux_schema_version_for_history(
                    trans,
                    idx_table_schema))) {
            }
          } // end SMART_VAR
        }
      }
    } // end for
  }
  return ret;
}


int ObDDLService::check_new_column_for_index(
    ObIArray<ObTableSchema> &idx_schemas,
    const ObColumnSchemaV2 &new_column_schema)
{
  int ret = OB_SUCCESS;
  int idx_cnt = idx_schemas.count();
  ObTableSchema *index_table_schema = NULL;
  ObColumnSchemaV2 copy_index_column_schema;
  bool for_view = false;
  for (int64_t i = 0; OB_SUCC(ret) && i < idx_cnt; ++i) {
    index_table_schema = &idx_schemas.at(i);
    if (OB_ISNULL(index_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
      RS_LOG(WARN, "table schema should not be null", K(ret));
    } else {
      const ObColumnSchemaV2 *origin_idx_column_schema =
        index_table_schema->get_column_schema(new_column_schema.get_column_id());
      if (NULL == origin_idx_column_schema) {
        RS_LOG(INFO, "index table do not contain this column",
               "column_name", new_column_schema.get_column_name_str(),
               "index_table", index_table_schema->get_table_name_str());
        continue;
      } else if (!origin_idx_column_schema->is_rowkey_column()) {
        RS_LOG(INFO, "ingore not rowkey column",
               "column_name", new_column_schema.get_column_name_str(),
               "index_table", index_table_schema->get_table_name_str());
      } else {
        copy_index_column_schema.reset();
        if (OB_FAIL(copy_index_column_schema.assign(new_column_schema))) {
        } else {
          copy_index_column_schema.set_rowkey_position(origin_idx_column_schema->get_rowkey_position());
          copy_index_column_schema.set_index_position(origin_idx_column_schema->get_index_position());
          copy_index_column_schema.set_tbl_part_key_pos(origin_idx_column_schema->get_tbl_part_key_pos());
          if (OB_FAIL(index_table_schema->alter_column(copy_index_column_schema,
                      ObTableSchema::CHECK_MODE_ONLINE,
                      for_view))) {
          } else if (!index_table_schema->is_valid()) {
            ret = OB_SCHEMA_ERROR;
            RS_LOG(WARN, "idx table schema is invalid!", K(ret));
          }
        }
      }
    }
  }
  return ret;
}

// wrapper for alter column effects
// if column is in
// 1. update index if modified column is in index
// but 2 is disabled for now
int ObDDLService::alter_table_update_index_and_view_column(
    const ObTableSchema &new_table_schema,
    const ObColumnSchemaV2 &new_column_schema,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    const ObIArray<ObTableSchema> *global_idx_schema_array/*=NULL*/)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(alter_table_update_aux_column(new_table_schema, new_column_schema,
             ddl_operator, trans, global_idx_schema_array))) {
  }
  return ret;
}

// aux schema column
int ObDDLService::alter_table_update_aux_column(
    const ObTableSchema &new_table_schema,
    const ObColumnSchemaV2 &new_column_schema,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    const ObIArray<ObTableSchema> *global_idx_schema_array/*=NULL*/)
{
  int ret = OB_SUCCESS;
  //update column in aux table
  ObSchemaGetterGuard schema_guard;
  ObColumnSchemaV2 new_aux_column_schema;
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  
  const bool need_del_stats = false;

  if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(new_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    //update all aux table schema
    const ObTableSchema *aux_table_schema = NULL;
    int64_t N = simple_index_infos.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
      aux_table_schema = NULL;
      if (OB_NOT_NULL(global_idx_schema_array) && !global_idx_schema_array->empty()) {
        for (int64_t j = 0; OB_SUCC(ret) && j < global_idx_schema_array->count(); ++j) {
          if (simple_index_infos.at(i).table_id_ == global_idx_schema_array->at(j).get_table_id()) {
            aux_table_schema = &(global_idx_schema_array->at(j));
            break;
          }
        }
      }
      uint64_t tid = simple_index_infos.at(i).table_id_;
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(aux_table_schema)
                 && OB_FAIL(schema_guard.get_table_schema( tid, aux_table_schema))) {
        RS_LOG(WARN, "get_table_schema failed", K(ret), K(tid));
      } else if (OB_ISNULL(aux_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
        RS_LOG(WARN, "aux schema should not be null", K(ret));
      } else if (aux_table_schema->is_in_recyclebin()) {
        ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
      } else {
        const ObColumnSchemaV2 *origin_column_schema =
            aux_table_schema->get_column_schema(new_column_schema.get_column_id());
        if (NULL != origin_column_schema) {
          // exist such column in aux schema
          if (OB_FAIL(new_aux_column_schema.assign(new_column_schema))) {
          } else {
            new_aux_column_schema.set_table_id(aux_table_schema->get_table_id());
            new_aux_column_schema.set_autoincrement(false);
            // Save the index rowkey and index positions.
            if (origin_column_schema->is_user_specified_storing_column()) {
              new_aux_column_schema.add_column_flag(USER_SPECIFIED_STORING_COLUMN_FLAG);
            }
            new_aux_column_schema.set_rowkey_position(origin_column_schema->get_rowkey_position());
            new_aux_column_schema.set_index_position(origin_column_schema->get_index_position());
            new_aux_column_schema.set_tbl_part_key_pos(origin_column_schema->get_tbl_part_key_pos());
            ObIndexBuilderUtil::del_column_flags_and_default_value(new_aux_column_schema);
            if (OB_SUCC(ret) && aux_table_schema->is_vec_index() &&
                OB_FAIL(ObVectorIndexUtil::alter_vec_aux_column_schema(*aux_table_schema, new_column_schema, new_aux_column_schema))) {
            }
          }
          //will only update some attribute, not include rowkey postion or aux position
          if (FAILEDx(ddl_operator.update_single_column(trans, *aux_table_schema, *aux_table_schema,
                                                                  new_aux_column_schema, need_del_stats))) {
          }

          //  update relevant shadow pk when column changed
          const ObColumnSchemaV2 *shadow_column = nullptr;
          if (OB_FAIL(ret)) {
          } else if (!aux_table_schema->is_global_index_table()) {
            /* skip */
          } else if (OB_ISNULL(shadow_column = aux_table_schema->get_column_schema(origin_column_schema->get_column_id() + common::OB_MIN_SHADOW_COLUMN_ID))) {
            /* skip */
          } else {
            const bool need_del_stat = false;
            ObColumnSchemaV2 new_shadow_column;
            new_shadow_column.assign(*shadow_column);
            new_shadow_column.set_data_type(new_column_schema.get_data_type());
            if (OB_FAIL(ddl_operator.update_single_column(trans, *aux_table_schema, *aux_table_schema,
                                                          new_shadow_column, need_del_stat))) {
            }
          }

          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(ddl_operator.sync_aux_schema_version_for_history(
                  trans,
                  *aux_table_schema))) {
          }
        }
      }
    } // end of for
  } // end of else
  return ret;
}


int ObDDLService::redistribute_column_ids(
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  hash::ObHashMap<uint64_t, uint64_t> column_id_map;
  if (OB_FAIL(column_id_map.create(OB_MAX_COLUMN_NUMBER / 2, lib::ObLabel("DDLSrvTmp")))) {
  } else if (OB_FAIL(new_table_schema.generate_new_column_id_map(column_id_map))) {
  } else if (OB_FAIL(new_table_schema.convert_column_ids_for_ddl(column_id_map))) {
  } else if (OB_FAIL(new_table_schema.sort_column_array_by_column_id())) {
  }
  return ret;
}

int ObDDLService::delete_constraint_update_new_table(
    const AlterTableSchema &alter_table_schema,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  // remove constraint from new table schema caused by drop column.
  for (ObTableSchema::const_constraint_iterator iter = alter_table_schema.constraint_begin();
      OB_SUCC(ret) && iter != alter_table_schema.constraint_end(); iter ++) {
    if (OB_FAIL(new_table_schema.delete_constraint((*iter)->get_constraint_name_str()))) {
    } else {/* do nothing */}
  }
  return ret;
}

int ObDDLService::drop_column_update_new_table(
    const ObString &column_name,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  
  ObColumnSchemaV2 *new_origin_col = new_table_schema.get_column_schema(column_name);
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
  } else if (OB_ISNULL(new_origin_col)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObColumnSchemaV2 *next_col = new_table_schema.get_column_schema_by_prev_next_id(new_origin_col->get_next_column_id());
    if (OB_ISNULL(next_col)) {
      // do nothing since local_column is tail column
    } else {
      next_col->set_prev_column_id(new_origin_col->get_prev_column_id());
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(new_table_schema.delete_column(new_origin_col->get_column_name_str()))) {
    }
  }
  return ret;
}

// update relevant inner table if all of schema_guard, ddl_operator and trans are not null
int ObDDLService::add_new_column_to_table_schema(
    const ObTableSchema &origin_table_schema,
    const AlterTableSchema &alter_table_schema,
    const common::ObTimeZoneInfoWrap &tz_info_wrap,
    share::ObLocalSessionVar &local_session_var,
    common::ObIAllocator &allocator,
    ObTableSchema &new_table_schema,
    AlterColumnSchema &alter_column_schema,
    ObIArray<ObString> &gen_col_expr_arr,
    ObSchemaGetterGuard &schema_guard,
    uint64_t &curr_udt_set_id,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans)
{
  int ret = OB_SUCCESS;
  const ObSQLMode sql_mode = alter_table_schema.get_sql_mode();
  const bool update_inner_table = nullptr != ddl_operator && nullptr != trans;

  bool is_contain_part_key = false;
  if (OB_ISNULL(tz_info_wrap.get_time_zone_info())
             || OB_ISNULL(tz_info_wrap.get_time_zone_info()->get_tz_info_map())) {
    ret = OB_ERR_UNEXPECTED;
  }
  // fill column collation
  if (OB_FAIL(ret)) {
  } else if (ObGeometryTC == alter_column_schema.get_data_type_class()
             && !alter_column_schema.is_nullable()) {
    ret = OB_ER_INVALID_USE_OF_NULL;
  } else if (OB_FAIL(fill_column_collation(sql_mode,
                                           new_table_schema,
                                           allocator,
                                           alter_column_schema))) {
  } else {
    int64_t max_used_column_id = new_table_schema.get_max_used_column_id();
    
    if (is_inner_table(new_table_schema.get_table_id())
        && (OB_INVALID_ID == alter_column_schema.get_column_id()
        || alter_column_schema.get_column_id() != max_used_column_id + 1)) {
      // 225 is barrier version, after this adding column in system table need specify column_id
      ret = OB_OP_NOT_ALLOW;
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, "inner table add column without column_id");
    } else {
      alter_column_schema.set_column_id(++max_used_column_id);
      alter_column_schema.set_rowkey_position(0);
      alter_column_schema.set_index_position(0);
      alter_column_schema.set_not_part_key();
      alter_column_schema.set_table_id(new_table_schema.get_table_id());
      
      new_table_schema.set_max_used_column_id(max_used_column_id);
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(refill_columns_id_for_check_constraint(origin_table_schema,
                                                            alter_table_schema,
                                                            alter_column_schema,
                                                            allocator))) {
  } else if (false
    && OB_FAIL(refill_columns_id_for_not_null_constraint(alter_table_schema,
                                                         alter_column_schema))) {
  }
  if (OB_SUCC(ret)) {
    ObSchemaChecker schema_checker;
    if (OB_FAIL(schema_checker.init(schema_guard))) {
    } else if (OB_FAIL(ObDDLResolver::check_default_value(
                alter_column_schema.get_cur_default_value(),
                tz_info_wrap, &local_session_var, allocator,
                new_table_schema,
                alter_column_schema,
                gen_col_expr_arr,
                alter_table_schema.get_sql_mode(),
                &schema_checker, nullptr, nullptr))) {
    } else if (OB_FAIL(resolve_orig_default_value(alter_column_schema,
                                                  tz_info_wrap,
                                                  allocator))) {
    } else if (alter_column_schema.is_primary_key_) {
      if (new_table_schema.get_rowkey_column_num() > 0) {
        if (new_table_schema.is_table_without_pk()) {
          ret = OB_NOT_SUPPORTED;
        } else {
          ret = OB_ERR_MULTIPLE_PRI_KEY;
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    const ObColumnSchemaV2 *mem_col = NULL;
    if (OB_FAIL(resolve_timestamp_column(&alter_column_schema,
                                         new_table_schema,
                                         alter_column_schema,
                                         tz_info_wrap,
                                         allocator))) {
    } else if (OB_FAIL(deal_default_value_padding(alter_column_schema, allocator))) {
    } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
    } else if (OB_FAIL(update_prev_id_and_add_column_(origin_table_schema,
               new_table_schema, alter_column_schema, ddl_operator, trans))) {
    } else if (OB_ISNULL(mem_col = new_table_schema.get_column_schema(
                                    alter_column_schema.get_column_id()))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      alter_column_schema.set_prev_column_id(mem_col->get_prev_column_id());
      if (update_inner_table) {
        if (OB_FAIL(ddl_operator->insert_single_column(*trans,
                new_table_schema, alter_column_schema))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::gen_alter_column_new_table_schema_offline(
    const ObTableSchema &origin_table_schema,
    AlterTableSchema &alter_table_schema,
    ObTableSchema &new_table_schema,
    obcall::ObAlterTableArg &alter_table_arg,
    ObSchemaGetterGuard &schema_guard,
    bool &need_redistribute_column_id)
{
  int ret = OB_SUCCESS;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  need_redistribute_column_id = false;
  bool is_contain_part_key = false;
  // drop column related.
  int64_t new_tbl_visible_cols_cnt_after_alter = 0;
  int64_t last_drop_column_id = 0;
  ObArray<uint64_t> drop_cols_id_arr;
  uint64_t curr_udt_set_id = 0;

  ObSchemaChecker schema_checker;
  if (OB_ISNULL(tz_info_wrap.get_time_zone_info())
      || OB_ISNULL(tz_info_wrap.get_time_zone_info()->get_tz_info_map())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_checker.init(schema_guard))) {
  } else {
    AlterColumnSchema *alter_column_schema;
    ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
    ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
    common::hash::ObHashSet<ObColumnNameHashWrapper> update_column_name_set;
    ObSEArray<ObString, 4> gen_col_expr_arr;
    if (OB_FAIL(update_column_name_set.create(32))) {
    } else if (OB_FAIL(get_all_dropped_column_ids(alter_table_arg,
                                                  origin_table_schema,
                                                  drop_cols_id_arr,
                                                  &new_tbl_visible_cols_cnt_after_alter/*final columns count of new table*/,
                                                  &last_drop_column_id))) {
    } else if (drop_cols_id_arr.size() > 0) {
      if (OB_FAIL(check_drop_column_with_drop_foreign_key(alter_table_arg,
                                                          origin_table_schema,
                                                          drop_cols_id_arr))) {
      } else if (OB_FAIL(check_drop_column_with_drop_constraint(alter_table_arg,
                                                                schema_guard,
                                                                origin_table_schema,
                                                                drop_cols_id_arr))) {
      } else if (OB_FAIL(delete_constraint_update_new_table(alter_table_schema,
                                                            new_table_schema))) {
      } else {/* do nothing. */}
    }
    bool is_rename_first = false;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(check_rename_first(alter_table_schema, origin_table_schema,
                                          is_rename_first))) {
    }
    if (OB_SUCC(ret) && is_rename_first) {
      if (OB_FAIL(pre_rename_mysql_columns_offline(
                   origin_table_schema, alter_table_schema, alter_table_arg,
                   new_table_schema, schema_checker, schema_guard, update_column_name_set,
                   need_redistribute_column_id, is_contain_part_key))) {
      }
    }
    share::schema::ObTableSchema::const_column_iterator iter = origin_table_schema.column_begin();
    share::schema::ObTableSchema::const_column_iterator end = origin_table_schema.column_end();
    for (; OB_SUCC(ret) && iter != end; ++iter) {
      const share::schema::ObColumnSchemaV2 *column = *iter;
      if (OB_ISNULL(column)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("invalid column schema", K(column));
      } else if (column->is_generated_column()) {
        const common::ObObj* ObObjtmp = &column->get_cur_default_value();
        if (OB_FAIL(gen_col_expr_arr.push_back(ObObjtmp->get_string()))) {
        }
      }
    }
    for (; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
      if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
        // column that has been add, alter, change or modify
        const ObColumnSchemaV2 *orig_column_schema = NULL;
        const ObSchemaOperationType op_type = alter_column_schema->alter_type_;
        switch (op_type) {
          case OB_DDL_DROP_COLUMN: {
            if (OB_FAIL(drop_column_offline(origin_table_schema, new_table_schema,
                                                   schema_guard, orig_column_name,
                                                   new_tbl_visible_cols_cnt_after_alter, last_drop_column_id))) {
            } else {
              need_redistribute_column_id = true;
            }
            break;
          }
          case OB_DDL_ADD_COLUMN: {
            if (OB_FAIL(add_new_column_to_table_schema(origin_table_schema,
                                                       alter_table_schema,
                                                       tz_info_wrap,
                                                       alter_table_arg.local_session_var_,
                                                       alter_table_arg.allocator_,
                                                       new_table_schema,
                                                       *alter_column_schema,
                                                       gen_col_expr_arr,
                                                       schema_guard,
                                                       curr_udt_set_id,
                                                       nullptr,
                                                       nullptr))) {
            } else {
              ObSEArray<ObString, 1> new_pk_column;
              if (alter_column_schema->is_primary_key_) {
                if (new_table_schema.is_table_with_pk()) {
                  ret = OB_ERR_MULTIPLE_PRI_KEY;
                } else if (OB_FAIL(new_pk_column.push_back(alter_column_schema->get_column_name_str()))){
                } else if (OB_FAIL(add_primary_key(new_pk_column, new_table_schema))) {
                } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
                }
              }
            }
            if (OB_FAIL(ret)) {
            } else {
              const ObString &column_name = alter_column_schema->get_column_name_str();
              ObColumnNameHashWrapper column_key(column_name);
              if (OB_FAIL(ret)) {
              } else {
                need_redistribute_column_id = true;
              }
            }
            break;
          }
          case OB_DDL_CHANGE_COLUMN:
          case OB_DDL_MODIFY_COLUMN: {
            if (is_rename_first && alter_column_schema->alter_type_ == OB_DDL_CHANGE_COLUMN
                && is_rename_column(*alter_column_schema)) {
              // do nothing
            } else {
              ObColumnSchemaV2 new_column_schema;
              ObSEArray<ObString, 1> new_pk_column;
              bool is_change_column_order = false;
              orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
              ObColumnNameHashWrapper orig_column_key(orig_column_name);
              if (OB_FAIL(prepare_change_modify_column_offline(
                                                       *alter_column_schema, origin_table_schema,
                                                       alter_table_schema,
                                                       alter_table_arg, new_table_schema,
                                                       schema_checker, schema_guard,
                                                       update_column_name_set,
                                                       new_column_schema,
                                                       is_contain_part_key))) {
              } else if (OB_FAIL(new_table_schema.alter_column(
                           new_column_schema, ObTableSchema::CHECK_MODE_OFFLINE, false))) {
              } else if (alter_column_schema->is_primary_key_) {
                if (OB_FAIL(new_pk_column.push_back(alter_column_schema->get_column_name_str()))) {
                }
              }
              if (OB_FAIL(ret)) {
              } else if (!new_pk_column.empty() && OB_FAIL(add_primary_key(new_pk_column, new_table_schema))) {
              } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
              } else {
                if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
                  ret = OB_HASH_EXIST;
                  RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
                } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
                } else if (OB_FAIL(check_is_change_column_order(
                             new_table_schema, *alter_column_schema, is_change_column_order))) {
                } else if (is_change_column_order) {
                  //in add column instant, same column name's column id is not the same
                  //no need to check column schema's column id
                  if (OB_FAIL(new_table_schema.reorder_column(
                               new_column_schema.get_column_name_str(),
                               alter_column_schema->is_first_,
                               alter_column_schema->get_prev_column_name(),
                               alter_column_schema->get_next_column_name()))) {
                  } else {
                    need_redistribute_column_id = true;
                  }
                }
              }
            }
            break;
          }
          case OB_DDL_ALTER_COLUMN: {
            ObSchemaChecker schema_checker;
            orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
            ObColumnNameHashWrapper orig_column_key(orig_column_name);
            if (OB_FAIL(schema_checker.init(schema_guard))) {
            } else if (OB_ISNULL(orig_column_schema)) {
              ret = OB_ERR_BAD_FIELD_ERROR;
              LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, orig_column_name.length(), orig_column_name.ptr(),
                    origin_table_schema.get_table_name_str().length(), origin_table_schema.get_table_name_str().ptr());
            } else if (OB_FAIL(pre_check_orig_column_schema(*alter_column_schema,
                                                     origin_table_schema,
                                                     update_column_name_set))) {
            }
            //column that has been modified, can't not modify again
            if (OB_SUCC(ret)) {
              ObColumnSchemaV2 new_column_schema;
              bool for_view = false;
              if (OB_FAIL(new_column_schema.assign(*orig_column_schema))) {
              } else if (OB_FAIL(resolve_timestamp_column(alter_column_schema,
                                                   new_table_schema,
                                                   new_column_schema,
                                                   tz_info_wrap,
                                                   allocator))) {
              } else if (OB_FAIL(new_table_schema.alter_column(new_column_schema,
                         ObTableSchema::CHECK_MODE_OFFLINE,
                         for_view))) {
              } else {
                ObObj default_value;
                if (alter_column_schema->is_drop_default_) {
                  default_value.set_null();
                  if (OB_FAIL(new_column_schema.set_cur_default_value(default_value, false))) {
                  } else {
                    new_column_schema.del_column_flag(DEFAULT_EXPR_V2_COLUMN_FLAG);
                  }
                } else {
                  default_value = alter_column_schema->get_cur_default_value();
                  bool is_default_expr_v2 = alter_column_schema->is_default_expr_v2_column();
                  if (!default_value.is_null() && ob_is_text_tc(new_column_schema.get_data_type())) {
                    ret = OB_INVALID_DEFAULT;
                    LOG_USER_ERROR(OB_INVALID_DEFAULT, new_column_schema.get_column_name_str().length(),
                                                       new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "BLOB, TEXT column can't have a default value!", K(default_value), K(ret));
                  } else if (ob_is_json_tc(new_column_schema.get_data_type())
                             || ob_is_geometry_tc(new_column_schema.get_data_type())
                             || ob_is_collection_sql_type(new_column_schema.get_data_type())) {
                    // cannot alter json column to any default value
                    // text column also cannot be alter to null in mysql
                    ret = OB_ERR_BLOB_CANT_HAVE_DEFAULT;
                    LOG_USER_ERROR(OB_ERR_BLOB_CANT_HAVE_DEFAULT, new_column_schema.get_column_name_str().length(),
                                   new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "JSON column can't have a default value!", K(default_value), K(ret));
                  } else if (!new_column_schema.is_nullable() && default_value.is_null()) {
                    ret = OB_INVALID_DEFAULT;
                    LOG_USER_ERROR(OB_INVALID_DEFAULT, new_column_schema.get_column_name_str().length(),
                                   new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "not null column with default value null!", K(ret));
                  } else if (OB_FAIL(new_column_schema.set_cur_default_value(default_value,
                                                                             is_default_expr_v2))) {
                  } else if (OB_FAIL(ObDDLResolver::check_default_value(new_column_schema.get_cur_default_value(),
                                                                        tz_info_wrap,
                                                                        &alter_table_arg.local_session_var_,
                                                                        allocator,
                                                                        new_table_schema,
                                                                        new_column_schema,
                                                                        gen_col_expr_arr,
                                                                        alter_table_schema.get_sql_mode(),
                                                                        &schema_checker, nullptr, nullptr))) {
                  }
                }
              }
              if (OB_SUCC(ret)) {
                if (OB_FAIL(new_table_schema.alter_column(new_column_schema,
                            ObTableSchema::CHECK_MODE_OFFLINE,
                            for_view))) {
                } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
                } else {
                  if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
                    ret = OB_HASH_EXIST;
                    RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
                  } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
                  }
                }
              }
            }
            break;
          }
          default: {
            ret = OB_ERR_UNEXPECTED;
            RS_LOG(WARN, "invalid offline ddl operator type!", K_(alter_column_schema->alter_type));
            break;
          }
        }
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(check_has_multi_autoinc(new_table_schema))) {
    }
    if (OB_SUCC(ret) && need_redistribute_column_id) {
      if (OB_FAIL(redistribute_column_ids(new_table_schema))) {
      } else {
        // do nothing
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(new_table_schema.sort_column_array_by_column_id())) {
      }
    }
  }
  return ret;
}

// update relevant inner table if both ddl_operator and trans are not null
int ObDDLService::update_prev_id_for_add_column(const ObTableSchema &origin_table_schema,
    ObTableSchema &new_table_schema,
    AlterColumnSchema &alter_column_schema,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans)
{
  int ret = OB_SUCCESS;
  
  const bool is_first = alter_column_schema.is_first_;
  const bool is_after = (!alter_column_schema.get_prev_column_name().empty());
  const bool is_before = (!alter_column_schema.get_next_column_name().empty());
  const bool is_last = !(is_first || is_after || is_before);
  const bool update_inner_table = nullptr != ddl_operator && nullptr != trans;
  const bool need_del_stats = false;
  if (is_last) {
    // do nothing
  } else {
    ObString pos_column_name;
    const uint64_t alter_column_id = alter_column_schema.get_column_id();
    if (is_first) {
      // this first means the first of no hidden/shdow column.
      ObColumnIterByPrevNextID iter(new_table_schema);
      const ObColumnSchemaV2 *head_col = NULL;
      const ObColumnSchemaV2 *col = NULL;
      bool is_first = false;
      while (OB_SUCC(ret) && OB_SUCC(iter.next(col))) {
        if (OB_ISNULL(col)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (col->is_shadow_column() || col->is_hidden()) {
          // do nothing
        } else if (!is_first) {
          head_col = col;
          is_first = true;
        }
      }
      if (ret != OB_ITER_END) {
      } else {
        ret = OB_SUCCESS;
        if (OB_ISNULL(head_col)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          alter_column_schema.set_next_column_name(head_col->get_column_name());
        }
      }
    }
    if (OB_SUCC(ret)) {
      pos_column_name = (is_after ? alter_column_schema.get_prev_column_name()
          : alter_column_schema.get_next_column_name());
      ObColumnSchemaV2 *pos_column_schema = new_table_schema.get_column_schema(pos_column_name);
      ObColumnSchemaV2 *update_column_schema = NULL;
      if (OB_ISNULL(pos_column_schema)) {
        ret = OB_ERR_BAD_FIELD_ERROR;
        LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, pos_column_name.length(), pos_column_name.ptr(),
                      new_table_schema.get_table_name_str().length(),
                      new_table_schema.get_table_name_str().ptr());
      } else {
        if (is_after) {
          // add column after
          alter_column_schema.set_prev_column_id(pos_column_schema->get_column_id());
          update_column_schema = new_table_schema.get_column_schema_by_prev_next_id(pos_column_schema->get_next_column_id());
          if (OB_NOT_NULL(update_column_schema)) {
            update_column_schema->set_prev_column_id(alter_column_id);
          }
        } else {
          // add column before / first
          alter_column_schema.set_prev_column_id(pos_column_schema->get_prev_column_id());
          update_column_schema = pos_column_schema;
          update_column_schema->set_prev_column_id(alter_column_id);
        }
        if (OB_SUCC(ret)) {
          if (OB_ISNULL(update_column_schema)) {
            // alter column is the last column
          } else if (update_inner_table) {
            if (OB_FAIL(ddl_operator->update_single_column(
                        *trans,
                        origin_table_schema,
                        new_table_schema,
                        *update_column_schema,
                        need_del_stats))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::update_prev_id_and_add_column_(
    const ObTableSchema &origin_table_schema,
    ObTableSchema &new_table_schema,
    AlterColumnSchema &alter_column_schema,
    ObDDLOperator *ddl_operator,
    common::ObMySQLTransaction *trans)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(update_prev_id_for_add_column(origin_table_schema, new_table_schema,
              alter_column_schema, ddl_operator, trans))) {
  } else if (OB_FAIL(new_table_schema.add_column(alter_column_schema))) {
    if (OB_ERR_COLUMN_DUPLICATE == ret) {
      const ObString &column_name = alter_column_schema.get_column_name_str();
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, column_name.length(), column_name.ptr());
    }
  }
  return ret;
}

int ObDDLService::alter_table_column(const ObTableSchema &origin_table_schema,
                                     const AlterTableSchema &alter_table_schema,
                                     ObTableSchema &new_table_schema,
                                     obcall::ObAlterTableArg &alter_table_arg,
                                     ObSchemaGetterGuard &schema_guard,
                                     ObDDLOperator &ddl_operator,
                                     common::ObMySQLTransaction &trans,
                                     ObIArray<ObTableSchema> *global_idx_schema_array/*=NULL*/)
{
  int ret = OB_SUCCESS;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;

  bool for_view = false;
  const bool need_del_stats = false;
  LOG_INFO("check before alter table column", K(origin_table_schema),
  K(alter_table_schema), K(new_table_schema));
  ObSchemaChecker schema_checker;
  // drop column related.
  int64_t new_tbl_visible_cols_cnt_after_alter = 0;
  int64_t last_drop_column_id = OB_INVALID_ID;
  ObArray<uint64_t> drop_cols_id_arr;
  ObArray<uint64_t> unused_column_ids;
  if (OB_FAIL(schema_checker.init(schema_guard))) {
  } else if (OB_ISNULL(tz_info_wrap.get_time_zone_info())
             || OB_ISNULL(tz_info_wrap.get_time_zone_info()->get_tz_info_map())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_all_dropped_column_ids(alter_table_arg, origin_table_schema,
      drop_cols_id_arr, &new_tbl_visible_cols_cnt_after_alter/*final columns count of new table*/, &last_drop_column_id))) {
  } else if (OB_FAIL(origin_table_schema.get_unused_column_ids(unused_column_ids))) {
  } else {
    AlterColumnSchema *alter_column_schema;
    ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
    ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
    ObArray<ObTableSchema> idx_schema_array;
    common::hash::ObHashSet<ObColumnNameHashWrapper> update_column_name_set;
    ObSEArray<ObString, 4> gen_col_expr_arr;
    uint64_t curr_udt_set_id = 0;
    bool is_origin_table_has_lob_column = false;
    if (OB_FAIL(update_column_name_set.create(32))) {
    } else if (OB_FAIL(generate_tmp_idx_schemas(new_table_schema, idx_schema_array, schema_guard))) {
    } else {
      ObColumnIterByPrevNextID iter(origin_table_schema);
      while (OB_SUCC(ret)) {
        const share::schema::ObColumnSchemaV2 *column = nullptr;
        if (OB_FAIL(iter.next(column))) {
          if (OB_ITER_END == ret) {
            ret = OB_SUCCESS;
            break;
          } else {
          }
        } else if (OB_ISNULL(column)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (column->is_generated_column()) {
          const common::ObObj* ObObjtmp = &column->get_cur_default_value();
          if (OB_FAIL(gen_col_expr_arr.push_back(ObObjtmp->get_string()))) {
          }
        }
        if (OB_SUCC(ret) && is_lob_storage(column->get_data_type())) {
          is_origin_table_has_lob_column = true;
        }
      }
    }
    bool is_rename_first = false;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(check_rename_first(alter_table_schema, origin_table_schema,
                                          is_rename_first))) {
    }

    if (OB_SUCC(ret) && is_rename_first) {
      if (OB_FAIL(pre_rename_mysql_columns_online(
                   origin_table_schema, alter_table_schema, new_table_schema,
                   alter_table_arg, schema_checker, ddl_operator, update_column_name_set, trans,
                   schema_guard, idx_schema_array, global_idx_schema_array))) {
      }
    }

    // Extended type info is resolved in session collation type, then we convert it to
    // system collation in ObDDLResolver::fill_extended_type_info().
    bool is_all_column_exactly_same_type = true;
    const ObCollationType cur_extended_type_info_collation = ObCharset::get_system_collation();
    for(;OB_SUCC(ret) && it_begin != it_end; it_begin++) {
      if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_UNLIKELY(!drop_cols_id_arr.empty() && OB_DDL_DROP_COLUMN != alter_column_schema->alter_type_)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
        //column that has been alter, change or modify
        const ObColumnSchemaV2 *orig_column_schema = NULL;
        ObColumnSchemaV2 new_column_schema;
        switch (alter_column_schema->alter_type_) {
          case OB_DDL_DROP_COLUMN: {
            const bool overall_check_need =
              (alter_column_schema == static_cast<AlterColumnSchema *>(*alter_table_schema.column_begin()));
            if (overall_check_need) {
              if (OB_FAIL(ObDDLLock::lock_for_online_drop_column_in_trans(origin_table_schema, trans))) {
              } else if (OB_UNLIKELY(unused_column_ids.count() >= OB_MAX_UNUSED_COLUMNS_COUNT)) {
                ret = OB_OP_NOT_ALLOW;
                LOG_USER_ERROR(OB_OP_NOT_ALLOW, "The number of obsolete columns reaches the limit. Use \"alter table table_name force\" to defragment first, otherwise dropping column is");
              } else if (OB_UNLIKELY(drop_cols_id_arr.empty())) {
                ret = OB_ERR_UNEXPECTED;
              } else if (OB_FAIL(check_drop_column_with_drop_foreign_key(alter_table_arg,
                  origin_table_schema, drop_cols_id_arr))) {
              } else if (OB_FAIL(check_drop_column_with_drop_constraint(alter_table_arg,
                  schema_guard, origin_table_schema, drop_cols_id_arr))) {
              } else {/* do nothing. */}
            }
            if (FAILEDx(drop_column_online(schema_guard, origin_table_schema, orig_column_name,
                  new_tbl_visible_cols_cnt_after_alter, last_drop_column_id, ddl_operator, trans, new_table_schema, update_column_name_set))) {
            }
            break;
          }
          case OB_DDL_ADD_COLUMN: {
            if (OB_UNLIKELY(unused_column_ids.count() >= OB_MAX_UNUSED_COLUMNS_COUNT)) {
              ret = OB_OP_NOT_ALLOW;
              LOG_USER_ERROR(OB_OP_NOT_ALLOW, "The number of obsolete columns reaches the limit. Use \"alter table table_name force\" to defragment first, otherwise adding column instantly is");
            } else if (OB_FAIL(add_new_column_to_table_schema(origin_table_schema,
                                                       alter_table_schema,
                                                       tz_info_wrap,
                                                       alter_table_arg.local_session_var_,
                                                       alter_table_arg.allocator_,
                                                       new_table_schema,
                                                       *alter_column_schema,
                                                       gen_col_expr_arr,
                                                       schema_guard,
                                                       curr_udt_set_id,
                                                       &ddl_operator,
                                                       &trans))) {
            }
            break;
          }
          case OB_DDL_CHANGE_COLUMN: {
            if (is_rename_first && is_rename_column(*alter_column_schema)) { break; }
            orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
            if (OB_FAIL(prepare_change_modify_column_online(
                         *alter_column_schema, origin_table_schema, alter_table_schema,
                         alter_table_arg, new_table_schema, schema_checker,
                         ddl_operator, trans, schema_guard, global_idx_schema_array,
                         update_column_name_set, new_column_schema))) {
            } else if (OB_FAIL(new_table_schema.alter_column(
                         new_column_schema, ObTableSchema::CHECK_MODE_ONLINE, for_view))) {
            } else if (OB_FAIL(check_new_column_for_index(idx_schema_array, new_column_schema))) {
            } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
            } else if (OB_FAIL(ddl_operator.update_single_column(trans, origin_table_schema, new_table_schema,
                                                                           new_column_schema, need_del_stats))) {
            } else if (OB_FAIL(alter_shadow_column_for_index(idx_schema_array, alter_column_schema, new_column_schema, ddl_operator, trans))) {
            } else if (OB_FAIL(alter_table_update_index_and_view_column(
                                 new_table_schema,
                                 new_column_schema,
                                 ddl_operator,
                                 trans,
                                 global_idx_schema_array))) {
            } else {
              ObColumnNameHashWrapper orig_column_key(orig_column_name);
              if (OB_FAIL(update_column_name_set.exist_refactored(orig_column_key))) {
                if (OB_HASH_EXIST == ret) {
                  RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
                } else if (OB_HASH_NOT_EXIST == ret) {
                  ret = OB_SUCCESS;
                } else {
                  RS_LOG(WARN, "exist refactored failed", K(ret));
                }
              }
              if (OB_FAIL(ret)) {
              } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
              }
            }
            break;
          }
          case OB_DDL_MODIFY_COLUMN: {
            orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
            ObColumnNameHashWrapper orig_column_key(orig_column_name);
            if (alter_column_schema->is_generated_column()
                && OB_FAIL(ObDDLResolver::reformat_generated_column_expr(
                                                alter_column_schema->get_cur_default_value(),
                                                tz_info_wrap,
                                                orig_column_schema->get_local_session_var(),
                                                allocator,
                                                new_table_schema,
                                                *alter_column_schema,
                                                alter_table_schema.get_sql_mode(),
                                                &schema_checker))) {
            } else if (OB_FAIL(pre_check_orig_column_schema(*alter_column_schema,
                                                            origin_table_schema,
                                                            update_column_name_set))) {
            } else if (!alter_column_schema->is_generated_column()   /* Not support modify to generate columns, so there is no need to check again here */
                      && OB_FAIL(ObDDLResolver::check_default_value(alter_column_schema->get_cur_default_value(),
                                                                    tz_info_wrap,
                                                                    NULL,
                                                                    allocator,
                                                                    new_table_schema,
                                                                    *alter_column_schema,
                                                                    gen_col_expr_arr,
                                                                    alter_table_schema.get_sql_mode(),
                                                                    &schema_checker, nullptr, nullptr))) {
            } else if (alter_column_schema->is_primary_key_) {
              if (new_table_schema.get_rowkey_column_num() > 0) {
                if (new_table_schema.is_table_without_pk()) {
                  ret = OB_NOT_SUPPORTED;
                  RS_LOG(WARN, "not support to add primary key!", K(ret));
                } else {
                  ret = OB_ERR_MULTIPLE_PRI_KEY;
                  RS_LOG(WARN, "multiple primary key defined", K(ret));
                }
              }
            }
            if (OB_SUCC(ret) && alter_column_schema->is_autoincrement_) {
              if (alter_column_schema->is_autoincrement()) {
                if (orig_column_schema->get_column_id() != new_table_schema.get_autoinc_column_id()) {
                  // not supported now; from non-auto-increment column to auto-increment column
                  ret = OB_NOT_SUPPORTED;
                  RS_LOG(WARN, "from non-auto-increment column to auto-increment column", K(ret));
                }
              }
            }

            if (OB_SUCC(ret)) {
              if (OB_FAIL(check_can_alter_column_type(*orig_column_schema, *alter_column_schema, origin_table_schema))) {
              }
            }

            if (OB_SUCC(ret)) {
              if (OB_FAIL(new_column_schema.assign(*orig_column_schema))) {
              } else if (OB_FAIL(fill_new_column_attributes(*alter_column_schema,
                                                     new_column_schema))) {
              } else if (OB_FAIL(resolve_timestamp_column(alter_column_schema,
                                                          new_table_schema,
                                                          new_column_schema,
                                                          tz_info_wrap,
                                                          allocator))) {
              } else if (OB_FAIL(new_table_schema.alter_column(new_column_schema,
                                 ObTableSchema::CHECK_MODE_ONLINE,
                                 for_view))) {
              } else if (OB_FAIL(check_new_column_for_index(
                                 idx_schema_array,
                                 new_column_schema))) {
              } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
              } else if (OB_FAIL(ddl_operator.update_single_column(
                                 trans,
                                 origin_table_schema,
                                 new_table_schema,
                                 new_column_schema,
                                 need_del_stats))) {
              } else if (OB_FAIL(alter_shadow_column_for_index(idx_schema_array, alter_column_schema, new_column_schema, ddl_operator, trans))) {
              } else if (OB_FAIL(alter_table_update_index_and_view_column(new_table_schema,
                                                                          new_column_schema,
                                                                          ddl_operator,
                                                                          trans))) {
              } else {
                if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
                  ret = OB_HASH_EXIST;
                  RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
                } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
                }
              }
            }
            break;
          }
          case OB_DDL_ALTER_COLUMN: {
            orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
            ObColumnNameHashWrapper orig_column_key(orig_column_name);
            if (OB_FAIL(pre_check_orig_column_schema(*alter_column_schema,
                                                     origin_table_schema,
                                                     update_column_name_set))) {
            }

            //column that has been modified, can't not modify again
            if (OB_SUCC(ret)) {
              if (OB_FAIL(new_column_schema.assign(*orig_column_schema))) {
              } else if (OB_FAIL(resolve_timestamp_column(alter_column_schema,
                                                   new_table_schema,
                                                   new_column_schema,
                                                   tz_info_wrap,
                                                   allocator))) {
              } else {
                ObObj default_value;
                if (alter_column_schema->is_drop_default_) {
                  default_value.set_null();
                  if (OB_FAIL(new_column_schema.set_cur_default_value(default_value, false))) {
                  } else {
                    new_column_schema.del_column_flag(DEFAULT_EXPR_V2_COLUMN_FLAG);
                  }
                } else {
                  bool is_default_expr_v2 = alter_column_schema->is_default_expr_v2_column();
                  default_value = alter_column_schema->get_cur_default_value();
                  if (!default_value.is_null() && ob_is_text_tc(new_column_schema.get_data_type())) {
                    ret = OB_INVALID_DEFAULT;
                    LOG_USER_ERROR(OB_INVALID_DEFAULT, new_column_schema.get_column_name_str().length(),
                                                       new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "BLOB, TEXT column can't have a default value!", K(default_value), K(ret));
                  } else if (ob_is_json_tc(new_column_schema.get_data_type())
                             || ob_is_geometry_tc(new_column_schema.get_data_type())
                             || ob_is_collection_sql_type(new_column_schema.get_data_type())) {
                    // cannot alter json column to any default value
                    // text column also cannot be alter to null in mysql
                    ret = OB_ERR_BLOB_CANT_HAVE_DEFAULT;
                    LOG_USER_ERROR(OB_ERR_BLOB_CANT_HAVE_DEFAULT, new_column_schema.get_column_name_str().length(),
                                   new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "JSON column can't have a default value!", K(default_value), K(ret));
                  } else if (!new_column_schema.is_nullable() && default_value.is_null()) {
                    ret = OB_INVALID_DEFAULT;
                    LOG_USER_ERROR(OB_INVALID_DEFAULT, new_column_schema.get_column_name_str().length(),
                                   new_column_schema.get_column_name_str().ptr());
                    RS_LOG(WARN, "not null column with default value null!", K(ret));
                  } else if (OB_FAIL(new_column_schema.set_cur_default_value(default_value,
                                                                             is_default_expr_v2))) {
                  } else if (OB_FAIL(ObDDLResolver::check_default_value(new_column_schema.get_cur_default_value(),
                                                                        tz_info_wrap,
                                                                        &alter_table_arg.local_session_var_,
                                                                        allocator,
                                                                        new_table_schema,
                                                                        new_column_schema,
                                                                        gen_col_expr_arr,
                                                                        alter_table_schema.get_sql_mode(),
                                                                        &schema_checker, nullptr, nullptr))) {
                  }
                }
              }
              if (OB_SUCC(ret)) {
                if (OB_FAIL(new_table_schema.alter_column(new_column_schema,
                            ObTableSchema::CHECK_MODE_ONLINE,
                            for_view))) {
                } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
                } else if (OB_FAIL(ddl_operator.update_single_column(trans,
                                                                     origin_table_schema,
                                                                     new_table_schema,
                                                                     new_column_schema,
                                                                     need_del_stats))) {
                } else if (OB_FAIL(alter_table_update_index_and_view_column(new_table_schema,
                                                                            new_column_schema,
                                                                            ddl_operator,
                                                                            trans))) {
                } else {
                  if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
                    ret = OB_HASH_EXIST;
                    RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
                  } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
                  }
                }
              }
            }
            break;
          }
          default: {
            ret = OB_INVALID_ARGUMENT;
            RS_LOG(WARN, "unhandled operator type!", K_(alter_column_schema->alter_type));
            break;
          }
        }

        if (OB_SUCC(ret) && is_all_column_exactly_same_type && OB_NOT_NULL(orig_column_schema)) {
          if (OB_FAIL(ObTableSchema::check_is_exactly_same_type(*orig_column_schema, new_column_schema, is_all_column_exactly_same_type))) {
          }
        }
      }
    }

    bool is_add_lob = false;
    if(OB_FAIL(ret)) {
    } else if (OB_FAIL(sql::command::validate_table_skip_indexes(new_table_schema))) {
    } else if (OB_FAIL(new_table_schema.check_row_length())) {
    } else if (!is_origin_table_has_lob_column) {
      if (OB_FAIL(create_aux_lob_table_if_need(
          new_table_schema, schema_guard, ddl_operator, trans,
          false/*need_sync_schema_version*/, is_add_lob))) {
      }
    }
    if (OB_SUCC(ret) && !is_add_lob && drop_cols_id_arr.empty()) {
      const bool require_strict_binary_format = share::ObDDLUtil::use_idempotent_mode() && !is_all_column_exactly_same_type;
      if (OB_FAIL(ObDDLLock::lock_for_common_ddl_in_trans(new_table_schema, require_strict_binary_format, trans))) {
      }
    }
  }

  return ret;
}

int ObDDLService::create_aux_lob_table_if_need(ObTableSchema &data_table_schema,
                                               ObSchemaGetterGuard &schema_guard,
                                               ObDDLOperator &ddl_operator,
                                               common::ObMySQLTransaction &trans,
                                               const bool need_sync_schema_version,
                                               bool &is_add_lob,
                                               const bool is_hybrid_vector_column)
{
  int ret = OB_SUCCESS;
  is_add_lob = false;
  ObArray<ObTableSchema> aux_table_schemas;
  
  SCN frozen_scn;
  const uint64_t data_format_version = DATA_CURRENT_VERSION;
  ObArray<bool> need_create_empty_majors;

  if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
  } else if (OB_FAIL(build_aux_lob_table_schema_if_need(data_table_schema, aux_table_schemas, is_hybrid_vector_column))) {
  } else if (aux_table_schemas.count() == 0) {
    // no need create aux lob table, do nothing
  } else if (is_sys_table(data_table_schema.get_table_id())) {
    // whatever enable_sys_table_ddl is, sys table do not allow create lob aux tables by alter columns
    char err_msg[number::ObNumber::MAX_PRINTABLE_SIZE];
    ret = OB_OP_NOT_ALLOW;
    (void)snprintf(err_msg, sizeof(err_msg),"%s", "system table add or modify column");
    LOG_USER_ERROR(OB_OP_NOT_ALLOW, err_msg);
  } else {
    ObTableCreator table_creator(
                   frozen_scn,
                   trans);
    int64_t last_schema_version = OB_INVALID_VERSION;
    is_add_lob = true;
    if (OB_FAIL(get_last_schema_version(last_schema_version))) {
      if (OB_ERR_UNEXPECTED == ret && is_hybrid_vector_column
          && OB_INVALID_VERSION != data_table_schema.get_schema_version()) {
        // Post-create hybrid vector index builds LOB aux tables before the
        // generated column schema is written, so TSILastOper may still be empty.
        ret = OB_SUCCESS;
        last_schema_version = data_table_schema.get_schema_version();
      } else {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObDDLLock::lock_for_add_lob_in_trans(data_table_schema, trans))) {
      } else if (OB_FAIL(table_creator.init(true/*need_tablet_cnt_check*/))) {
      }
    }

    ObSEArray<const ObTableSchema*, 2> schemas;
    for (int64_t i = 0; OB_SUCC(ret) && i < aux_table_schemas.count(); i++) {
      share::schema::ObTableSchema &table_schema = aux_table_schemas.at(i);
      if (OB_FAIL(ddl_operator.create_table(table_schema, trans, NULL,
        need_sync_schema_version && (i == aux_table_schemas.count() - 1)))) {
      } else if (OB_FAIL(schemas.push_back(&table_schema))
        || OB_FAIL(need_create_empty_majors.push_back(true))) {
      }

      if (OB_SUCC(ret)) {
        if (OB_FAIL(ddl_operator.insert_ori_schema_version(
            trans, table_schema.get_table_id(), last_schema_version))) {
        }
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(table_creator.add_create_tablets_of_local_aux_tables_arg(
          schemas, &data_table_schema, data_format_version,
          need_create_empty_majors /*online_ddl, need_create_empty_major_sstable*/))) {
      } else if (OB_FAIL(table_creator.execute())) {
      }
    }
    FLOG_INFO("finish create aux lob table for data table", K(ret), K(data_table_schema));
  }

  return ret;
}

int ObDDLService::alter_table_foreign_keys(const share::schema::ObTableSchema &orig_table_schema,
                                           share::schema::ObTableSchema &inc_table_schema,
                                           ObDDLOperator &ddl_operator,
                                           common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ddl_operator.add_table_foreign_keys(
      orig_table_schema,
      inc_table_schema,
      trans))) {
  }
  return ret;
}

int ObDDLService::drop_not_null_cst_in_column_flag(
    const ObTableSchema &orig_table_schema,
    const AlterTableSchema &alter_table_schema,
    ObTableSchema &new_table_schema,
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  const bool need_del_stats = false;
  int64_t col_cnt = new_table_schema.get_column_count();

  common::hash::ObHashSet<uint64_t> drop_col_id;
  ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
  /* get column in drop */
  int64_t hash_set_size = alter_table_schema.get_column_count() > 0 ? alter_table_schema.get_column_count() : 1;
  if (OB_FAIL(drop_col_id.create(hash_set_size,
                                 lib::ObLabel("ChkDropCol"),
                                 lib::ObLabel("ChkDropCol")))) {
  }
  for (; OB_SUCC(ret) && it_begin != it_end; it_begin ++) {
    const AlterColumnSchema *alter_col = static_cast<AlterColumnSchema*>(*it_begin);
    if (OB_ISNULL(alter_col)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_DDL_DROP_COLUMN != alter_col->alter_type_) {
    } else {
      const ObColumnSchemaV2 *orig_col = orig_table_schema.get_column_schema(alter_col->get_origin_column_name());
      if (OB_ISNULL(orig_col)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(drop_col_id.set_refactored(orig_col->get_column_id()))) {
      }
    }
  }

  for (ObTableSchema::const_constraint_iterator iter = alter_table_schema.constraint_begin(); OB_SUCC(ret) &&
      iter != alter_table_schema.constraint_end(); iter ++) {
    if (CONSTRAINT_TYPE_NOT_NULL == (*iter)->get_constraint_type()) {
      const uint64_t column_id = *((*iter)->cst_col_begin());
      ObColumnSchemaV2 *column = new_table_schema.get_column_schema(column_id);
      if (OB_ISNULL(column)) {
        /* if col in drop, skip */
        if (OB_HASH_EXIST != drop_col_id.exist_refactored(column_id)) {
          if (ret == OB_HASH_NOT_EXIST) {
            ret = OB_ERR_UNEXPECTED;
          } else {
          }
        }
      } else if (column->has_not_null_constraint()) {
        column->drop_not_null_cst();
        if (OB_FAIL(ddl_operator.update_single_column(
            trans, orig_table_schema, new_table_schema, *column, need_del_stats))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::alter_not_null_cst_in_column_flag(
    const ObTableSchema &orig_table_schema,
    const AlterTableSchema &alter_table_schema,
    ObTableSchema &new_table_schema,
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  const bool need_del_stats = false;
  for (ObTableSchema::const_constraint_iterator iter = alter_table_schema.constraint_begin(); OB_SUCC(ret) &&
      iter != alter_table_schema.constraint_end(); iter ++) {
    if (CONSTRAINT_TYPE_NOT_NULL == (*iter)->get_constraint_type()) {
      const uint64_t column_id = *((*iter)->cst_col_begin());
      ObColumnSchemaV2 *column = new_table_schema.get_column_schema(column_id);
      if (OB_ISNULL(column)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        int64_t column_flags = column->get_column_flags();
        column->add_or_del_column_flag(NOT_NULL_ENABLE_FLAG, (*iter)->get_enable_flag());
        column->add_or_del_column_flag(NOT_NULL_RELY_FLAG, (*iter)->get_rely_flag());
        column->add_or_del_column_flag(NOT_NULL_VALIDATE_FLAG, (*iter)->is_validated());
        if (column_flags != column->get_column_flags()
            && OB_FAIL(ddl_operator.update_single_column(
                       trans, orig_table_schema, new_table_schema, *column, need_del_stats))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::alter_table_auto_increment(
    const ObTableSchema &orig_table_schema,
    const AlterTableSchema &alter_table_schema,
    const obcall::ObAlterTableArg &alter_table_arg,
    share::schema::ObSchemaGetterGuard &schema_guard,
    ObTableSchema &new_table_schema,
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObAutoincrementService &auto_inc_service = ObAutoincrementService::get_instance();
  
  const uint64_t table_id = orig_table_schema.get_table_id();
  const uint64_t column_id = orig_table_schema.get_autoinc_column_id();
  const int64_t truncate_version = orig_table_schema.get_truncate_version();
  uint64_t current_auto_increment = 0;
  // Step 1: Determine whether the auto-increment value needs to be increased or decreased.
  // If increased, only the table schema needs to be updated. It reduces the complexity of the
  // alter_table operation.
  const bool is_reduced_autoinc =
      (alter_table_schema.get_auto_increment() < orig_table_schema.get_auto_increment());
  if (!is_reduced_autoinc && OB_FAIL(auto_inc_service.get_sequence_value(
          table_id, column_id, truncate_version, current_auto_increment))) {
  } else if (is_reduced_autoinc ||
      (alter_table_schema.get_auto_increment() < current_auto_increment)) {
    // Step 2: Query the maximum value of the auto-increment column and use it as a base value.
    const ObDatabaseSchema *db_schema = nullptr;
    const ObColumnSchemaV2 *column_schema = nullptr;
    if (OB_FAIL(schema_guard.get_database_schema( orig_table_schema.get_database_id(),
                                                 db_schema))) {
    } else if (OB_ISNULL(db_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(column_schema = orig_table_schema.get_column_schema(column_id))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(lock_table(trans, orig_table_schema))) {
    } else {
      uint64_t current_max_value = 0;
      SMART_VAR(ObMySQLProxy::MySQLResult, res) {
        ObTimeoutCtx timeout_ctx;
        ObSqlString sql;
        sqlclient::ObMySQLResult *result = NULL;
        common::ObCommonSqlProxy *user_sql_proxy = GCTX.ddl_sql_proxy_;
        ObSessionParam session_param;
        int64_t sql_mode = alter_table_arg.sql_mode_;
        session_param.sql_mode_ = reinterpret_cast<int64_t *>(&sql_mode);
        session_param.ddl_info_.set_is_ddl(true);
        // if data_table_id != dest_table_id, meaning this is happening in ddl double write
        session_param.ddl_info_.set_source_table_hidden(orig_table_schema.is_user_hidden_table());
        ObObj obj;
        const int64_t DDL_INNER_SQL_EXECUTE_TIMEOUT = ObDDLUtil::calc_inner_sql_execute_timeout();
        const bool is_unsigned_type = ob_is_unsigned_type(column_schema->get_data_type());
        if (OB_FAIL(timeout_ctx.set_trx_timeout_us(DDL_INNER_SQL_EXECUTE_TIMEOUT))) {
        } else if (OB_FAIL(timeout_ctx.set_timeout(DDL_INNER_SQL_EXECUTE_TIMEOUT))) {
        } else if (OB_FAIL(sql.assign_fmt("SELECT /*+no_rewrite*/ CAST(MAX(`%s`) AS %s) AS MAX_VALUE FROM `%s`.`%s`",
                                    column_schema->get_column_name(),
                                    is_unsigned_type ? "UNSIGNED" : "SIGNED",
                                    db_schema->get_database_name(),
                                    orig_table_schema.get_table_name()))) {
        } else if (OB_FAIL(user_sql_proxy->read(res, sql.ptr(), &session_param))) {
        } else if (OB_ISNULL(result = res.get_result())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(result->next())) {
          if (OB_ITER_END == ret) {
            // empty table
            ret = OB_SUCCESS;
          } else {
          }
        } else if (OB_FAIL(result->get_obj("MAX_VALUE", obj))) {
        } else if (is_unsigned_type) {
          current_max_value = obj.get_uint64();
        } else {
          current_max_value = MAX(0, obj.get_int());
        }
      }

      // Step 3: Clear the auto increment cache and reset the inner table of the auto-increment
      // column. all new auto_inc request will be based on the auto_increment value in the table
      // schema.
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(auto_inc_service.clear_autoinc_cache(table_id,
                                                              column_id))) {
      } else if (OB_FAIL(ddl_operator.reinit_autoinc_row(new_table_schema, trans))) {
      } else {
        // Step 4: Update the table schema with the maximum values of auto_increment by setting and
        // max_value plus 1.
        const uint64_t next_value =
          (current_max_value == UINT64_MAX) ? UINT64_MAX : (current_max_value + 1);
        new_table_schema.set_auto_increment(MAX(next_value, new_table_schema.get_auto_increment()));
      }
    }
  }
  return ret;
}

int ObDDLService::alter_table_constraints(const ObAlterTableArg::AlterConstraintType op_type,
                                          share::schema::ObSchemaGetterGuard &schema_guard,
                                          const ObTableSchema &orig_table_schema,
                                          const AlterTableSchema &inc_table_schema,
                                          ObTableSchema &new_table_schema,
                                          ObDDLOperator &ddl_operator,
                                          ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_can_alter_table_constraints(op_type, schema_guard, orig_table_schema, inc_table_schema))) {
  }

  if (OB_SUCC(ret)) {
    if (obcall::ObAlterTableArg::ADD_CONSTRAINT == op_type) {
      if (OB_FAIL(ddl_operator.add_table_constraints(inc_table_schema,
                                                     new_table_schema,
                                                     trans))) {
      }
    } else if (obcall::ObAlterTableArg::DROP_CONSTRAINT == op_type) {
      if (OB_FAIL(drop_not_null_cst_in_column_flag(orig_table_schema, inc_table_schema, new_table_schema, ddl_operator, trans))) {
      } else if (OB_FAIL(ddl_operator.drop_table_constraints(orig_table_schema,
                                                      inc_table_schema,
                                                      new_table_schema,
                                                      trans))) {
      }
    } else if (obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE == op_type) {
      if (OB_FAIL(alter_not_null_cst_in_column_flag(orig_table_schema, inc_table_schema,
                                                    new_table_schema, ddl_operator, trans))) {
      } else if (OB_FAIL(ddl_operator.modify_check_constraints_state(
                  orig_table_schema,
                  inc_table_schema,
                  new_table_schema,
                  trans))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObDDLService::check_can_alter_table_constraints(
  const ObAlterTableArg::AlterConstraintType op_type,
  share::schema::ObSchemaGetterGuard &schema_guard,
  const ObTableSchema &orig_table_schema,
  const AlterTableSchema &inc_table_schema)
{
  int ret = OB_SUCCESS;


  {
    for (ObTableSchema::const_constraint_iterator iter = inc_table_schema.constraint_begin(); OB_SUCC(ret) &&
      iter != inc_table_schema.constraint_end(); iter ++) {
      const ObString &cst_name = (*iter)->get_constraint_name_str();
      if (ObAlterTableArg::AlterConstraintType::ADD_CONSTRAINT == op_type) {
        bool is_check_constraint_name_exist = true;
        if (OB_FAIL(check_constraint_name_is_exist(schema_guard,
                                                   orig_table_schema,
                                                   cst_name,
                                                   false,
                                                   is_check_constraint_name_exist))) {
        } else if (is_check_constraint_name_exist) {
          ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
            LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, cst_name.length(), cst_name.ptr());
        }
      }
      for (ObTableSchema::const_constraint_iterator iter_r = iter + 1; OB_SUCC(ret) &&
        iter_r != inc_table_schema.constraint_end(); iter_r ++) {
        if (0 == cst_name.case_compare((*iter_r)->get_constraint_name_str())) {
          ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
          LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, cst_name.length(), cst_name.ptr());
        }
      }
      if (OB_SUCC(ret)) {
        ObConstraint* const* res = nullptr;
          res = std::find_if(orig_table_schema.constraint_begin(), orig_table_schema.constraint_end(), [&cst_name](const ObConstraint* cst)
                             { return 0 == cst_name.case_compare(cst->get_constraint_name_str()); });
        if (orig_table_schema.constraint_end() == res) {
          if (obcall::ObAlterTableArg::DROP_CONSTRAINT == op_type
              || obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE == op_type) {
            ret = OB_ERR_CONTRAINT_NOT_FOUND;
          }
        } else {
          if (obcall::ObAlterTableArg::ADD_CONSTRAINT == op_type) {
            ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
              LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, cst_name.length(), cst_name.ptr());
          } else if (obcall::ObAlterTableArg::DROP_CONSTRAINT == op_type
                     || obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE == op_type) {
            // drop or modify state
            if ((*iter)->get_constraint_id() != OB_INVALID_ID) {
              if ((*iter)->get_constraint_id() != (*res)->get_constraint_id()) {
                ret = OB_ERR_CONTRAINT_NOT_FOUND;
              }
            }
            if (OB_FAIL(ret)) {
            } else if (CONSTRAINT_TYPE_PRIMARY_KEY == (*res)->get_constraint_type()) {
              if (obcall::ObAlterTableArg::DROP_CONSTRAINT == op_type) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                ret = OB_NOT_SUPPORTED;
                LOG_USER_ERROR(OB_NOT_SUPPORTED, "alter state of primary key constraint");
              }
            } else {
              const_cast<ObConstraint *>(*iter)->set_constraint_id((*res)->get_constraint_id());
              const_cast<ObConstraint *>(*iter)->set_constraint_type((*res)->get_constraint_type());
            }
          }
        }
      }
    }
  }
  return ret;
}

static int materialize_partition_append(const ObTableSchema &original, AlterTableSchema &increment,
                                        bool subpartition)
{
  using Status = sql::command::CatalogAppendStatus;
  const sql::command::PartitionAppendCatalog catalog{original, increment};
  const auto plan = sql::command::plan_catalog_partition_append_indexes(
      catalog, subpartition, original.get_part_level() == PARTITION_LEVEL_TWO,
      increment.get_part_option().get_part_num(), original.get_first_part_num());
  if (plan.code != OB_SUCCESS) {
    return plan.code;
  }
  if (plan.status == Status::UnknownParent) {
    return OB_PARTITION_NOT_EXIST;
  }
  if (plan.status != Status::Valid) {
    return OB_ERR_UNEXPECTED;
  }
  // The append plan assigns indexes; object and tablet IDs are allocated by the DDL transaction.
  auto *parts = increment.get_part_array();
  for (size_t i = 0; i < plan.assignments.size(); ++i) {
    const auto &assignment = plan.assignments[i];
    auto &part = *parts[i];
    if (subpartition) {
      part.set_part_id(assignment.parent);
    } else {
      part.set_part_idx(assignment.parent);
    }
    auto *children = part.get_subpart_array();
    for (size_t j = 0; j < assignment.children.size(); ++j) {
      children[j]->set_sub_part_idx(assignment.children[j]);
    }
  }
  return OB_SUCCESS;
}

int ObDDLService::gen_inc_table_schema_for_rename_part_(
    const ObTableSchema &orig_table_schema,
    AlterTableSchema &inc_table_schema)
{
  int ret = OB_SUCCESS;
  ObPartition **inc_part_array = inc_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  const int64_t inc_part_num = inc_table_schema.get_partition_num();
  if (OB_ISNULL(inc_part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(1 != inc_part_num)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(inc_part = inc_part_array[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObPartition *part = nullptr;
    const ObString &part_name = inc_part->get_part_name();
    const ObString &new_part_name = inc_table_schema.get_new_part_name();
    if (OB_FAIL(orig_table_schema.get_partition_by_name(part_name, part))) {
    } else if (OB_ISNULL(part)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(inc_part->assign(*part))) {
    } else if (OB_FAIL(inc_part->set_part_name(new_part_name))) {
    }
  }
  return ret;
}


int ObDDLService::gen_inc_table_schema_for_rename_subpart_(
    const share::schema::ObTableSchema &orig_table_schema,
    share::schema::AlterTableSchema &inc_table_schema)
{
  int ret = OB_SUCCESS;
  ObPartition **inc_part_array = inc_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  const int64_t inc_part_num = inc_table_schema.get_partition_num();
  if (OB_ISNULL(inc_part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(1 != inc_part_num)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(inc_part = inc_part_array[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObPartition *part = nullptr;
    const ObSubPartition *subpart = nullptr;
    ObSubPartition **inc_subpart_array = inc_part->get_subpart_array();
    ObSubPartition *inc_subpart = nullptr;
    ObSubPartition inc_subpart_content;
    const int64_t inc_subpart_num = inc_part->get_subpartition_num();
    const ObString &new_part_name = inc_table_schema.get_new_part_name();
    if (OB_ISNULL(inc_subpart_array)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_UNLIKELY(1 != inc_subpart_num)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(inc_subpart = inc_subpart_array[0])) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(orig_table_schema.get_subpartition_by_name(inc_subpart->get_part_name(), part, subpart))) {
    } else if (OB_ISNULL(part) || OB_ISNULL(subpart)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(inc_subpart_content.assign(*subpart))) {
    } else if (OB_FAIL(inc_subpart_content.set_part_name(new_part_name))) {
    } else if (OB_FAIL(inc_part->ObBasePartition::assign(*part))) {
    } else if (OB_FAIL(inc_part->add_partition(inc_subpart_content))) {
    } else {
      //not used in rename subpartition, just for integrity
      inc_part->set_sub_part_num(part->get_sub_part_num());
    }
  }
  return ret;
}

static int materialize_partition_removal(const ObTableSchema &original,
                                         AlterTableSchema &increment,
                                         AlterTableSchema *deleted)
{
  int ret = OB_SUCCESS;
  const int64_t count = increment.get_part_option().get_part_num();
  auto *inc_parts = increment.get_part_array();
  auto *del_parts = deleted == nullptr ? nullptr : deleted->get_part_array();
  if ((count > 0 && OB_ISNULL(inc_parts))
      || (deleted != nullptr && (OB_ISNULL(inc_parts) || OB_ISNULL(del_parts)
                                 || count != deleted->get_part_option().get_part_num()))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    using Status = sql::command::CatalogRemovalStatus;
    const sql::command::PartitionRemovalCatalog catalog{original, increment};
    const auto plan = sql::command::route_catalog_partition_removal(catalog, count, original.get_first_part_num());
    if (plan.check.code != OB_SUCCESS) {
      ret = plan.check.code;
    } else if (plan.check.status == Status::UnknownPartition) {
      ret = OB_PARTITION_NOT_EXIST;
    } else if (plan.check.status != Status::Valid) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const auto *original_parts = original.get_part_array();
      for (size_t i = 0; OB_SUCC(ret) && i < plan.slots.size(); ++i) {
        const auto &part = *original_parts[plan.slots[i]];
        if (del_parts != nullptr && OB_ISNULL(del_parts[i])) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(inc_parts[i]->assign(part))) {
        } else if (del_parts != nullptr && OB_FAIL(del_parts[i]->assign(part))) {
        }
      }
    }
  }
  return ret;
}

static int subpartition_routing_error(const sql::command::SubpartitionRoutingResult &result)
{
  using Status = sql::command::SubpartitionRoutingStatus;
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case Status::Routed: return OB_SUCCESS;
    case Status::Unknown:
      LOG_USER_ERROR(OB_PARTITION_NOT_EXIST);
      return OB_PARTITION_NOT_EXIST;
    case Status::LastChild:
      LOG_USER_ERROR(OB_ERR_DROP_LAST_PARTITION);
      return OB_ERR_DROP_LAST_PARTITION;
    case Status::OtherParent:
      LOG_USER_ERROR(OB_INVALID_PARTITION);
      return OB_INVALID_PARTITION;
  }
  return OB_ERR_UNEXPECTED;
}

static sql::command::SubpartitionRoutingResult route_subpartition_removal(
    const ObTableSchema &original, const ObPartition &requested, bool truncate)
{
  const sql::command::SubpartitionRemovalCatalog catalog{original, requested};
  return sql::command::route_catalog_subpartition_removal(catalog, truncate,
      static_cast<size_t>(std::max(int64_t{0}, requested.get_subpartition_num())),
      static_cast<size_t>(std::max(int64_t{0}, original.get_first_part_num())));
}

int ObDDLService::gen_inc_table_schema_for_drop_subpart(const ObTableSchema &orig_table_schema,
                                                        AlterTableSchema &inc_table_schema)
{
  int ret = OB_SUCCESS;
  auto *parts = inc_table_schema.get_part_array();
  if (inc_table_schema.get_partition_num() != 1 || OB_ISNULL(parts) || OB_ISNULL(parts[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto &requested = *parts[0];
    const auto plan = route_subpartition_removal(orig_table_schema, requested, false);
    if (OB_FAIL(subpartition_routing_error(plan))) {
    } else {
      for (size_t i = 0; OB_SUCC(ret) && i < plan.routes.size(); ++i) {
        const auto &route = plan.routes[i];
        const auto &parent = *orig_table_schema.get_part_array()[route.parent];
        if (OB_FAIL(requested.get_subpart_array()[i]->assign(*parent.get_subpart_array()[route.child]))) {
        } else if (i == 0) {
          requested.set_part_id(parent.get_part_id());
        }
      }
    }
  }
  return ret;
}

int ObDDLService::gen_inc_table_schema_for_trun_subpart(
    const ObTableSchema &orig_table_schema,
    AlterTableSchema &inc_table_schema,
    AlterTableSchema &del_table_schema)
{
  int ret = OB_SUCCESS;
  const auto *parts = inc_table_schema.get_part_array();
  if (OB_ISNULL(parts) || OB_ISNULL(parts[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const auto plan = route_subpartition_removal(orig_table_schema, *parts[0], true);
    if (OB_FAIL(subpartition_routing_error(plan))) {
    } else {
      inc_table_schema.reset_partition_array();
      for (const auto &route : plan.routes) {
        const auto &original = *orig_table_schema.get_part_array()[route.parent];
        const auto &child = *original.get_subpart_array()[route.child];
        if (route.group == static_cast<size_t>(inc_table_schema.get_partition_num())) {
          ObPartition parent;
          parent.set_part_id(original.get_part_id());
          if (OB_FAIL(parent.add_partition(child))) {
            break;
          } else if (OB_FAIL(inc_table_schema.add_partition(parent))) {
            break;
          }
        } else if (OB_FAIL(inc_table_schema.get_part_array()[route.group]->add_partition(child))) {
          break;
        }
      }
      if (OB_SUCC(ret)) {
        const int64_t count = inc_table_schema.get_partition_num();
        inc_table_schema.set_part_num(count);
        auto *groups = inc_table_schema.get_part_array();
        if (OB_ISNULL(groups)) {
          ret = OB_ERR_UNEXPECTED;
        }
        for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
          groups[i]->set_sub_part_num(groups[i]->get_subpartition_num());
        }
      }
    }
  }
  if (FAILEDx(del_table_schema.assign_partition_schema(inc_table_schema))) {
  }
  return ret;
}

const char* ObDDLService::ddl_type_str(const ObDDLType ddl_type)
{
  const char *str = "";
  if (DDL_CREATE_INDEX == ddl_type) {
    str = "create index";
  } else if (DDL_CREATE_PARTITIONED_LOCAL_INDEX == ddl_type) {
    str = "create partitioned local index";
  } else if (DDL_MODIFY_COLUMN == ddl_type) {
    str = "alter column";
  } else if (DDL_CHECK_CONSTRAINT == ddl_type) {
    str = "add or modify check constraint";
  } else if (DDL_FOREIGN_KEY_CONSTRAINT == ddl_type) {
    str = "alter foreign key constraint";
  } else if (DDL_ADD_PRIMARY_KEY == ddl_type) {
    str = "add primary key";
  } else if (DDL_DROP_PRIMARY_KEY == ddl_type) {
    str = "drop primary key";
  } else if (DDL_ALTER_PRIMARY_KEY == ddl_type) {
    str = "alter primary key";
  } else if (DDL_ALTER_PARTITION_BY == ddl_type) {
    str = "alter partition by";
  } else if (DDL_DROP_COLUMN == ddl_type) {
    str = "drop column";
  } else if (DDL_ADD_NOT_NULL_COLUMN == ddl_type) {
    str = "add not null column";
  } else if (DDL_ADD_COLUMN_OFFLINE == ddl_type) {
    str = "add column offline";
  } else if (DDL_ADD_COLUMN_ONLINE == ddl_type) {
    str = "add column online";
  } else if (DDL_ADD_COLUMN_INSTANT == ddl_type) {
    str = "add column instant";
  } else if (DDL_COMPOUND_INSTANT == ddl_type) {
    str = "ddl compound instant";
  } else if (DDL_COLUMN_REDEFINITION == ddl_type) {
    str = "column redefinition";
  } else if (DDL_TABLE_REDEFINITION == ddl_type) {
    str = "table redefinition";
  } else if (DDL_MODIFY_AUTO_INCREMENT == ddl_type) {
    str = "modify auto_increment";
  } else if (DDL_CONVERT_TO_CHARACTER == ddl_type) {
    str = "convert to character";
  } else if (DDL_CHANGE_COLUMN_NAME == ddl_type) {
    str = "change column name";
  }

  return str;
}

int ObDDLService::make_index_unusable_(common::ObIAllocator &allocator,
                                       ObMySQLTransaction &trans,
                                       ObDDLOperator &ddl_operator,
                                       const ObTableSchema &orig_table_schema,
                                       const ObTableSchema &index_table_schema,
                                       ObTableSchema &new_index_table_schema,
                                       ObIArray<ObDDLTaskRecord> &ddl_tasks,
                                       ObIArray<obcall::ObDDLRes> &ddl_res_array)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!index_table_schema.is_valid()) || OB_UNLIKELY(!orig_table_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_operator.update_index_status(
                                  index_table_schema.get_data_table_id(),
                                  index_table_schema.get_table_id(),
                                  INDEX_STATUS_UNAVAILABLE,
                                  orig_table_schema.get_in_offline_ddl_white_list(),
                                  trans,
                                  nullptr /* ddl_stmt_str */))) {
  }
  if (OB_SUCC(ret)) {
    bool has_index_task = false;
    obcall::ObDropIndexArg *drop_index_arg = nullptr;
    typedef common::ObSEArray<share::schema::ObTableSchema, 4> TableSchemaArray;
    SMART_VAR(TableSchemaArray, drop_index_schemas) {
    if (OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(
                trans, index_table_schema, orig_table_schema.get_table_id(),
                has_index_task))) {
    } else if (has_index_task) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_FAIL(drop_index_schemas.push_back(new_index_table_schema))) {
    } else if (OB_FAIL(prepare_drop_index_arg_(allocator, new_index_table_schema, true/*only_set_status*/,
                                              true/*is_add_to_scheduler*/, true/*is_inner*/, drop_index_arg))) {
    } else if (OB_ISNULL(drop_index_arg)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(submit_drop_index_task_and_fill_ddl_result_(allocator, trans, drop_index_schemas, orig_table_schema,
                       drop_index_arg, nullptr /*inc_data_tablet_ids*/, nullptr /*del_data_tablet_ids*/, has_index_task,
                                                                   ddl_tasks, ddl_res_array))) {
    }
    } // end smart var
  }
  return ret;
}

int ObDDLService::prepare_drop_index_arg_(common::ObIAllocator &allocator,
                                          ObTableSchema &index_table_schema,
                                          const bool only_set_status,
                                          const bool is_add_to_scheduler,
                                          const bool is_inner,
                                          obcall::ObDropIndexArg *&drop_index_arg)
{
  int ret = OB_SUCCESS;
  drop_index_arg = nullptr;
  void *tmp_ptr = nullptr;
  if (OB_UNLIKELY(!index_table_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(index_table_schema.generate_origin_index_name())) {
  } else if (nullptr == (tmp_ptr = (ObDropIndexArg*)allocator.alloc(sizeof(ObDropIndexArg)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    SHARE_LOG(ERROR, "failed to alloc memory!", KR(ret));
  } else {
    drop_index_arg = new (tmp_ptr)ObDropIndexArg();
    drop_index_arg->index_action_type_ = ObIndexArg::DROP_INDEX;
    drop_index_arg->is_add_to_scheduler_ = is_add_to_scheduler;
    drop_index_arg->is_inner_ = is_inner;
    
    
    if (OB_FAIL(ob_write_string(allocator, index_table_schema.get_origin_index_name_str(),drop_index_arg->index_name_))) {
    }
  }
  return ret;
}

int ObDDLService::submit_drop_index_task_and_fill_ddl_result_(common::ObIAllocator &allocator,
                                                              ObMySQLTransaction &trans,
                                                              const common::ObIArray<share::schema::ObTableSchema> &drop_index_schemas,
                                                              const ObTableSchema &orig_table_schema,
                                                              const obcall::ObDropIndexArg *drop_index_arg,
                                                              const common::ObIArray<common::ObTabletID> *inc_data_tablet_ids,
                                                              const common::ObIArray<common::ObTabletID> *del_data_tablet_ids,
                                                              bool &has_index_task,
                                                              ObIArray<ObDDLTaskRecord> &ddl_tasks,
                                                              ObIArray<obcall::ObDDLRes> &ddl_res_array)
{
  int ret = OB_SUCCESS;
  ObIndexBuilder index_builder(*this);
  ObDDLRes ddl_res;
  ObDDLTaskRecord task_record;
  if (0 >= drop_index_schemas.count() || OB_ISNULL(drop_index_arg)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(index_builder.submit_drop_index_task(trans, orig_table_schema, drop_index_schemas,
                                                          *drop_index_arg, inc_data_tablet_ids, del_data_tablet_ids,
                                                          allocator, has_index_task, task_record))) {
  } else {
    const ObTableSchema &drop_index_schema = drop_index_schemas.at(0);
    ddl_res.task_id_ = task_record.task_id_;
    
    
    ddl_res.schema_id_ = drop_index_schema.get_table_id();
    if (OB_FAIL(ddl_tasks.push_back(task_record))) {
    } else if (OB_FAIL(ddl_res_array.push_back(ddl_res))) {
    }
  }
  return ret;
}
int ObDDLService::drop_and_create_index_schema_(obcall::ObAlterTableArg &arg,
                                                share::schema::ObSchemaGetterGuard &schema_guard,
                                                ObMySQLTransaction &trans,
                                                ObDDLOperator &ddl_operator,
                                                const ObTableSchema &orig_table_schema,
                                                const ObTableSchema &index_table_schema,
                                                const int64_t data_format_version,
                                                ObTableSchema &new_index_table_schema,
                                                ObIArray<ObDDLTaskRecord> &ddl_tasks,
                                                ObIArray<obcall::ObDDLRes> &ddl_res_array)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(!orig_table_schema.is_valid() || !index_table_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_operator.update_index_status(
                                  index_table_schema.get_data_table_id(),
                                  index_table_schema.get_table_id(),
                                  INDEX_STATUS_UNAVAILABLE,
                                  orig_table_schema.get_in_offline_ddl_white_list(),
                                  trans,
                                  nullptr /* ddl_stmt_str */))) {
  }
  if (OB_SUCC(ret)) {
    obcall::ObDropIndexArg *drop_index_arg = nullptr;
    bool has_index_task = false;
    bool is_inner_and_domain_index = index_table_schema.is_fts_or_multivalue_index();
    ObSArray<obcall::ObIndexArg *> &index_arg_list = arg.index_arg_list_;
    if (OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(
                trans, index_table_schema, orig_table_schema.get_table_id(), has_index_task))) {
    } else if (has_index_task) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_FAIL(prepare_drop_index_arg_(arg.allocator_, new_index_table_schema, true/*only_set_status*/,
                                              true/*is_add_to_scheduler*/, true/*is_inner*/, drop_index_arg))) {
    } else if (OB_ISNULL(drop_index_arg)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(index_arg_list.push_back(drop_index_arg))) {
    }
  }
  if (OB_SUCC(ret)) {
    uint64_t new_table_id = OB_INVALID_ID;
    ObSchemaService *schema_service = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
    } else {
      new_index_table_schema.set_table_id(new_table_id);
      new_index_table_schema.set_index_status(INDEX_STATUS_UNAVAILABLE);
      if (OB_FAIL(generate_tablet_id(new_index_table_schema))) {
      } else if (OB_FAIL(create_index_table_in_trans(new_index_table_schema,
                         nullptr /* ddl_stmt */, &trans, schema_guard,
                         false/*need_check_tablet_cnt*/, data_format_version, false /*is_table_empty*/))) {
      }
    }
  }
  return ret;
}

int ObDDLService::prepare_create_index_arg_(common::ObIAllocator &allocator,
                                            const ObTableSchema &new_index_table_schema,
                                            const obcall::ObIndexArg::IndexActionType index_action_type,
                                            obcall::ObCreateIndexArg *&create_index_arg)
{
  int ret = OB_SUCCESS;
  void *tmp_ptr = nullptr;
  create_index_arg = nullptr;
  if (nullptr == (tmp_ptr = (ObCreateIndexArg*)allocator.alloc(sizeof(ObCreateIndexArg)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    SHARE_LOG(ERROR, "failed to alloc memory!", KR(ret));
  } else {
    create_index_arg = new (tmp_ptr)ObCreateIndexArg();
    create_index_arg->index_action_type_ = index_action_type;
    create_index_arg->index_type_ = new_index_table_schema.get_index_type();
    if (OB_FAIL(create_index_arg->index_schema_.assign(new_index_table_schema))) {
    }
  }
  return ret;
}

int ObDDLService::update_global_index(ObAlterTableArg &arg,
                                      const ObTableSchema &orig_table_schema,
                                      ObDDLOperator &ddl_operator,
                                      ObMySQLTransaction &trans,
                                      const uint64_t data_format_version,
                                      obcall::ObAlterTableRes &res,
                                      ObIArray<ObDDLTaskRecord> &ddl_tasks)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  ObSchemaGetterGuard schema_guard;
  UpdateGlobalIndexOpType suggest_op_type = MAX_OP_TYPE;
  const uint64_t data_table_id = orig_table_schema.get_table_id();
  if (obcall::ObAlterTableArg::DROP_PARTITION == arg.alter_part_type_
      || obcall::ObAlterTableArg::DROP_SUB_PARTITION == arg.alter_part_type_
      || obcall::ObAlterTableArg::TRUNCATE_SUB_PARTITION == arg.alter_part_type_
      || obcall::ObAlterTableArg::TRUNCATE_PARTITION == arg.alter_part_type_) {
    if (OB_ISNULL(schema_service_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
    } else {
      SMART_VARS_2((ObTableSchema, new_index_table_schema), (ObTruncateInfoService, truncate_service, arg, orig_table_schema)) {
      for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
        const uint64_t index_table_id = simple_index_infos.at(i).table_id_;
        const ObTableSchema *index_table_schema = nullptr;
        UpdateGlobalIndexOpType op_type = MAX_OP_TYPE;
        new_index_table_schema.reset();
        if (OB_FAIL(schema_guard.get_table_schema( index_table_id, index_table_schema))) {
        } else if (OB_ISNULL(index_table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (index_table_schema->is_unavailable_index()) {
            ret = OB_NOT_SUPPORTED;
            LOG_USER_ERROR(OB_NOT_SUPPORTED, "drop/truncate partition before finishing index build ");
        } else if (!index_table_schema->can_read_index()) {
          // If the index is not available, the partition operation will not do any intervention
        } else if (!index_table_schema->is_global_index_table()) {
          // do nothing
        } else if (OB_FAIL(new_index_table_schema.assign(*index_table_schema))) {
        } else if (MAX_OP_TYPE == suggest_op_type && OB_FAIL(decide_global_index_suggest_op_type_(
                   arg, data_format_version, orig_table_schema,
                   simple_index_infos, schema_guard, truncate_service, suggest_op_type))) { // only init once
        } else if (OB_FAIL(decide_global_index_op_type_by_index_(new_index_table_schema,
                  truncate_service, suggest_op_type, op_type))) {
        } else if (OB_UNLIKELY(op_type >= MAX_OP_TYPE || op_type < WRITE_TRUNCATE_INFO)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (WRITE_TRUNCATE_INFO == op_type) {
          // truncate_service will be inited in func decide_global_index_suggest_op_type_()
          if (OB_FAIL(truncate_service.execute(trans, ddl_operator, new_index_table_schema))) {
          }
        } else if (MARK_INDEX_UNUSABLE == op_type) {
          if (OB_FAIL(make_index_unusable_(arg.allocator_, trans, ddl_operator, orig_table_schema, *index_table_schema,
                                           new_index_table_schema, ddl_tasks, res.ddl_res_array_))) {
          }
        } else if (DROP_AND_CREATE_INDEX == op_type) {
          if (OB_FAIL(drop_and_create_index_schema_(arg, schema_guard, trans, ddl_operator, orig_table_schema,
                                                     *index_table_schema, data_format_version, new_index_table_schema,
                                                     ddl_tasks, res.ddl_res_array_))) {
          }
          if (OB_SUCC(ret) && arg.is_update_global_indexes_) {
            ObSArray<obcall::ObIndexArg *> &index_arg_list = arg.index_arg_list_;
            obcall::ObCreateIndexArg *create_index_arg = nullptr;
            if (OB_FAIL(prepare_create_index_arg_(arg.allocator_, new_index_table_schema,
                                                  ObIndexArg::REBUILD_INDEX, create_index_arg))) {
            } else if (OB_FAIL(index_arg_list.push_back(create_index_arg))) {
            }
          }
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      } // for
      }// end smart var
    }
  }
  return ret;
}

const static char * UpdateGlobalIndexOpStr[] = {
    "WRITE_TRUNCATE_INFO",
    "DROP_AND_CREATE_INDEX",
    "MARK_INDEX_UNUSABLE"
};

const char *ObDDLService::op_type_to_str(const UpdateGlobalIndexOpType &op_type)
{
  STATIC_ASSERT(static_cast<int64_t>(MAX_OP_TYPE) == ARRAYSIZEOF(UpdateGlobalIndexOpStr), "op type str len is mismatch");
  const char *str = "";
  if (op_type >= WRITE_TRUNCATE_INFO && op_type < MAX_OP_TYPE) {
    str = UpdateGlobalIndexOpStr[op_type];
  } else {
    str = "invalid_op_type";
  }
  return str;
}

int ObDDLService::decide_global_index_suggest_op_type_(
  const obcall::ObAlterTableArg &arg,
  const uint64_t data_format_version,
  const share::schema::ObTableSchema &orig_table_schema,
  const ObIArray<ObAuxTableMetaInfo> &simple_index_infos,
  ObSchemaGetterGuard &schema_guard,
  ObTruncateInfoService &truncate_service,
  UpdateGlobalIndexOpType &suggest_op_type)
{
  int ret = OB_SUCCESS;
  suggest_op_type = MAX_OP_TYPE;
  bool check_could_write_truncate_info = false;
  if (arg.is_update_global_indexes_) {
    if (OB_FAIL(check_could_write_truncate_info_(arg, data_format_version,
        orig_table_schema, simple_index_infos, schema_guard, truncate_service, check_could_write_truncate_info))) {
    } else if (check_could_write_truncate_info) {
      suggest_op_type = WRITE_TRUNCATE_INFO;
    } else {
      suggest_op_type = DROP_AND_CREATE_INDEX;
    }
  } else { // arg.is_update_global_indexes_ = false
    suggest_op_type = MARK_INDEX_UNUSABLE;
  }
  if (OB_SUCC(ret)) {
    LOG_INFO("decide global inedx op", KR(ret), K(data_format_version),
      "suggest_op_type", op_type_to_str(suggest_op_type), K(arg.is_update_global_indexes_));
  }
  return ret;
}

int ObDDLService::decide_global_index_op_type_by_index_(
    const share::schema::ObTableSchema &index_table_schema,
    ObTruncateInfoService &truncate_service,
    const UpdateGlobalIndexOpType &suggest_op_type,
    UpdateGlobalIndexOpType &op_type)
{
  int ret = OB_SUCCESS;
  const uint64_t index_table_id = index_table_schema.get_table_id();
  if (WRITE_TRUNCATE_INFO == suggest_op_type) {
    bool stored_ref_columns = false;
    if (!index_table_schema.should_not_validate_data_index_ckm() // except fts / spatial / vector index
        && OB_FAIL(truncate_service.check_stored_ref_columns_for_index(index_table_schema, stored_ref_columns))) {
    } else if (stored_ref_columns) {
      op_type = WRITE_TRUNCATE_INFO;
    } else {
      op_type = DROP_AND_CREATE_INDEX;
      LOG_INFO("[TRUNCATE INFO]not stored ref columns in index, can not write truncate info", KR(ret),
        K(index_table_id), K(op_type));
    }
  } else {
    op_type = suggest_op_type;
  }
  return ret;
}

int ObDDLService::check_could_write_truncate_info_(
    const obcall::ObAlterTableArg &arg,
    const uint64_t data_format_version,
    const share::schema::ObTableSchema &orig_table_schema,
    const ObIArray<ObAuxTableMetaInfo> &simple_index_infos,
    ObSchemaGetterGuard &schema_guard,
    ObTruncateInfoService &truncate_service,
    bool &check_could_write_truncate_info)
{
  int ret = OB_SUCCESS;
  check_could_write_truncate_info = false;
  bool enable_preserve_index = false;
  bool only_ref_columns = false;
  const ObPartitionOption &part_option = orig_table_schema.get_part_option();
  const ObSubPartitionOption &sub_part_option = orig_table_schema.get_sub_part_option();
  if (!arg.is_update_global_indexes_) {
  } else {
    {
      if (!config::_ob_enable_truncate_partition_preserve_global_index()) {
        enable_preserve_index = false;
        LOG_INFO("_ob_enable_truncate_partition_preserve_global_index is false, need rebuild global index when truncate partition", KR(ret));
      } else {
        enable_preserve_index = true;
      }
    }
    if (OB_FAIL(ret) || !enable_preserve_index) {
    } else if (ObTruncateInfoUtil::could_write_truncate_info_part_type(
          arg.alter_part_type_,
          part_option.get_part_func_type(),
          sub_part_option.get_part_func_type())) {
      bool exist_global_index = false;
      for (int64_t idx = 0; OB_SUCC(ret) && idx < simple_index_infos.count(); ++idx) {
        const ObTableSchema *index_table_schema = nullptr;
        const uint64_t index_id = simple_index_infos.at(idx).table_id_;
        if (OB_FAIL(schema_guard.get_table_schema( index_id, index_table_schema))) {
        } else if (OB_ISNULL(index_table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          exist_global_index = true;
          break;
        }
      } // for
      if (OB_FAIL(ret) || !exist_global_index) {
      } else if (OB_ISNULL(sql_proxy_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(truncate_service.init(*sql_proxy_))) {
      } else if (OB_FAIL(truncate_service.check_only_have_ref_columns(arg.alter_part_type_, only_ref_columns))) {
      } else if (only_ref_columns) {
        check_could_write_truncate_info = true;
        LOG_INFO("write truncate info to update global index", KR(ret), K(part_option), K(sub_part_option),
          "data_table_id", orig_table_schema.get_table_id());
      } else {
        LOG_TRACE("expr part key is not allowed to write truncate info", KR(ret),
          "data_table_id", orig_table_schema.get_table_id(),
          "alter_part_type", arg.alter_part_type_,
          K(only_ref_columns));
      }
    } else {
      LOG_TRACE("part func type is not allowed to write truncate info", KR(ret),
        "data_table_id", orig_table_schema.get_table_id(),
        "alter_part_type", arg.alter_part_type_,
        K(part_option), K(sub_part_option), K(check_could_write_truncate_info));
    }
  }
  return ret;
}

//For truncate part/subpart, inc_table_schema and del_table_schema should be different in the later process.
//For other situations, del_table_schema is useless and equal to inc_table_schema.
int ObDDLService::generate_tables_array(const obcall::ObAlterTableArg &alter_table_arg,
                                        ObIArray<const ObTableSchema*> &orig_table_schemas,
                                        ObIArray<ObTableSchema*> &new_table_schemas,
                                        ObIArray<AlterTableSchema*> &inc_table_schemas,
                                        ObIArray<AlterTableSchema*> &del_table_schemas,
                                        const ObTableSchema &orig_table_schema,
                                        ObTableSchema &new_table_schema,
                                        AlterTableSchema &inc_table_schema,
                                        ObSchemaGetterGuard &schema_guard,
                                        ObArenaAllocator &allocator)
{
  int ret = OB_SUCCESS;
  const ObAlterTableArg::AlterPartitionType op_type = alter_table_arg.alter_part_type_;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  ObSEArray<uint64_t, 20> aux_table_ids;
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  AlterTableSchema tmp_inc_table_schema;
  bool modify_sub_part_template_flags = false;
  if (PARTITION_LEVEL_TWO == orig_table_schema.get_part_level()
      && orig_table_schema.sub_part_template_def_valid()) {
    // sub_part_template_def_valid() is only used for schema printer.
    // To simplify relate logic, we consider that add partition/subpartition or add subpartition
    // make cause partitions different.
    if (obcall::ObAlterTableArg::ADD_SUB_PARTITION == op_type
        || obcall::ObAlterTableArg::DROP_SUB_PARTITION == op_type
        || (obcall::ObAlterTableArg::ADD_PARTITION == op_type && !alter_table_schema.sub_part_template_def_valid())) {
      modify_sub_part_template_flags = true;
      new_table_schema.unset_sub_part_template_def_valid();
    }
  }
  const ObString new_part_name = inc_table_schema.get_new_part_name();
  if (!orig_table_schema.has_tablet()
      || orig_table_schema.is_index_local_storage()
      || orig_table_schema.is_aux_lob_table()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(orig_table_schemas.push_back(&orig_table_schema))) {
  } else if (OB_FAIL(new_table_schemas.push_back(&new_table_schema))) {
  } else if (OB_FAIL(tmp_inc_table_schema.assign(new_table_schema))) {
  } else if (OB_FAIL(tmp_inc_table_schema.assign_partition_schema(inc_table_schema))) {
  } else if (OB_FAIL(inc_table_schema.assign(tmp_inc_table_schema))) {
  } else if (OB_FAIL(inc_table_schema.set_new_part_name(new_part_name))) {
  } else if (OB_FAIL(inc_table_schemas.push_back(&inc_table_schema))) {
  } else if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
  }
  if (obcall::ObAlterTableArg::RENAME_PARTITION == op_type
   ||obcall::ObAlterTableArg::RENAME_SUB_PARTITION == op_type) {
    //do nothing
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      if (OB_FAIL(aux_table_ids.push_back(simple_index_infos.at(i).table_id_))) {
      }
    }
    if (OB_SUCC(ret)) {
      uint64_t mtid = orig_table_schema.get_aux_lob_meta_tid();
      uint64_t ptid = orig_table_schema.get_aux_lob_piece_tid();
      if (!((mtid != OB_INVALID_ID && ptid != OB_INVALID_ID) || (mtid == OB_INVALID_ID && ptid == OB_INVALID_ID))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_INVALID_ID != mtid &&
          OB_FAIL(aux_table_ids.push_back(mtid))) {
      } else if (OB_INVALID_ID != ptid &&
          OB_FAIL(aux_table_ids.push_back(ptid))) {
      }
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < aux_table_ids.count(); ++i) {
    const ObTableSchema *orig_aux_table_schema = NULL;
    if (OB_FAIL(schema_guard.get_table_schema(
        aux_table_ids.at(i), orig_aux_table_schema))) {
    } else if (OB_ISNULL(orig_aux_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (orig_aux_table_schema->is_index_local_storage()
        || orig_aux_table_schema->is_aux_lob_table()) {
      ObTableSchema *new_aux_table_schema = NULL;
      AlterTableSchema *inc_aux_table_schema = NULL;
      void *new_schema_ptr = allocator.alloc(sizeof(ObTableSchema));
      void *inc_schema_ptr = allocator.alloc(sizeof(AlterTableSchema));
      if (OB_ISNULL(new_schema_ptr) || OB_ISNULL(inc_schema_ptr)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        new_aux_table_schema = new (new_schema_ptr)ObTableSchema(&allocator);
        inc_aux_table_schema = new (inc_schema_ptr)AlterTableSchema(&allocator);
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(new_aux_table_schema->assign(*orig_aux_table_schema))) {
      } else if (modify_sub_part_template_flags
                 && FALSE_IT(new_aux_table_schema->unset_sub_part_template_def_valid())) {
      } else if (OB_FAIL(inc_aux_table_schema->assign(*new_aux_table_schema))) {
      } else if (OB_FAIL(inc_aux_table_schema->assign_partition_schema(inc_table_schema))) {
      } else if (OB_FAIL(new_table_schemas.push_back(new_aux_table_schema))) {
      } else if (OB_FAIL(orig_table_schemas.push_back(orig_aux_table_schema))) {
      } else if (OB_FAIL(inc_table_schemas.push_back(inc_aux_table_schema))) {
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (obcall::ObAlterTableArg::TRUNCATE_PARTITION == op_type
             || obcall::ObAlterTableArg::TRUNCATE_SUB_PARTITION == op_type) {
    // truncate part/subpart may cause del_table_schema and inc_table_schema
    for (int i = 0; OB_SUCC(ret) && i < inc_table_schemas.count(); i++) {
      AlterTableSchema *del_table_schema = NULL;
      void *del_schema_ptr = allocator.alloc(sizeof(AlterTableSchema));
      if (OB_ISNULL(del_schema_ptr)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(del_table_schema = new (del_schema_ptr)AlterTableSchema(&allocator))) {
      } else if (OB_FAIL(del_table_schema->assign(*inc_table_schemas.at(i)))) {
      } else if (OB_FAIL(del_table_schemas.push_back(del_table_schema))) {
      }
    }
  }
  // for other situations, del_table_schemas is useless and equal to inc_table_schemas
  else if (OB_FAIL(del_table_schemas.assign(inc_table_schemas))) {
  }
  return ret;
}

int ObDDLService::alter_tables_partitions(const obcall::ObAlterTableArg &alter_table_arg,
                                          ObIArray<const ObTableSchema*> &orig_table_schemas,
                                          ObIArray<ObTableSchema*> &new_table_schemas,
                                          ObIArray<AlterTableSchema*> &inc_table_schemas,
                                          ObIArray<AlterTableSchema*> &del_table_schemas,
                                          ObDDLOperator &ddl_operator,
                                          ObSchemaGetterGuard &schema_guard,
                                          ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  if (orig_table_schemas.count() != new_table_schemas.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (orig_table_schemas.count() != inc_table_schemas.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (orig_table_schemas.count() != del_table_schemas.count()) {
    ret = OB_INVALID_ARGUMENT;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < new_table_schemas.count(); ++i) {
    if (OB_ISNULL(new_table_schemas.at(i)) || OB_ISNULL(inc_table_schemas.at(i))
        || OB_ISNULL(orig_table_schemas.at(i)) || OB_ISNULL(del_table_schemas.at(i))) {
      ret = OB_ERR_UNEXPECTED;

    } else if (OB_FAIL(alter_table_partitions(alter_table_arg,
                                              *orig_table_schemas.at(i),
                                              *inc_table_schemas.at(i),
                                              *del_table_schemas.at(i),
                                              *new_table_schemas.at(i),
                                              ddl_operator,
                                              schema_guard,
                                              trans,
                                              *orig_table_schemas.at(0)))) {
    }
  }
  return ret;
}

static int map_local_index_partition_targets(const ObSimpleTableSchemaV2 &data, const ObSimpleTableSchemaV2 &index,
                                             ObSimpleTableSchemaV2 &increment, bool subpartition)
{
  using Status = sql::command::LocalIndexPartitionStatus;
  sql::command::LocalIndexPartitionCatalog catalog{data, index, increment};
  const sql::command::LocalIndexPartitionContext context{
      index.is_aux_table(),
      data.get_table_id() == index.get_data_table_id() && index.get_table_id() == increment.get_table_id(),
      increment.get_part_level() != PARTITION_LEVEL_ZERO,
      increment.get_part_level() == PARTITION_LEVEL_TWO,
      increment.get_part_array() != nullptr,
      static_cast<size_t>(std::max(int64_t{0}, increment.get_partition_num())),
  };
  const auto result = sql::command::map_local_index_partition_names(catalog, context, subpartition);
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case Status::Mapped: return OB_SUCCESS;
    case Status::InvalidArgument: return OB_INVALID_ARGUMENT;
    case Status::MissingParts: return OB_ERR_UNEXPECTED;
    case Status::Incompatible: return OB_SCHEMA_ERROR;
  }
  return OB_ERR_UNEXPECTED;
}

int ObDDLService::alter_table_partitions(const obcall::ObAlterTableArg &alter_table_arg,
                                         const ObTableSchema &orig_table_schema,
                                         AlterTableSchema &inc_table_schema,
                                         AlterTableSchema &del_table_schema,
                                         ObTableSchema &new_table_schema,
                                         ObDDLOperator &ddl_operator,
                                         ObSchemaGetterGuard &schema_guard,
                                         ObMySQLTransaction &trans,
                                         const ObTableSchema &orig_data_table_schema)
{
  DEBUG_SYNC(BEFORE_ALTER_TABLE_PARTITION);
  int ret = OB_SUCCESS;
  
  const int64_t table_id = orig_table_schema.get_table_id();
  const obcall::ObAlterTableArg::AlterPartitionType &op_type = alter_table_arg.alter_part_type_;
  int64_t schema_version = OB_INVALID_VERSION;
  if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (obcall::ObAlterTableArg::ADD_PARTITION == op_type) {
    if (OB_FAIL(ObDDLLock::lock_for_add_partition_in_trans(orig_table_schema, trans))) {
    } else if (OB_FAIL(materialize_partition_append(orig_table_schema, inc_table_schema, false))) {
    } else if (OB_FAIL(generate_object_id_for_partition_schema(inc_table_schema))) {
    } else if (OB_FAIL(generate_tablet_id(inc_table_schema))) {
    } else if (OB_FAIL(fix_local_idx_part_name_for_add_part_(orig_table_schema, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.add_table_partitions(orig_table_schema,
                                                  inc_table_schema,
                                                  new_table_schema,
                                                  trans))) {
    }
  } else if (obcall::ObAlterTableArg::ADD_SUB_PARTITION == op_type) {
    if (OB_FAIL(ObDDLLock::lock_for_add_partition_in_trans(orig_table_schema, trans))) {
    } else if (OB_FAIL(map_local_index_partition_targets(orig_data_table_schema, orig_table_schema, inc_table_schema, false))) {
    } else if (OB_FAIL(materialize_partition_append(orig_table_schema, inc_table_schema, true))) {
    } else if (OB_FAIL(generate_object_id_for_partition_schema(inc_table_schema, true))) {
    } else if (OB_FAIL(generate_tablet_id(inc_table_schema))) {
    } else if (OB_FAIL(fix_local_idx_part_name_for_add_subpart_(orig_table_schema, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.add_table_subpartitions(orig_table_schema,
                                                            inc_table_schema,
                                                            new_table_schema,
                                                            trans))) {
    }

  } else if (obcall::ObAlterTableArg::RENAME_PARTITION == op_type) {
    if (OB_FAIL(gen_inc_table_schema_for_rename_part_(orig_table_schema, inc_table_schema))) {
    } else if (OB_FAIL(lock_partitions(trans, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.rename_table_partitions(orig_table_schema,
                                                            inc_table_schema,
                                                            new_table_schema,
                                                            trans))) {
      }
  } else if (obcall::ObAlterTableArg::RENAME_SUB_PARTITION == op_type) {
    if (OB_FAIL(gen_inc_table_schema_for_rename_subpart_(orig_table_schema, inc_table_schema))) {
    } else if (OB_FAIL(lock_partitions(trans, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.rename_table_subpartitions(orig_table_schema,
                                                               inc_table_schema,
                                                               new_table_schema,
                                                               trans))) {
    }
  } else if (obcall::ObAlterTableArg::DROP_PARTITION == op_type) {
    if (OB_FAIL(map_local_index_partition_targets(orig_data_table_schema, orig_table_schema, inc_table_schema, false))) {
    } else if (OB_FAIL(materialize_partition_removal(orig_table_schema, inc_table_schema, nullptr))) {
    } else if (OB_FAIL(lock_partitions(trans, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.drop_table_partitions(orig_table_schema,
                                                          inc_table_schema,
                                                          new_table_schema,
                                                          trans))) {
    }
  } else if (obcall::ObAlterTableArg::DROP_SUB_PARTITION == op_type) {
    if (inc_table_schema.get_partition_num() != 1) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(map_local_index_partition_targets(orig_data_table_schema, orig_table_schema, inc_table_schema, true))) {
    } else if (OB_FAIL(gen_inc_table_schema_for_drop_subpart(orig_table_schema, inc_table_schema))) {
    } else if (OB_FAIL(lock_partitions(trans, inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.drop_table_subpartitions(orig_table_schema,
                                                   inc_table_schema,
                                                   new_table_schema,
                                                   trans))) {
    }
  } else if (obcall::ObAlterTableArg::TRUNCATE_PARTITION == op_type) {
    if (OB_FAIL(map_local_index_partition_targets(orig_data_table_schema, orig_table_schema, inc_table_schema, false))) {
    } else if (OB_FAIL(materialize_partition_removal(orig_table_schema, inc_table_schema, &del_table_schema))) {
    } else if (OB_FAIL(lock_partitions(trans, del_table_schema))) {
    } else if (OB_FAIL(generate_object_id_for_partition_schema(inc_table_schema))) {
    } else if (OB_FAIL(generate_tablet_id(inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.truncate_table_partitions(orig_table_schema,
                                                              inc_table_schema,
                                                              del_table_schema,
                                                              trans))) {
    }
  } else if (obcall::ObAlterTableArg::TRUNCATE_SUB_PARTITION == op_type) {
    if (OB_FAIL(map_local_index_partition_targets(orig_data_table_schema, orig_table_schema, inc_table_schema, true))) {
    } else if (OB_FAIL(gen_inc_table_schema_for_trun_subpart(
        orig_table_schema, inc_table_schema, del_table_schema))) {
    } else if (OB_FAIL(lock_partitions(trans, del_table_schema))) {
    } else if (OB_FAIL(generate_object_id_for_partition_schema(inc_table_schema, true))) {
    } else if (OB_FAIL(generate_tablet_id(inc_table_schema))) {
    } else if (OB_FAIL(ddl_operator.truncate_table_subpartitions(orig_table_schema,
                                                                 inc_table_schema,
                                                                 del_table_schema,
                                                                 trans))) {
    }
  }
  return ret;
}

int ObDDLService::check_enable_sys_table_ddl(const ObTableSchema &table_schema,
                                             const ObSchemaOperationType operation_type)
{
  int ret = OB_SUCCESS;
  if (is_inner_table(table_schema.get_table_id())) {
    const bool enable_sys_table_ddl = ::oceanbase::config::enable_sys_table_ddl();
    char err_msg[number::ObNumber::MAX_PRINTABLE_SIZE];
    if (!enable_sys_table_ddl) {
      ret = OB_OP_NOT_ALLOW;
      switch(operation_type) {
        case OB_DDL_CREATE_TABLE: {
          (void)snprintf(err_msg, sizeof(err_msg), "%s", "create system table");
          break;
        }
        case OB_DDL_ALTER_TABLE: {
          (void)snprintf(err_msg, sizeof(err_msg), "%s", "alter system table");
          break;
        }
        case OB_DDL_TABLE_RENAME: {
          (void)snprintf(err_msg, sizeof(err_msg), "%s", "rename system table");
          break;
        }
        case OB_DDL_DROP_TABLE: {
          if (table_schema.is_view_table()) {
            (void)snprintf(err_msg, sizeof(err_msg), "%s", "drop system view");
          } else {
            (void)snprintf(err_msg, sizeof(err_msg), "%s", "drop system table");
          }
          break;
        }
        case OB_DDL_TRUNCATE_TABLE_CREATE: {
          (void)snprintf(err_msg, sizeof(err_msg), "%s", "truncate system table");
          break;
        }
        default : {
          (void)snprintf(err_msg, sizeof(err_msg), "%s", "ddl on system table");
        }
      }
    } else if (OB_DDL_DROP_TABLE == operation_type && table_schema.has_partition()) {
      ret = OB_OP_NOT_ALLOW;
      (void)snprintf(err_msg, sizeof(err_msg),
               "%s", "drop partitioned system table");
    } else if (OB_DDL_DROP_COLUMN == operation_type && is_sys_table(table_schema.get_table_id())) {
      ret = OB_OP_NOT_ALLOW;
      (void)snprintf(err_msg, sizeof(err_msg),
               "%s", "system table drop column");

    }
    if (OB_FAIL(ret)) {
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, err_msg);
    }
  }
  return ret;
}

int ObDDLService::update_tables_attribute(ObIArray<ObTableSchema*> &new_table_schemas,
                                          ObDDLOperator &ddl_operator,
                                          common::ObMySQLTransaction &trans,
                                          const ObSchemaOperationType operation_type,
                                          const ObString &ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  int64_t schema_count = new_table_schemas.count();
  if (schema_count < 1) {
    ret = OB_INVALID_ARGUMENT;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < schema_count; ++i) {
    if (OB_ISNULL(new_table_schemas.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ddl_operator.update_table_attribute(*new_table_schemas.at(i),
                                                    trans,
                                                    operation_type,
                                                    0 == i ? &ddl_stmt_str : NULL))) {
    }
  }
  return ret;
}

int ObDDLService::check_need_add_progressive_round(
  const ObTableSchema &table_schema,
  const AlterTableSchema &alter_table_schema,
  bool &need_add_progressive_round)
{
  int ret = OB_SUCCESS;
  UNUSED(table_schema);
  UNUSED(alter_table_schema);
  need_add_progressive_round = true;
  return ret;
}

int ObDDLService::check_is_only_add_index_on_empty_table(ObSchemaGetterGuard &schema_guard, ObMySQLTransaction &trans,
                                                         const ObString &database_name,
                                                         const share::schema::ObTableSchema &table_schema,
                                                         const obcall::ObAlterTableArg &alter_table_arg,
                                                         bool &is_only_creata_index_on_empty_table)
{
  int ret = OB_SUCCESS;
  is_only_creata_index_on_empty_table = false;
  const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
  if (alter_table_arg.is_only_alter_index() && 0 < index_arg_list.count()) {
    is_only_creata_index_on_empty_table = true;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.size() && is_only_creata_index_on_empty_table; ++i) {
    ObIndexArg *index_arg = const_cast<ObIndexArg *>(index_arg_list.at(i));
    ObCreateIndexArg *create_index_arg = static_cast<ObCreateIndexArg *>(index_arg);
    if (OB_ISNULL(index_arg) || OB_ISNULL(create_index_arg)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (index_arg->index_action_type_ != ObIndexArg::ADD_INDEX || !share::schema::is_index_support_empty_table_opt(create_index_arg->index_type_)) {
      is_only_creata_index_on_empty_table = false;
    }
  }
  if (OB_SUCC(ret) && is_only_creata_index_on_empty_table) {
    const ObSysVariableSchema *sys_var_schema = nullptr;
    
    if (OB_FAIL(schema_guard.get_sys_variable_schema( sys_var_schema))) {
    } else if (OB_ISNULL(sys_var_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObCreateIndexOnEmptyTableHelper::check_create_index_on_empty_table_opt(*this,
                                                                                       trans,
                                                                                       *sys_var_schema,
                                                                                       database_name,
                                                                                       table_schema,
                                                                                       ObIndexType::INDEX_TYPE_IS_NOT,
                                                                                       alter_table_arg.data_version_,
                                                                                       alter_table_arg.sql_mode_,
                                                                                       is_only_creata_index_on_empty_table))) {
    }
  }
  return ret;
}

//fix me :Check whether the newly added index column covers the partition column --by rongxuan.lc
// It can be repaired after the featrue that add index in alter_table statement
int ObDDLService::alter_table_in_trans(obcall::ObAlterTableArg &alter_table_arg,
                                       obcall::ObAlterTableRes &res,
                                       const uint64_t data_format_version)
{
  DEBUG_SYNC(BEFORE_ALTER_TABLE_IN_TRANS);
  int ret = OB_SUCCESS;
  ObDDLType &ddl_type = res.ddl_type_;

  if (OB_FAIL(check_inner_stat())) {
  } else {

    ObArray<uint64_t> drop_cols_id_arr; // for defensive check.
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
    HEAP_VAR(ObArray<ObDDLTaskRecord>, ddl_tasks) {
    HEAP_VAR(ObTableSchema, new_table_schema) {
    HEAP_VAR(ObAlterTableArg, const_alter_table_arg) {
    HEAP_VAR(ObMockFKParentTableSchema, mock_fk_parent_table_schema) {
    HEAP_VAR(ObSchemaGetterGuard, schema_guard) {
    const ObTableSchema *orig_table_schema = NULL;
    const ObServerRuntimeSchema *runtime_schema = NULL;
    
    schema_guard.set_session_id(alter_table_arg.session_id_);
    int64_t refreshed_schema_version = 0;
    ObArenaAllocator allocator;
    ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
    using namespace sql::command;
    OnlineAlterValidation validation{*this, alter_table_arg, const_alter_table_arg, allocator};
    const OnlineValidationRequest validation_request{
        online_constraint_action(alter_table_arg.alter_constraint_type_),
        static_cast<size_t>(alter_table_arg.foreign_key_arg_list_.count()),
        online_foreign_key_facts(alter_table_arg)};
    ret = prepare_online_alter_validation(validation, validation_request);

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(get_and_check_table_schema(alter_table_arg,
                                                  schema_guard,
                                                  alter_table_schema,
                                                  orig_table_schema))) {
    } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
    } else if (OB_UNLIKELY(NULL == runtime_schema)) {
      ret =  OB_ERR_UNEXPECTED;
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(new_table_schema.assign(*orig_table_schema))) {
    } else if (OB_FAIL(get_all_dropped_column_ids(alter_table_arg, *orig_table_schema, drop_cols_id_arr))) {
    } else if (!guard_online_alter_drops(!drop_cols_id_arr.empty(),
        ObAlterTableArg::AlterAlgorithm::INSTANT == alter_table_arg.alter_algorithm_,
        alter_table_task_kind(ddl_type))) {
      ret = OB_NOT_SUPPORTED;
    }

    if (OB_SUCC(ret)) {
      bool need_update_index_table = false;
      ObDDLSQLTransaction trans(schema_service_);
      OnlineAlterTransaction online{*this, alter_table_arg, const_alter_table_arg, alter_table_schema,
          res, ddl_type, orig_table_schema, new_table_schema, schema_guard, ddl_operator, trans,
          ddl_tasks, mock_fk_parent_table_schema_array, mock_fk_parent_table_schema, data_format_version};
      ret = prepare_online_alter_progressive(online, alter_table_arg.is_alter_columns_);
      if (OB_SUCC(ret)) {
        // check foreign key info and check constraint
        // and put foreign_key_info into table schema
        if (OB_FAIL(deal_with_cst_for_alter_table(schema_guard, orig_table_schema, alter_table_arg, mock_fk_parent_table_schema))) {
        } else if (MOCK_FK_PARENT_TABLE_OP_INVALID != mock_fk_parent_table_schema.get_operation_type()
                  && OB_FAIL(mock_fk_parent_table_schema_array.push_back(mock_fk_parent_table_schema))) {
          // scence : alter table add fk referenced a parent table which is not exist
        } else if (OB_FAIL(set_new_table_options(alter_table_arg,
                    alter_table_schema, new_table_schema,
                    *orig_table_schema, schema_guard,
                    need_update_index_table))) {
        } else {
          new_table_schema.set_table_flags(alter_table_schema.get_table_flags());
        }
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else {
        const OnlineAlterRequest request{alter_table_task_kind(ddl_type), alter_table_arg.is_alter_columns_,
            alter_table_arg.is_alter_indexs_, online_constraint_action(alter_table_arg.alter_constraint_type_),
            online_partition_action(alter_table_arg), alter_table_arg.is_alter_partitions_,
            alter_table_arg.has_rename_action(), orig_table_schema->is_user_table(), need_update_index_table};
        ret = execute_online_alter(online, request);
        const bool is_commit = OB_SUCC(ret);
        if (trans.is_started()) {
          int temp_ret = OB_SUCCESS;
          if (OB_SUCCESS != (temp_ret = trans.end(is_commit))) {
            LOG_ERROR("trans end failed", K(is_commit), K(temp_ret));
            ret = is_commit ? temp_ret : ret;
          }
        }

        if (OB_SUCC(ret)) {
          int tmp_ret = OB_SUCCESS;
          if (OB_FAIL(publish_schema())) {
          } else {
            for (int64_t i = 0; OB_SUCCESS == tmp_ret && i < ddl_tasks.count(); i++) {
              ObDDLTaskRecord &task_record = ddl_tasks.at(i);
              if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
              }
            }
          }

          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(delete_auto_increment_attribute(orig_table_schema, new_table_schema, alter_table_schema))) {
          }
        }
      }
    }
    }
    }
    }
    }
    }
  }
  return ret;
}

int ObDDLService::check_is_offline_ddl(ObAlterTableArg &alter_table_arg,
                                       ObDDLType &ddl_type,
                                       bool &ddl_need_retry_at_executor)
{
  int ret = OB_SUCCESS;
  ddl_type = ObDDLType::DDL_INVALID;

  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *orig_table_schema = nullptr;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(get_and_check_table_schema(alter_table_arg,
      schema_guard, alter_table_schema, orig_table_schema))) {
  } else {
    bool has_drop_and_add_index = false;
    if (OB_SUCC(ret) && alter_table_arg.is_alter_columns_
        && OB_FAIL(check_alter_table_column(alter_table_arg,
                                            *orig_table_schema,
                                            schema_guard,
                                            ddl_type,
                                            ddl_need_retry_at_executor))) {
    }
    const ObDDLType alter_table_ddl_type = ddl_type;
    if (OB_SUCC(ret) && alter_table_arg.is_alter_indexs_
        && OB_FAIL(check_alter_table_index(alter_table_arg, *orig_table_schema,
                                           ddl_type,
                                           schema_guard,
                                           has_drop_and_add_index))) {
    }
    if (OB_SUCC(ret)) {
      using namespace sql::command;
      const bool decreases_lob = is_dec_table_lob_inrow_threshold(
          alter_table_arg, alter_table_schema, orig_table_schema);
      bool other_lob_options = false;
      if (decreases_lob) {
        for (int32_t i = ObAlterTableArg::AUTO_INCREMENT; i < ObAlterTableArg::MAX_OPTION; ++i) {
          if (i != ObAlterTableArg::LOB_INROW_THRESHOLD && alter_table_schema.alter_option_bitset_.has_member(i)) {
            other_lob_options = true;
            break;
          }
        }
      }
      AlterTaskPartition partition = AlterTaskPartition::None;
      if (alter_table_arg.is_alter_partitions_) {
        partition = alter_table_arg.alter_part_type_ == ObAlterTableArg::REPARTITION_TABLE
            ? AlterTaskPartition::Repartition : AlterTaskPartition::Edit;
      }
      const AlterTableTaskFacts facts{
          alter_table_task_kind(alter_table_ddl_type),
          alter_table_arg.foreign_key_arg_list_.count() > 0,
          !alter_table_schema.get_foreign_key_infos().empty(),
          alter_table_arg.is_alter_options_,
          alter_table_arg.is_alter_indexs_,
          alter_table_arg.alter_constraint_type_ != ObAlterTableArg::CONSTRAINT_NO_OPERATION,
          partition,
          alter_table_arg.is_convert_to_character_,
          static_cast<size_t>(orig_table_schema->get_column_count()),
          has_drop_and_add_index,
          alter_table_arg.alter_algorithm_ == ObAlterTableArg::AlterAlgorithm::INSTANT,
          alter_table_arg.ddl_task_type_ == ObDDLTaskType::DELETE_COLUMN_FROM_SCHEMA,
          decreases_lob,
          other_lob_options,
          static_cast<size_t>(alter_table_schema.get_column_count())};
      AlterTableTaskReader reader{*this, *orig_table_schema, alter_table_arg, schema_guard, ddl_type};
      const auto result = route_alter_table_task(reader, alter_table_task_kind(ddl_type), facts);
      ret = apply_alter_table_task(reader, result, ddl_type);
    }
  }
  return ret;
}

int ObDDLService::check_has_sparse_index(
    ObSchemaGetterGuard &schema_guard,
    const uint64_t data_table_id,
    bool &sparse_vector_index_exist)
{
  int ret = OB_SUCCESS;
  ObLocalManagementService *local_management_service = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>();
  const ObTableSchema *table_schema = nullptr;
  if (OB_ISNULL(local_management_service)) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(local_management_service->get_ddl_service().get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( data_table_id, table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const common::ObIArray<ObAuxTableMetaInfo> &index_infos = table_schema->get_simple_index_infos();
    if (index_infos.count() > 0) {
      // if there is indexes in new tables, if so, the indexes is already rebuilt in new table
      for (int64_t i = 0; OB_SUCC(ret) && i < index_infos.count(); ++i) {
        if (share::schema::is_vec_dim_docid_value_type(index_infos.at(i).index_type_)) {
          sparse_vector_index_exist = true;
          break;
        }
      }
    }
  }
  return ret;
}

int ObDDLService::check_will_be_having_domain_index_operation(
    const obcall::ObAlterTableArg &alter_table_arg,
    bool &will_be_having_domain_index_operation/*false*/)
{
  int ret = OB_SUCCESS;
  will_be_having_domain_index_operation = false;
  const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
  for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.size(); ++i) {
      ObIndexArg *index_arg = index_arg_list.at(i);
      if (OB_ISNULL(index_arg)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        ObCreateIndexArg *create_index_arg = static_cast<ObCreateIndexArg *>(index_arg);
        if (share::schema::is_fts_or_multivalue_index(create_index_arg->index_type_) ||
            share::schema::is_vec_index(create_index_arg->index_type_)) {
          will_be_having_domain_index_operation = true;
          break;
        }
      }
  }
  return ret;
}

// check whether there is index operation, including add index and drop index.
int ObDDLService::check_has_index_operation(ObSchemaGetterGuard &schema_guard,
                                          const uint64_t table_id,
                                          bool &has_index_operation)
{
  int ret = OB_SUCCESS;
  has_index_operation = false;
  // 1. get table schema
  const ObTableSchema *orig_table = nullptr;
  ObSEArray<ObAuxTableMetaInfo, 16> index_infos;

  if (OB_UNLIKELY(table_id == OB_INVALID_ID)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_table_schema( table_id, orig_table))) {
  } else if (OB_ISNULL(orig_table)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("invalid table id", "table_id", table_id);
  } else if (OB_FAIL(orig_table->get_simple_index_infos(index_infos))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_infos.count(); i++) {
      // 2. get all index schemas
      const ObTableSchema *index_schema = NULL;
      if (OB_FAIL(schema_guard.get_table_schema(
                                                index_infos.at(i).table_id_,
                                                index_schema))) {
      } else if (OB_ISNULL(index_schema)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("invalid index table id", "index_table_id", index_infos.at(i).table_id_);
      } else if (index_schema->is_unavailable_index()) {
        // 3. check if index is still constructing
        has_index_operation = true;
        break;
      }
    }
  }
  return ret;
}

// check if is adding check constraint, foreign key, not null constraint
int ObDDLService::check_is_adding_constraint(const uint64_t table_id, bool &is_building)
{
  ObArenaAllocator allocator(lib::ObLabel("DdlTasRecord"));
  return ObDDLTaskRecordOperator::check_is_adding_constraint(sql_proxy_, allocator, table_id, is_building);
}

// check whether the foreign key related table is executing specifing long-running ddl.
// And ddl should be refused if the foreign key related table is executing above ddl.
int ObDDLService::check_fk_related_table_ddl(
    const share::schema::ObTableSchema &data_table_schema,
    const share::ObDDLType &ddl_type)
{
  int ret = OB_SUCCESS;
  
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(share::ObDDLType::DDL_INVALID == ddl_type)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else {
    const ObIArray<ObForeignKeyInfo> &foreign_key_infos = data_table_schema.get_foreign_key_infos();
    const ObCheckExistedDDLMode check_mode = is_double_table_long_running_ddl(ddl_type) ?
        ObCheckExistedDDLMode::ALL_LONG_RUNNING_DDL : ObCheckExistedDDLMode::DOUBLE_TABLE_RUNNING_DDL;
    for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
      const uint64_t related_table_id = data_table_schema.get_table_id() == foreign_key_info.parent_table_id_
          ? foreign_key_info.child_table_id_
          : foreign_key_info.parent_table_id_;
      bool has_long_running_ddl = false;
      const ObSimpleTableSchemaV2 *related_schema = nullptr;
      if (foreign_key_info.is_parent_table_mock_
        || data_table_schema.get_table_id() == related_table_id) {
        // mock table and self reference foreign key table, no need to check.
      } else if (OB_FAIL(schema_guard.get_simple_table_schema( related_table_id, related_schema))) {
      } else if (OB_ISNULL(related_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!related_schema->check_can_do_ddl()) {
        ret = OB_OP_NOT_ALLOW;
        LOG_USER_ERROR(OB_OP_NOT_ALLOW, "execute ddl while foreign key related table is executing long running ddl");
      } else if (OB_FAIL(ObDDLTaskRecordOperator::check_has_long_running_ddl(sql_proxy_,
                                                                            related_table_id,
                                                                            check_mode,
                                                                            has_long_running_ddl))) {
      } else if (has_long_running_ddl) {
        ret = OB_OP_NOT_ALLOW;
        LOG_USER_ERROR(OB_OP_NOT_ALLOW, "execute ddl while there are some long running ddl on foreign key related table");
      }
    }
  }
  return ret;
}

int ObDDLService::do_offline_ddl_in_trans(obcall::ObAlterTableArg &alter_table_arg,
                                          const uint64_t data_format_version,
                                          obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  const ObDDLType ddl_type = res.ddl_type_;
  if (OB_UNLIKELY(DDL_INVALID == ddl_type || data_format_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObTableSchema new_table_schema;
    const ObTableSchema *orig_table_schema = NULL;

    if (OB_FAIL(get_and_check_table_schema(alter_table_arg,
                                           schema_guard,
                                           alter_table_schema,
                                           orig_table_schema))) {
    } else if (FAILEDx(new_table_schema.assign(*orig_table_schema))) {
    } else if (OB_FAIL(delete_unused_columns_and_redistribute_schema(*orig_table_schema,
        true/*need_redistribute_column_id, to redistribute columns id and index tables will be rebuilt with new column_id*/,
        new_table_schema))) {
    } else if (OB_FAIL(delete_domain_index_columns_and_redistribute_schema(*orig_table_schema, new_table_schema))) {
    } else {
      ObDDLSQLTransaction trans(schema_service_);
      ObDDLTaskRecord task_record;
      int64_t task_id = 0;
      int64_t refreshed_schema_version = 0;
      ObTableLockOwnerID owner_id;
      if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (OB_FAIL(ObDDLTask::fetch_new_task_id(*GCTX.sql_proxy_, task_id))) {
      } else if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                     task_id))) {
      } else if (OB_FAIL(ObDDLLock::lock_for_offline_ddl(*orig_table_schema,
                                                         nullptr,
                                                         owner_id,
                                                         trans))) {
      }
      if (OB_SUCC(ret)) {
        using namespace sql::command;
        const auto constraint = alter_table_arg.alter_constraint_type_;
        const OfflineAlterRequest request{
            alter_table_task_kind(ddl_type),
            alter_table_arg.is_alter_columns_,
            alter_table_arg.is_alter_options_
                && alter_table_schema.alter_option_bitset_.has_member(ObAlterTableArg::TABLE_NAME),
            alter_table_arg.ddl_task_type_ == ObDDLTaskType::DELETE_COLUMN_FROM_SCHEMA,
            alter_table_arg.is_alter_partitions_,
            constraint != ObAlterTableArg::CONSTRAINT_NO_OPERATION && constraint != ObAlterTableArg::DROP_CONSTRAINT,
            alter_table_arg.is_convert_to_character_,
            static_cast<size_t>(alter_table_arg.index_arg_list_.size())};
        OfflineAlterTransaction offline{*this, alter_table_arg, res, *orig_table_schema, new_table_schema,
            schema_guard, ddl_operator, trans, task_record, data_format_version, task_id};
        ret = execute_offline_alter(offline, request);
      }

      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR_RET(temp_ret, "trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      if (OB_SUCC(ret)) {
        DEBUG_SYNC(RENAME_TABLE_BEFORE_PUBLISH_SCHEMA);
        int tmp_ret = OB_SUCCESS;
        if (OB_FAIL(publish_schema())) {
        } else if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::get_and_check_table_schema(
    const obcall::ObAlterTableArg &alter_table_arg,
    ObSchemaGetterGuard &schema_guard,
    const AlterTableSchema &alter_table_schema,
    const ObTableSchema *&orig_table_schema,
    bool is_offline_ddl/*false*/)
{
  int ret = OB_SUCCESS;
  
  schema_guard.set_session_id(alter_table_arg.session_id_);
  const ObString &origin_database_name = alter_table_schema.get_origin_database_name();
  const ObString &origin_table_name = alter_table_schema.get_origin_table_name();
  bool is_alter_comment = false;
  if (origin_database_name.empty() || origin_table_name.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    bool is_index = false;
    bool is_db_in_recyclebin = false;
    if (OB_FAIL(schema_guard.get_table_schema(
                origin_database_name,
                origin_table_name,
                is_index,
                orig_table_schema))) {
    } else if (NULL == orig_table_schema) {
      ret = OB_TABLE_NOT_EXIST;
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(origin_database_name),
      helper.convert(origin_table_name));
    } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(orig_table_schema->get_database_id(),
                       is_db_in_recyclebin))) {
    } else if (!alter_table_arg.is_inner_ && is_db_in_recyclebin) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (!alter_table_arg.skip_sys_table_check_
      && OB_FAIL(check_enable_sys_table_ddl(*orig_table_schema, OB_DDL_ALTER_TABLE))) {
    } else if (!alter_table_arg.is_inner_
      && (orig_table_schema->is_in_recyclebin() || is_db_in_recyclebin)) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (OB_FAIL(alter_table_arg.is_alter_comment(is_alter_comment))) {
    } else if (!orig_table_schema->is_user_table()
               && !orig_table_schema->is_sys_table()
               && !(orig_table_schema->is_view_table() && is_alter_comment)
               && !orig_table_schema->is_tmp_table()) {
      ret = OB_ERR_WRONG_OBJECT;
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_WRONG_OBJECT,
      helper.convert(origin_database_name), helper.convert(origin_table_name), "BASE TABLE");
    // NOTE: if_offline_ddl is true only in the execution phase of offline ddl, skip check_can_do_ddl check
    } else if (!is_offline_ddl && !orig_table_schema->check_can_do_ddl()) {
      ret = OB_OP_NOT_ALLOW;
    }
  }
  return ret;
}

/*
 * FIXME:
 * Before minor merge sstable sparse format support, in order to relieve the dependence on gc_snapshot_timestamp,
 * first implement a temporary solution to avoid the operation of modifying columns in the process of
 * merging the standalone cluster.
 * >= 3.3, allow drop column when doing major freeze
 */
int ObDDLService::check_can_alter_column(
    const AlterTableSchema &alter_table_schema,
    const ObTableSchema &orig_table_schema)
{
  int ret = OB_SUCCESS;
  DEBUG_SYNC(BEFORE_ALTER_TABLE_COLUMN);
  if (THIS_WORKER.is_timeout_ts_valid()
      && THIS_WORKER.is_timeout()) {
    ret = OB_TIMEOUT;
  } else {
    ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
    ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
    AlterColumnSchema *alter_column_schema = NULL;
    bool need_drop_column = false;
    for(; OB_SUCC(ret) && !need_drop_column && it_begin != it_end; it_begin++) {
      if (OB_ISNULL(*it_begin)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin);
        if (OB_DDL_DROP_COLUMN == alter_column_schema->alter_type_) {
          need_drop_column = true;
          if (OB_FAIL(check_enable_sys_table_ddl(orig_table_schema, OB_DDL_DROP_COLUMN))) {
          }
        }

      }
    }
  }
  return ret;
}

// This code is used for table partition operations.
// 1. for table, parameter is_drop_truncate_and_alter_index parameter avoids the drop/truncate partition
// of table with global index and the index create in the same alter table statement
int ObDDLService::check_index_valid_for_alter_partition(
    const share::schema::ObTableSchema &orig_table_schema,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const bool is_drop_truncate_and_alter_index)
{
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      const ObTableSchema *index_table_schema = NULL;
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (index_table_schema->is_global_index_table()) {
        if (is_drop_truncate_and_alter_index) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "alter index and drop/truncate tables with global index");
        }
      }
    }
  }
  return ret;
}

static std::optional<sql::command::CatalogRemovalOperation> partition_removal_operation(
    ObAlterTableArg::AlterPartitionType operation)
{
  using Operation = sql::command::CatalogRemovalOperation;
  switch (operation) {
    case ObAlterTableArg::DROP_PARTITION: return Operation::Drop;
    case ObAlterTableArg::TRUNCATE_PARTITION: return Operation::Truncate;
    case ObAlterTableArg::DROP_SUB_PARTITION: return Operation::DropSubpartition;
    case ObAlterTableArg::TRUNCATE_SUB_PARTITION: return Operation::TruncateSubpartition;
    default: return std::nullopt;
  }
}

static int check_partition_removal(const ObTableSchema &original, const AlterTableSchema &requested,
                                  sql::command::CatalogRemovalOperation operation)
{
  using Status = sql::command::CatalogRemovalStatus;
  const auto &parent = original.get_part_option();
  const auto &child = original.get_sub_part_option();
  const sql::command::CatalogRemovalFacts facts{
      original.get_part_level() != PARTITION_LEVEL_ZERO,
      original.get_part_level() == PARTITION_LEVEL_TWO,
      parent.is_range_part() || parent.is_list_part(),
      child.is_range_part() || child.is_list_part(),
      static_cast<size_t>(original.get_foreign_key_infos().count()),
      requested.get_part_array() != nullptr,
      requested.get_part_option().get_part_num(),
      parent.get_part_num(),
  };
  const sql::command::PartitionRemovalCatalog catalog{original, requested};
  const auto result = sql::command::validate_catalog_partition_removal(operation, facts, catalog);
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case Status::Valid: return OB_SUCCESS;
    case Status::MissingRequest: return OB_ERR_UNEXPECTED;
    case Status::NotPartitioned: return OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED;
    case Status::RequiresRangeOrList: return OB_ERR_ONLY_ON_RANGE_LIST_PARTITION;
    case Status::ForeignKey:
      LOG_USER_ERROR(OB_ERR_ATLER_TABLE_ILLEGAL_FK);
      return OB_ERR_ATLER_TABLE_ILLEGAL_FK;
    case Status::LastPartition:
      LOG_USER_ERROR(OB_ERR_DROP_LAST_PARTITION);
      return OB_ERR_DROP_LAST_PARTITION;
    case Status::UnknownPartition:
      LOG_USER_ERROR(OB_ERR_DROP_PARTITION_NON_EXISTENT);
      return OB_ERR_DROP_PARTITION_NON_EXISTENT;
  }
  return OB_ERR_UNEXPECTED;
}

static int check_partition_append(const ObTableSchema &original, const AlterTableSchema &increment,
                                  bool subpartition)
{
  using Family = sql::command::CatalogAppendFamily;
  using Status = sql::command::CatalogAppendStatus;
  const bool range = subpartition ? original.is_range_subpart() : original.is_range_part();
  const bool list = subpartition ? original.is_list_subpart() : original.is_list_part();
  const sql::command::PartitionAppendCatalog catalog{original, increment};
  const sql::command::CatalogAppendFacts facts{
      original.get_part_level() != PARTITION_LEVEL_ZERO,
      original.get_part_level() == PARTITION_LEVEL_TWO,
      range ? Family::Range : list ? Family::List : Family::Unsupported,
      original.get_part_array() != nullptr,
      increment.get_part_array() != nullptr,
      original.get_first_part_num(),
      subpartition ? increment.get_partition_num() : increment.get_part_option().get_part_num(),
      original.get_all_part_num(),
      ObResolverUtils::get_mysql_max_partition_num(),
  };
  const auto result = sql::command::validate_catalog_partition_append(catalog, facts, subpartition);
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case Status::Valid: return OB_SUCCESS;
    case Status::InvalidLayout: return OB_ERR_UNEXPECTED;
    case Status::NotPartitioned: return OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED;
    case Status::RequiresRangeOrList: return OB_ERR_ONLY_ON_RANGE_LIST_PARTITION;
    case Status::Limit: return OB_TOO_MANY_PARTITIONS_ERROR;
    case Status::DuplicateParent:
      LOG_USER_ERROR(OB_ERR_SAME_NAME_PARTITION, static_cast<int32_t>(result.name.size()),
                     reinterpret_cast<const char *>(result.name.data()));
      return OB_ERR_SAME_NAME_PARTITION;
    case Status::DuplicateChild:
      LOG_USER_ERROR(OB_ERR_SAME_NAME_SUBPARTITION, static_cast<int32_t>(result.name.size()),
                     reinterpret_cast<const char *>(result.name.data()));
      return OB_ERR_SAME_NAME_SUBPARTITION;
    case Status::UnknownParent:
      LOG_USER_ERROR(OB_PARTITION_NOT_EXIST);
      return OB_PARTITION_NOT_EXIST;
    case Status::RangeOrder:
      if (!subpartition) {
        LOG_USER_ERROR(OB_ERR_ADD_PART_BOUN_NOT_INC);
      }
      return OB_ERR_ADD_PART_BOUN_NOT_INC;
  }
  return OB_ERR_UNEXPECTED;
}

// Check various conditions of partition management
int ObDDLService::check_alter_partitions(const ObTableSchema &orig_table_schema,
                                         obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  const obcall::ObAlterTableArg::AlterPartitionType alter_part_type = alter_table_arg.alter_part_type_;
  ObSchemaGetterGuard schema_guard;
  const auto removal = partition_removal_operation(alter_part_type);
  bool has_local_index = false;
  if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(orig_table_schema.check_has_index_local_storage(schema_guard, has_local_index))) {
  }

  if (OB_FAIL(ret)) {
  } else if (removal.has_value()) {
    ret = check_partition_removal(orig_table_schema, alter_table_arg.alter_table_schema_, *removal);
  } else if (obcall::ObAlterTableArg::RENAME_PARTITION == alter_part_type) {
    if (OB_FAIL(check_alter_rename_partitions_(orig_table_schema, alter_table_arg))) {
    }
  } else if (obcall::ObAlterTableArg::RENAME_SUB_PARTITION == alter_part_type) {
    if (OB_FAIL(check_alter_rename_subpartitions_(orig_table_schema, alter_table_arg))) {
    }
  } else if (obcall::ObAlterTableArg::ADD_PARTITION == alter_part_type) {
    ret = check_partition_append(orig_table_schema, alter_table_arg.alter_table_schema_, false);
  } else if (obcall::ObAlterTableArg::ADD_SUB_PARTITION == alter_part_type) {
    ret = check_partition_append(orig_table_schema, alter_table_arg.alter_table_schema_, true);
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(check_index_valid_for_alter_partition(orig_table_schema,
                                                      schema_guard,
                                                      removal.has_value() && alter_table_arg.index_arg_list_.size() != 0))) {
    }
  }
  return ret;
}

// rename partition
//1. is partition table
//2. ensure that origin partition name exist and new partition name not exist

int ObDDLService::check_alter_rename_partitions_(const share::schema::ObTableSchema &orig_table_schema,
                                                const obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  const ObPartitionLevel part_level = orig_table_schema.get_part_level();
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  const int64_t part_num = alter_table_schema.get_partition_num();
  ObPartition **part_array = alter_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  ObCheckPartitionMode check_partition_mode = CHECK_PARTITION_MODE_NORMAL;
  const ObPartition *part = nullptr;
  if (!orig_table_schema.is_user_table()) {
    ret = OB_NOT_SUPPORTED;
  } else if (PARTITION_LEVEL_ZERO == part_level) {
    ret = OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED;
    LOG_USER_ERROR(OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED);
  } else if (OB_ISNULL(part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(1 != part_num)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(inc_part = part_array[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObString &origin_partition_name = inc_part->get_part_name();
    const ObString &new_partition_name = alter_table_schema.get_new_part_name();
    if (OB_UNLIKELY(ObCharset::case_insensitive_equal(origin_partition_name, new_partition_name))) {
      ret = OB_ERR_RENAME_PARTITION_NAME_DUPLICATE;
      LOG_USER_ERROR(OB_ERR_RENAME_PARTITION_NAME_DUPLICATE, new_partition_name.length(), new_partition_name.ptr());
    } else if (OB_FAIL(orig_table_schema.check_partition_duplicate_with_name(new_partition_name))) {
      if (OB_DUPLICATE_OBJECT_NAME_EXIST == ret) {
        ret = OB_ERR_RENAME_PARTITION_NAME_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_RENAME_PARTITION_NAME_DUPLICATE, new_partition_name.length(), new_partition_name.ptr());
      } else {
      }
    } else if (OB_FAIL(orig_table_schema.get_partition_by_name(origin_partition_name, part))) {
    }
  }
  return ret;
}

// rename subpartition
//1. is subpartition table
//2. ensure that origin subpartition name exist and new subpartition name not exist

int ObDDLService::check_alter_rename_subpartitions_(const share::schema::ObTableSchema &orig_table_schema,
                                                    const obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  const ObPartitionLevel part_level = orig_table_schema.get_part_level();
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  const int64_t part_num = alter_table_schema.get_partition_num();
  ObPartition **part_array = alter_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  const ObPartition *part = nullptr;
  const ObSubPartition *subpart = nullptr;
  if (!orig_table_schema.is_user_table()) {
    ret = OB_NOT_SUPPORTED;
  } else if (PARTITION_LEVEL_ZERO == part_level) {
    ret = OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED;
    LOG_USER_ERROR(OB_ERR_PARTITION_MGMT_ON_NONPARTITIONED);
  } else if (PARTITION_LEVEL_ONE == part_level) {
    ret = OB_ERR_NOT_COMPOSITE_PARTITION;
    LOG_USER_ERROR(OB_ERR_NOT_COMPOSITE_PARTITION);
  } else if (OB_ISNULL(part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(1 != part_num)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(inc_part = part_array[0])) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObSubPartition **subpart_array = inc_part->get_subpart_array();
    ObSubPartition *inc_subpart = nullptr;
    const int64_t subpart_num = inc_part->get_subpartition_num();
    if (OB_ISNULL(subpart_array)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_UNLIKELY(1 != subpart_num)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(inc_subpart = subpart_array[0])) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const ObString &origin_partition_name = inc_subpart->get_part_name();
      const ObString &new_partition_name = alter_table_schema.get_new_part_name();
      if (OB_UNLIKELY(ObCharset::case_insensitive_equal(origin_partition_name, new_partition_name))) {
        ret = OB_ERR_RENAME_SUBPARTITION_NAME_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_RENAME_SUBPARTITION_NAME_DUPLICATE, new_partition_name.length(), new_partition_name.ptr());
      } else if (OB_FAIL(orig_table_schema.check_partition_duplicate_with_name(new_partition_name))) {
        if (OB_DUPLICATE_OBJECT_NAME_EXIST == ret) {
          ret = OB_ERR_RENAME_SUBPARTITION_NAME_DUPLICATE;
          LOG_USER_ERROR(OB_ERR_RENAME_SUBPARTITION_NAME_DUPLICATE, new_partition_name.length(), new_partition_name.ptr());
        } else {
        }
      } else if (OB_FAIL(orig_table_schema.get_subpartition_by_name(origin_partition_name, part, subpart))) {
      }
    }
  }
  return ret;
}

int ObDDLService::alter_table(obcall::ObAlterTableArg &alter_table_arg,
                              obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  int64_t start_usec = 0;
  int64_t end_usec = 0;
  int64_t cost_usec = 0;
  start_usec = ObTimeUtility::current_time();
  bool is_alter_comment = false;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  int64_t &task_id = res.task_id_;
  ObDDLType &ddl_type = res.ddl_type_;
  bool &ddl_need_retry_at_executor = res.ddl_need_retry_at_executor_;
  ddl_type = DDL_INVALID;

  if (OB_FAIL(check_inner_stat())) {
  }

  ObSimpleTableSchemaV2 orig_table;
  if (OB_SUCC(ret)) {
    AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
    ObSchemaGetterGuard schema_guard;
    schema_guard.set_session_id(alter_table_arg.session_id_);
    const ObTableSchema *orig_table_schema =  NULL;
    is_alter_comment = alter_table_schema.alter_option_bitset_.has_member(obcall::ObAlterTableArg::COMMENT);
    ObTZMapWrap tz_map_wrap;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(OTTZ_MGR.get_timezone_map(tz_map_wrap))) {
    } else if (FALSE_IT(alter_table_arg.set_tz_info_map(tz_map_wrap.get_tz_map()))) {
    } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(check_based_schema_objects(schema_guard, alter_table_arg))) {
    } else {
      const ObString &origin_database_name = alter_table_schema.get_origin_database_name();
      const ObString &origin_table_name = alter_table_schema.get_origin_table_name();
      if (origin_database_name.empty() || origin_table_name.empty()) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        if (OB_FAIL(schema_guard.get_table_schema(
                                                  origin_database_name,
                                                  origin_table_name,
                                                  false,
                                                  orig_table_schema))) {
        } else if (NULL == orig_table_schema) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(orig_table.assign(*orig_table_schema))) {
        }
      }
    }
    // check schema
    if (OB_SUCC(ret)
        && alter_table_arg.is_alter_partitions_
        && obcall::ObAlterTableArg::REPARTITION_TABLE != alter_table_arg.alter_part_type_) {
      if (OB_ISNULL(orig_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        if (obcall::ObAlterTableArg::DROP_PARTITION != alter_table_arg.alter_part_type_) {
          if (alter_table_arg.alter_table_schema_.is_range_part()
              || alter_table_arg.alter_table_schema_.is_list_part()) {
            if (OB_FAIL(fill_part_name(*orig_table_schema, alter_table_arg.alter_table_schema_))) {
            }
          }
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(check_alter_partitions(*orig_table_schema, alter_table_arg))) {
        }
      }
    }

    //do alter table in transaction
    if (OB_SUCC(ret)) {
      const uint64_t data_format_version = DATA_CURRENT_VERSION;
      if (OB_FAIL(check_is_offline_ddl(alter_table_arg, ddl_type, ddl_need_retry_at_executor))) {
      } else {
        // offline ddl cannot appear at the same time with other ddl types
        if (is_long_running_ddl(ddl_type)) {
          if (OB_FAIL(do_offline_ddl_in_trans(alter_table_arg, data_format_version, res))) {
          }
        } else {
          if (OB_FAIL(alter_table_in_trans(alter_table_arg, res, data_format_version))) {
          }
        }
      }
      end_usec = ObTimeUtility::current_time();
      cost_usec = end_usec - start_usec;
      start_usec = end_usec;
      LOG_INFO("alter_table_in_trans cost: ", KR(ret), K(cost_usec), K(ddl_type), "ddl_stmt", alter_table_arg.ddl_stmt_str_,
        K(alter_table_arg));
    }
  }

  // just for debug
  if (OB_SUCC(ret)) {
    int tmp_ret = OB_SUCCESS;
    const uint64_t table_id = (OB_INVALID_ID == orig_table.get_table_id()) ?
        alter_table_arg.alter_table_schema_.get_table_id() :
        orig_table.get_table_id();
    const ObTableSchema *new_table_schema = NULL;
    HEAP_VAR(ObSchemaGetterGuard, new_schema_guard) {
      if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(new_schema_guard))) {
      } else if (OB_FAIL(new_schema_guard.get_table_schema( table_id, new_table_schema))) {
      } else if (NULL == new_table_schema) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
		// check const_column_iterator and ObColumnIterByPrevNextID
    if (OB_SUCC(ret)) {
      // unused_columns + prev_next_iter_columns = columns_arry_in_schema.
      ObArray<uint64_t> unused_column_ids; // caused by drop column online.
      const int64_t column_cnt_in_column_arr = new_table_schema->get_column_count();
      int64_t column_cnt_in_prev_next_iter = 0;
      const ObColumnSchemaV2 *col = nullptr;
      ObColumnIterByPrevNextID iter(*new_table_schema);
      while (OB_SUCC(ret) && OB_SUCC(iter.next(col))) {
        column_cnt_in_prev_next_iter++;
      }
      if (ret != OB_ITER_END) {
      } else if (OB_FAIL(new_table_schema->get_unused_column_ids(unused_column_ids))) {
      } else if (OB_UNLIKELY(column_cnt_in_column_arr != column_cnt_in_prev_next_iter + unused_column_ids.count())) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  return ret;
}

int ObDDLService::rename_table(const obcall::ObRenameTableArg &rename_table_arg)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObSchemaGetterGuard schema_guard;
    
    ObTableLockOwnerID owner_id;
    int64_t timeout_us = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else {
      ObSchemaService *schema_service = schema_service_->get_schema_service();
      if (OB_ISNULL(schema_service)) {
        ret = OB_ERR_UNEXPECTED;
      }
      ObDDLSQLTransaction trans(schema_service_);
      int64_t refreshed_schema_version = 0;
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else {
        //todo use array to replace hashmap and hashset @hualong
        //record table already be renamed in the schema mgr
        common::hash::ObHashSet<ObTableItem> delete_table_set;
        //record new table name set
        //table_item -> table_id
        common::hash::ObHashMap<ObTableItem, uint64_t> new_table_map;
        ObArray<std::pair<uint64_t, share::schema::ObObjectType>> all_dep_objs;
        ObSEArray<ObRenameTableItem, 4> full_rename_items;
        ObArenaAllocator allocator(ObModIds::OB_SCHEMA);

        for (int64_t i = 0; OB_SUCC(ret) && i < rename_table_arg.rename_table_items_.size(); ++i) {
          const ObRenameTableItem &rename_item = rename_table_arg.rename_table_items_.at(i);
          const ObTableSchema *table_schema = nullptr;
          if (OB_FAIL(schema_guard.get_table_schema( rename_item.origin_db_name_,
                                                    rename_item.origin_table_name_, false,
                                                    table_schema))) {
          } else if (nullptr == table_schema) {
            // skip
          } else if (OB_FAIL(validate_rename_table_args(table_schema))) {
          } else if (OB_FAIL(ObDependencyInfo::collect_all_dep_objs(
                         table_schema->get_table_id(), trans, all_dep_objs))) {
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(full_rename_items.push_back(rename_item))) {
          }
        }
        const int64_t rename_items_count = full_rename_items.count();
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(delete_table_set.create(rename_items_count))) {
        } else if (OB_FAIL(new_table_map.create(rename_items_count, ObModIds::OB_HASH_BUCKET_RENAME_TABLE_MAP))) {
        }
        for (int32_t i = 0; OB_SUCC(ret) && i < full_rename_items.count(); ++i) {
          const ObRenameTableItem &rename_item = full_rename_items.at(i);
          bool in_new_table_set = false;  //table has be rename before
          if (!rename_item.is_valid()) {
            ret = OB_INVALID_ARGUMENT;
          } else {
            //check table duplicate
            ObTableItem to_table_item;
            to_table_item.table_name_ = rename_item.new_table_name_;
            to_table_item.database_name_ = rename_item.new_db_name_;
            uint64_t table_id = OB_INVALID_ID;
            const ObDatabaseSchema *database_schema = NULL;
            if (OB_FAIL(schema_guard.get_runtime_name_case_mode(to_table_item.mode_))) {
            } else if (OB_FAIL(schema_guard.get_database_schema(
                                                                to_table_item.database_name_,
                                                                database_schema))) {
            } else if(OB_ISNULL(database_schema)) {
              ret = OB_ERR_BAD_DATABASE;
              LOG_USER_ERROR(OB_ERR_BAD_DATABASE, rename_item.new_db_name_.length(), rename_item.new_db_name_.ptr());
            } else  {
              const ObTableSchema *to_table_schema = NULL;
              if (ObString(OB_RECYCLEBIN_SCHEMA_NAME) == to_table_item.database_name_
                  || ObString(OB_PUBLIC_SCHEMA_NAME) == to_table_item.database_name_) {
                ret = OB_OP_NOT_ALLOW;
                LOG_WARN("rename table to __recyclebin database is not allowd", K(to_table_item));
              }
              // check similar to rename table t1 to t3, t2 to t3 in mysql mode
              if (OB_FAIL(ret)) {
              } else if (OB_SUCCESS == new_table_map.get_refactored(to_table_item, table_id)) {
                //already had t1,t2
                //rename table t1 to t3, t2 to t3(t3 exist!)
                ret = OB_ERR_TABLE_EXIST;
                LOG_USER_ERROR(OB_ERR_TABLE_EXIST, to_table_item.table_name_.length(),
                    to_table_item.table_name_.ptr());
              } else if (OB_FAIL(schema_guard.get_table_schema(
                                                               to_table_item.database_name_,
                                                               to_table_item.table_name_,
                                                               false,
                                                               to_table_schema))) {
              } else if (NULL != to_table_schema) {
                int hash_ret = OB_SUCCESS;
                hash_ret = delete_table_set.exist_refactored(to_table_item);
                if (OB_HASH_EXIST != hash_ret && OB_HASH_NOT_EXIST != hash_ret) {
                  ret = hash_ret;
                } else if (OB_HASH_NOT_EXIST == hash_ret) {
                  //already had t1,t2
                  //rename table t2 to t1 (t1 exist!)
                  ret = OB_ERR_TABLE_EXIST;
                  LOG_USER_ERROR(OB_ERR_TABLE_EXIST, to_table_item.table_name_.length(),
                      to_table_item.table_name_.ptr());
                } else if (OB_HASH_EXIST == hash_ret) {
                  //already had t1,t2
                  //rename table t1 to t3, t2 to t1(success!)
                  //[delete(t1), new(t3)] -> [delete(t1, t2), new(t3, t1)]
                  LOG_INFO("rename to new table name", K(rename_item));
                }
              }
            }
            const ObTableSchema *from_table_schema = NULL;
            ObTableItem from_table_item;
            from_table_item.table_name_ = rename_item.origin_table_name_;
            from_table_item.database_name_ = rename_item.origin_db_name_;
            if (OB_SUCC(ret) && OB_FAIL(schema_guard.get_runtime_name_case_mode(from_table_item.mode_))) {
            }
            if (OB_SUCC(ret)) {
              table_id = OB_INVALID_ID;
              if (OB_SUCCESS != new_table_map.get_refactored(from_table_item, table_id)) {
                if (OB_FAIL(schema_guard.get_table_schema(
                                                          from_table_item.database_name_,
                                                          from_table_item.table_name_,
                                                          false,
                                                          from_table_schema))) {
                } else if (NULL != from_table_schema) {
                  bool is_db_in_recyclebin = false;
                  if (from_table_schema->is_in_recyclebin()) {
                    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
                  } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(from_table_schema->get_database_id(),
                                                                               is_db_in_recyclebin))) {
                  } else if (is_db_in_recyclebin) {
                    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
                  } else if (OB_HASH_EXIST == delete_table_set.exist_refactored(from_table_item)) {
                    //already had t1,t2
                    //rename table t1 to table1, t1 to t3 (t1 not exist)
                    ret = OB_FILE_NOT_EXIST;
                  } else if (OB_FAIL(check_enable_sys_table_ddl(*from_table_schema, OB_DDL_TABLE_RENAME))) {
                  } else {
                    in_new_table_set = false; //has not been rename before
                    LOG_WARN("orgin table exist! can do rename", K(rename_item), K(in_new_table_set));
                  }
                } else {
                  //already had t1,t2
                  //rename table t3 to table3 (t3 not exist)
                  ret = OB_FILE_NOT_EXIST;
                }
              } else {
                //rename table t1 to t2, t2 to t3
                //[new(t2), delete(t1)] -> [new(t3), delete(t1)]
                in_new_table_set = true;
                LOG_INFO("origin table exist in new table set", K(rename_item), K(in_new_table_set));
                if (OB_INVALID_ID == table_id) {
                  ret = OB_ERR_UNEXPECTED;
                } else if (OB_FAIL(schema_guard.get_table_schema( table_id, from_table_schema))) {
                } else if (OB_ISNULL(from_table_schema)) {
                  ret = OB_ERR_UNEXPECTED;
                }
              }
            }
            if (OB_SUCC(ret)
                && OB_FAIL(check_cst_name_dup_for_rename_table_mysql(schema_guard, from_table_schema, database_schema->get_database_id()))) {
            }
            if (OB_SUCC(ret)) {
              ObSqlString sql;
              if (OB_FAIL(sql.append_fmt("RENAME TABLE `%.*s`.`%.*s` TO `%.*s`.`%.*s`",
                          rename_item.origin_db_name_.length(),
                          rename_item.origin_db_name_.ptr(),
                          rename_item.origin_table_name_.length(),
                          rename_item.origin_table_name_.ptr(),
                          rename_item.new_db_name_.length(),
                          rename_item.new_db_name_.ptr(),
                          rename_item.new_table_name_.length(),
                          rename_item.new_table_name_.ptr()))) {
              }
              bool need_reset_object_status = false;
              if (OB_SUCC(ret) && OB_NOT_NULL(from_table_schema)) {
                for (int64_t i = 0; i < all_dep_objs.count(); ++i) {
                  if (from_table_schema->get_table_id() == all_dep_objs.at(i).first) {
                    need_reset_object_status = true;
                    // reset to invalid id and dependencyinfo will not touch
                    all_dep_objs.at(i).first = OB_INVALID_ID;
                    // do not break to avoid duplicate obj in all_dep_objs
                  }
                }
              }

              bool need_table_lock_and_defense = false; // need table lock and rw defense
              if (OB_FAIL(ret) || nullptr == from_table_schema) {
                 // OB_FAIL(ret) : error occur
                 // OB_SUCC(ret) but nullptr == from_table_schema: rename A to B without a table schema
              } else if (OB_FALSE_IT(need_table_lock_and_defense = from_table_schema->is_user_table())) {
              } else if (need_table_lock_and_defense
                         && OB_FAIL(get_lock_argument_for_rename_(rename_table_arg.lock_session_id_,
                                                                  rename_table_arg.lock_session_create_ts_,
                                                                  rename_table_arg.lock_priority_,
                                                                  timeout_us,
                                                                  owner_id))) {
              } else if (need_table_lock_and_defense &&
                         OB_FAIL(lock_table(trans,
                                            *from_table_schema,
                                            owner_id,
                                            rename_table_arg.lock_priority_,
                                            timeout_us))) {
              }

              if (OB_SUCC(ret)) {
                ObString rename_sql = sql.string();
                ObSArray<std::pair<uint64_t, int64_t>> idx_schema_versions;
                int64_t new_table_schema_version = 0;
                if (database_schema->is_in_recyclebin()) {
                  ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
                } else if (OB_FAIL(ddl_operator.rename_table(*from_table_schema,
                                                             to_table_item.table_name_,
                                                             database_schema->get_database_id(),
                                                             need_reset_object_status,
                                                             trans,
                                                             &rename_sql,
                                                             new_table_schema_version,
                                                             idx_schema_versions))) {
                } else if (need_table_lock_and_defense &&
                           !in_new_table_set && // to avoid defense twice on the same table
                           OB_FAIL(build_rw_defense_for_table_(
                              *from_table_schema,
                              new_table_schema_version,
                              idx_schema_versions,
                              trans))) {
                } else if (OB_FAIL(ObPLDDLService::rebuild_trigger_on_rename(schema_guard,
                                                                             from_table_schema->get_trigger_list(),
                                                                             database_schema->get_database_name_str(),
                                                                             to_table_item.table_name_,
                                                                             ddl_operator, trans))) {
                } else {
                  table_id = from_table_schema->get_table_id();
                  if (OB_FAIL(new_table_map.set_refactored(to_table_item, table_id))) {
                  } else {
                    if (!in_new_table_set) {
                      if (OB_FAIL(delete_table_set.set_refactored(from_table_item))) {
                      }
                    } else {
                      //rename table t1 to t3, t3 to t4, t2 to t3;
                      //should drop t3, when execute t3 to t4
                      if (OB_FAIL(new_table_map.erase_refactored(from_table_item))) {
                      }
                    }
                  }
                }
              }
            }
          }
        } // end for
        if (OB_SUCC(ret)) {
          if (OB_FAIL(ObDependencyDDLHelper::modify_all_obj_status(all_dep_objs, trans, ddl_operator,
                                                              *schema_service_))) {
          }
        }
        if (OB_SUCC(ret)) {
          ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
          for (int64_t i = 0; OB_SUCC(ret) && i < full_rename_items.count(); ++i) {
            const ObRenameTableItem &rename_item = full_rename_items.at(i);
            uint64_t from_table_id = OB_INVALID_ID;
            const ObDatabaseSchema *to_database_schema = NULL;
            ObTableItem to_table_item;
            to_table_item.database_name_ = rename_item.new_db_name_;
            to_table_item.table_name_ = rename_item.new_table_name_;
            if (OB_FAIL(schema_guard.get_runtime_name_case_mode(to_table_item.mode_))) {
            } else if (OB_FAIL(new_table_map.get_refactored(to_table_item, from_table_id))) {
              if (OB_HASH_NOT_EXIST == ret) {
                ret = OB_SUCCESS; // continue
              } else {
              }
            } else if (OB_FAIL(schema_guard.get_database_schema( to_table_item.database_name_, to_database_schema))) {
            } else if (OB_ISNULL(to_database_schema)) {
              ret = OB_ERR_UNEXPECTED;
              SQL_RESV_LOG(WARN, "to_database_schema is null", K(ret), K(rename_item));
            } else {
              const ObMockFKParentTableSchema *ori_mock_parent_table_schema_ptr = NULL;
              if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_name(to_database_schema->get_database_id(),
                  to_table_item.table_name_, ori_mock_parent_table_schema_ptr))) {
              } else if (OB_NOT_NULL(ori_mock_parent_table_schema_ptr)) { // will replace mock_parent_table with this new table
                const ObTableSchema *from_table_schema = NULL;
                if (OB_FAIL(schema_guard.get_table_schema( from_table_id, from_table_schema))) {
                } else if (OB_ISNULL(from_table_schema)) {
                  ret = OB_ERR_UNEXPECTED;
                } else {
                  ObArray<ObAuxTableMetaInfo> simple_index_infos;
                  ObArray<const share::schema::ObTableSchema*> unique_index_schemas;
                  if (OB_FAIL(from_table_schema->get_simple_index_infos(simple_index_infos))) {
                  } else {
                    const ObTableSchema *index_schema = NULL;
                    for (int64_t j = 0; OB_SUCC(ret) && j < simple_index_infos.count(); ++j) {
                      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(j).table_id_, index_schema))) {
                      } else if (OB_ISNULL(index_schema)) {
                        ret = OB_ERR_UNEXPECTED;
                      } else if (index_schema->is_unique_index() && OB_FAIL(unique_index_schemas.push_back(index_schema))) {
                      }
                    }
                    if (OB_SUCC(ret)) {
                      ObMockFKParentTableSchema mock_fk_parent_table_schema;
                      if (OB_FAIL(gen_mock_fk_parent_table_for_replacing_mock_fk_parent_table(
                          schema_guard, ori_mock_parent_table_schema_ptr->get_mock_fk_parent_table_id(),
                          *from_table_schema, unique_index_schemas, mock_fk_parent_table_schema))) {
                      } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(mock_fk_parent_table_schema))) {
                      }
                    }
                  }
                }
              }
            }
          } // end for
          if (FAILEDx(ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array))) {
          }
        }
      } // trans.start
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      //refresh table schema
      if (OB_SUCC(ret)) {
        DEBUG_SYNC(RENAME_TABLE_BEFORE_PUBLISH_SCHEMA);
        if (OB_FAIL(publish_schema())) {
        }
      }
    } // get_schema_guard
  } // ddl_operator
  return ret;
}

int ObDDLService::validate_rename_table_args(const ObTableSchema *table_schema)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(OB_ISNULL(table_schema))) {
    ret = OB_ERR_UNEXPECTED;
  }

  return ret;
}

int ObDDLService::build_single_table_rw_defensive_(const ObArray<ObTabletID> &tablet_ids,
    const int64_t schema_version,
    ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(tablet_ids.empty() || schema_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const int64_t abs_timeout_us = THIS_WORKER.is_timeout_ts_valid() ? THIS_WORKER.get_timeout_ts()
                                                                     : ObTimeUtility::current_time() + config::rpc_timeout();
    if (OB_FAIL(ObTabletBindingMdsHelper::modify_tablet_binding_for_rw_defensive(tablet_ids, schema_version, abs_timeout_us, trans))) {
    }
  }
  return ret;
}

/*
 * Emphasize: Build read and write defense by new_schema_version through registing mds.
 * This function is design for building rw defense during renaming table,
 * table_schema may be an origin_table_schema, please be careful when using this interface.
*/
int ObDDLService::build_rw_defense_for_table_(
      const ObTableSchema &table_schema,
      const int64_t new_data_table_schema_version,
      const ObIArray<std::pair<uint64_t, int64_t>> &aux_schema_versions, // pair: table_id, schema_version
      ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;

  if (!table_schema.is_valid() ||
      OB_INVALID_SCHEMA_VERSION == new_data_table_schema_version) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; i < aux_schema_versions.count(); ++i) {
      if (OB_INVALID_ID == aux_schema_versions.at(i).first ||
          OB_INVALID_SCHEMA_VERSION == aux_schema_versions.at(i).second) {
        ret = OB_INVALID_ARGUMENT;
      }
    }
  }

  ObSchemaGetterGuard schema_guard;
  ObArray<ObTabletID> tablet_ids;
  
  ObSchemaService *schema_service = nullptr;

  if (OB_FAIL(ret)) {
    // error occur
  } else if (!table_schema.is_user_table()) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(table_schema.get_tablet_ids(tablet_ids))) {
  } else if (OB_FAIL(build_single_table_rw_defensive_(tablet_ids, new_data_table_schema_version, trans))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < aux_schema_versions.count(); ++i) {
      tablet_ids.reuse();
      const ObTableSchema *aux_table_schema = NULL;
      const uint64_t table_id = aux_schema_versions.at(i).first;
      const int64_t schema_version = aux_schema_versions.at(i).second;
      if (OB_FAIL(schema_guard.get_table_schema( table_id, aux_table_schema))) {
      } else if (OB_ISNULL(aux_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(aux_table_schema->get_tablet_ids(tablet_ids))) {
      } else if (OB_FAIL(build_single_table_rw_defensive_(tablet_ids, schema_version, trans))) {
      }
    }
  }
  return ret;
}

int ObDDLService::truncate_table_in_trans(const obcall::ObTruncateTableArg &arg,
                                          const ObTableSchema &orig_table_schema,
                                          ObIArray<ObTableSchema> &table_schemas,
                                          const ObIArray<ObRecycleObject> &index_recycle_objs,
                                          ObSchemaGetterGuard &schema_guard,
                                          ObMySQLTransaction &trans,
                                          const ObString *ddl_stmt_str,
                                          const ObString &database_name)
{
  int ret = OB_SUCCESS;
  const uint64_t data_format_version = DATA_CURRENT_VERSION;
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObSchemaService *schema_service = schema_service_->get_schema_service();
    ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);
    ObArray<ObObjPriv> orig_obj_privs_ora;
    if (table_schemas.count() < 1) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_UNEXPECTED;
    }
    // Save object privileges on the table for later restore.
    if (OB_SUCC(ret) && OB_FAIL(get_obj_privs_ora(
                                                  orig_table_schema.get_table_id(),
                                                  static_cast<uint64_t>(ObObjectType::TABLE),
                                                  schema_guard,
                                                  orig_obj_privs_ora))) {
    }
    if (OB_SUCC(ret) && OB_FAIL(drop_aux_table_in_truncate(
        orig_table_schema, schema_guard, trans, ddl_operator,
        USER_INDEX))) {
    } else if (OB_FAIL(drop_aux_table_in_truncate(
        orig_table_schema, schema_guard, trans, ddl_operator,
        AUX_LOB_META))) {
    } else if (OB_FAIL(drop_aux_table_in_truncate(
        orig_table_schema, schema_guard, trans, ddl_operator,
        AUX_LOB_PIECE))) {
    } else {
      if (OB_FAIL(ObPLDDLService::drop_trigger_in_drop_table(trans,
                                                             ddl_operator,
                                                             schema_guard,
                                                             orig_table_schema,
                                                             false /* to_recyclebin */))) {
      } else if (OB_FAIL(ddl_operator.drop_table(orig_table_schema, trans, ddl_stmt_str,
                                                 true /* is_truncate_table */))) {
      }

      bool is_truncate_table = false;
      int recycle_cnt = 0;
      for (int64_t i = 0; i < table_schemas.count() && OB_SUCC(ret); i++) {
        if (0 == i) {
          is_truncate_table = true; //record create table with opertion type TRUNCATE_TABLE_CREATE
        } else {
          is_truncate_table = false;
        }
        ObTableSchema &tmp_schema = table_schemas.at(i);
        bool is_table_in_recyclebin = false;
        if (tmp_schema.is_in_recyclebin()) {
          is_table_in_recyclebin = true;
          if (!tmp_schema.is_index_table()) {
            ret = OB_ERR_UNEXPECTED;
            continue;
          }
          if (recycle_cnt >= index_recycle_objs.count()) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            const ObRecycleObject &recycle_obj = index_recycle_objs.at(recycle_cnt);
            if (OB_FAIL(reconstruct_table_schema_from_recyclebin(tmp_schema, recycle_obj, schema_guard))) {
            }
          }
          if (OB_SUCC(ret)) {
            recycle_cnt++;
            ObString new_index_name;
            ObString new_index_table_name;
            if (OB_FAIL(ObTableSchema::get_index_name(allocator,
                    orig_table_schema.get_table_id(),
                    tmp_schema.get_table_name_str(),
                    new_index_name))) {
              continue;
            } else if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                    tmp_schema.get_data_table_id(),
                    new_index_name,
                    new_index_table_name))) {
              LOG_WARN("failed to build new index table name!", K(tmp_schema.get_data_table_id()));
              continue;
            } else {
              tmp_schema.set_table_name(new_index_table_name);
            }
            const int VISIBLE = 0;
            const uint64_t DROPINDEX = 0;
            const uint64_t INVISIBLEBEFORE = 0;
            tmp_schema.set_drop_index(DROPINDEX);
            if (!tmp_schema.is_invisible_before()) {
              tmp_schema.set_index_visibility(VISIBLE);
            }
            tmp_schema.set_invisible_before(INVISIBLEBEFORE);
          }
        }
        if (OB_SUCC(ret) && (0 == i)) {
          // truncate table need update child table foreign key ID and foreign_key_id
          ObIArray<ObForeignKeyInfo> &foreign_key_infos = tmp_schema.get_foreign_key_infos();
          for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
            ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
            foreign_key_info.foreign_key_id_ = OB_INVALID_ID;
            if (OB_FAIL(schema_service->fetch_new_constraint_id(foreign_key_info.foreign_key_id_))) {
            } else if (orig_table_schema.get_table_id() == foreign_key_info.child_table_id_) {
              if (foreign_key_info.child_table_id_ == foreign_key_info.parent_table_id_) {
                // When it depends on itself, the parent table ID also needs to be updated
                foreign_key_info.parent_table_id_ = tmp_schema.get_table_id();
              }
              foreign_key_info.child_table_id_ = tmp_schema.get_table_id();
            } else if (orig_table_schema.get_table_id() == foreign_key_info.parent_table_id_) {
              foreign_key_info.parent_table_id_ = tmp_schema.get_table_id();
            } else {
              ret = OB_ERR_UNEXPECTED;
            }
          }
        }
        if (OB_SUCC(ret)) {
          if (!is_table_in_recyclebin) {
            if (OB_FAIL(ddl_operator.create_table(
                               tmp_schema,
                               trans,
                               0 == i ? ddl_stmt_str : NULL,
                               true, /*need_sync_schema_version*/
                               is_truncate_table))) {
            }
          } else {
            if (OB_FAIL(ddl_operator.create_index_in_recyclebin(
                        tmp_schema,
                        schema_guard,
                        trans,
                        NULL))) {
            }
          }
        }
        // If table truncate is child table which has mock parent tables, will update the schema version of mock parent tables
        if (OB_SUCC(ret) && tmp_schema.get_foreign_key_real_count() > 0) {
          const ObIArray<ObForeignKeyInfo> &foreign_key_infos = tmp_schema.get_foreign_key_infos();
          ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
          for (int64_t j = 0; OB_SUCC(ret) && j < foreign_key_infos.count(); ++j) {
            const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(j);
            if (foreign_key_info.is_parent_table_mock_) {
              const ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL;
              if (OB_FAIL(schema_guard.get_mock_fk_parent_table_schema_with_id(foreign_key_info.parent_table_id_, mock_fk_parent_table_ptr))) {
              } else if (OB_ISNULL(mock_fk_parent_table_ptr)) {
                ret = OB_ERR_UNEXPECTED;
              } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(*mock_fk_parent_table_ptr))) {
              }
            }
          }
          if (OB_SUCC(ret) && !mock_fk_parent_table_schema_array.empty()) {
            if (!mock_fk_parent_table_schema_array.empty()) {
              for (int64_t k = 0; k < mock_fk_parent_table_schema_array.count(); ++k) {
                mock_fk_parent_table_schema_array.at(k).set_operation_type(MOCK_FK_PARENT_TABLE_OP_UPDATE_SCHEMA_VERSION);
              }
              if (OB_FAIL(ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array))) {
              }
            }
          }
        }
        if (OB_SUCC(ret) && (0 == i)) {
          // truncate table needs to rebuild the obj privs for the newly created table
          if (OB_FAIL(restore_obj_privs_for_table(tmp_schema.get_table_id(),
                                                  database_name,
                                                  tmp_schema.get_table_name_str(),
                                                  ddl_operator,
                                                  trans,
                                                  orig_obj_privs_ora))) {
            LOG_WARN("restore_obj_privs_for_table failed", KR(ret),
                     K(tmp_schema.get_table_id()),
                     K(database_name),
                     K(tmp_schema.get_table_name_str()));
          }
        }
      }

      SCN frozen_scn;
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
      } else {
        ObTableCreator table_creator(frozen_scn,
                                     trans);
        const ObTableSchema &data_table_schema = table_schemas.at(0);

        if (OB_FAIL(table_creator.init(false/*need_check_tablet_cnt*/))) {
        }

        ObArray<const ObTableSchema*> schemas;
        ObArray<bool> need_create_empty_majors;
        int64_t last_schema_version = OB_INVALID_VERSION;
        for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
          const share::schema::ObTableSchema &this_table = table_schemas.at(i);
          const int64_t table_id = this_table.get_table_id();
          if (!this_table.has_tablet()) {
          } else if (!this_table.is_global_index_table()) {
            if (OB_FAIL(schemas.push_back(&this_table))
              || OB_FAIL(need_create_empty_majors.push_back(true))) {
            }
          } else {
            if (OB_FAIL(table_creator.add_create_tablets_of_table_arg(
                this_table,
                data_format_version,
                true /*need_create_empty_major_sstable*/))) {
            }
          }
          if (OB_SUCC(ret)) {
            if (OB_INVALID_VERSION == last_schema_version
              && OB_FAIL(get_last_schema_version(last_schema_version))) {
            } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(
                trans, table_id, last_schema_version))) {
            }
          }
        }
        if (OB_FAIL(ret)) {
        }
        // virtual table and view skip
        else if (schemas.count() <= 0) {
        } else if (OB_FAIL(table_creator.add_create_tablets_of_tables_arg(
                schemas,
                data_format_version,
                need_create_empty_majors/*need_create_empty_major_sstable*/))) {
        } else if (OB_FAIL(table_creator.execute())) {
        }
      }
    }
    // Create the trigger after creating the table,table_schemas.at(0) is new table schema
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObPLDDLService::create_trigger_for_truncate_table(schema_guard,
                                                                    orig_table_schema.get_trigger_list(),
                                                                    table_schemas.at(0),
                                                                    ddl_operator,
                                                                    trans))) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (arg.task_id_ > 0 && OB_FAIL(ObDDLRetryTask::update_task_status_wait_child_task_finish(trans, arg.task_id_))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  return ret;
}

int ObDDLService::restore_obj_privs_for_table(const uint64_t new_table_id,
                                              const ObString &database_name,
                                              const ObString &table_name,
                                              ObDDLOperator &ddl_operator,
                                              ObMySQLTransaction &trans,
                                              ObIArray<ObObjPriv> &orig_obj_privs_ora) {
  int ret = OB_SUCCESS;
  for (int i = 0; OB_SUCC(ret) && i < orig_obj_privs_ora.count(); ++i) {
    ObObjPriv &obj_priv = orig_obj_privs_ora.at(i);
    ObRawObjPrivArray raw_priv_array_option; // privs with grant option
    ObRawObjPrivArray raw_priv_array_no_option; // privs without grant option
    if (OB_FAIL(ObPrivPacker::raw_option_obj_priv_from_pack(
                            obj_priv.get_obj_privs(),
                            raw_priv_array_option))) {
    } else if (OB_FAIL(ObPrivPacker::raw_no_option_obj_priv_from_pack(
                            obj_priv.get_obj_privs(),
                            raw_priv_array_no_option))) {
    } else {
      ObTablePrivSortKey table_key(obj_priv.get_grantee_id(),
                                   database_name,
                                   table_name);
      obj_priv.set_obj_id(new_table_id); // truncate can change table_id
      ObObjPrivSortKey obj_priv_key = obj_priv.get_sort_key();
      // Restore obj privs without grant option
      if (OB_FAIL(ddl_operator.grant_table(
          table_key,
          0, // priv_set is null
          NULL,
          trans,
          raw_priv_array_no_option, // add new priv
          NO_OPTION,
          obj_priv_key))) {
      } else if (OB_FAIL(ddl_operator.grant_table( // Restore obj priv with grant option
          table_key,
          0, // priv_set is null
          NULL,
          trans,
          raw_priv_array_option, // add new priv
          GRANT_OPTION,
          obj_priv_key))) {
      } else {
        LOG_INFO("succ to add priv for truncate table", K(ret), K(table_key));
      }
    }
  }
  return ret;
}

int ObDDLService::drop_aux_table_in_truncate(
    const ObTableSchema &orig_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObMySQLTransaction &trans,
    ObDDLOperator &ddl_operator,
    const ObTableType table_type)
{
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  uint64_t lob_meta_table_id = 0;
  uint64_t lob_piece_table_id = 0;
  int64_t N = 0;
  if (table_type == USER_INDEX) {
    if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
    } else {
      N = simple_index_infos.count();
    }
  } else if (table_type == AUX_LOB_META) {
    lob_meta_table_id = orig_table_schema.get_aux_lob_meta_tid();
    N = orig_table_schema.has_lob_aux_table() ? 1 : 0;
  } else if (table_type == AUX_LOB_PIECE) {
    lob_piece_table_id = orig_table_schema.get_aux_lob_piece_tid();
    N = orig_table_schema.has_lob_aux_table() ? 1 : 0;
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
    const ObTableSchema *aux_table_schema = NULL;
    uint64_t tid = 0;
    if (table_type == USER_INDEX) {
      tid = simple_index_infos.at(i).table_id_;
    } else if (table_type == AUX_LOB_META) {
      tid = lob_meta_table_id;
    } else if (table_type == AUX_LOB_PIECE) {
      tid = lob_piece_table_id;
    }
    if (OB_FAIL(schema_guard.get_table_schema( tid, aux_table_schema))) {
    } else if (OB_ISNULL(aux_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (aux_table_schema->is_in_recyclebin()) {
      // if aux table is in recyclebin (not support now), can purge
      if (OB_FAIL(ddl_operator.purge_table_in_recyclebin(
          *aux_table_schema, trans, NULL))) {
      }
    } else if (OB_FAIL(ddl_operator.drop_table(*aux_table_schema, trans))) {
    }
  }
  return ret;
}

int ObDDLService::maintain_obj_dependency_info(const obcall::ObDependencyObjDDLArg &arg)
{
  int ret = OB_SUCCESS;
  
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObSchemaGetterGuard schema_guard;
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (!arg.update_dep_objs_.empty()
      && OB_FAIL(process_schema_object_dependency(arg.update_dep_objs_,
      schema_guard, trans, ddl_operator, ObReferenceObjTable::UPDATE_OP))) {
    } else if (!arg.insert_dep_objs_.empty()
      && OB_FAIL(process_schema_object_dependency(arg.insert_dep_objs_,
      schema_guard, trans, ddl_operator, ObReferenceObjTable::INSERT_OP))) {
    } else if (!arg.delete_dep_objs_.empty()
      && OB_FAIL(process_schema_object_dependency(arg.delete_dep_objs_,
      schema_guard, trans, ddl_operator, ObReferenceObjTable::DELETE_OP))) {
    } else if (arg.schema_.is_valid() && OB_FAIL(recompile_view(arg.schema_, arg.reset_view_column_infos_, trans))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::process_schema_object_dependency(const ObReferenceObjTable::DependencyObjKeyItemPairs &dep_objs,
    ObSchemaGetterGuard &schema_guard,
    ObMySQLTransaction &trans,
    ObDDLOperator &ddl_operator,
    ObReferenceObjTable::ObSchemaRefObjOp op)
{
  int ret = OB_SUCCESS;
  int64_t new_schema_version = OB_INVALID_VERSION;
  if (dep_objs.empty()) {
    // do nothing
  } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
  } else {
    switch (op) {
    case ObReferenceObjTable::INSERT_OP:
    case ObReferenceObjTable::UPDATE_OP:
      OZ (ObDependencyDDLHelper::batch_execute_insert_or_update_obj_dependency(new_schema_version, dep_objs, trans, schema_guard, ddl_operator));
      break;
    case ObReferenceObjTable::DELETE_OP:
      OZ (ObReferenceObjTable::batch_execute_delete_obj_dependency(dep_objs, trans));
      break;
    default:
      break;
    }
  }
  return ret;
}

int ObDDLService::gen_hidden_obj_name(const uint64_t obj_id,
                                      const uint64_t table_id,
                                      const uint64_t origin_fk_id,
                                      ObIAllocator &allocator,
                                      ObString &hidden_obj_name,
                                      const ObSchemaType schema_type)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_TABLE_NAME_LENGTH;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%s", "__hidden_"))) {
  } else if (FK_SCHEMA == schema_type
    && OB_FAIL(databuff_printf(buf, buf_len, pos, "%" PRId64 "_", origin_fk_id))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%" PRId64 "", obj_id))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "_%" PRId64 "", table_id))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%s", schema_type_str(schema_type)))) {
  } else {
    hidden_obj_name.assign_ptr(buf, pos);
  }
  return ret;
}

int ObDDLService::is_foreign_key_name_prefix_match(const ObForeignKeyInfo &origin_fk_info,
                                                  const ObForeignKeyInfo &hidden_fk_info,
                                                  common::ObIAllocator &allocator,
                                                  bool &is_prefix_match)
{
  int ret = OB_SUCCESS;
  is_prefix_match = false;
  int64_t pos = 0;
  char *buf = nullptr;
  int64_t buf_len = OB_MAX_TABLE_NAME_LENGTH;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%s", "__hidden_"))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%" PRId64 "_", origin_fk_info.foreign_key_id_))) {
  } else {
    ObString prefix_hidden_fk_name;
    prefix_hidden_fk_name.assign_ptr(buf, pos);
    is_prefix_match = hidden_fk_info.foreign_key_name_.prefix_match(prefix_hidden_fk_name);
  }
  return ret;
}

int ObDDLService::delete_unused_columns_and_redistribute_schema(
    const ObTableSchema &orig_table_schema,
    const bool need_redistribute_column_id,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  ObArray<uint64_t> unused_column_ids;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(orig_table_schema.get_unused_column_ids(unused_column_ids))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < unused_column_ids.count(); i++) {
      const ObColumnSchemaV2 *unused_col_schema = orig_table_schema.get_column_schema(unused_column_ids.at(i));
      if (OB_ISNULL(unused_col_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(drop_column_update_new_table(unused_col_schema->get_column_name_str(), new_table_schema))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (need_redistribute_column_id) {
    bool add_column_instant = false;
    if (OB_FAIL(orig_table_schema.has_add_column_instant(add_column_instant))) {
    } else if (add_column_instant
              || unused_column_ids.count() > 0) {
      if (OB_FAIL(redistribute_column_ids(new_table_schema))) {
      }
    }
  }
  return ret;
}

int ObDDLService::delete_domain_index_columns_and_redistribute_schema(
    const ObTableSchema &orig_table_schema,
    ObTableSchema &new_table_schema)
{
  int ret = OB_SUCCESS;
  ObTableSchema::const_column_iterator iter = orig_table_schema.column_begin();
  bool need_redistribute = false;
  for ( ; iter != orig_table_schema.column_end() && OB_SUCC(ret); ++iter) {
    if (OB_NOT_NULL(iter) && (*iter)->is_domain_index_column()) {
      if (OB_FAIL(new_table_schema.delete_column((*iter)->get_column_name_str()))) {
      } else {
        need_redistribute = true;
      }
    }
  }
  if (OB_SUCC(ret) && need_redistribute && OB_FAIL(redistribute_column_ids(new_table_schema))) {
  }
  return ret;
}

int ObDDLService::prepare_hidden_table_schema(const ObTableSchema &orig_table_schema,
                                              ObIAllocator &allocator,
                                              ObTableSchema &hidden_table_schema,
                                              const ObString &index_name)
{
  int ret = OB_SUCCESS;

  uint64_t new_table_id = OB_INVALID_ID;
  ObString new_table_name;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
  } else {
    // in the first stage, create a hidden table without creating constraints, foreign keys
    // and indexes. if it needs to be created, it will be created in the second stage
    hidden_table_schema.clear_constraint();
    hidden_table_schema.clear_foreign_key_infos();
    hidden_table_schema.set_data_table_id(0);
    if (OB_FAIL(gen_hidden_obj_name(new_table_id,
                                    orig_table_schema.get_table_id(),
                                    common::OB_INVALID_ID,
                                    allocator,
                                    new_table_name,
                                    TABLE_SCHEMA))) {
    } else if (OB_FAIL(try_format_partition_schema(hidden_table_schema))) {
    } else if (OB_FAIL(generate_object_id_for_partition_schema(hidden_table_schema))) {
    } else if (OB_FAIL(generate_tablet_id(hidden_table_schema))) {
    } else if (orig_table_schema.is_ctas_tmp_table() &&
               OB_FAIL(clear_ctas_hidden_table_session_id_(hidden_table_schema))) {
      // for CTAS table, clear its session id, otherwise this table schema will not be visble
      // to the index rebuiding phase.
    } else {
      // offline ddl change table_id, so we need to reset truncate_version
      hidden_table_schema.set_truncate_version(OB_INVALID_VERSION);
      hidden_table_schema.set_table_id(new_table_id);
      hidden_table_schema.set_table_name(new_table_name);
      hidden_table_schema.set_association_table_id(orig_table_schema.get_table_id());
      // set the hidden attributes of the table
      hidden_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
    }
  }
  return ret;
}

int ObDDLService::clear_ctas_hidden_table_session_id_(share::schema::ObTableSchema &hidden_table_schema)
{
  int ret = OB_SUCCESS;

  if (!hidden_table_schema.is_ctas_tmp_table()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    hidden_table_schema.set_session_id(0);
    LOG_INFO("clear session_id of hidden table copied from CTAS table", K(hidden_table_schema));
  }

  return ret;
}

int ObDDLService::swap_ctas_hidden_table_session_id_(
    const share::schema::ObTableSchema &orig_table_schema,
    const share::schema::ObTableSchema &hidden_table_schema,
    share::schema::ObTableSchema &new_orig_table_schema,
    share::schema::ObTableSchema &new_hidden_table_schema)
{
  int ret = OB_SUCCESS;

  if (!orig_table_schema.is_ctas_tmp_table() || hidden_table_schema.is_ctas_tmp_table()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    new_orig_table_schema.set_session_id(hidden_table_schema.get_session_id());
    new_hidden_table_schema.set_session_id(orig_table_schema.get_session_id());
    LOG_INFO("restore session_id of hidden table copied from CTAS table",
             K(new_hidden_table_schema), K(new_orig_table_schema));
  }

  return ret;
}

int ObDDLService::rebuild_hidden_table_priv(const ObTableSchema &orig_table_schema,
                                            const ObTableSchema &hidden_table_schema,
                                            ObSchemaGetterGuard &schema_guard,
                                            ObDDLOperator &ddl_operator,
                                            ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObArray<ObObjPriv> orig_obj_privs_ora;
  const ObDatabaseSchema *database_schema = nullptr;
  if (OB_FAIL(get_obj_privs_ora(
                                orig_table_schema.get_table_id(),
                                static_cast<uint64_t>(ObObjectType::TABLE),
                                schema_guard,
                                orig_obj_privs_ora))) {
  } else if (OB_FAIL(schema_guard.get_database_schema(orig_table_schema.get_database_id(), database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < orig_obj_privs_ora.count(); i++) {
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(restore_obj_privs_for_table(hidden_table_schema.get_table_id(),
                                                 database_schema->get_database_name_str(),
                                                 hidden_table_schema.get_table_name_str(),
                                                 ddl_operator,
                                                 trans,
                                                 orig_obj_privs_ora))) {
    // need to rebuild permissions for the newly created table
    LOG_WARN("restore_obj_privs_for_table failed", KR(ret),
             K(hidden_table_schema.get_table_id()),
             K(hidden_table_schema.get_table_name_str()));
  }
  return ret;
}

int ObDDLService::create_user_hidden_table(const ObTableSchema &orig_table_schema,
                                           ObTableSchema &hidden_table_schema,
                                           const bool bind_tablets,
                                           share::schema::ObSchemaGetterGuard &src_runtime_schema_guard,
                                           share::schema::ObSchemaGetterGuard &dst_runtime_schema_guard,
                                           ObDDLOperator &ddl_operator,
                                           ObMySQLTransaction &trans,
                                           ObIAllocator &allocator,
                                           const uint64_t data_format_version,
                                           const ObString &index_name/*default ""*/)
{
  int ret = OB_SUCCESS;
  
  ObArray<ObTableSchema> aux_table_schemas;
  ObSEArray<const ObTableSchema*, 3> schemas; // 1(hidden_table) + 2(aux_lob_table)
  ObSEArray<bool, 3> need_create_empty_majors;
  bool need_sync_schema_version = false;
  SCN frozen_scn = SCN::min_scn();
  const bool in_offline_ddl_white_list = false ?
    true : orig_table_schema.check_can_do_ddl();
  hidden_table_schema.set_in_offline_ddl_white_list(in_offline_ddl_white_list); // allow offline ddl execute if there's no offline ddl doing
  if (OB_UNLIKELY(data_format_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen_scn))) {
  } else if (OB_FAIL(prepare_hidden_table_schema(orig_table_schema,
                                          allocator,
                                          hidden_table_schema,
                                          index_name))) {
  } else if (OB_FAIL(build_aux_lob_table_schema_if_need(hidden_table_schema, aux_table_schemas))) {
  } else if (OB_FAIL(rebuild_hidden_table_priv(orig_table_schema,
                                               hidden_table_schema,
                                               src_runtime_schema_guard,
                                               ddl_operator,
                                               trans))) {
  } else if (OB_FAIL(schemas.push_back(&hidden_table_schema))) {
  } else if (OB_FAIL(need_create_empty_majors.push_back(false))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < aux_table_schemas.count(); i++) {
      ObTableSchema &table_schema = aux_table_schemas.at(i);
      // allow offline ddl execute if there's no offline ddl doing
      table_schema.set_in_offline_ddl_white_list(in_offline_ddl_white_list);
      if (OB_FAIL(schemas.push_back(&table_schema))) {
      } else if (table_schema.is_aux_lob_piece_table()) {
        if (OB_FAIL(need_create_empty_majors.push_back(true))) {
        }
      } else if (table_schema.is_aux_lob_meta_table()) {
        if (OB_FAIL(need_create_empty_majors.push_back(false))) {
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  if (OB_SUCC(ret)) {
    ObTableCreator table_creator(
                   frozen_scn,
                   trans);
    if (OB_FAIL(table_creator.init(false/*need_tablet_cnt_check*/))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < schemas.count(); i++) {
      share::schema::ObTableSchema *table_schema = const_cast<ObTableSchema*>(schemas.at(i));
      if (OB_FAIL(ddl_operator.create_table(*table_schema, trans, NULL,
          i == schemas.count() - 1/*need_sync_schema_version, to update data table schema version*/))) {
      }
    }

    int64_t last_schema_version = OB_INVALID_VERSION;
    if (FAILEDx(get_last_schema_version(last_schema_version))) {
    } else if (OB_UNLIKELY(last_schema_version < schemas.at(schemas.count() - 1)->get_schema_version())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      // update schema version after sync version by creating lob table.
      hidden_table_schema.set_schema_version(last_schema_version);
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < schemas.count(); i++) {
      share::schema::ObTableSchema *table_schema = const_cast<ObTableSchema*>(schemas.at(i));
      if (OB_FAIL(ddl_operator.insert_ori_schema_version(trans,
                  table_schema->get_table_id(), last_schema_version))) {
      }
    }
    // when need bind tablets, schemas array only store aux tables, need remove data schema
    if (OB_SUCC(ret) && bind_tablets) {
      if (OB_FAIL(schemas.remove(0)) || OB_FAIL(need_create_empty_majors.remove(0))) {
        LOG_ERROR("failed to remove data schema.", K(ret));
      }
    }

    if (OB_SUCC(ret) && hidden_table_schema.has_tablet()) {
      if (!bind_tablets && OB_FAIL(table_creator.add_create_tablets_of_tables_arg(
              schemas,
              data_format_version,
              need_create_empty_majors/*need_create_empty_major_sstable*/))) {
      } else if (bind_tablets && OB_FAIL(table_creator.add_create_bind_tablets_of_hidden_table_arg(
              orig_table_schema,
              hidden_table_schema,
              data_format_version))) {
      } else if (bind_tablets && schemas.count() > 0 &&
              OB_FAIL(table_creator.add_create_tablets_of_local_aux_tables_arg(
              schemas,
              &hidden_table_schema,
              data_format_version,
              need_create_empty_majors/*need_create_empty_major_sstable*/))) {
      } else if (OB_FAIL(table_creator.execute())) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
    ObTableSchema table_schema;
    if (OB_FAIL(table_schema.assign(orig_table_schema))) {
    } else {
      // here need to change the state of the orig table to TABLE_STATE_OFFLINE_DDL, and at
      // the same time update association table id
      table_schema.set_in_offline_ddl_white_list(orig_table_schema.check_can_do_ddl());
      table_schema.set_association_table_id(hidden_table_schema.get_table_id());
      table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_OFFLINE_DDL);
      if (OB_FAIL(ddl_operator.update_table_attribute(table_schema, trans, operation_type))) {
      }
    }
  }

  return ret;
}

int ObDDLService::build_aux_lob_table_schema_if_need(
      ObTableSchema &data_table_schema,
      ObIArray<ObTableSchema> &table_schemas,
      const bool force_generate_lob)
{
  int ret = OB_SUCCESS;
  ObLobMetaBuilder lob_meta_builder(*this);
  ObLobPieceBuilder lob_piece_builder(*this);
  const uint64_t new_table_id = OB_INVALID_ID;
  if (force_generate_lob || data_table_schema.has_lob_column(true/*ignore_unused_column*/)) {
    HEAP_VARS_2((ObTableSchema, lob_meta_schema), (ObTableSchema, lob_piece_schema)) {
      if (OB_FAIL(lob_meta_builder.generate_aux_lob_meta_schema(
        schema_service_->get_schema_service(), data_table_schema, new_table_id, lob_meta_schema, true))) {
      } else if (FALSE_IT(lob_meta_schema.set_in_offline_ddl_white_list(data_table_schema.get_in_offline_ddl_white_list()))) {
      } else if (OB_FAIL(table_schemas.push_back(lob_meta_schema))) {
      } else if (OB_FAIL(lob_piece_builder.generate_aux_lob_piece_schema(
        schema_service_->get_schema_service(), data_table_schema, new_table_id, lob_piece_schema, true))) {
      } else if (FALSE_IT(lob_piece_schema.set_in_offline_ddl_white_list(data_table_schema.get_in_offline_ddl_white_list()))) {
      } else if (OB_FAIL(table_schemas.push_back(lob_piece_schema))) {
      } else {
        data_table_schema.set_aux_lob_meta_tid(lob_meta_schema.get_table_id());
        data_table_schema.set_aux_lob_piece_tid(lob_piece_schema.get_table_id());
      }
    }
  }
  return ret;
}

int ObDDLService::gen_new_index_table_name(
                  const ObString &orig_index_table_name,
                  const uint64_t orig_table_id,
                  const uint64_t new_table_id,
                  ObIAllocator &allocator,
                  ObString &new_index_table_name)
{
  int ret = OB_SUCCESS;
  ObString index_name;
  if (OB_FAIL(ObTableSchema::get_index_name(
                             allocator,
                             orig_table_id,
                             orig_index_table_name,
                             index_name))) {
  } else if (OB_FAIL(ObTableSchema::build_index_table_name(
                                    allocator,
                                    new_table_id,
                                    index_name,
                                    new_index_table_name))) {
  }
  return ret;
}

// col_name_map must live beyond index_schema
int ObDDLService::gen_hidden_index_schema_columns(const ObTableSchema &orig_table_schema,
                                                  const ObTableSchema &orig_index_schema,
                                                  ObSchemaGetterGuard &schema_guard,
                                                  const common::ObIArray<uint64_t> &drop_cols_id_arr,
                                                  const ObColumnNameMap &col_name_map,
                                                  ObTableSchema &new_table_schema,
                                                  ObTableSchema &index_schema,
                                                  const ObIArray<ObColumnSortItem> &domain_index_columns,
                                                  const ObIArray<ObString> &domain_store_columns)
{
  int ret = OB_SUCCESS;
  SMART_VAR(ObCreateIndexArg, create_index_arg) {
    ObTableSchema::const_column_iterator tmp_begin = index_schema.column_begin();
    ObTableSchema::const_column_iterator tmp_end = index_schema.column_end();
    ObArray<std::pair<int64_t, obcall::ObColumnSortItem>> index_columns;
    const bool is_vec_fts_mtv_index = index_schema.is_vec_index() || index_schema.is_fts_index() || index_schema.is_multivalue_index();
    for (; OB_SUCC(ret) && tmp_begin != tmp_end; tmp_begin++) {
      ObColumnSchemaV2 *col = (*tmp_begin);
      ObString col_name;
      bool is_dropped = false;
      if (is_vec_fts_mtv_index) {
      } else if (OB_ISNULL(col)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col->is_shadow_column()) {
        // shadown column doesn't exist in data table
        col_name = col->get_column_name_str();
      } else if (OB_FAIL(col_name_map.get(col->get_column_name_str(), col_name))) {
        if (OB_ENTRY_NOT_EXIST == ret) {
          ret = OB_SUCCESS;
          // test whether the column is dropped;
          FOREACH_CNT_X(dropped_col, drop_cols_id_arr, OB_SUCC(ret) && !is_dropped) {
            if (*dropped_col == col->get_column_id()) {
              is_dropped = true;
            }
          }
          if (!is_dropped) {
            ret = OB_ERR_UNEXPECTED;
          }
        } else {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (is_dropped) {
        // drop in index
      } else if (is_vec_fts_mtv_index) {
      } else if (col->get_index_position() > 0) {
        obcall::ObColumnSortItem sort_item;
        sort_item.column_name_ = col_name;
        sort_item.order_type_ = col->get_order_in_rowkey();
        if (col->is_prefix_column()) {
          sort_item.prefix_len_ = col->get_data_length();
        }
        if (OB_FAIL(index_columns.push_back(std::make_pair(col->get_index_position(), sort_item)))) {
        }
      } else if (col->is_user_specified_storing_column()) {
        if (0 < col->get_index_position() || col->is_hidden()
          || col->is_hidden_pk_column_id(col->get_column_id())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(create_index_arg.store_columns_.push_back(col_name))) {
        } else { /* do nothing. */ }
      }
    }
    if (OB_SUCC(ret)) {
      if (is_vec_fts_mtv_index) {
        // domain index's index_columns and store_columns generated by their rules.
        ARRAY_FOREACH_X(domain_index_columns, idx, cnt, OB_SUCC(ret)) {
          if (OB_FAIL(create_index_arg.index_columns_.push_back(domain_index_columns.at(idx)))) {
          }
        }
        ARRAY_FOREACH_X(domain_store_columns, idx, cnt, OB_SUCC(ret)) {
          if (OB_FAIL(create_index_arg.store_columns_.push_back(domain_store_columns.at(idx)))) {
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      lib::ob_sort(index_columns.begin(), index_columns.end(),
        [](const std::pair<int64_t, obcall::ObColumnSortItem> &lhs, const std::pair<int64_t, obcall::ObColumnSortItem> &rhs) -> bool {
          return lhs.first < rhs.first;
        });
      for (int64_t i = 0; OB_SUCC(ret) && i < index_columns.count(); i++) {
        if (OB_FAIL(create_index_arg.index_columns_.push_back(index_columns[i].second))) {
        }
      }
    }
    if (OB_SUCC(ret)) {
      index_schema.reset_column_info();
      create_index_arg.index_type_ = index_schema.get_index_type();
      if (INDEX_TYPE_NORMAL_LOCAL == create_index_arg.index_type_
          || INDEX_TYPE_UNIQUE_LOCAL == create_index_arg.index_type_
          || INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL == create_index_arg.index_type_
          || INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == create_index_arg.index_type_) {
        if (OB_FAIL(sql::ObResolverUtils::check_unique_index_cover_partition_column(
                    new_table_schema, create_index_arg))) {
        }
      }
    }
    if (OB_SUCC(ret) && orig_index_schema.is_vec_hnsw_index()) {
      if (OB_FAIL(ObVecIndexBuilderUtil::vec_set_index_arg_index_schema(create_index_arg, schema_guard, orig_table_schema, orig_index_schema))) {
      }
    }
    OZ(ObIndexBuilderUtil::set_index_table_columns(create_index_arg, new_table_schema, index_schema));

    bool drop_idx_partkey = false;
    if (OB_SUCC(ret) && index_schema.is_global_index_table()) {
      tmp_begin = orig_index_schema.column_begin();
      tmp_end = orig_index_schema.column_end();
      for (; OB_SUCC(ret) && !drop_idx_partkey && tmp_begin != tmp_end; tmp_begin++) {
        ObColumnSchemaV2 *orig_col = (*tmp_begin);
        ObString col_name;
        if (OB_ISNULL(orig_col)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (orig_col->is_tbl_part_key_column() && is_contain(drop_cols_id_arr, orig_col->get_column_id())) {
          drop_idx_partkey = true;
        }
      }
    }

    if (OB_SUCC(ret) && drop_idx_partkey) {
      const ObPartitionFuncType part_func_type = index_schema.get_part_option().get_part_func_type();
      if (index_schema.is_global_index_table()
          && PARTITION_LEVEL_ONE == index_schema.get_part_level()
          && (PARTITION_FUNC_TYPE_RANGE == part_func_type
            || PARTITION_FUNC_TYPE_RANGE_COLUMNS == part_func_type)) {
        // fix partition key infos
        if (OB_SUCC(ret)) {
          index_schema.reset_column_part_key_info();
          const ObPartitionKeyInfo &partkey_info = orig_index_schema.get_partition_key_info();
          for (int64_t i = 0; OB_SUCC(ret) && i < partkey_info.get_size(); i++) {
            const ObPartitionKeyColumn *partkey_column = nullptr;
            if (OB_ISNULL(partkey_column = partkey_info.get_column(i))) {
              ret = OB_ERR_UNEXPECTED;
            } else if (!is_contain(drop_cols_id_arr, partkey_column->column_id_)) {
              const ObColumnSchemaV2 *orig_column = nullptr;
              ObString col_name;
              if (OB_ISNULL(orig_column = orig_index_schema.get_column_schema(partkey_column->column_id_))) {
                ret = OB_ERR_UNEXPECTED;
              } else if (OB_FAIL(col_name_map.get(orig_column->get_column_name_str(), col_name))) {
              } else if (OB_FAIL(index_schema.add_partition_key(col_name))) {
              }
            }
          }
        }

        // fix part_func_expr
        if (OB_SUCC(ret)) {
          ObArray<uint64_t> partkey_column_ids;
          share::schema::ObSchemaPrinter schema_printer(schema_guard/*unused*/);
          int64_t buf_len = OB_MAX_TEXT_LENGTH;
          int64_t pos = 0;
          char *buf = static_cast<char *>(index_schema.get_allocator()->alloc(buf_len));
          ObString part_func_expr;
          ObPartitionFuncType part_func_type = PARTITION_FUNC_TYPE_RANGE;
          bool has_partition_range_column_type = false;
          if (OB_ISNULL(buf)) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else if (OB_FAIL(index_schema.get_partition_key_info().get_column_ids(partkey_column_ids))) {
          } else if (OB_FAIL(schema_printer.print_column_list(index_schema, partkey_column_ids, buf, buf_len, pos))) {
          } else {
            part_func_expr.assign_ptr(buf, pos);
          }
          for (int64_t i = 0; OB_SUCC(ret) && i < partkey_column_ids.count(); i++) {
            const ObColumnSchemaV2 *column_schema = index_schema.get_column_schema(partkey_column_ids.at(i));
            if (OB_ISNULL(column_schema)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (ObResolverUtils::is_partition_range_column_type(column_schema->get_meta_type().get_type())) {
              has_partition_range_column_type = true;
            }
          }
          if (OB_FAIL(ret)) {
          } else if (partkey_column_ids.count() > 1 || has_partition_range_column_type) {
            part_func_type = PARTITION_FUNC_TYPE_RANGE_COLUMNS;
          } else {
            part_func_type = PARTITION_FUNC_TYPE_RANGE;
          }
          if (OB_SUCC(ret)) {
            index_schema.get_part_option().set_part_func_type(part_func_type);
            index_schema.get_part_option().set_part_expr(part_func_expr);
          }
        }
      } else {
        ret = OB_NOT_SUPPORTED;
      }
    }

    if (OB_SUCC(ret) && !drop_idx_partkey) {
      tmp_begin = orig_index_schema.column_begin();
      tmp_end = orig_index_schema.column_end();
      for (; OB_SUCC(ret) && tmp_begin != tmp_end; tmp_begin++) {
        ObColumnSchemaV2 *orig_col = (*tmp_begin);
        ObString col_name;
        if (OB_ISNULL(orig_col)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (orig_col->is_tbl_part_key_column()) {
          if (OB_UNLIKELY(orig_col->is_shadow_column())) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(col_name_map.get(orig_col->get_column_name_str(), col_name))) {
          } else {
            ObColumnSchemaV2 *col = index_schema.get_column_schema(col_name);
            if (OB_ISNULL(col)) {
              ret = OB_ERR_UNEXPECTED;
            } else {
              col->set_tbl_part_key_pos(orig_col->get_tbl_part_key_pos());
              col->set_part_key_pos(orig_col->get_part_key_pos());
              col->set_subpart_key_pos(orig_col->get_subpart_key_pos());
            }
          }
        }
      }
    }

  }
  return ret;
}

int ObDDLService::add_new_index_schema(obcall::ObAlterTableArg &alter_table_arg,
                                       const share::schema::ObTableSchema &orig_table_schema,
                                       const ObTableSchema &hidden_table_schema,
                                       ObSchemaGetterGuard &schema_guard,
                                       ObDDLOperator &ddl_operator,
                                       common::ObMySQLTransaction &trans,
                                       ObSArray<ObTableSchema> &new_table_schemas,
                                       ObSArray<uint64_t> &index_ids)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObTableSchema new_table_schema;
  if (OB_FAIL(check_inner_stat())) {
  } else if (!alter_table_arg.is_alter_columns_) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(new_table_schema.assign(hidden_table_schema))) {
  } else {
    ObIndexBuilder index_builder(*this);
    auto history = sql::command::new_index_name_history(OB_MAX_COLUMN_NUMBER);
    const sql::command::IndexCatalogNames catalog{*this, orig_table_schema, schema_guard};
    const ObString &table_name = orig_table_schema.get_table_name_str();
    const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
    for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.size(); ++i) {
      ObIndexArg *index_arg = const_cast<ObIndexArg *>(index_arg_list.at(i));
      int64_t index_count = new_table_schema.get_index_count();
      int64_t index_aux_count = new_table_schema.get_index_tid_count();
      if (OB_ISNULL(index_arg)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        if (index_arg->index_action_type_ == ObIndexArg::ADD_INDEX) {
          if (OB_MAX_AUX_TABLE_PER_MAIN_TABLE <= index_aux_count || OB_MAX_INDEX_PER_TABLE <= index_count) {
            ret = OB_ERR_TOO_MANY_KEYS;
            LOG_USER_ERROR(OB_ERR_TOO_MANY_KEYS, OB_MAX_INDEX_PER_TABLE);
            LOG_WARN("too many index or index aux for table!",
                     K(index_count), K(OB_MAX_INDEX_PER_TABLE), K(index_aux_count), K(OB_MAX_AUX_TABLE_PER_MAIN_TABLE));
          }
          ObCreateIndexArg *create_index_arg = static_cast<ObCreateIndexArg *>(index_arg);
          if (!new_table_schema.is_partitioned_table()
              && !create_index_arg->index_schema_.is_partitioned_table()) {
            if (INDEX_TYPE_NORMAL_GLOBAL == create_index_arg->index_type_) {
              create_index_arg->index_type_ = INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE;
            } else if (INDEX_TYPE_UNIQUE_GLOBAL == create_index_arg->index_type_) {
              create_index_arg->index_type_ = INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE;
            }
          }
          if (OB_SUCC(ret)) {
            if (create_index_arg->index_type_ == INDEX_TYPE_PRIMARY) {
              if (new_table_schema.get_rowkey_column_num() > 0) {
                if (new_table_schema.is_table_without_pk()) {
                  ret = OB_NOT_SUPPORTED;
                } else {
                  ret = OB_ERR_MULTIPLE_PRI_KEY;
                }
              }
              continue;
            }
          }
          if (create_index_arg->index_name_.empty()) {
            ret = assign_generated_index_name(*create_index_arg, orig_table_schema, *history,
                schema_guard, alter_table_arg.allocator_);
          } else {
            const ObString &name = create_index_arg->index_name_;
            ret = report_index_name_conflict(sql::command::check_index_add_name(catalog, *history, sql::sql_bytes(name)),
                name, name, table_name);
          }
          if (OB_SUCC(ret)) {
            HEAP_VAR(ObTableSchema, index_schema) {
              ObArray<ObColumnSchemaV2*> gen_columns;
              bool global_storage = INDEX_TYPE_NORMAL_GLOBAL == create_index_arg->index_type_
                                    || INDEX_TYPE_UNIQUE_GLOBAL == create_index_arg->index_type_;
              if (global_storage) {
                if (OB_FAIL(index_schema.assign(create_index_arg->index_schema_))) {
                }
              }
              bool global_index_without_column_info = create_index_arg->index_schema_.is_partitioned_table() ? false : true;
              if (OB_FAIL(ret)) {
              } else if (OB_FAIL(ObIndexBuilderUtil::adjust_expr_index_args(
                      *create_index_arg, new_table_schema, alter_table_arg.allocator_, gen_columns))) {
              } else if (OB_FAIL(index_builder.generate_schema(*create_index_arg,
                                                        new_table_schema,
                                                        global_index_without_column_info,
                                                        true, /*generate_id*/
                                                        index_schema))) {
              } else {
                bool is_exist = false;
                ObString final_index_name;
                if (OB_FAIL(build_hidden_table_index_schema_(
                    hidden_table_schema, index_schema))) {
                } else if (OB_FAIL(index_schema.get_index_name(final_index_name))) {
                } else if (OB_FAIL(check_hidden_index_exist(index_schema.get_database_id(),
                    orig_table_schema,
                    final_index_name,
                    schema_guard,
                    is_exist))) {
                } else if (is_exist) {
                  ret = OB_EAGAIN;
                  LOG_WARN("index name conflict, need retry", K(index_schema.get_table_id()), K(index_schema.get_table_name_str()));
                } else if (OB_FAIL(new_table_schemas.push_back(index_schema))) {
                } else if (OB_FAIL(index_ids.push_back(index_schema.get_table_id()))) {
                } else {
                  // add new function index should add additional SYS_NC column into data table.
                  new_table_schema.set_in_offline_ddl_white_list(true);
                  for (int64_t i = 0; OB_SUCC(ret) && i < gen_columns.count(); ++i) {
                    ObColumnSchemaV2 *new_column_schema = gen_columns.at(i);
                    if (OB_ISNULL(new_column_schema)) {
                      ret = OB_ERR_UNEXPECTED;
                    } else if (OB_FAIL(ddl_operator.insert_single_column(trans, new_table_schema, *new_column_schema))) {
                    }
                  }
                }
                if (OB_SUCC(ret)) {
                  const ObString &name = create_index_arg->index_name_;
                  if (OB_FAIL(create_index_arg->index_schema_.assign(index_schema))) {
                  } else {
                    ret = report_index_name_conflict(sql::command::record_index_add_name(*history, sql::sql_bytes(name)),
                        name, name, table_name);
                  }
                }
              }
            }
          }
        } else if (index_arg->index_action_type_ == ObIndexArg::DROP_FOREIGN_KEY
                   || index_arg->index_action_type_ == ObIndexArg::RENAME_INDEX
                   || index_arg->index_action_type_ == ObIndexArg::ADD_PRIMARY_KEY) {
          // ignore drop foreign key and rename index, it should be handled outside
        } else {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "There are several mutually exclusive DDL in single statement");
        }
      }
    } //end for
  }
  return ret;
}

int ObDDLService::build_hidden_table_index_schema_(
    const ObTableSchema &hidden_table_schema,
    ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;
  uint64_t new_idx_tid = OB_INVALID_ID;
  ObSchemaService *schema_service = nullptr;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->fetch_new_table_id(new_idx_tid))) {
  } else if (OB_FAIL(generate_object_id_for_partition_schema(index_schema))) {
  } else if (OB_FAIL(generate_tablet_id(index_schema))) {
  } else {
    index_schema.set_table_id(new_idx_tid);
    index_schema.set_data_table_id(hidden_table_schema.get_table_id());
    
    index_schema.set_database_id(hidden_table_schema.get_database_id());
    index_schema.set_index_status(INDEX_STATUS_UNAVAILABLE);
    // set the hidden attributes of the table
    index_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
  }
  return ret;
}

// check whether the index table need to be rebuilt.
// TODO @yiren 2022-05-05 indexes should not be rebuilt if there is no relationship to drop columns.
int ObDDLService::check_index_table_need_rebuild(const share::schema::ObTableSchema &index_table_schema,
                                                 const common::ObIArray<uint64_t> &drop_cols_id_arr,
                                                 bool &need_rebuild)
{
  int ret = OB_SUCCESS;
  need_rebuild = true;
  if (OB_FAIL(check_inner_stat())) {
  } else if (ObIndexStatus::INDEX_STATUS_INDEX_ERROR == index_table_schema.get_index_status()) {
    need_rebuild = false;
    LOG_INFO("skip error index", K(index_table_schema.get_table_id()));
  } else {
    // For mysql mode, index is invalid if its' rowkey columns specified by user are all dropped.
    int64_t drop_check_column_cnt = 0;
    ObSArray<uint64_t> check_columns_id;
    if (OB_FAIL(index_table_schema.get_index_info().get_column_ids(check_columns_id))) {
    } else {
      FOREACH_CNT_X(dropped_col, drop_cols_id_arr, OB_SUCC(ret) && need_rebuild) {
        bool is_drop_check_column = false;
        for (int64_t i = 0; OB_SUCC(ret) && !is_drop_check_column && i < check_columns_id.count(); i++) {
          if (*dropped_col == check_columns_id.at(i)) {
            is_drop_check_column = true;
            drop_check_column_cnt++;
          }
        }
      }
      if (OB_SUCC(ret) && drop_check_column_cnt == check_columns_id.count()) {
        need_rebuild = false;
      }
    }
  }
  return ret;
}

int ObDDLService::reconstruct_index_schema(obcall::ObAlterTableArg &alter_table_arg,
                                           const ObTableSchema &orig_table_schema,
                                           const ObTableSchema &hidden_table_schema,
                                           ObSchemaGetterGuard &schema_guard,
                                           const common::ObIArray<uint64_t> &drop_cols_id_arr,
                                           const ObColumnNameMap &col_name_map,
                                           const common::ObTimeZoneInfo &tz_info,
                                           ObIAllocator &allocator,
                                           oceanbase::rootserver::ObDDLOperator &ddl_operator,
                                           common::ObMySQLTransaction &trans,
                                           ObSArray<ObTableSchema> &new_table_schemas,
                                           ObSArray<uint64_t> &index_ids)
{
  int ret = OB_SUCCESS;
  
  ObSchemaService *schema_service = schema_service_->get_schema_service();

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTableSchema new_table_schema;
    ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
    if (OB_FAIL(orig_table_schema.get_simple_index_infos(simple_index_infos))) {
    } else if (OB_FAIL(new_table_schema.assign(hidden_table_schema))) {
    }
    const ObTableStateFlag &target_flag = hidden_table_schema.get_table_state_flag();
    const ObSchemaGetterGuard::CheckTableType check_table_type =
        ObSchemaGetterGuard::USER_HIDDEN_TABLE_TYPE;
    // if new table should not build doc id column, don't need build doc-rowkey mapping
    // which come from rebuild hidden table index
    ObDocIDType doc_id_type = ObDocIDType::INVALID;
    ObDocIDType vid_type = ObDocIDType::INVALID;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(ObFtsIndexBuilderUtil::determine_docid_type(hidden_table_schema, doc_id_type))) {
    } else if (OB_FAIL(ObVectorIndexUtil::determine_vid_type(hidden_table_schema, vid_type))) {
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      const ObTableSchema *index_table_schema = NULL;
      bool need_rebuild = true;
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(check_index_table_need_rebuild(*index_table_schema,
                                                        drop_cols_id_arr,
                                                        need_rebuild))) {
      } else if (is_rowkey_doc_aux(index_table_schema->get_index_type()) || is_doc_rowkey_aux(index_table_schema->get_index_type())) {
        if (doc_id_type == ObDocIDType::HIDDEN_INC_PK) {
          need_rebuild = false;
        }
      } else if (is_vec_rowkey_vid_type(index_table_schema->get_index_type()) || is_vec_vid_rowkey_type(index_table_schema->get_index_type())) {
        if (vid_type == ObDocIDType::HIDDEN_INC_PK) {
          need_rebuild = false;
        }
      }

      if (OB_FAIL(ret)) {
      } else if (!need_rebuild) {
      } else {
        ObString new_index_table_name;
        HEAP_VAR(ObTableSchema, new_index_schema) {
          int64_t rebuild_index_arg_schema_id = OB_INVALID_ID;
          ObSEArray<ObColumnSortItem, 2> domain_index_columns;
          ObSEArray<ObString, 1> domain_store_columns;
          // No need to convert hidden table column id since indexes are rebuilt based on column names.
          for (int64_t i = 0; OB_SUCC(ret) && rebuild_index_arg_schema_id == OB_INVALID_ID
              && i < alter_table_arg.rebuild_index_arg_list_.count(); ++i) {
            const int64_t tmp_index_id = alter_table_arg.rebuild_index_arg_list_.at(i).get_table_id();
            if (tmp_index_id == index_table_schema->get_table_id()) {
              rebuild_index_arg_schema_id = i;
            }
          }
          if (OB_FAIL(ret)) {
          } else if (rebuild_index_arg_schema_id != OB_INVALID_ID) {
            if (OB_FAIL(new_index_schema.assign(alter_table_arg.rebuild_index_arg_list_.at(rebuild_index_arg_schema_id)))) {
            } else {
              // set rebuild index arg schema as old index_table_schema
              index_table_schema = &alter_table_arg.rebuild_index_arg_list_.at(rebuild_index_arg_schema_id);
            }
          } else {
            if (OB_FAIL(new_index_schema.assign(*index_table_schema))) {
            }
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(gen_new_index_table_name(
                             index_table_schema->get_table_name_str(),
                             orig_table_schema.get_table_id(),
                             hidden_table_schema.get_table_id(),
                             allocator,
                             new_index_table_name))) {
          } else if (OB_FAIL(new_index_schema.set_table_name(new_index_table_name))) {
          } else if (hidden_table_schema.get_part_level() > 0 && new_index_schema.is_index_local_storage()) {
            if (INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE == new_index_schema.get_index_type()) {
              new_index_schema.set_index_type(INDEX_TYPE_NORMAL_GLOBAL);
            } else if (INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE == new_index_schema.get_index_type()) {
              new_index_schema.set_index_type(INDEX_TYPE_UNIQUE_GLOBAL);
            } else if (INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE == new_index_schema.get_index_type()) {
              new_index_schema.set_index_type(INDEX_TYPE_SPATIAL_GLOBAL);
            }
          }

          if (OB_FAIL(ret)) {
          } else if (new_index_schema.is_global_index_table() && new_index_schema.is_partitioned_table()) {
            ObArray<std::pair<ObString, ObString>> changed_names;
            if (OB_FAIL(col_name_map.get_changed_names(changed_names))) {
            }
            for (int64_t i = 0; OB_SUCC(ret) && i < changed_names.count(); i++) {
              if (OB_FAIL(modify_part_func_expr(
                      changed_names[i].first,
                      changed_names[i].second,
                      new_index_schema,
                      tz_info,
                      allocator))) {
              }
            }
          }

          if (OB_FAIL(ret)) {
          } else if ((new_index_schema.is_vec_index() && !new_index_schema.is_vec_spiv_index()) && OB_FAIL(ObVecIndexBuilderUtil::generate_vec_index_aux_columns(
            schema_guard, orig_table_schema, *index_table_schema, new_table_schema, new_index_schema, allocator, ddl_operator, trans, domain_index_columns, domain_store_columns))) {
          } else if ((new_index_schema.is_fts_index() || new_index_schema.is_multivalue_index()) && OB_FAIL(ObFtsIndexBuilderUtil::generate_fts_mtv_index_aux_columns(
              orig_table_schema, *index_table_schema, new_table_schema, new_index_schema, allocator, ddl_operator, trans, domain_index_columns, domain_store_columns))) {
          }
          if (OB_SUCC(ret) && new_index_schema.is_hybrid_vec_index()) {
            const bool has_lob_in_origin_table = new_table_schema.has_lob_aux_table();
            bool is_add_lob = false;
            if (!has_lob_in_origin_table) {
              new_table_schema.set_in_offline_ddl_white_list(true);
              if (OB_FAIL(create_aux_lob_table_if_need(new_table_schema, schema_guard, ddl_operator, trans,
                  true/*need_sync_schema_version*/, is_add_lob, true))) {
              }
            }
          }

          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(gen_hidden_index_schema_columns(
                     orig_table_schema, *index_table_schema, schema_guard, drop_cols_id_arr, col_name_map, new_table_schema, new_index_schema, domain_index_columns, domain_store_columns))) {
          } else if (hidden_table_schema.get_part_level() > 0
                     && new_index_schema.is_index_local_storage()
                     && OB_FAIL(new_index_schema.assign_partition_schema(hidden_table_schema))) {
          } else {
            uint64_t new_idx_tid = OB_INVALID_ID;
            if (OB_FAIL(schema_service->fetch_new_table_id(new_idx_tid))) {
            } else if (OB_FAIL(generate_object_id_for_partition_schema(new_index_schema))) {
            } else if (OB_FAIL(generate_tablet_id(new_index_schema))) {
            } else {
              bool is_exist = false;
              const ObIndexStatus new_index_status = (new_index_schema.is_vec_delta_buffer_type() || new_index_schema.is_hybrid_vec_index_log_type() || new_index_schema.is_vec_index_id_type()) ? INDEX_STATUS_AVAILABLE : INDEX_STATUS_UNAVAILABLE;
              new_index_schema.set_max_used_column_id(max(
              new_index_schema.get_max_used_column_id(), hidden_table_schema.get_max_used_column_id()));
              new_index_schema.set_table_id(new_idx_tid);
              new_index_schema.set_data_table_id(hidden_table_schema.get_table_id());
              new_index_schema.set_index_status(new_index_status);
              
              new_index_schema.set_database_id(hidden_table_schema.get_database_id());
              new_index_schema.set_table_state_flag(target_flag);

              if (OB_FAIL(schema_guard.check_table_exist(new_index_schema.get_database_id(),
                                                         new_index_schema.get_table_name_str(),
                                                         true/*is_index*/,
                                                         check_table_type,
                                                         is_exist))) {
              } else if (is_exist) {
                LOG_INFO("index already existed, skip", K(new_index_schema.get_table_id()), K(new_index_schema.get_table_name_str()));
              } else if (new_index_schema.is_vec_hnsw_index() &&
                         OB_FAIL(ObVectorIndexUtil::update_param_extra_actual_size(hidden_table_schema,
                                                                                   new_index_schema))) {
              } else if (OB_FAIL(new_table_schemas.push_back(new_index_schema))) {
              } else if (OB_FAIL(index_ids.push_back(new_idx_tid))) {
              }
            }
          }
        }
      }
    } //end for
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_index(ObSchemaGetterGuard &schema_guard,
                  ObDDLOperator &ddl_operator,
                  ObMySQLTransaction &trans,
                  ObSArray<ObTableSchema> &new_table_schemas)
{
  int ret = OB_SUCCESS;
  const uint64_t data_format_version = DATA_CURRENT_VERSION;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    for (int64_t i = 0; i < new_table_schemas.count() && OB_SUCC(ret); i++) {
      ObTableSchema &tmp_schema = new_table_schemas.at(i);
      tmp_schema.set_in_offline_ddl_white_list(true); // allow rebuild table index of hidden table
      if (OB_FAIL(ddl_operator.create_table(tmp_schema, trans, NULL, true))) {
      }
    }
    if (OB_SUCC(ret)) {
      int64_t last_schema_version = OB_INVALID_VERSION;
      for (int64_t i = 0; OB_SUCC(ret) && i < new_table_schemas.count(); i++) {
        const share::schema::ObTableSchema &this_table = new_table_schemas.at(i);
        uint64_t table_id = this_table.get_table_id();
        bool has_tablet = false;
        if (!is_inner_table(table_id)) {
          has_tablet = this_table.has_tablet();
        } else {
          has_tablet = is_system_table(table_id);
        }
        if (!has_tablet) {
        } else if (OB_FAIL(create_index_tablet(this_table, trans, schema_guard, false/*need_check_tablet_cnt*/, data_format_version, false /*is_table_empty*/))) {
        } else {}
        if (OB_SUCC(ret)) {
          if (OB_INVALID_VERSION == last_schema_version
            && OB_FAIL(get_last_schema_version(last_schema_version))) {
          } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(
              trans, table_id, last_schema_version))) {
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_index_in_trans(obcall::ObAlterTableArg &alter_table_arg,
                                                      ObSArray<uint64_t> &index_ids)
{
  int ret = OB_SUCCESS;
  ObSArray<ObTableSchema> new_table_schemas;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  
  ObColumnNameMap col_name_map;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(tz_info_wrap.get_time_zone_info())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObSchemaGetterGuard runtime_schema_guard;
    runtime_schema_guard.set_session_id(alter_table_arg.session_id_);
    const ObTableSchema *orig_table_schema = nullptr;
    const ObTableSchema *hidden_table_schema = nullptr;
    int64_t refreshed_schema_version = 0;
    ObArray<uint64_t> drop_cols_id_arr;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(runtime_schema_guard))) {
    } else if (OB_FAIL(runtime_schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,
                                                        runtime_schema_guard,
                                                        orig_table_schema,
                                                        hidden_table_schema))) {
    } else if (hidden_table_schema->get_simple_index_infos().count() > 0) {
      // if there is any index in the hidden table, all indexes are already rebuilt because the rebuild is wrap in a transaction
      const common::ObIArray<ObAuxTableMetaInfo> &index_infos = hidden_table_schema->get_simple_index_infos();
      for (int64_t i = 0; OB_SUCC(ret) && i < index_infos.count(); ++i) {
        if (OB_FAIL(index_ids.push_back(index_infos.at(i).table_id_))) {
        }
      }
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(col_name_map.init(*orig_table_schema, *hidden_table_schema, alter_table_schema))) {
      } else if (OB_FAIL(get_all_dropped_column_ids(alter_table_arg, *orig_table_schema, drop_cols_id_arr))) {
      } else if (OB_FAIL(reconstruct_index_schema(alter_table_arg,
                                                  *orig_table_schema,
                                                  *hidden_table_schema,
                                                  runtime_schema_guard,
                                                  drop_cols_id_arr,
                                                  col_name_map,
                                                  *tz_info_wrap.get_time_zone_info(),
                                                  alter_table_arg.allocator_,
                                                  ddl_operator,
                                                  trans,
                                                  new_table_schemas,
                                                  index_ids))) {
      } else if (OB_FAIL(add_new_index_schema(alter_table_arg,
                                              *orig_table_schema,
                                              *hidden_table_schema,
                                              runtime_schema_guard,
                                              ddl_operator,
                                              trans,
                                              new_table_schemas,
                                              index_ids))) {
      } else if (OB_FAIL(rebuild_hidden_table_index(runtime_schema_guard,
                                                   ddl_operator,
                                                   trans,
                                                   new_table_schemas))) {
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::get_hidden_table_column_id_by_orig_column_id(
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    const ObColumnNameMap &col_name_map,
    const uint64_t orig_column_id,
    uint64_t &hidden_column_id) const
{
  int ret = OB_SUCCESS;
  ObString orig_column_name;
  ObString col_name;
  const ObColumnSchemaV2 *orig_column = nullptr;
  const ObColumnSchemaV2 *hidden_column = nullptr;
  if (OB_ISNULL(orig_column = orig_table_schema.get_column_schema(orig_column_id))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FALSE_IT(orig_column_name = orig_column->get_column_name_str())) {
  } else if (OB_FAIL(col_name_map.get(orig_column_name, col_name))) {
  } else if (OB_ISNULL(hidden_column = hidden_table_schema.get_column_schema(col_name))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    hidden_column_id = hidden_column->get_column_id();
  }
  return ret;
}

int ObDDLService::copy_constraint_for_hidden_table(
  const ObTableSchema &orig_table_schema,
  const ObTableSchema &hidden_table_schema,
  const ObColumnNameMap &col_name_map,
  const ObConstraint &orig_constraint,
  ObConstraint &hidden_constraint)
{
  int ret = OB_SUCCESS;
  ObSEArray<uint64_t, 16> column_ids;
  if (OB_FAIL(hidden_constraint.assign(orig_constraint))) {
  }
  for (ObConstraint::const_cst_col_iterator it = hidden_constraint.cst_col_begin();
    OB_SUCC(ret) && it != hidden_constraint.cst_col_end(); it++) {
    uint64_t orig_column_id = *it;
    uint64_t column_id = 0;
    if (OB_FAIL(get_hidden_table_column_id_by_orig_column_id(orig_table_schema, hidden_table_schema, col_name_map, orig_column_id, column_id))) {
    } else if (OB_FAIL(column_ids.push_back(column_id))) {
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(hidden_constraint.assign_column_ids(column_ids))) {
  } else {
    // do nothing
  }
  return ret;
}

// check whether the csts have been rebuilt, and get rebuilds constraints.
int ObDDLService::check_and_get_rebuild_constraints(
                  const ObAlterTableArg &alter_table_arg,
                  const ObTableSchema &orig_table_schema,
                  const ObTableSchema &new_table_schema,
                  ObIArray<ObConstraint> &rebuild_constraints)
{
  int ret = OB_SUCCESS;
  ObArray<uint64_t> drop_cols_id_arr;
  rebuild_constraints.reset();
  bool has_rebuilt = false;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    // check whether the csts have been rebuilt.
    for (ObTableSchema::const_constraint_iterator iter = orig_table_schema.constraint_begin();
        OB_SUCC(ret) && !has_rebuilt && iter != orig_table_schema.constraint_end(); ++iter) {
      if (OB_ISNULL(*iter)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (CONSTRAINT_TYPE_PRIMARY_KEY == (*iter)->get_constraint_type()) {
        // the primary key has been added when creating the hidden table, so won't add it again
      } else {
        const ObString &cst_name = (*iter)->get_constraint_name();
        has_rebuilt = nullptr != new_table_schema.get_constraint(cst_name) ?
                       true : has_rebuilt;
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (has_rebuilt) {
  } else if (OB_FAIL(get_all_dropped_column_ids(alter_table_arg, orig_table_schema, drop_cols_id_arr))) {
  } else {
    // remove invalid constraint caused by drop column.
    for (ObTableSchema::const_constraint_iterator iter = orig_table_schema.constraint_begin();
        OB_SUCC(ret) && iter != orig_table_schema.constraint_end(); ++iter) {
      if (OB_ISNULL(*iter)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (CONSTRAINT_TYPE_PRIMARY_KEY == (*iter)->get_constraint_type()) {
        // the primary key has been added when creating the hidden table, so won't add it again
      } else {
        bool need_rebuild = true;
        const ObString &cst_name = (*iter)->get_constraint_name_str();
        // check whether the constraint is invalid caused by drop constraint.
        if (obcall::ObAlterTableArg::DROP_CONSTRAINT == alter_table_arg.alter_constraint_type_) {
          const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
          for (ObTableSchema::const_constraint_iterator dropped_cst = alter_table_schema.constraint_begin();
            OB_SUCC(ret) && need_rebuild && dropped_cst != alter_table_schema.constraint_end(); dropped_cst++) {
            if (0 == cst_name.case_compare((*dropped_cst)->get_constraint_name_str())) {
              need_rebuild = false;
            }
          }
        }
        // check whether the constraint is invalid caused by drop column.
        for (ObConstraint::const_cst_col_iterator it_col = (*iter)->cst_col_begin();
          OB_SUCC(ret) && need_rebuild && it_col != (*iter)->cst_col_end(); it_col++) {
          FOREACH_CNT_X(dropped_col, drop_cols_id_arr, OB_SUCC(ret) && need_rebuild) {
            if (*dropped_col == *it_col) {
              need_rebuild = false;
            }
          }
        }
        if (OB_FAIL(ret)) {
        } else if (need_rebuild && OB_FAIL(rebuild_constraints.push_back(**iter))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_constraints(
                  const ObAlterTableArg &alter_table_arg,
                  const ObTableSchema &orig_table_schema,
                  const ObTableSchema &hidden_table_schema,
                  ObMySQLTransaction &trans,
                  ObSArray<uint64_t> &cst_ids)
{
  int ret = OB_SUCCESS;
  ObTableSchema new_table_schema;
  ObColumnNameMap col_name_map;
  ObArray<ObConstraint> rebuild_constraints;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(new_table_schema.assign(hidden_table_schema))) {
  } else if (OB_FAIL(check_and_get_rebuild_constraints(alter_table_arg, orig_table_schema, new_table_schema, rebuild_constraints))) {
  } else if (rebuild_constraints.count() == 0) {
    // no constraints, or constraints have been rebuilt.
  } else if (OB_FAIL(col_name_map.init(orig_table_schema, hidden_table_schema, alter_table_arg.alter_table_schema_))) {
  } else {
    new_table_schema.clear_constraint();
    new_table_schema.set_in_offline_ddl_white_list(true);
    for (int64_t i = 0; OB_SUCC(ret) && i < rebuild_constraints.size(); i++) {
      ObConstraint constraint;
      if (OB_FAIL(copy_constraint_for_hidden_table(orig_table_schema, hidden_table_schema, col_name_map, rebuild_constraints.at(i), constraint))) {
      } else if (OB_FAIL(new_table_schema.add_constraint(constraint))) {
      } else {/* do nothing. */}
    }
    if (OB_SUCC(ret) && new_table_schema.has_constraint()) {
      if (OB_FAIL(ddl_operator.add_table_constraints(new_table_schema,
                                                     new_table_schema,
                                                     trans,
                                                     &cst_ids))) {
      } else {
        ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
        if (OB_FAIL(ddl_operator.update_table_attribute(new_table_schema,
                                                        trans,
                                                        operation_type))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_constraints_in_trans(ObAlterTableArg &alter_table_arg,
                                                            ObSArray<uint64_t> &cst_ids)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObSchemaGetterGuard runtime_schema_guard;
    runtime_schema_guard.set_session_id(alter_table_arg.session_id_);
    const ObTableSchema *orig_table_schema = nullptr;
    const ObTableSchema *hidden_table_schema = nullptr;
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(runtime_schema_guard))) {
    } else if (OB_FAIL(runtime_schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,
                                                        runtime_schema_guard,
                                                        orig_table_schema,
                                                        hidden_table_schema))) {
    } else if (OB_FAIL(rebuild_hidden_table_constraints(alter_table_arg,
                                                        *orig_table_schema,
                                                        *hidden_table_schema,
                                                        trans,
                                                        cst_ids))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::swap_child_table_fk_name(
                  const uint64_t child_table_id,
                  const ObTableSchema &orig_table_schema,
                  const ObTableSchema &hidden_table_schema,
                  ObSchemaGetterGuard &schema_guard,
                  ObDDLOperator &ddl_operator,
                  ObMySQLTransaction &trans,
                  ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  
  ObTableSchema new_table_schema;
  const ObTableSchema *child_table_schema;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_guard.get_table_schema( child_table_id, child_table_schema))) {
  } else if (OB_ISNULL(child_table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(new_table_schema.assign(*child_table_schema))) {
  } else {
    ObIArray<ObForeignKeyInfo> &new_foreign_key_infos = new_table_schema.get_foreign_key_infos();
    const ObIArray<ObForeignKeyInfo> &orig_foreign_key_infos = child_table_schema->get_foreign_key_infos();
    for (int64_t i = 0; OB_SUCC(ret) && i < new_foreign_key_infos.count(); i++) {
      ObForeignKeyInfo &fk_info1 = new_foreign_key_infos.at(i);
      // rename hidden fk_name to orig fk_name
      if (fk_info1.parent_table_id_ == hidden_table_schema.get_table_id()) {
        bool is_prefix_match = false;
        for (int64_t j = 0; OB_SUCC(ret) && !is_prefix_match && j < orig_foreign_key_infos.count(); j++) {
          const ObForeignKeyInfo &fk_info2 = orig_foreign_key_infos.at(j);
          if (OB_FAIL(is_foreign_key_name_prefix_match(fk_info2, fk_info1, allocator, is_prefix_match))) {
          } else if (is_prefix_match
                  && fk_info1.child_table_id_ == fk_info2.child_table_id_
                  && fk_info2.parent_table_id_ == orig_table_schema.get_table_id()) {
            fk_info1.set_is_modify_fk_state(true);
            fk_info1.set_is_modify_fk_name_flag(true);
            if (OB_FAIL(ob_write_string(allocator,
                                        fk_info2.foreign_key_name_,
                                        fk_info1.foreign_key_name_))) {
            }
          }
        }
        if (OB_SUCC(ret) && !is_prefix_match) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else if (fk_info1.parent_table_id_ == orig_table_schema.get_table_id()) {
        // rename orig fk_name to hidden fk_name
        bool is_prefix_match = false;
        for (int64_t j = 0; OB_SUCC(ret) && !is_prefix_match && j < orig_foreign_key_infos.count(); j++) {
          const ObForeignKeyInfo &fk_info2 = orig_foreign_key_infos.at(j);
          if (OB_FAIL(is_foreign_key_name_prefix_match(fk_info1, fk_info2, allocator, is_prefix_match))) {
          } else if (is_prefix_match
                  && fk_info1.child_table_id_ == fk_info2.child_table_id_
                  && fk_info2.parent_table_id_ == hidden_table_schema.get_table_id()) {
            fk_info1.set_is_modify_fk_state(true);
            fk_info1.set_is_modify_fk_name_flag(true);
            if (OB_FAIL(ob_write_string(allocator,
                                        fk_info2.foreign_key_name_,
                                        fk_info1.foreign_key_name_))) {
            }
          }
        }
        if (OB_SUCC(ret) && !is_prefix_match) {
          ret = OB_ERR_UNEXPECTED;
        }
      }
    }
    // update foreign key name
    if (OB_SUCC(ret)) {
      new_table_schema.set_in_offline_ddl_white_list(true);
      if (OB_FAIL(new_table_schema.add_depend_table_id(orig_table_schema.get_table_id()))
          || OB_FAIL(new_table_schema.add_depend_table_id(hidden_table_schema.get_table_id()))) {
      } else if (OB_FAIL(ddl_operator.update_table_foreign_keys(
                 new_table_schema, trans, true/*in_offline_ddl_white_list*/))) {
      }
    }
  }
  return ret;
}

int ObDDLService::drop_child_table_fk(
    const ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  
  ObArray<uint64_t> cst_ids;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    common::ObSEArray<uint64_t, 16> child_table_ids;
    const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema.get_foreign_key_infos();
    const bool prev_in_offline_ddl_white_list = orig_table_schema.get_in_offline_ddl_white_list();
    for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
      if (foreign_key_info.parent_table_id_ == orig_table_schema.get_table_id()
          && foreign_key_info.child_table_id_ != orig_table_schema.get_table_id()) {
        ObDropForeignKeyArg drop_fk_arg;
        drop_fk_arg.foreign_key_name_ = foreign_key_info.foreign_key_name_;
        const ObTableSchema *child_table_schema = nullptr;
        const ObForeignKeyInfo *parent_table_mock_fk_info = nullptr;
        if (OB_FAIL(schema_guard.get_table_schema( foreign_key_info.child_table_id_, child_table_schema))) {
        } else if (OB_ISNULL(child_table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(ddl_operator.alter_table_drop_foreign_key(*child_table_schema, drop_fk_arg, trans, parent_table_mock_fk_info,
            true/*parent_table_in_offline_ddl_white_list*/))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::swap_all_child_table_fk_name(
                  const ObTableSchema &orig_table_schema,
                  const ObTableSchema &hidden_table_schema,
                  ObSchemaGetterGuard &schema_guard,
                  ObMySQLTransaction &trans,
                  ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    common::ObSEArray<uint64_t, 16> child_table_ids;
    const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema.get_foreign_key_infos();
    // get all child table id
    for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
      if (foreign_key_info.parent_table_id_ == orig_table_schema.get_table_id()
          && foreign_key_info.child_table_id_ != orig_table_schema.get_table_id()) {
        if (OB_FAIL(child_table_ids.push_back(foreign_key_info.child_table_id_))) {
        }
      }
    }
    // modify all child table foreign key
    for (int64_t i = 0; OB_SUCC(ret) && i < child_table_ids.count(); i++) {
      uint64_t child_table_id = child_table_ids.at(i);
      if (OB_FAIL(swap_child_table_fk_name(child_table_id,
                                           orig_table_schema,
                                           hidden_table_schema,
                                           schema_guard,
                                           ddl_operator,
                                           trans,
                                           allocator))) {
      }
    }
  }
  return ret;
}

int ObDDLService::build_hidden_index_table_map(
    const ObTableSchema &hidden_table_schema,
    ObSchemaGetterGuard &schema_guard,
    hash::ObHashMap<common::ObString, uint64_t> &new_index_table_map)
{
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  if (OB_FAIL(hidden_table_schema.get_simple_index_infos(simple_index_infos))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
    const ObSimpleTableSchemaV2 *index_table_schema = NULL;
    if (OB_FAIL(schema_guard.get_simple_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
    } else if (OB_ISNULL(index_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(new_index_table_map.set_refactored(index_table_schema->get_table_name_str(),
                       index_table_schema->get_table_id()))) {
    }
  }
  return ret;
}

int ObDDLService::convert_hidden_table_column_ids_by_orig_column_ids(
  const ObTableSchema &orig_table_schema,
  const ObTableSchema &hidden_table_schema,
  const ObColumnNameMap &col_name_map,
  ObIArray<uint64_t> &column_ids) const
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < column_ids.count(); i++) {
    const uint64_t orig_column_id = column_ids.at(i);
    uint64_t &hidden_column_id = column_ids.at(i);
    if (OB_FAIL(get_hidden_table_column_id_by_orig_column_id(orig_table_schema, hidden_table_schema, col_name_map, orig_column_id, hidden_column_id))) {
    } else {
      // do nothing
    }
  }
  return ret;
}

// remove invalid foreign key, caused by drop column and drop fk.
int ObDDLService::get_rebuild_foreign_key_infos(
    const ObAlterTableArg &alter_table_arg,
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    const bool rebuild_child_table_fk,
    ObIArray<ObForeignKeyInfo> &original_fk_infos,
    ObIArray<ObForeignKeyInfo> &rebuild_fk_infos)
{
  int ret = OB_SUCCESS;
  original_fk_infos.reset();
  rebuild_fk_infos.reset();
  if (OB_FAIL(check_inner_stat())) {
  } else {
    const ObSArray<ObIndexArg *> &index_arg_list = alter_table_arg.index_arg_list_;
    const ObIArray<ObForeignKeyInfo> &all_fk_infos = orig_table_schema.get_foreign_key_infos();
    for (int64_t i = 0; OB_SUCC(ret) && i < all_fk_infos.count(); i++) {
      bool need_rebuild = true;
      ObForeignKeyInfo new_fk_info = all_fk_infos.at(i);
      for (int64_t j = 0; OB_SUCC(ret) && need_rebuild && j < index_arg_list.size(); j++) {
        ObIndexArg *index_arg = const_cast<ObIndexArg *>(index_arg_list.at(j));
        if (OB_ISNULL(index_arg)) {
          ret = OB_INVALID_ARGUMENT;
        } else if (ObIndexArg::DROP_FOREIGN_KEY == index_arg->index_action_type_) {
          const ObDropForeignKeyArg *drop_fk_arg = static_cast<ObDropForeignKeyArg *>(index_arg);
          if (0 == (drop_fk_arg->foreign_key_name_).case_compare(new_fk_info.foreign_key_name_)) {
            need_rebuild = false;
          } else {/* do nothing.*/ }
        }
      }
      if (OB_SUCC(ret) && need_rebuild) {
        const int64_t orig_table_id = orig_table_schema.get_table_id();
        
        
        if (new_fk_info.child_table_id_ != orig_table_id && new_fk_info.parent_table_id_ == orig_table_id) {
          need_rebuild = rebuild_child_table_fk;
        } else if (new_fk_info.child_table_id_ == orig_table_id) {
          need_rebuild = !rebuild_child_table_fk;
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      if (OB_FAIL(ret) || !need_rebuild) {
      } else if (OB_FAIL(original_fk_infos.push_back(all_fk_infos.at(i)))) {
      } else if (OB_FAIL(rebuild_fk_infos.push_back(new_fk_info))) {
      } else {/* do nothing. */}
    }
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_foreign_key(
                  ObAlterTableArg &alter_table_arg,
                  const ObTableSchema &orig_table_schema,
                  const ObTableSchema &hidden_table_schema,
                  const bool rebuild_child_table_fk,
                  ObSchemaGetterGuard &schema_guard,
                  ObMySQLTransaction &trans,
                  ObSArray<uint64_t> &cst_ids)
{
  int ret = OB_SUCCESS;

  ObTableSchema inc_table_schema;
  ObArray<ObForeignKeyInfo> original_fk_infos;
  ObArray<ObForeignKeyInfo> rebuild_fk_infos;
  ObColumnNameMap col_name_map;
  common::hash::ObHashMap<ObString, uint64_t> new_index_table_map;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(inc_table_schema.assign(hidden_table_schema))) {
  } else if (OB_FAIL(new_index_table_map.create(16, "HashBucIdxTabMa"))) {
  } else if (OB_FAIL(build_hidden_index_table_map(hidden_table_schema,
                                                  schema_guard,
                                                  new_index_table_map))) {
  } else if (OB_FAIL(get_rebuild_foreign_key_infos(alter_table_arg,
                                                   orig_table_schema,
                                                   hidden_table_schema,
                                                   rebuild_child_table_fk,
                                                   original_fk_infos,
                                                   rebuild_fk_infos))) {
  } else if (OB_FAIL(inc_table_schema.set_foreign_key_infos(rebuild_fk_infos))) {
  } else if (OB_FAIL(col_name_map.init(orig_table_schema, hidden_table_schema, alter_table_arg.alter_table_schema_))) {
  } else {
    ObIArray<ObForeignKeyInfo> &foreign_key_infos = inc_table_schema.get_foreign_key_infos();
    for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
      ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
      const ObForeignKeyInfo &original_fk_info = original_fk_infos.at(i);
      const uint64_t origin_fk_id = foreign_key_info.foreign_key_id_;
      foreign_key_info.foreign_key_id_ = OB_INVALID_ID;

      // add depend table id
      if (original_fk_info.parent_table_id_ != orig_table_schema.get_table_id()) {
        if (!foreign_key_info.is_parent_table_mock_) {
          if (OB_FAIL(inc_table_schema.add_depend_table_id(foreign_key_info.parent_table_id_))) {
          }
        } else if (OB_FAIL(inc_table_schema.add_depend_mock_fk_parent_table_id(foreign_key_info.parent_table_id_))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (original_fk_info.child_table_id_ != orig_table_schema.get_table_id()
              && OB_FAIL(inc_table_schema.add_depend_table_id(foreign_key_info.child_table_id_))) {
      } else if (OB_FAIL(schema_service->fetch_new_constraint_id(foreign_key_info.foreign_key_id_))) {
      } else if (original_fk_info.parent_table_id_ == orig_table_schema.get_table_id()) {
        // update referenced constraint id
        if (FK_REF_TYPE_PRIMARY_KEY == foreign_key_info.fk_ref_type_ ||
            (FK_REF_TYPE_NON_UNIQUE_KEY == foreign_key_info.fk_ref_type_ &&
             foreign_key_info.ref_cst_id_ == orig_table_schema.get_table_id())) {
            if (FK_REF_TYPE_PRIMARY_KEY == foreign_key_info.fk_ref_type_) {
              foreign_key_info.ref_cst_id_ = common::OB_INVALID_ID;
            } else if (FK_REF_TYPE_NON_UNIQUE_KEY == foreign_key_info.fk_ref_type_) {
              foreign_key_info.ref_cst_id_ = hidden_table_schema.get_table_id();
            }
        } else {
          const ObSimpleTableSchemaV2 *orig_index_table_schema = NULL;
          ObString new_index_table_name;
          uint64_t new_ref_cst_id = OB_INVALID_ID;
          if (OB_FAIL(schema_guard.get_simple_table_schema(
                  foreign_key_info.ref_cst_id_, orig_index_table_schema))) {
          } else if (OB_ISNULL(orig_index_table_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(gen_new_index_table_name(
                            orig_index_table_schema->get_table_name_str(),
                            orig_table_schema.get_table_id(),
                            hidden_table_schema.get_table_id(),
                            alter_table_arg.allocator_,
                            new_index_table_name))) {
          } else if (OB_FAIL(new_index_table_map.get_refactored(new_index_table_name,
                            new_ref_cst_id))) {
          } else {
            foreign_key_info.ref_cst_id_ = new_ref_cst_id;
          }
        }
      }
      if (OB_SUCC(ret)) {
        if (original_fk_info.parent_table_id_ == orig_table_schema.get_table_id()) {
          // self-dependent
          if (original_fk_info.child_table_id_ == original_fk_info.parent_table_id_) {
            foreign_key_info.parent_table_id_ = hidden_table_schema.get_table_id();
            foreign_key_info.child_table_id_ = hidden_table_schema.get_table_id();
            if (OB_FAIL(convert_hidden_table_column_ids_by_orig_column_ids(orig_table_schema, hidden_table_schema, col_name_map, foreign_key_info.parent_column_ids_))) {
            } else if (OB_FAIL(convert_hidden_table_column_ids_by_orig_column_ids(orig_table_schema, hidden_table_schema, col_name_map, foreign_key_info.child_column_ids_))) {
            }
          } else {
            foreign_key_info.parent_table_id_ = hidden_table_schema.get_table_id();
            if (OB_FAIL(convert_hidden_table_column_ids_by_orig_column_ids(orig_table_schema, hidden_table_schema, col_name_map, foreign_key_info.parent_column_ids_))) {
            }
          }
        } else {
          foreign_key_info.child_table_id_ = hidden_table_schema.get_table_id();
          if (OB_FAIL(convert_hidden_table_column_ids_by_orig_column_ids(orig_table_schema, hidden_table_schema, col_name_map, foreign_key_info.child_column_ids_))) {
          }
        }
        if (OB_SUCC(ret) && foreign_key_info.validate_flag_ && alter_table_arg.foreign_key_checks_) {
          if (OB_FAIL(cst_ids.push_back(foreign_key_info.foreign_key_id_))) {
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      inc_table_schema.set_in_offline_ddl_white_list(true);
      if (OB_FAIL(ddl_operator.add_table_foreign_keys(hidden_table_schema,
                                                      inc_table_schema,
                                                      trans))) {
      } else {
        ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
        if (OB_FAIL(ddl_operator.update_table_attribute(inc_table_schema,
                                                        trans,
                                                        operation_type))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_hidden_table_foreign_key_in_trans(ObAlterTableArg &alter_table_arg,
                                                            ObSArray<uint64_t> &cst_ids)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObSchemaGetterGuard runtime_schema_guard;
    runtime_schema_guard.set_session_id(alter_table_arg.session_id_);
    const ObTableSchema *orig_table_schema = nullptr;
    const ObTableSchema *hidden_table_schema = nullptr;
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(runtime_schema_guard))) {
    } else if (OB_FAIL(runtime_schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,
                                                        runtime_schema_guard,
                                                        orig_table_schema,
                                                        hidden_table_schema))) {
    } else if (!hidden_table_schema->get_foreign_key_infos().empty()) {
      // not empty means already rebuilt.
    } else if (OB_FAIL(rebuild_hidden_table_foreign_key(alter_table_arg,
                                                        *orig_table_schema,
                                                        *hidden_table_schema,
                                                        false/*rebuild_child_table_fk*/,
                                                        runtime_schema_guard,
                                                        trans,
                                                        cst_ids))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::get_orig_and_hidden_table_schema(
                  const ObAlterTableArg &alter_table_arg,
                  ObSchemaGetterGuard &schema_guard,
                  const ObTableSchema *&orig_table_schema,
                  const ObTableSchema *&hidden_table_schema)
{
  int ret = OB_SUCCESS;
  const int64_t orig_table_id = alter_table_arg.table_id_;
  const int64_t hidden_table_id = alter_table_arg.hidden_table_id_;
  
  
  if (OB_FAIL(schema_guard.get_table_schema( orig_table_id, orig_table_schema))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( hidden_table_id, hidden_table_schema))) {
  } else if (OB_ISNULL(orig_table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_ISNULL(hidden_table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_UNLIKELY(orig_table_schema->get_association_table_id() != hidden_table_schema->get_table_id())) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLService::get_tablets(
    const ObArray<common::ObTabletID> &tablet_ids,
    ObIArray<common::ObTabletID> &tablets,
    ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObArray<ObTabletTablePair> tablet_infos;
  if (OB_FAIL(ObTabletMappingTableOperator::batch_get(trans, tablet_ids, tablet_infos))) {
  } else if (OB_UNLIKELY(tablet_ids.count() != tablet_infos.count())) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); i++) {
    if (OB_FAIL(tablets.push_back(tablet_ids.at(i)))) {
    }
  }
  return ret;
}

int ObDDLService::unbind_hidden_tablets(
    const ObTableSchema &orig_table_schema,
    const ObTableSchema &hidden_table_schema,
    const int64_t schema_version,
    ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  
  ObArray<ObTabletID> orig_tablet_ids;
  ObArray<ObTabletID> hidden_tablet_ids;
  if (OB_FAIL(orig_table_schema.get_tablet_ids(orig_tablet_ids))) {
  } else if (OB_FAIL(hidden_table_schema.get_tablet_ids(hidden_tablet_ids))) {
  } else {
    const int64_t abs_timeout_us = THIS_WORKER.is_timeout_ts_valid() ? THIS_WORKER.get_timeout_ts()
                                                                     : ObTimeUtility::current_time() + config::rpc_timeout();
    if (OB_FAIL(ObTabletBindingMdsHelper::modify_tablet_binding_for_unbind(orig_tablet_ids, hidden_tablet_ids, schema_version, abs_timeout_us, trans))) {
    }
  }
  return ret;
}

int ObDDLSQLTransaction::register_tx_data(const transaction::ObTxDataSourceType &type,
    const char *buf,
    const int64_t buf_len)
{
  int ret = OB_SUCCESS;
  sqlclient::ObISQLConnection *isql_conn = nullptr;
  if (OB_ISNULL(isql_conn = get_connection())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (OB_FAIL(query::ObInnerSQLConnectionAccess::register_multi_data_source(
            isql_conn, type, buf, buf_len))) {
    }
  }
  return ret;
}

int ObDDLService::check_hidden_table_constraint_exist(
    const ObTableSchema *hidden_table_schema,
    const ObTableSchema *orig_table_schema,
    ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  for (ObTableSchema::const_constraint_iterator iter = hidden_table_schema->constraint_begin();
      OB_SUCC(ret) && iter != hidden_table_schema->constraint_end(); ++iter) {
    if (OB_ISNULL(*iter)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const ObString &cst_name = (*iter)->get_constraint_name();
      bool is_check_constraint_name_exist = false;
      const ObConstraint *cst = orig_table_schema->get_constraint(cst_name);
      if (cst == nullptr) { // duplicate name which is not from orig table
        if (OB_FAIL(check_constraint_name_is_exist(schema_guard,
                *hidden_table_schema,
                cst_name,
                false,
                is_check_constraint_name_exist))) {
        } else if (is_check_constraint_name_exist) {
          ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
        }
      }
    }
  }
  return ret;
}

int ObDDLService::swap_orig_and_hidden_table_state(obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    const ObTableSchema *orig_table_schema = NULL;
    const ObTableSchema *hidden_table_schema = NULL;
    HEAP_VARS_2((ObTableSchema, new_orig_table_schema),
                (ObTableSchema, new_hidden_table_schema)) {
      ObSchemaGetterGuard schema_guard;
      ObSArray<ObTableSchema> table_schemas;
      ObSArray<uint64_t> fk_cst_ids;
      ObSEArray<ObAuxTableMetaInfo, 16> orig_simple_index_infos;
      ObSEArray<ObAuxTableMetaInfo, 16> new_simple_index_infos;
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      schema_guard.set_session_id(alter_table_arg.session_id_);
      ObTableLockOwnerID owner_id;
      int64_t refreshed_schema_version = 0;
      if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,
                                                          schema_guard,
                                                          orig_table_schema,
                                                          hidden_table_schema))) {
      } else if (OB_FAIL(orig_table_schema->get_simple_index_infos(
                orig_simple_index_infos))) {
      } else if (OB_FAIL(hidden_table_schema->get_simple_index_infos(
                new_simple_index_infos))) {
      } else if (OB_FAIL(new_orig_table_schema.assign(*orig_table_schema))
                || OB_FAIL(new_hidden_table_schema.assign(*hidden_table_schema))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (0 == hidden_table_schema->get_table_name_str().case_compare(alter_table_arg.alter_table_schema_.get_origin_table_name())) {
        // ignore case sensitivity is expected.
        ret = OB_NO_NEED_UPDATE;
      } else if (OB_FAIL(drop_child_table_fk(alter_table_arg, new_orig_table_schema,
          *hidden_table_schema, schema_guard, trans))) {
      } else if (OB_FAIL(rebuild_hidden_table_foreign_key(alter_table_arg,
          *orig_table_schema, *hidden_table_schema, true/*rebuild_child_table_fk*/, schema_guard, trans, fk_cst_ids))) {
      } else if (OB_FAIL(check_hidden_table_constraint_exist(hidden_table_schema,
                                                            orig_table_schema,
                                                            schema_guard))) {
      } else {
        if (OB_SUCC(ret) && alter_table_arg.need_rebuild_trigger_) {
          if (OB_FAIL(ObPLDDLService::rebuild_triggers_on_hidden_table(*orig_table_schema,
                                                                       *hidden_table_schema,
                                                                       schema_guard,
                                                                       ddl_operator,
                                                                       trans))) {
          }
        }
        // prepare schema
        if (OB_SUCC(ret)) {
          ObTableSchema tmp_schema;
          for (int64_t i = 0; OB_SUCC(ret) && i < orig_simple_index_infos.count(); ++i) {
            const ObTableSchema *index_table_schema = NULL;
            tmp_schema.reset();
            if (OB_FAIL(schema_guard.get_table_schema( orig_simple_index_infos.at(i).table_id_, index_table_schema))) {
            } else if (OB_ISNULL(index_table_schema)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(tmp_schema.assign(*index_table_schema))) {
            } else {
              // modify the state of the all original index tables to hidden
              tmp_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
              if (OB_FAIL(table_schemas.push_back(tmp_schema))) {
              }
            }
          }
          for (int64_t i = 0; OB_SUCC(ret) && i < new_simple_index_infos.count(); ++i) {
            const ObTableSchema *index_table_schema = NULL;
            tmp_schema.reset();
            if (OB_FAIL(schema_guard.get_table_schema( new_simple_index_infos.at(i).table_id_, index_table_schema))) {
            } else if (OB_ISNULL(index_table_schema)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(tmp_schema.assign(*index_table_schema))) {
            } else {
              // modify the state of the all hidden index tables to non-hidden
              tmp_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_NORMAL);
              if (OB_FAIL(table_schemas.push_back(tmp_schema))) {
              }
            }
          }
        }
        if (OB_SUCC(ret)) {
          new_orig_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL);
          new_hidden_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_OFFLINE_DDL);
          if (OB_FAIL(new_orig_table_schema.set_table_name(hidden_table_schema->get_table_name_str()))) {
          } else if (OB_FAIL(new_hidden_table_schema.set_table_name(orig_table_schema->get_table_name_str()))) {
          }
          // in prepare_hidden_table_schema, we clear the session id for hidden table of
          // CTAS tmp table. now, data loading stage is finished, we are ready to swap hidden table
          // with CTAS tmp table. we should exchange the session id property to
          // ensure the new CTAS tmp table has correct state.
          if (OB_FAIL(ret)) {
          } else if (orig_table_schema->is_ctas_tmp_table() &&
              OB_FAIL(swap_ctas_hidden_table_session_id_(
                  *orig_table_schema, *hidden_table_schema, new_orig_table_schema,
                  new_hidden_table_schema))) {
          } else if (OB_FAIL(table_schemas.push_back(new_orig_table_schema)) ||
                     OB_FAIL(table_schemas.push_back(new_hidden_table_schema))) {
          }
        }
        for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
          const ObString *ddl_stmt_str = NULL;
          ObTableSchema &tmp_schema = table_schemas.at(i);
          ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
          tmp_schema.set_in_offline_ddl_white_list(true);
          if (tmp_schema.get_table_id() == orig_table_schema->get_table_id()) {
            ddl_stmt_str = &alter_table_arg.ddl_stmt_str_;
          }
          if (OB_FAIL(ddl_operator.update_table_attribute(tmp_schema,
                                                          trans,
                                                          operation_type,
                                                          ddl_stmt_str))) {
          }
        }
        if (OB_SUCC(ret)) {
          int64_t schema_version = table_schemas[table_schemas.count()-1].get_schema_version();
          if (OB_FAIL(unbind_hidden_tablets(*orig_table_schema, *hidden_table_schema,
              schema_version, trans))) {
          }
        }
        if (OB_SUCC(ret)) {
          if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE, alter_table_arg.task_id_))) {
          } else if (OB_FAIL(ObDDLLock::unlock_for_offline_ddl(orig_table_schema->get_table_id(),
                                                               nullptr/*hidden_tablet_ids_alone*/,
                                                               owner_id,
                                                               trans))) {
          }
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  DEBUG_SYNC(SWAP_ORIG_AND_HIDDEN_TABLE_BEFORE_PUBLISH_SCHEMA);
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  if (OB_NO_NEED_UPDATE == ret) {
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObDDLService::modify_hidden_table_fk_state(obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (alter_table_arg.foreign_key_arg_list_.empty()) {
    // do nothing
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);

    bool to_recyclebin = false;
    const ObTableSchema *hidden_table_schema = NULL;
    ObTableSchema new_hidden_table_schema;
    ObSchemaGetterGuard schema_guard;
    schema_guard.set_session_id(alter_table_arg.session_id_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( alter_table_arg.hidden_table_id_, hidden_table_schema))) {
    } else if (OB_ISNULL(hidden_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else if (OB_FAIL(new_hidden_table_schema.assign(*hidden_table_schema))) {
    } else {
      new_hidden_table_schema.reset_foreign_key_infos(); // must reset, to avoid insert all fk records into all_foreign_key.
      for (int64_t i = 0; OB_SUCC(ret) && i < alter_table_arg.foreign_key_arg_list_.count(); i++) {
        const ObCreateForeignKeyArg &foreign_key_arg = alter_table_arg.foreign_key_arg_list_.at(i);
        if (foreign_key_arg.is_modify_fk_state_) {
          bool is_found = false;
          ObForeignKeyInfo found_foreign_key_info;
          found_foreign_key_info.reset();
          const ObIArray<ObForeignKeyInfo> &foreign_key_infos = hidden_table_schema->get_foreign_key_infos();
          for (int64_t j = 0; OB_SUCC(ret) && !is_found && j < foreign_key_infos.count(); ++j) {
              is_found = 0 == foreign_key_arg.foreign_key_name_.case_compare(foreign_key_infos.at(j).foreign_key_name_) ? true : false;
            if (is_found) {
              if (OB_FAIL(found_foreign_key_info.assign(foreign_key_infos.at(j)))) {
              } else {
                found_foreign_key_info.is_modify_fk_state_ = true;
                if (foreign_key_arg.is_modify_enable_flag_) {
                  found_foreign_key_info.is_modify_enable_flag_ = true;
                  found_foreign_key_info.enable_flag_ = foreign_key_arg.enable_flag_;
                }
                if (foreign_key_arg.is_modify_validate_flag_) {
                  found_foreign_key_info.is_modify_validate_flag_ = true;
                  found_foreign_key_info.validate_flag_ = foreign_key_arg.validate_flag_;
                }
                if (foreign_key_arg.is_modify_rely_flag_) {
                  found_foreign_key_info.is_modify_rely_flag_ = true;
                  found_foreign_key_info.rely_flag_ = foreign_key_arg.rely_flag_;
                }
              }
            }
          }
          if (!is_found) {
            ret = OB_ERR_UNEXPECTED;
          }
          if (OB_SUCC(ret)) {
            if (found_foreign_key_info.child_table_id_ != found_foreign_key_info.parent_table_id_) {
              // If the reference table is itself, there is no need to update sync_versin_for_cascade_table
              if (new_hidden_table_schema.get_table_id() != found_foreign_key_info.parent_table_id_
                && new_hidden_table_schema.get_table_id() != found_foreign_key_info.child_table_id_) {
                ret = OB_ERR_UNEXPECTED;
              } else if (new_hidden_table_schema.get_table_id() == found_foreign_key_info.parent_table_id_
                && OB_FAIL(new_hidden_table_schema.add_depend_table_id(found_foreign_key_info.child_table_id_))) {
              } else if (new_hidden_table_schema.get_table_id() == found_foreign_key_info.child_table_id_) {
                if (!found_foreign_key_info.is_parent_table_mock_) {
                  if (OB_FAIL(new_hidden_table_schema.add_depend_table_id(found_foreign_key_info.parent_table_id_))) {
                  }
                } else if (OB_FAIL(new_hidden_table_schema.add_depend_mock_fk_parent_table_id(found_foreign_key_info.parent_table_id_))) {
                }
              }
            }
            if (OB_FAIL(ret)) {
            } else if (OB_FAIL(new_hidden_table_schema.add_foreign_key_info(found_foreign_key_info))) {
            }
          }
        }
      }
      if (OB_SUCC(ret)) {
        ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
        new_hidden_table_schema.set_in_offline_ddl_white_list(true);
        if (OB_FAIL(alter_table_foreign_keys(*hidden_table_schema, new_hidden_table_schema,
                                            ddl_operator, trans))) {
        } else if (OB_FAIL(ddl_operator.update_table_attribute(
                                        new_hidden_table_schema,
                                        trans,
                                        operation_type))) {
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::modify_hidden_table_not_null_column_state(const obcall::ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  const AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  const bool need_del_stats = false;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);

    const ObTableSchema *orig_table_schema = NULL;
    const ObTableSchema *hidden_table_schema = NULL;
    ObTableSchema new_hidden_table_schema;
    ObSchemaGetterGuard schema_guard;
    schema_guard.set_session_id(alter_table_arg.session_id_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( alter_table_arg.hidden_table_id_, hidden_table_schema))) {
    } else if (OB_ISNULL(hidden_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_table_schema(
                                                     hidden_table_schema->get_association_table_id(),
                                                     orig_table_schema))) {
    } else if (OB_ISNULL(orig_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(new_hidden_table_schema.assign(*hidden_table_schema))) {
    } else {
      ObColumnNameMap col_name_map;
      const ObConstraint *cst = *alter_table_schema.constraint_begin_for_non_const_iter();
      const uint64_t hidden_column_id = *(cst->cst_col_begin());
      if (OB_SUCC(ret)) {
        const ObColumnSchemaV2 *col_schema = new_hidden_table_schema.get_column_schema(hidden_column_id);
        ObColumnSchemaV2 new_col_schema;
        if (OB_ISNULL(col_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(new_col_schema.assign(*col_schema))) {
        } else {
          new_col_schema.set_nullable(false);
          new_col_schema.drop_not_null_cst();
          new_hidden_table_schema.set_in_offline_ddl_white_list(true);
          ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
          bool for_view = false;
          if (OB_FAIL(new_hidden_table_schema.alter_column(new_col_schema, ObTableSchema::CHECK_MODE_ONLINE, for_view))) {
          } else if (OB_FAIL(ddl_operator.update_single_column(trans,
                                                              *hidden_table_schema,
                                                              new_hidden_table_schema,
                                                              new_col_schema,
                                                              need_del_stats))) {
          } else if (OB_FAIL(ddl_operator.drop_table_constraints(*hidden_table_schema,
                                                                                    alter_table_schema,
                                                                                    new_hidden_table_schema,
                                                                                    trans))) {
          } else if (OB_FAIL(ddl_operator.update_table_attribute(new_hidden_table_schema, trans, operation_type))) {
          }
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  DEBUG_SYNC(MODIFY_HIDDEN_TABLE_NOT_NULL_COLUMN_STATE_BEFORE_PUBLISH_SCHEMA);
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  return ret;
}

int ObDDLService::cleanup_garbage(ObAlterTableArg &alter_table_arg)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    bool to_recyclebin = false;
    const ObTableSchema *old_orig_table_schema = NULL;
    const ObTableSchema *old_hidden_table_schema = NULL;
    const ObTableSchema *orig_table_schema = NULL;
    const ObTableSchema *hidden_table_schema = NULL;
    HEAP_VARS_2((ObTableSchema, new_orig_table_schema),
                (ObTableSchema, new_hidden_table_schema)) {
      ObSchemaGetterGuard schema_guard;
      schema_guard.set_session_id(alter_table_arg.session_id_);
      int64_t refreshed_schema_version = 0;
      bool ddl_succ = false;
      if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (OB_FAIL(get_orig_and_hidden_table_schema(alter_table_arg,  /* get orig_table_schema through its name, thus the hidden_table_schema is orign table schema */
                                                          schema_guard,
                                                          orig_table_schema,
                                                          hidden_table_schema))) {
      } else {
        const ObString &orig_table_name = alter_table_arg.alter_table_schema_.get_origin_table_name();
        // ignore case sensitivity is expected.
        if (0 == orig_table_schema->get_table_name_str().case_compare(orig_table_name)) {
          ddl_succ = false;
        } else if (0 == hidden_table_schema->get_table_name_str().case_compare(orig_table_name)) {
          ddl_succ = true;
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      if (OB_SUCC(ret)) {
        if (ddl_succ) {
          if (OB_FAIL(new_orig_table_schema.assign(*hidden_table_schema))
                || OB_FAIL(new_hidden_table_schema.assign(*orig_table_schema))) {
          }
        } else {
          if (OB_FAIL(new_orig_table_schema.assign(*orig_table_schema))
                || OB_FAIL(new_hidden_table_schema.assign(*hidden_table_schema))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        // if the previous step fails, the newly created hidden table should be deleted.
        // if the previous steps are successful, the original table is changed to a hidden table
        // so regardless of success or failure, only need to delete the hidden table
        new_hidden_table_schema.set_association_table_id(OB_INVALID_ID);
        new_hidden_table_schema.set_in_offline_ddl_white_list(true);
        if (!ddl_succ) {
          if (OB_FAIL(unbind_hidden_tablets(*orig_table_schema, *hidden_table_schema,
              OB_INVALID_VERSION, trans))) {
          }
        } else {
          // previous step succeeds, no need to unbind
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(lock_table(trans, new_hidden_table_schema))) {
        } else if (OB_FAIL(drop_table_in_trans(schema_guard,
                                        new_hidden_table_schema,
                                        false,
                                        new_hidden_table_schema.is_index_table(),
                                        to_recyclebin,
                                        NULL,
                                        &trans,
                                        NULL,
                                        NULL))) {
        } else {
          // update table state flag
          ObSchemaOperationType operation_type = OB_DDL_ALTER_TABLE;
          new_orig_table_schema.set_association_table_id(OB_INVALID_ID);
          new_orig_table_schema.set_table_state_flag(ObTableStateFlag::TABLE_STATE_NORMAL);
          new_orig_table_schema.set_in_offline_ddl_white_list(true);
          if (OB_FAIL(ddl_operator.update_table_attribute(
                                  new_orig_table_schema,
                                  trans,
                                  operation_type))) {
          }
        }
        if (OB_SUCC(ret)) {
          ObTableLockOwnerID owner_id;
          if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                  alter_table_arg.task_id_))) {
          } else if (OB_FAIL(ObDDLLock::unlock_for_offline_ddl(orig_table_schema->get_table_id(),
                                                               nullptr/*hidden_tablet_ids_alone*/,
                                                               owner_id,
                                                               trans))) {
          }
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  int tmp_ret = OB_SUCCESS;
  if (OB_FAIL(ret)) {
  } else if (OB_SUCCESS != (tmp_ret = publish_schema())) {
  }
  if (OB_SUCC(ret)) {
    ret = tmp_ret;
  }
  if (OB_NO_NEED_UPDATE == ret) {
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObDDLService::get_last_schema_version(int64_t &last_schema_version)
{
  int ret = OB_SUCCESS;
  auto *tsi_oper = GET_TSI(share::schema::TSILastOper);
  if (OB_ISNULL(tsi_oper)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    last_schema_version = tsi_oper->last_operation_schema_version_;
    if (OB_INVALID_VERSION == last_schema_version) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObDDLService::check_based_schema_objects(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const obcall::ObDDLArg &arg)
{
  int ret = OB_SUCCESS;
  int64_t schema_version = OB_INVALID_VERSION;

  if (arg.is_need_check_based_schema_objects()) {
    for (int64_t i = 0; OB_SUCC(ret) && (i < arg.based_schema_object_infos_.count()); ++i) {
      const ObBasedSchemaObjectInfo &info = arg.based_schema_object_infos_.at(i);
      if (OB_FAIL(schema_guard.get_schema_version(
          info.schema_type_,
          info.schema_id_,
          schema_version))) {
      } else if (OB_INVALID_VERSION == schema_version) {
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
      } else if (schema_version != info.schema_version_) {
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
      }
    }
  }

  return ret;
}
int ObDDLService::truncate_table(const ObTruncateTableArg &arg,
                                 const obcall::ObDDLRes &ddl_res,
                                 const SCN &frozen_scn)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  schema_guard.set_session_id(arg.session_id_);
  ObSchemaService *schema_service = NULL;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);
  ObDDLSQLTransaction trans(schema_service_);
  
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
  } else {
    schema_service = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (arg.database_name_.empty()
        || arg.table_name_.empty()) {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_SUCC(ret)) {
      const ObTableSchema *orig_table_schema = NULL;
      bool is_index = false;
      bool is_db_in_recyclebin = false;
      if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_,
              arg.table_name_, is_index, orig_table_schema))) {
      } else if (NULL == orig_table_schema) {
        ret = OB_TABLE_NOT_EXIST;
        ObCStringHelper helper;
        LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
      } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(orig_table_schema->get_database_id(), is_db_in_recyclebin))) {
      } else if (orig_table_schema->is_in_recyclebin() || is_db_in_recyclebin) {
        ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
      } else if (orig_table_schema->is_index_table() || orig_table_schema->is_aux_lob_table()) {
        ret = OB_NOT_SUPPORTED;
      } else if (!orig_table_schema->is_user_table() && !orig_table_schema->is_tmp_table()) {
        if (orig_table_schema->is_sys_table()) {
          ret = OB_NOT_SUPPORTED;
        } else {
          ret = OB_TABLE_NOT_EXIST;
          ObCStringHelper helper;
          LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
        }
      } else if (OB_FAIL(check_enable_sys_table_ddl(*orig_table_schema, OB_DDL_TRUNCATE_TABLE_CREATE))) {
      } else if (!orig_table_schema->check_can_do_ddl()) {
        ret = OB_NOT_SUPPORTED;
      } else { // else-start

        if (OB_SUCC(ret) && arg.foreign_key_checks_) {
          // When truncate table, check whether the table being truncate is the parent table
          // of the foreign key constraint
          // if it is parent table, not allow truncate
          if (orig_table_schema->is_parent_table()) {
            char *err_desciption_buf = NULL;
            int64_t err_desciption_buf_len = OB_MAX_VARCHAR_LENGTH;
            int64_t pos = 0;
            // Check if it is self-referential
            if (orig_table_schema->is_child_table()) {
              const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema->get_foreign_key_infos();
              FOREACH_CNT_X(foreign_key_info, foreign_key_infos, OB_SUCC(ret)) {
                if (orig_table_schema->get_table_id() != foreign_key_info->child_table_id_) {
                  // Not self-referencing, truncate is not allowed
                  // Need to set the error code to OB_ERR_TRUNCATE_ILLEGAL_FK
                  if (OB_ISNULL(err_desciption_buf = static_cast<char *>(allocator.alloc(err_desciption_buf_len)))) {
                    ret = OB_ALLOCATE_MEMORY_FAILED;
                    SERVER_LOG(ERROR, "fail to alloc table_def_buf", K(ret));
                  } else if(OB_FAIL(fill_truncate_table_fk_err_msg(*foreign_key_info,
                                                                   schema_guard,
                                                                   *orig_table_schema,
                                                                   err_desciption_buf,
                                                                   err_desciption_buf_len,
                                                                   pos))) {
                  } else {
                    ret = OB_ERR_TRUNCATE_ILLEGAL_FK;
                    ObString truncate_table_err_desciption(static_cast<int32_t>(pos), static_cast<int32_t>(pos), err_desciption_buf);
                    LOG_USER_ERROR(OB_ERR_TRUNCATE_ILLEGAL_FK, truncate_table_err_desciption.length(), truncate_table_err_desciption.ptr());
                  }
                } else { } // do-nothing This table is only its own parent table in self-reference, and can be truncate
              }
            } else {
              // Need to set the error code to OB_ERR_TRUNCATE_ILLEGAL_FK
              const ObIArray<ObForeignKeyInfo> &foreign_key_infos = orig_table_schema->get_foreign_key_infos();
              FOREACH_CNT_X(foreign_key_info, foreign_key_infos, OB_SUCC(ret)) {
                if (orig_table_schema->get_table_id() == foreign_key_info->parent_table_id_) {
                  if (OB_UNLIKELY(NULL == (err_desciption_buf = static_cast<char *>(allocator.alloc(err_desciption_buf_len))))) {
                    ret = OB_ALLOCATE_MEMORY_FAILED;
                    SERVER_LOG(ERROR, "fail to alloc table_def_buf", K(ret));
                  } else if (OB_FAIL(fill_truncate_table_fk_err_msg(*foreign_key_info,
                                                                    schema_guard,
                                                                    *orig_table_schema,
                                                                    err_desciption_buf,
                                                                    err_desciption_buf_len,
                                                                    pos))) {
                  } else {
                    ret = OB_ERR_TRUNCATE_ILLEGAL_FK;
                    ObString truncate_table_err_desciption(static_cast<int32_t>(pos), static_cast<int32_t>(pos), err_desciption_buf);
                    LOG_USER_ERROR(OB_ERR_TRUNCATE_ILLEGAL_FK, truncate_table_err_desciption.length(), truncate_table_err_desciption.ptr());
                  }
                }
              }
            }
          }
        }

        // lock table when drop data table
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(lock_table(trans, *orig_table_schema))) {
        }

        if (OB_SUCC(ret)) {
          ObSArray<ObTableSchema> table_schemas;
          ObSArray<ObRecycleObject> index_recycle_objs;
          const uint64_t old_table_id = orig_table_schema->get_table_id();
          const bool has_referencing_foreign_keys = orig_table_schema->is_parent_table();
          hash::ObHashMap<uint64_t, uint64_t> recreated_table_ids;
          uint64_t new_table_id = OB_INVALID_ID;
          ObTableSchema new_table_schema;
          if (OB_FAIL(new_table_schema.assign(*orig_table_schema))) {
          } else if (OB_FAIL(delete_unused_columns_and_redistribute_schema(*orig_table_schema,
            false/*need_redistribute_column_id, to avoid column_id mismatched between data table and index ones.*/,
            new_table_schema))) {
          } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
          } else if (has_referencing_foreign_keys
                     && (OB_FAIL(recreated_table_ids.create(16, "TruncFkIds"))
                         || OB_FAIL(recreated_table_ids.set_refactored(old_table_id, new_table_id)))) {
            LOG_WARN("failed to record truncated table id", KR(ret), K(old_table_id), K(new_table_id));
          } else {
            new_table_schema.set_table_id(new_table_id);
            // reset auto increment after truncate table
            new_table_schema.set_auto_increment(1);
            if (OB_FAIL(table_schemas.push_back(new_table_schema))) {
            }
          }
          //reconstruct index schema
          if (OB_SUCC(ret)) {
            ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
            if (OB_FAIL(orig_table_schema->get_simple_index_infos(
                        simple_index_infos))) {
            }
            for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
              const ObTableSchema *index_table_schema = NULL;
              if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
              } else if (OB_ISNULL(index_table_schema)) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                ObString index_name;
                ObString new_index_table_name;
                ObTableSchema new_index_schema;
                if (OB_FAIL(new_index_schema.assign(*index_table_schema))) {
                } else if (OB_FAIL(ObTableSchema::get_index_name(allocator,
                        orig_table_schema->get_table_id(), index_table_schema->get_table_name_str(),
                        index_name))) {
                  const ObString &index_table_name = index_table_schema->get_table_name_str();
                  uint64_t orig_tid = orig_table_schema->get_table_id();
                } else if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                        new_table_id,
                        index_name,
                        new_index_table_name))) {
                } else {
                  uint64_t new_idx_tid = OB_INVALID_ID;
                  if (OB_FAIL(schema_service->fetch_new_table_id(new_idx_tid))) {
                  } else if (has_referencing_foreign_keys
                             && OB_FAIL(recreated_table_ids.set_refactored(
                                 index_table_schema->get_table_id(), new_idx_tid))) {
                    LOG_WARN("failed to record truncated index id", KR(ret),
                             "old_index_id", index_table_schema->get_table_id(), K(new_idx_tid));
                  } else {
                    new_index_schema.set_table_id(new_idx_tid);
                    new_index_schema.set_data_table_id(new_table_id);
                    // The index table generated by truncate is empty, set directly to AVAILABLE
                    new_index_schema.set_index_status(INDEX_STATUS_AVAILABLE);
                    if (new_index_schema.is_in_recyclebin()) {
                      new_index_schema.set_table_name(index_table_schema->get_table_name_str());
                      ObArray<ObRecycleObject> recycle_objs;
                      ObRecycleObject::RecycleObjType recycle_type = ObRecycleObject::get_type_by_table_schema(new_index_schema);
                      if (OB_FAIL(schema_service->fetch_recycle_object(new_index_schema.get_table_name_str(),
                              recycle_type,
                              trans,
                              recycle_objs))) {
                      } else if (recycle_objs.size() != 1) {
                        ret = OB_ERR_UNEXPECTED;
                      } else {
                        ObRecycleObject &recycle_obj = recycle_objs.at(0);
                        if (OB_FAIL(index_recycle_objs.push_back(recycle_obj))) {
                        }
                      }
                    } else {
                      new_index_schema.set_table_name(new_index_table_name);
                    }
                    if (OB_FAIL(table_schemas.push_back(new_index_schema))) {
                    }
                  }
                }
              }
            } //end for
          }
          if (OB_SUCC(ret) && has_referencing_foreign_keys) {
            // The recreated table carries both self-referencing and incoming foreign keys.
            ObIArray<ObForeignKeyInfo> &foreign_keys = table_schemas.at(0).get_foreign_key_infos();
            for (int64_t i = 0; OB_SUCC(ret) && i < foreign_keys.count(); ++i) {
              ObForeignKeyInfo &fk = foreign_keys.at(i);
              if (fk.parent_table_id_ == old_table_id && OB_INVALID_ID != fk.ref_cst_id_) {
                uint64_t new_ref_cst_id = OB_INVALID_ID;
                if (OB_FAIL(recreated_table_ids.get_refactored(fk.ref_cst_id_, new_ref_cst_id))) {
                  LOG_WARN("failed to find recreated foreign key target", KR(ret), K(fk));
                } else {
                  fk.ref_cst_id_ = new_ref_cst_id;
                }
              }
            }
          }
          if (OB_FAIL(ret)) {
          } else if (new_table_schema.has_lob_column(true/*ignore_unused_column*/)) {
            ObLobMetaBuilder lob_meta_builder(*this);
            ObLobPieceBuilder lob_data_builder(*this);
            const uint64_t new_table_id = OB_INVALID_ID;
            ObTableSchema lob_meta_schema;
            ObTableSchema lob_piece_schema;
            if (OB_FAIL(lob_meta_builder.generate_aux_lob_meta_schema(
                schema_service, new_table_schema, new_table_id, lob_meta_schema, false))) {
            } else if (OB_FAIL(table_schemas.push_back(lob_meta_schema))) {
            } else if (OB_FAIL(lob_data_builder.generate_aux_lob_piece_schema(
                       schema_service, new_table_schema, new_table_id, lob_piece_schema, false))) {
            } else if (OB_FAIL(table_schemas.push_back(lob_piece_schema))) {
            } else {
              table_schemas.at(0).set_aux_lob_meta_tid(lob_meta_schema.get_table_id());
              table_schemas.at(0).set_aux_lob_piece_tid(lob_piece_schema.get_table_id());
            }
          }

          if (FAILEDx(generate_object_id_for_partition_schemas(table_schemas))) {
          } else if (OB_FAIL(generate_tables_tablet_id(table_schemas))) {
          }
          //check table
          if (OB_SUCC(ret)) {
            if (OB_FAIL(truncate_table_in_trans(arg, *orig_table_schema, table_schemas, index_recycle_objs, schema_guard, trans, &arg.ddl_stmt_str_, arg.database_name_))) {
            } else if (OB_FAIL(publish_schema())) {
            }
          }
        }
      } // else-end
    }
  }
  allocator.clear();
  return ret;
}

// description: when error code is OB_ERR_TRUNCATE_ILLEGAL_FK, print error
// Because there are very detailed error messages in mysql mode when truncate a parent table with foreign key constraints,
// so in order to be compatible with mysql, the following interface is used to generate error messages
//
// @param [in] foreign_key_info    ObForeignKeyInfo
// @param [in] schema_guard        ObSchemaGetterGuard
// @param [in] buf                 print buff
// @param [in] buf_len             OB_MAX_VARCHAR_LENGTH
// @param [in] pos                 eror info last byte offset
//
// @return oceanbase error code defined in lib/ob_errno.def
int ObDDLService::fill_truncate_table_fk_err_msg(const ObForeignKeyInfo &foreign_key_info,
                                                 ObSchemaGetterGuard &schema_guard,
                                                 const ObTableSchema &parent_table_schema,
                                                 char *buf,
                                                 const int64_t &buf_len,
                                                 int64_t &pos) const
{
  int ret = OB_SUCCESS;
  ObSchemaPrinter schema_printer(schema_guard);
  const ObDatabaseSchema *parent_db_schema = NULL;
  const ObDatabaseSchema *child_db_schema = NULL;
  const ObTableSchema *child_table_schema = NULL;
  
  if (OB_FAIL(schema_guard.get_table_schema( foreign_key_info.child_table_id_, child_table_schema))) {
  } else if (NULL == child_table_schema) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_guard.get_database_schema( child_table_schema->get_database_id(), child_db_schema))) {
  } else if (NULL == child_db_schema) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "(`%s`.`%s`, ", child_db_schema->get_database_name(),
                                     child_table_schema->get_table_name()))) {
    // print "(`child_db_name`.`child_table_name`, "
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "CONSTRAINT "))) {
  } else if (!foreign_key_info.foreign_key_name_.empty() &&
             OB_FAIL(databuff_printf(buf, buf_len, pos, "`%.*s` ",
                                     foreign_key_info.foreign_key_name_.length(),
                                     foreign_key_info.foreign_key_name_.ptr()))) {
    // print "`constraint_name` "
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "FOREIGN KEY ("))) {
  } else if (OB_FAIL(schema_printer.print_column_list(*child_table_schema, foreign_key_info.child_column_ids_, buf, buf_len, pos))) {
    // print "child table foreign key column list", eg: "`c1`, `c2`"
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, ") REFERENCES "))) {
  } else if (OB_FAIL(schema_guard.get_database_schema( parent_table_schema.get_database_id(), parent_db_schema))) {
    SHARE_SCHEMA_LOG(WARN, "failed to get database", K(ret), K(parent_table_schema.get_database_id()));
  } else if(OB_FAIL(databuff_printf(buf, buf_len, pos, "`%s`.`%s` (", parent_db_schema->get_database_name(), parent_table_schema.get_table_name()))) {
  } else if (OB_FAIL(schema_printer.print_column_list(parent_table_schema, foreign_key_info.parent_column_ids_, buf, buf_len, pos))) {
    // print "parent table foreign key column list" and "))", eg: "`c1`, `c2`))"
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "))"))) {
  }
  return ret;
}

int ObDDLService::fill_truncate_table_fk_err_msg_without_schema_guard(const ObForeignKeyInfo &foreign_key_info,
                                                                      const ObTableSchema &parent_table_schema,
                                                                      const ObRefreshSchemaStatus &schema_status,
                                                                      ObMySQLTransaction &trans,
                                                                      char *buf,
                                                                      const int64_t &buf_len,
                                                                      int64_t &pos) const
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  ObSchemaFetcher schema_fetcher;
  ObSchemaPrinter schema_printer(schema_guard);
  ObArenaAllocator allocator("FillFkErrMsg");
  ObTableSchema child_table_schema;
  ObArray<ObDatabaseSchema> child_db_array;
  ObArray<ObDatabaseSchema> parent_db_array;
  const int64_t table_id = foreign_key_info.child_table_id_;
  
  ObSchemaService *schema_service = NULL;
  if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->get_full_table_schema_from_inner_table(schema_status, table_id,
                                    child_table_schema, allocator, trans))) {
  } else if (OB_FAIL(schema_service->get_db_schema_from_inner_table(schema_status, child_table_schema.get_database_id(), child_db_array, trans))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "(`%s`.`%s`, ", child_db_array.at(0).get_database_name(),
                                     child_table_schema.get_table_name()))) {
    // print "(`child_db_name`.`child_table_name`, "
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "CONSTRAINT "))) {
  } else if (!foreign_key_info.foreign_key_name_.empty() &&
             OB_FAIL(databuff_printf(buf, buf_len, pos, "`%.*s` ",
                                     foreign_key_info.foreign_key_name_.length(),
                                     foreign_key_info.foreign_key_name_.ptr()))) {
    // print "`constraint_name` "
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "FOREIGN KEY ("))) {
  } else if (OB_FAIL(schema_printer.print_column_list(child_table_schema, foreign_key_info.child_column_ids_, buf, buf_len, pos))) {
    // print "child table foreign key column list", eg: "`c1`, `c2`"
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, ") REFERENCES "))) {
  } else if (OB_FAIL(schema_service->get_db_schema_from_inner_table(schema_status, parent_table_schema.get_database_id(), parent_db_array, trans))) {
  } else if(OB_FAIL(databuff_printf(buf, buf_len, pos, "`%s`.`%s` (", parent_db_array.at(0).get_database_name(), parent_table_schema.get_table_name()))) {
  } else if (OB_FAIL(schema_printer.print_column_list(parent_table_schema, foreign_key_info.parent_column_ids_, buf, buf_len, pos))) {
    // print "parent table foreign key column list" and "))", eg: "`c1`, `c2`))"
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "))"))) {
  }
  return ret;
}

//the first schema in new_schemas is data table schema
//other is the index table schema
//only used create table like
int ObDDLService::rebuild_table_schema_with_new_id(const ObTableSchema &orig_table_schema,
                                                   const ObDatabaseSchema &new_database_schema,
                                                   const ObString &new_table_name,
                                                   const int64_t session_id,
                                                   const share::schema::ObTableType table_type_,
                                                   ObSchemaService &schema_service,
                                                   ObIArray<ObTableSchema> &new_schemas,
                                                   ObArenaAllocator &allocator,
                                                   const uint64_t define_user_id,
                                                   const bool delete_unused_columns,
                                                   const bool preserve_constraint_names)
{
  int ret = OB_SUCCESS;
  uint64_t orig_tid = orig_table_schema.get_table_id();
  uint64_t new_table_id = OB_INVALID_ID;
  ObSchemaGetterGuard schema_guard;
  
  ObTableSchema new_table_schema;

  if (OB_FAIL(new_table_schema.assign(orig_table_schema))) {
  } else if (delete_unused_columns
             && OB_FAIL(delete_unused_columns_and_redistribute_schema(orig_table_schema,
               false/*need_redistribute_column_id, to avoid column_id mismatched between data table and index ones.*/,
               new_table_schema))) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service.fetch_new_table_id(new_table_id))) {
  } else {
    new_table_schema.set_table_id(new_table_id);
    new_table_schema.set_table_name(new_table_name);
    new_table_schema.set_database_id(new_database_schema.get_database_id());
    new_table_schema.set_define_user_id(define_user_id);
    new_table_schema.reset_foreign_key_infos();
    new_table_schema.reset_trigger_list();
    if (new_table_schema.has_constraint()) {
      ObTableSchema::const_constraint_iterator iter = new_table_schema.constraint_begin();
      ObTableSchema::const_constraint_iterator iter_last = iter;
      ObString new_constraint_name;
      bool is_constraint_name_exist = false;
      for (; OB_SUCC(ret) && iter != new_table_schema.constraint_end();++iter) {
        (*iter)->set_table_id(new_table_id);
        if (!preserve_constraint_names) {
          // FORK TABLE can target the source database, where names would collide.
          do {
            if (OB_FAIL(ObTableSchema::create_cons_name_automatically(
                        new_constraint_name, new_table_name, allocator,
                        (*iter)->get_constraint_type()))) {
            } else if (OB_UNLIKELY(0 == new_constraint_name.case_compare((*iter_last)->get_constraint_name_str()))) {
              is_constraint_name_exist = true;
            } else if (OB_FAIL(check_constraint_name_is_exist(
                               schema_guard, new_table_schema, new_constraint_name, false, is_constraint_name_exist))) {
            }
          } while (OB_SUCC(ret) && is_constraint_name_exist);
          if (OB_SUCC(ret)) {
            (*iter)->set_constraint_name(new_constraint_name);
            (*iter)->set_name_generated_type(GENERATED_TYPE_SYSTEM);
          }
        }
        iter_last = iter;
      }
    }
    if (orig_table_schema.is_sys_table() || orig_table_schema.is_vir_table()) {
      new_table_schema.set_table_type(USER_TABLE);
    } else if (orig_table_schema.is_sys_view()) {
      new_table_schema.set_table_type(USER_VIEW);
    }
    if (new_table_schema.is_user_table() && TMP_TABLE == table_type_) {
      new_table_schema.set_table_type(table_type_);
      new_table_schema.set_session_id(session_id);
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(new_schemas.push_back(new_table_schema))) {
    }
  }

  if (OB_SUCC(ret)) {
    //reconstruct index schema
    ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
    ObSArray<ObTableSchema> shared_schema_array;
    ObSArray<ObTableSchema> domain_schema_array;
    ObSArray<ObTableSchema> aux_schema_array;

    if (OB_FAIL(new_table_schema.get_simple_index_infos(
                simple_index_infos))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
      const ObTableSchema *index_table_schema = NULL;
      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(i).table_id_, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (index_table_schema->is_in_recyclebin() ||
                 INDEX_STATUS_AVAILABLE != index_table_schema->get_index_status()) {
        continue;
      } else {
        ObString index_name;
        ObString new_index_table_name;
        HEAP_VAR(ObTableSchema, new_index_schema) {
          if (OB_FAIL(new_index_schema.assign(*index_table_schema))) {
          } else if (OB_FAIL(ObTableSchema::get_index_name(allocator,
              orig_table_schema.get_table_id(), index_table_schema->get_table_name_str(),
              index_name))) {
            const ObString &index_table_name = index_table_schema->get_table_name_str();
          } else if (OB_FAIL(ObTableSchema::build_index_table_name(allocator,
                                                                   new_table_id,
                                                                   index_name,
                                                                   new_index_table_name))) {
          } else {
            uint64_t new_idx_tid = OB_INVALID_ID;
            if (OB_FAIL(schema_service.fetch_new_table_id(new_idx_tid))) {
            } else {
              new_index_schema.set_table_id(new_idx_tid);
              new_index_schema.set_data_table_id(new_table_id);
              new_index_schema.set_table_name(new_index_table_name);
              new_index_schema.set_database_id(new_database_schema.get_database_id());
              //create table like, index always is valid
              new_index_schema.set_index_status(INDEX_STATUS_AVAILABLE);

              const ObIndexType index_type = new_index_schema.get_index_type();
              if (new_index_schema.is_rowkey_doc_id() ||
                  new_index_schema.is_doc_id_rowkey() ||
                  new_index_schema.is_vec_rowkey_vid_type() ||
                  new_index_schema.is_vec_vid_rowkey_type()) {
                if (OB_FAIL(shared_schema_array.push_back(new_index_schema))) {
                }
              } else if (new_index_schema.is_fts_index_aux() ||
                         new_index_schema.is_multivalue_index_aux() ||
                         new_index_schema.is_vec_domain_index()) {
                if (OB_FAIL(domain_schema_array.push_back(new_index_schema))) {
                }
              } else if (share::schema::is_fts_doc_word_aux(index_type) ||
                         share::schema::is_vec_index_id_type(index_type) ||
                         share::schema::is_vec_index_snapshot_data_type(index_type) ||
                         share::schema::is_built_in_vec_ivf_index(index_type) ||
                         share::schema::is_hybrid_vec_index_embedded_type(index_type)) {
                if (OB_FAIL(aux_schema_array.push_back(new_index_schema))) {
                }
              } else if (OB_FAIL(new_schemas.push_back(new_index_schema))) {
              }
            }
          }
        }
      }
    } //end for

    if (OB_SUCC(ret) && !domain_schema_array.empty()) {
      bool need_doc_id = false;
      bool need_vid = false;
      if (OB_FAIL(ObFtsIndexBuilderUtil::check_need_doc_id(new_table_schema, need_doc_id))) {
      } else if (OB_FAIL(ObVectorIndexUtil::check_need_vid(new_table_schema, need_vid))) {
      } else if (OB_FAIL(ObDomainIndexBuilderUtil::retrieve_complete_domain_index(shared_schema_array,
                                                                                  domain_schema_array,
                                                                                  aux_schema_array,
                                                                                  allocator,
                                                                                  new_table_id,
                                                                                  new_schemas,
                                                                                  need_doc_id,
                                                                                  need_vid))) {
      }
    }

    if (OB_FAIL(ret)) {
    } else if (new_table_schema.has_lob_column(true/*ignore_unused_column*/)) {
      ObLobMetaBuilder lob_meta_builder(*this);
      ObLobPieceBuilder lob_data_builder(*this);
      const uint64_t new_table_id = OB_INVALID_ID;
      HEAP_VARS_2((ObTableSchema, lob_meta_schema), (ObTableSchema, lob_piece_schema)) {
        if (OB_FAIL(lob_meta_builder.generate_aux_lob_meta_schema(
                    &schema_service, new_table_schema, new_table_id, lob_meta_schema, false))) {
        } else if (OB_FAIL(new_schemas.push_back(lob_meta_schema))) {
        } else if (OB_FAIL(lob_data_builder.generate_aux_lob_piece_schema(
                   &schema_service, new_table_schema, new_table_id, lob_piece_schema, false))) {
        } else if (OB_FAIL(new_schemas.push_back(lob_piece_schema))) {
        } else {
          new_schemas.at(0).set_aux_lob_meta_tid(lob_meta_schema.get_table_id());
          new_schemas.at(0).set_aux_lob_piece_tid(lob_piece_schema.get_table_id());
        }
      }
    }
  }
  return ret;
}

// Delete index information and write to system tables in a transaction.
// If sql_trans is NULL, you need to create a transaction inside the function
int ObDDLService::drop_table_in_trans(
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &table_schema,
    const bool is_rebuild_index,
    const bool is_index,
    const bool to_recyclebin,
    const ObString *ddl_stmt_str,
    ObMySQLTransaction *sql_trans,
    DropTableIdHashSet *drop_table_set,
    ObMockFKParentTableSchema *mock_fk_parent_table_ptr, /* will use it when drop a fk_parent_table */
    const bool delete_priv)
{
  int ret = OB_SUCCESS;
  UNUSED(is_index);
  if (OB_FAIL(check_inner_stat())) {
  }
  //do drop table in trans
  if (OB_SUCC(ret)) {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction tmp_trans(schema_service_);
    ObMySQLTransaction &trans = OB_ISNULL(sql_trans) ? tmp_trans : *sql_trans;
    
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(sql_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("start transaction failed", KR(ret), K(refreshed_schema_version));
    } else if (!table_schema.is_aux_table()) {
      if (OB_FAIL((drop_aux_table_in_drop_table(trans, ddl_operator, schema_guard,
          table_schema, USER_INDEX, to_recyclebin)))) {
      } else if (OB_FAIL((drop_aux_table_in_drop_table(trans, ddl_operator, schema_guard,
          table_schema, AUX_LOB_META, to_recyclebin)))) {
      } else if (OB_FAIL((drop_aux_table_in_drop_table(trans, ddl_operator, schema_guard,
          table_schema, AUX_LOB_PIECE, to_recyclebin)))) {
      } else if (OB_FAIL(ObPLDDLService::drop_trigger_in_drop_table(trans,
                                                                    ddl_operator,
                                                                    schema_guard,
                                                                    table_schema,
                                                                    to_recyclebin))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (to_recyclebin && !table_schema.is_index_table()
          && !is_inner_table(table_schema.get_table_id())
          && !table_schema.is_aux_lob_table()) { // index/aux_lob and inner tables will drop directly
        if (OB_FAIL(ddl_operator.drop_table_to_recyclebin(table_schema,
                                                          schema_guard,
                                                          trans,
                                                          ddl_stmt_str))) {
        }
      } else {
        if (!is_rebuild_index && table_schema.is_index_table()) {
          ObTableSchema tmp_schema;
          tmp_schema.reset();
          if (OB_FAIL(ddl_operator.drop_inner_generated_index_column(
                      trans, schema_guard, table_schema, tmp_schema))) {
          }
        }
        if (OB_SUCC(ret) && OB_FAIL(ddl_operator.drop_table(
                                    table_schema, trans, ddl_stmt_str,
                                    false/*is_truncate_table*/, drop_table_set, false, delete_priv))) {
        }
      }
    }
    // deal with mock_fk_parent_table in drop_table begin
    ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
    // If table dropped is child table which has mock parent tables, will gen_mock_fk_parent_tables_for_drop_fks
    if (OB_SUCC(ret) && table_schema.get_foreign_key_real_count() > 0) {
      const ObIArray<ObForeignKeyInfo> &foreign_key_infos = table_schema.get_foreign_key_infos();
      ObArray<const ObForeignKeyInfo*> parent_table_mock_foreign_key_info_array;
      ObArray<const ObMockFKParentTableSchema*> mock_fk_parent_table_schema_ptr_array;
      for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
        const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
        if (foreign_key_info.is_parent_table_mock_) {
          // TODO:@xiaofeng.lby, delete this restriction,
          if (OB_NOT_NULL(drop_table_set)) {
            if (drop_table_set->size() > 1) {
              ret = OB_NOT_SUPPORTED;
            }
          }
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(parent_table_mock_foreign_key_info_array.push_back(&foreign_key_info))) {
          }
        }
      }
      if (OB_SUCC(ret) && !parent_table_mock_foreign_key_info_array.empty()) {
        if (OB_FAIL(prepare_gen_mock_fk_parent_tables_for_drop_fks(
            schema_guard,
            parent_table_mock_foreign_key_info_array,
            mock_fk_parent_table_schema_ptr_array,
            mock_fk_parent_table_schema_array))) {
        } else if (!mock_fk_parent_table_schema_array.empty()){
          if (OB_FAIL(gen_mock_fk_parent_tables_for_drop_fks(
              schema_guard, mock_fk_parent_table_schema_ptr_array, mock_fk_parent_table_schema_array))) {
          }
        }
      }
    }
    // If table dropped is real parent table, create mock fk parent table
    if (OB_SUCC(ret) && OB_NOT_NULL(mock_fk_parent_table_ptr)) {
      int64_t new_schema_version = OB_INVALID_VERSION;
      if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else if (FALSE_IT(mock_fk_parent_table_ptr->set_schema_version(new_schema_version))) {
      } else if (FALSE_IT(mock_fk_parent_table_ptr->set_operation_type(MOCK_FK_PARENT_TABLE_OP_CREATE_TABLE_BY_DROP_PARENT_TABLE))) {
      } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(*mock_fk_parent_table_ptr))) {
      }
    }
    if (OB_SUCC(ret) && !mock_fk_parent_table_schema_array.empty()) {
      if (OB_FAIL(ddl_operator.deal_with_mock_fk_parent_tables(trans, schema_guard, mock_fk_parent_table_schema_array))) {
      }
    }
    // deal with mock_fk_parent_table_schema in drop_table end
    if (OB_ISNULL(sql_trans) && trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  return ret;
}

int ObDDLService::drop_aux_table_in_drop_table(
    ObMySQLTransaction &trans,
    ObDDLOperator &ddl_operator,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &table_schema,
    ObTableType table_type,
    const bool to_recyclebin)
{
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  ObSEArray<uint64_t, 16> aux_tid_array;
  bool is_index = false;

  if (USER_INDEX == table_type) {
    is_index = true;
    if (OB_FAIL(table_schema.get_simple_index_infos(simple_index_infos))) {
    }
  } else if (AUX_LOB_META == table_type) {
    const uint64_t aux_lob_meta_tid = table_schema.get_aux_lob_meta_tid();
    ret = OB_E(EventTable::EN_SKIP_DROP_LOB_AUX_TABLE) OB_SUCCESS;
    if (OB_FAIL(ret)) {
      LOG_ERROR("skip drop lob meta table", KR(ret), K(aux_lob_meta_tid), K(table_schema));
      ret = OB_SUCCESS;
    } else if (OB_INVALID_ID != aux_lob_meta_tid && OB_FAIL(aux_tid_array.push_back(aux_lob_meta_tid))) {
    }
  } else if (AUX_LOB_PIECE == table_type) {
    const uint64_t aux_lob_piece_tid = table_schema.get_aux_lob_piece_tid();
    ret = OB_E(EventTable::EN_SKIP_DROP_LOB_AUX_TABLE) OB_SUCCESS;
    if (OB_FAIL(ret)) {
      LOG_ERROR("skip drop lob piece table", KR(ret), K(aux_lob_piece_tid), K(table_schema));
      ret = OB_SUCCESS;
    } else if (OB_INVALID_ID != aux_lob_piece_tid && OB_FAIL(aux_tid_array.push_back(aux_lob_piece_tid))) {
    }
  } else {
    ret = OB_INVALID_ARGUMENT;
  }

  ObTableSchema new_table_schema;
  int64_t N = is_index ? simple_index_infos.count() : aux_tid_array.count();
  for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
    const ObTableSchema *aux_table_schema = NULL;
    uint64_t tid = is_index ? simple_index_infos.at(i).table_id_ : aux_tid_array.at(i);
    if (OB_FAIL(schema_guard.get_table_schema( tid, aux_table_schema))) {
    } else if (OB_ISNULL(aux_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(new_table_schema.assign(*aux_table_schema))) {
    } else {
      // If the data table of the delayed index table is placed in the recycle bin,
      // the delayed index will also go in, and a row of data will be inserted into __all_recyclebin
      new_table_schema.set_in_offline_ddl_white_list(table_schema.get_in_offline_ddl_white_list());
      if (to_recyclebin && !is_inner_table(table_schema.get_table_id())) {
        if (new_table_schema.is_in_recyclebin()) {
          LOG_INFO("aux table is already in recyclebin");
        } else if (OB_FAIL(ddl_operator.drop_table_to_recyclebin(new_table_schema,
                                                                 schema_guard,
                                                                 trans,
                                                                 NULL /* ddl_stmt_str */))) {
        }
      } else if (OB_FAIL(ddl_operator.drop_table(new_table_schema, trans))) {
      }
    }
  }

  return ret;
}

int ObDDLService::restore_table_from_recyclebin_in_trans(const ObTableSchema &table_schema,
                                           const uint64_t new_db_id,
                                           const ObString &new_table_name,
                                           const ObString &ddl_stmt_str,
                                           ObSchemaGetterGuard &guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);
    
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      if (OB_FAIL(restore_aux_table(table_schema, guard, trans, ddl_operator,
          new_db_id, USER_INDEX))) {
      } else if (OB_FAIL(restore_aux_table(table_schema, guard, trans, ddl_operator,
          new_db_id, AUX_LOB_META))) {
      } else if (OB_FAIL(restore_aux_table(table_schema, guard, trans, ddl_operator,
          new_db_id, AUX_LOB_PIECE))) {
      } else if (OB_FAIL(ObPLDDLService::restore_trigger(table_schema,
                                                           new_db_id,
                                                           new_table_name,
                                                           guard,
                                                           trans,
                                                           ddl_operator))) {
      }
      if (OB_SUCC(ret)) {
        ObTableSchema new_table_schema;
        if (OB_FAIL(ddl_operator.restore_table_from_recyclebin(table_schema,
                                                                 new_table_schema,
                                                                 trans,
                                                                 new_db_id,
                                                                 new_table_name,
                                                                 &ddl_stmt_str,
                                                                 guard))) {
        } else {
            const ObMockFKParentTableSchema *ori_mock_parent_table_schema_ptr = NULL;
            if (OB_FAIL(guard.get_mock_fk_parent_table_schema_with_name(new_table_schema.get_database_id(), new_table_schema.get_table_name_str(),
                ori_mock_parent_table_schema_ptr))) {
            } else if (OB_NOT_NULL(ori_mock_parent_table_schema_ptr)) {
              ObArray<ObAuxTableMetaInfo> simple_index_infos;
              ObArray<const share::schema::ObTableSchema*> unique_index_schemas;
              if (OB_FAIL(new_table_schema.get_simple_index_infos(simple_index_infos))) {
              } else {
                const ObTableSchema *index_schema = NULL;
                for (int64_t j = 0; OB_SUCC(ret) && j < simple_index_infos.count(); ++j) {
                  if (OB_FAIL(guard.get_table_schema( simple_index_infos.at(j).table_id_, index_schema))) {
                  } else if (OB_ISNULL(index_schema)) {
                    ret = OB_ERR_UNEXPECTED;
                  } else if (index_schema->is_unique_index() && OB_FAIL(unique_index_schemas.push_back(index_schema))) {
                  }
                }
                if (OB_SUCC(ret)) {
                  ObArray<ObMockFKParentTableSchema> mock_fk_parent_table_schema_array;
                  ObMockFKParentTableSchema mock_fk_parent_table_schema;
                  if (OB_FAIL(gen_mock_fk_parent_table_for_replacing_mock_fk_parent_table(
                      guard, ori_mock_parent_table_schema_ptr->get_mock_fk_parent_table_id(),
                      new_table_schema, unique_index_schemas, mock_fk_parent_table_schema))) {
                  } else if (OB_FAIL(mock_fk_parent_table_schema_array.push_back(mock_fk_parent_table_schema))) {
                  } else if (OB_FAIL(ddl_operator.deal_with_mock_fk_parent_tables(trans, guard, mock_fk_parent_table_schema_array))) {
                  }
                }
              }
            }
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  return ret;
}

int ObDDLService::restore_aux_table(
    const ObTableSchema &table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObMySQLTransaction &trans,
    ObDDLOperator &ddl_operator,
    const uint64_t new_db_id,
    const ObTableType table_type)
{
  int ret = OB_SUCCESS;
  
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  uint64_t lob_meta_table_id = 0;
  uint64_t lob_piece_table_id = 0;
  int64_t N = 0;
  if (table_type == USER_INDEX) {
    if (OB_FAIL(table_schema.get_simple_index_infos(simple_index_infos))) {
    } else {
      N = simple_index_infos.count();
    }
  } else if (table_type == AUX_LOB_META) {
    lob_meta_table_id = table_schema.get_aux_lob_meta_tid();
    N = table_schema.has_lob_aux_table() ? 1 : 0;
  } else if (table_type == AUX_LOB_PIECE) {
    lob_piece_table_id = table_schema.get_aux_lob_piece_tid();
    N = table_schema.has_lob_aux_table() ? 1 : 0;
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
    const ObTableSchema *aux_table_schema = NULL;
    ObTableSchema new_table_schema;
    uint64_t tid = 0;
    if (table_type == USER_INDEX) {
      tid = simple_index_infos.at(i).table_id_;
    } else if (table_type == AUX_LOB_META) {
      tid = lob_meta_table_id;
    } else if (table_type == AUX_LOB_PIECE) {
      tid = lob_piece_table_id;
    }
    if (OB_FAIL(schema_guard.get_table_schema( tid, aux_table_schema))) {
    } else if (OB_ISNULL(aux_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (aux_table_schema->is_drop_index()) { // Temporarily keep the drop index into the recycle bin code
      ret = OB_SUCCESS;
      LOG_INFO("index table is dropped, can't restore", K(ret));
    } else if (OB_FAIL(ddl_operator.restore_table_from_recyclebin(
        *aux_table_schema,
        new_table_schema,
        trans,
        new_db_id,
        // set empty, because index tables restore with their own names
        ObString(),
        NULL, //ddl_stmt_str
        schema_guard))) {
    }
  }
  return ret;
}

// check whether org db of object name and arg.origin_db_name_ is same
int ObDDLService::check_object_name_matches_db_name(const ObString &origin_table_name,
    const uint64_t database_id,
    bool &is_match)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  HEAP_VAR(ObMySQLProxy::MySQLResult, res) {
    common::sqlclient::ObMySQLResult *result = NULL;
    is_match = false;

    if (OB_FAIL(sql.append_fmt(
        "SELECT 1 FROM __all_recyclebin WHERE OBJECT_NAME = '%.*s' \
        AND DATABASE_ID = %" PRIu64 "",
        static_cast<int>(origin_table_name.length()), origin_table_name.ptr(),
        database_id))) {
    } else if (OB_FAIL(sql_proxy_->read(res, sql.ptr()))) {
    } else if (OB_ISNULL(result = res.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(result->next())) {
      if (OB_ITER_END == ret) {
        ret = OB_SUCCESS;
        is_match = false;
      } else {
      }
    } else {
      is_match = true;
    }

  }
  return ret;
}

int ObDDLService::get_object_name_with_origin_name_in_recyclebin(const ObString &origin_table_name,
    const uint64_t database_id,
    const ObRecycleObject::RecycleObjType recycle_type,
    ObString &object_name,
    const bool is_newest,
    common::ObIAllocator *allocator,
    common::ObMySQLProxy *sql_proxy)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;

  HEAP_VAR(ObMySQLProxy::MySQLResult, res) {
    common::sqlclient::ObMySQLResult *result = NULL;
    if (ObRecycleObject::TABLE != recycle_type
        && ObRecycleObject::INDEX != recycle_type) {
      ret = OB_ERR_UNEXPECTED;
    } else if (ObRecycleObject::TABLE == recycle_type
               && OB_FAIL(sql.append_fmt("select database_id, object_name from oceanbase.__all_recyclebin where (type = %" PRIu64 " or type = %" PRIu64 ") and database_id = %" PRIu64 " and original_name = '%.*s' ",
                  static_cast<uint64_t>(ObRecycleObject::TABLE), static_cast<uint64_t>(ObRecycleObject::VIEW), database_id,
                  static_cast<int>(origin_table_name.length()), origin_table_name.ptr()))) {
    } else if (ObRecycleObject::INDEX == recycle_type
               && OB_FAIL(sql.append_fmt("select database_id, object_name from oceanbase.__all_recyclebin where type = %" PRIu64 " and database_id = %" PRIu64 " and substr(original_name, 7 + instr(substr(original_name, 7), '_')) = '%.*s' ",
               static_cast<uint64_t>(ObRecycleObject::INDEX), database_id,
               static_cast<int>(origin_table_name.length()), origin_table_name.ptr()))) {
    } else if (OB_FAIL(sql.append_fmt("order by gmt_create %s limit 1", is_newest ? "desc" : "asc"))) {
    } else if (OB_FAIL(sql_proxy->read(res, sql.ptr()))) {
    } else if (OB_ISNULL(result = res.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(result->next())) {
      if (OB_ITER_END == ret) {
        ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
      } else {
      }
    } else {
      ObString tmp_object_name;
      EXTRACT_VARCHAR_FIELD_MYSQL(*result, "object_name", tmp_object_name);
      if (OB_FAIL(deep_copy_ob_string(*allocator, tmp_object_name, object_name))) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ITER_END != result->next()) {
      // No more than one line
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObDDLService::restore_table_from_recyclebin(const ObRecyclebinRestoreTableArg &arg)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *table_schema = NULL;
  
  uint64_t database_id = OB_INVALID_ID;
  bool is_match = false;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_database_id(arg.origin_db_name_,
                                                  database_id))) {
  } else if (OB_INVALID_ID == database_id) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, arg.origin_db_name_.length(),
                                        arg.origin_db_name_.ptr());
  } else if (OB_FAIL(schema_guard.get_table_schema(
                     OB_RECYCLEBIN_SCHEMA_ID,
                     arg.origin_table_name_,
                     false, /* is_index */
                     table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    // use origin table name to restore from recyclebin
    ObString object_name;
    if (OB_FAIL(get_object_name_with_origin_name_in_recyclebin(arg.origin_table_name_,
                database_id,
                ObRecycleObject::TABLE,
                object_name,
                true,
                &allocator,
                sql_proxy_))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(
                       OB_RECYCLEBIN_SCHEMA_ID,
                       object_name,
                       false, /*is_index*/
                       table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (OB_FAIL(check_object_name_matches_db_name(arg.origin_table_name_,
                                                       database_id,
                                                       is_match))) {
  } else if (!is_match) {
    // The specified object name does not exist under the specified db
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  }
  if (OB_SUCC(ret)) {
    uint64_t new_db_id = OB_INVALID_ID;
    if (!arg.new_db_name_.empty() && !arg.new_table_name_.empty()) {
      bool is_table_exist = false;
      const ObDatabaseSchema *new_db_schema = NULL;
      if (ObString(OB_RECYCLEBIN_SCHEMA_NAME) == arg.new_db_name_
          || ObString(OB_PUBLIC_SCHEMA_NAME) == arg.new_db_name_) {
        ret = OB_OP_NOT_ALLOW;
        LOG_WARN("restore table to __recyclebin database is not allowed", K(arg), K(ret));
      } else if (OB_FAIL(schema_guard.get_database_schema(
                                                          arg.new_db_name_,
                                                          new_db_schema))) {
      } else if (OB_ISNULL(new_db_schema)) {
        ret = OB_ERR_BAD_DATABASE;
        LOG_USER_ERROR(OB_ERR_BAD_DATABASE, arg.new_db_name_.length(), arg.new_db_name_.ptr());
      } else if (new_db_schema->is_in_recyclebin()) {
        ret = OB_OP_NOT_ALLOW;
        LOG_WARN("restore table to recyclebin db is not allowed", K(ret), K(arg));
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(schema_guard.check_table_exist(new_db_schema->get_database_id(),
                                                          arg.new_table_name_,
                                                          table_schema->is_index_table(),
                                                          ObSchemaGetterGuard::ALL_NON_HIDDEN_TYPES,
                                                          is_table_exist))) {
        } else if (is_table_exist) {
          ret = OB_ERR_TABLE_EXIST;
          LOG_USER_ERROR(OB_ERR_TABLE_EXIST, arg.new_table_name_.length(),
                         arg.new_table_name_.ptr());
        } else {
          new_db_id = new_db_schema->get_database_id();
        }
      }
    } else {
    }
    if (OB_SUCC(ret)) {
      if (table_schema->is_index_table()
          || table_schema->is_aux_lob_table()) {
        ret = OB_NOT_SUPPORTED;
        LOG_WARN("restore index or auxiliary table is not supported now", K(ret));
      } else if (OB_FAIL(restore_table_from_recyclebin_in_trans(*table_schema,
                                                  new_db_id,
                                                  arg.new_table_name_,
                                                  arg.ddl_stmt_str_,
                                                  schema_guard))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }
  return ret;
}

int ObDDLService::purge_index(const obcall::ObPurgeIndexArg &arg)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *table_schema = NULL;
  
  uint64_t database_id = arg.database_id_;
  bool is_match = false;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema(
                                                   OB_RECYCLEBIN_SCHEMA_ID,
                                                   arg.table_name_,
                                                   true, /*is_index*/
                                                   table_schema))) {
  } else if (NULL == table_schema) { // try to purge with original table name
    ObString object_name;
    if (OB_FAIL(get_object_name_with_origin_name_in_recyclebin(arg.table_name_,
                database_id, ObRecycleObject::INDEX, object_name, false /* the oldest one */, &allocator, sql_proxy_))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(
                       OB_RECYCLEBIN_SCHEMA_ID,
                       object_name,
                       true, /*is_index*/
                       table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (OB_FAIL(check_object_name_matches_db_name(arg.table_name_,
                                                       database_id, is_match))) {
  } else if (!is_match) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  }

  if (OB_SUCC(ret)) {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    int64_t refreshed_schema_version = 0;
    const ObTableSchema *data_table_schema = NULL;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( table_schema->get_data_table_id(), data_table_schema))) {
    } else if (OB_ISNULL(data_table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index_in_trans(*data_table_schema, *table_schema, trans))) {
    } else if (OB_FAIL(ddl_operator.purge_table_in_recyclebin(
                       *table_schema,
                       trans,
                       &arg.ddl_stmt_str_))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }
  return ret;
}

int ObDDLService::purge_table(
    const ObPurgeTableArg &arg,
    ObMySQLTransaction *pr_trans)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *table_schema = NULL;
  
  uint64_t database_id = arg.database_id_;
  bool is_match = false;
  ObArenaAllocator allocator(ObModIds::OB_RS_PARTITION_TABLE_TEMP);

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema(
                                                   OB_RECYCLEBIN_SCHEMA_ID,
                                                   arg.table_name_,
                                                   false, /*is_index*/
                                                   table_schema))) {
  } else if (NULL == table_schema) { // try to purge with original table name
    ObString object_name;
    if (OB_FAIL(get_object_name_with_origin_name_in_recyclebin(arg.table_name_,
        database_id, ObRecycleObject::TABLE, object_name, false /* the oldest one */, &allocator, sql_proxy_))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(
                       OB_RECYCLEBIN_SCHEMA_ID,
                       object_name,
                       false, /*is_index */
                       table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (OB_FAIL(check_object_name_matches_db_name(arg.table_name_,
                                                       database_id,
                                                       is_match))) {
    } else if (!is_match) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  }
  if (OB_SUCC(ret)) {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(pr_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("start transaction failed", KR(ret), K(refreshed_schema_version));
    } else if (OB_FAIL(lock_table(OB_ISNULL(pr_trans) ? trans : *pr_trans, *table_schema))) {
    } else if (OB_FAIL(ddl_operator.purge_table_with_aux_table(*table_schema,
        schema_guard,
        OB_ISNULL(pr_trans) ? trans : *pr_trans,
        &arg.ddl_stmt_str_))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_ISNULL(pr_trans)) {
        if (OB_FAIL(publish_schema())) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::restore_database_in_trans(const ObDatabaseSchema &db_schema,
                                              const ObString &new_db_name,
                                              ObSchemaGetterGuard &schema_guard,
                                              const ObString &ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);
    
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(ddl_operator.restore_database_from_recyclebin(db_schema,
                                                                       trans,
                                                                       new_db_name,
                                                                       schema_guard,
                                                                       ddl_stmt_str))) {
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
  return ret;
}

int ObDDLService::restore_database(const ObRecyclebinRestoreDatabaseArg &arg)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObDatabaseSchema *database_schema = NULL;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_database_schema(
                                                      arg.origin_db_name_,
                                                      database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  } else if (!database_schema->is_in_recyclebin()) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  } else {
    ObString new_db_name;
    if (!arg.new_db_name_.empty()) {
      bool is_db_exist = false;
      if (OB_FAIL(schema_guard.check_database_exist(arg.new_db_name_,
                                                    is_db_exist))) {
      } else if (is_db_exist) {
        ret = OB_DATABASE_EXIST;
        LOG_USER_ERROR(OB_DATABASE_EXIST, arg.new_db_name_.length(), arg.new_db_name_.ptr());
      } else {
        new_db_name = arg.new_db_name_;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(restore_database_in_trans(*database_schema,
                                              new_db_name,
                                              schema_guard,
                                              arg.ddl_stmt_str_))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }
  return ret;
}

int ObDDLService::purge_database(
    const ObPurgeDatabaseArg &arg,
    ObMySQLTransaction *pr_trans)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObDatabaseSchema *database_schema = NULL;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_database_schema(
                                                      arg.db_name_,
                                                      database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  } else if (!database_schema->is_in_recyclebin()) {
    ret = OB_ERR_OBJECT_NOT_IN_RECYCLEBIN;
  } else {/*do nothing*/}

  if (OB_SUCC(ret)) {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(pr_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("start transaction failed", KR(ret), K(refreshed_schema_version));
    } else if (OB_FAIL(lock_tables_of_database_for_drop(*database_schema, OB_ISNULL(pr_trans) ? trans : *pr_trans))) {
    } else if (OB_FAIL(lock_tables_in_recyclebin(*database_schema, OB_ISNULL(pr_trans) ? trans : *pr_trans))) {
    } else if (OB_FAIL(ddl_operator.purge_database_in_recyclebin(*database_schema,
                                                                 OB_ISNULL(pr_trans) ? trans : *pr_trans,
                                                                 &arg.ddl_stmt_str_))) {
    }

    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_ISNULL(pr_trans)) {
        if (OB_FAIL(publish_schema())) {
        }
      }
    }
  }
  return ret;
}

/* purge the objects in the recycle bin, the current recycle bin object types
 * include database, table(view), index, trigger
 * Each round shares a transaction, each round of objects are purged, and then publish schema
     in: ObPurgeRecycleBinArg, include purge runtime ID and timestamp,
        Objects in the recycle bin earlier than the timestamp are purged
     out: purged_objects, The number of objects that rpc successfully purges each time,
        the default one is DEFAULT_PURGE_EACH_TIME (10)
*/
int ObDDLService::purge_expired_recycle_objects(const ObPurgeRecycleBinArg &arg,
                                                      int64_t &purged_objects)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObArray<ObRecycleObject> recycle_objs;
    if (OB_FAIL(ddl_operator.fetch_expire_recycle_objects(arg.expire_time_,
                                                          recycle_objs))) {
    } else {
      LOG_INFO("purge expire recycle object of runtime start", K(arg),
               K(recycle_objs.size()), K(ret));
      if (recycle_objs.size() == 0) {
      } else if (OB_FAIL(purge_recyclebin_objects(arg, recycle_objs,
                                                 purged_objects))) {
      }
    }
  }
  return ret;
}

int ObDDLService::purge_recyclebin_objects(
    const ObPurgeRecycleBinArg &arg,
    const ObIArray<ObRecycleObject> &recycle_objs,
    int64_t &purged_objects)
{
  int ret = OB_SUCCESS;
  LOG_INFO("start purge recyclebin execpt runtime", K(arg));
  
  purged_objects = 0;
  ObSqlString ddl_stmt;
  ObSchemaGetterGuard schema_guard;
  ObDDLSQLTransaction trans(schema_service_);
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (recycle_objs.count() == 0) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(
          schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
  } else {
    for (int i = 0; OB_SUCC(ret) && i < recycle_objs.count() && purged_objects < arg.purge_num_; ++i) {
      ddl_stmt.reset();
      const ObRecycleObject &recycle_obj = recycle_objs.at(i);
      switch(recycle_obj.get_type()) {
        case ObRecycleObject::TRIGGER:
        case ObRecycleObject::INDEX:
        case ObRecycleObject::AUX_LOB_META:
        case ObRecycleObject::AUX_LOB_PIECE:
        case ObRecycleObject::RESERVED_TYPE_5: {
          // Auxiliary tables do not enter the recycle bin separately; purging
          // their data table handles them as a unit.
          continue;
        }
        case ObRecycleObject::VIEW:
        case ObRecycleObject::TABLE: {
          //purge table
          if (OB_FAIL(ddl_stmt.assign_fmt("PURGE TABLE %.*s",
                                          recycle_obj.get_object_name().length(),
                                          recycle_obj.get_object_name().ptr()))) {
          } else {
            ObPurgeTableArg purge_table_arg;
            
            purge_table_arg.database_id_ = recycle_obj.get_database_id();
            purge_table_arg.table_name_ = recycle_obj.get_object_name();
            purge_table_arg.ddl_stmt_str_ = ddl_stmt.string();
            if (OB_FAIL(purge_table(purge_table_arg, &trans))) {
              if (OB_ERR_OBJECT_NOT_IN_RECYCLEBIN == ret) {
                ret = OB_SUCCESS;
              } else {
              }
            } else {
              ++purged_objects;
            }
          }
          break;
        }
        case ObRecycleObject::DATABASE: {
          if (OB_FAIL(ddl_stmt.assign_fmt("PURGE DATABASE %.*s",
                                          recycle_obj.get_object_name().length(),
                                          recycle_obj.get_object_name().ptr()))) {
          } else {
            ObPurgeDatabaseArg purge_database_arg;
            
            purge_database_arg.db_name_ = recycle_obj.get_object_name();
            purge_database_arg.ddl_stmt_str_ = ddl_stmt.string();
            if (OB_FAIL(purge_database(purge_database_arg, &trans))) {
            } else {
              ++purged_objects;
            }
          }
          break;
        }
        default: {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("unknown recycle object type", K(recycle_obj));
        }
      }
      LOG_INFO("purge expire recycle object execpt runtime finished",
                K(recycle_obj), K(arg), K(ret));
    }
  }
  LOG_INFO("purge expire recycle object of runtime finished", K(arg), K(ret));
  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }
  if (OB_SUCC(ret) && purged_objects > 0) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

/**
 * success on the table schema
 */
int ObDDLService::check_table_exists(const ObTableItem &table_item,
                                     const ObTableType expected_table_type,
                                     ObSchemaGetterGuard &guard,
                                     const ObTableSchema **table_schema)
{
  int ret = OB_SUCCESS;
  //check database
  uint64_t database_id = OB_INVALID_ID;
  const ObTableSchema *tmp_table_schema = NULL;
  bool exist = false;
  if (table_item.database_name_.empty()
      || table_item.table_name_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(guard.check_database_exist(table_item.database_name_,
                                                exist,
                                                &database_id))) {
  } else if (!exist) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, table_item.database_name_.length(),
                   table_item.database_name_.ptr());
  } else if (OB_INVALID_ID == database_id) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, table_item.database_name_.length(),
                   table_item.database_name_.ptr());
  }
  //check table exist
  if (OB_SUCC(ret)) {
    bool is_view = false;
    uint64_t org_sess_id = guard.get_session_id();
    if (USER_VIEW == expected_table_type) {
      is_view = true;
      guard.set_session_id(0);
    } else {
      is_view = false;
    }
    if (OB_INVALID_ID == table_item.table_id_) {
      if (OB_FAIL(guard.get_table_schema(
                                         database_id,
                                         table_item.table_name_,
                                         USER_INDEX == expected_table_type,
                                         tmp_table_schema,
                                         table_item.is_hidden_))) {
      }
    } else if (OB_FAIL(guard.get_table_schema( table_item.table_id_, tmp_table_schema))) {
    }
    if (OB_FAIL(ret)) {
    } else if (NULL == tmp_table_schema) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      if (is_view) {
        guard.set_session_id(org_sess_id);
      }
      if (expected_table_type == tmp_table_schema->get_table_type()
          || (TMP_TABLE_ALL == expected_table_type && tmp_table_schema->is_tmp_table())) {
        //ignore
      } else if (TMP_TABLE == expected_table_type) {
        if (!tmp_table_schema->is_tmp_table()) {
          ret = OB_TABLE_NOT_EXIST;
        }
      } else if (USER_TABLE == expected_table_type) {
        if (!tmp_table_schema->is_table() && !tmp_table_schema->is_tmp_table()) {
          ret = OB_TABLE_NOT_EXIST;
        } else { /*maybe SYS_TABLE or VIRTUAL TABLE */ }
      } else if (is_view) {
        if (SYSTEM_VIEW == tmp_table_schema->get_table_type()) {
          // let it go, for case compatible
        } else if (expected_table_type != tmp_table_schema->get_table_type()) {
          ret = OB_ERR_WRONG_OBJECT;
          ObCStringHelper helper;
          LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(table_item.database_name_),
              helper.convert(table_item.table_name_), "VIEW");
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("Unknow table type", K(expected_table_type),
            "table_type", tmp_table_schema->get_table_type());
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (table_schema != NULL) {
      *table_schema = tmp_table_schema;
    }
  }
  return ret;
}

int ObDDLService::construct_drop_sql(const ObTableItem &table_item,
                                     const ObTableType table_type,
                                     const bool is_cascade_constraints,
                                     ObSqlString &sql)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator("TmpDropSql");
  ObString table_type_name = table_type == USER_VIEW ? "VIEW" : "TABLE";
  ObString new_db_name;
  ObString new_tbl_name;

  if (OB_FAIL(sql::ObSQLUtils::generate_new_name_with_escape_character(
              allocator,
              table_item.database_name_,
              new_db_name))) {
  } else if (OB_FAIL(sql::ObSQLUtils::generate_new_name_with_escape_character(
                     allocator,
                     table_item.table_name_,
                     new_tbl_name))) {
  } else if (OB_FAIL(sql.append_fmt(
                     "DROP %.*s `%.*s`.`%.*s`",
                     table_type_name.length(), table_type_name.ptr(),
                     new_db_name.length(), new_db_name.ptr(),
                     new_tbl_name.length(), new_tbl_name.ptr()))) {
  } else if (is_cascade_constraints && OB_FAIL(sql.append_fmt(" CASCADE CONSTRAINTS"))) {
  }

  return ret;
}

/**
 * @table_item      table to drop
 * @if_exists       drop table if exists ...
 * @err_table_list  use for if_exists == false
 */
int ObDDLService::log_drop_warn_or_err_msg(const ObTableItem table_item,
                                           bool if_exists,
                                           ObSqlString &err_table_list)
{
  //if exists == true, log to warning
  //else log to err table list
  int ret = OB_SUCCESS;
  if (if_exists) {
    ObSqlString warning_str;
    if (OB_FAIL(warning_str.append_fmt("%.*s.%.*s",
                                       table_item.database_name_.length(),
                                       table_item.database_name_.ptr(),
                                       table_item.table_name_.length(),
                                       table_item.table_name_.ptr()))) {
    } else {
      LOG_USER_NOTE(OB_ERR_BAD_TABLE, static_cast<int>(warning_str.length()), warning_str.ptr());
    }
  } else {
    if (OB_FAIL(err_table_list.append_fmt("%.*s.%.*s,",
                                          table_item.database_name_.length(),
                                          table_item.database_name_.ptr(),
                                          table_item.table_name_.length(),
                                          table_item.table_name_.ptr()))) {
    }
  }
  return ret;
}

int ObDDLService::log_rebuild_warn_or_err_msg(const ObRebuildIndexArg &arg,
                                              ObSqlString &err_table_list)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(err_table_list.append_fmt("%.*s.%.*s,",
                                        arg.database_name_.length(),
                                        arg.database_name_.ptr(),
                                        arg.table_name_.length(),
                                        arg.table_name_.ptr()))) {
  }
  return ret;
}

// Check whether the temporary table has data for the specified session id


// Whether the current temporary table needs to be cleaned up,
// the session id can be the same under mysql mode
// make sure that T has the data of the session or a table under the same runtime as T
// (session id should only be cleaned up for one runtime)
int ObDDLService::need_collect_current_temp_table(ObSchemaGetterGuard &schema_guard,
                                                  ObDropTableArg &drop_table_arg,
                                                  const ObSimpleTableSchemaV2 *table_schema,
                                                  bool &need_collect)
{
  int ret = OB_SUCCESS;
  need_collect = false;
  if (OB_ISNULL(table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (drop_table_arg.session_id_ == table_schema->get_session_id()) {
    need_collect = true;
    //maybe it's alter system ...
  }
  return ret;
}

// The syntax for cleaning up temporary tables when the session is disconnected is similar to
// DROP TABLES IN SESSION #1, so first collect all temporary tables created by SESSION #1
// The session requested by this DDL is still being disconnected.
// The session id cannot be reused, so the situation of table_schema->session_id reuse is not considered
// alter system drop tables in session 1234 is special,
// it will delete all temporary tables under the specified session 1234
// FIXME: this function should move to observer
int ObDDLService::collect_temporary_tables_in_session(const ObDropTableArg &const_drop_table_arg)
{
  int ret = OB_SUCCESS;
  ObTableItem table_item;
  ObSchemaGetterGuard schema_guard;
  const ObDatabaseSchema *database_schema = NULL;
  ObSEArray<const ObSimpleTableSchemaV2 *, 512> table_schemas;
  ObDropTableArg &drop_table_arg = const_cast<ObDropTableArg &>(const_drop_table_arg);
  ObArray<uint64_t> tids;
  if (0 == drop_table_arg.session_id_) {
    //do nothing, in case of alter system drop tables in session 0
  } else if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(tids.push_back(1UL))) {
  } else {
    bool found = false;
    FOREACH_CNT_X(tid, tids, OB_SUCC(ret) && !found) {
      if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_table_schemas_in_runtime(table_schemas))) {
      } else {
        for (int64_t i = 0; i < table_schemas.count() && OB_SUCC(ret); i++) {
          const ObSimpleTableSchemaV2 *table_schema = table_schemas.at(i);
          bool need_collect = false;
          if (OB_ISNULL(table_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(need_collect_current_temp_table(schema_guard, drop_table_arg, table_schema, need_collect))) {
          } else if (need_collect) {
            found = true; // Session ids are local to this runtime.
            database_schema = NULL;
            table_item.mode_ = table_schema->get_name_case_mode();
            if (OB_FAIL(schema_guard.get_database_schema( table_schema->get_database_id(), database_schema))) {
            } else if (OB_ISNULL(database_schema)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (database_schema->is_in_recyclebin() || table_schema->is_in_recyclebin()) {
              LOG_INFO("skip table schema in recyclebin", K(*table_schema));
            } else if (OB_FAIL(ob_write_string(drop_table_arg.allocator_, database_schema->get_database_name_str(),
                                                                                            table_item.database_name_))
                    || OB_FAIL(ob_write_string(drop_table_arg.allocator_, table_schema->get_table_name_str(),
                                                                                                table_item.table_name_))) {
            } else if (OB_FAIL(drop_table_arg.tables_.push_back(table_item))) {
            } else {
              LOG_DEBUG("a temporary table is about to be dropped since session disconnected", K(table_item), K(drop_table_arg));
            }
          }
        } // end for
      }
    } // end FOREACH_CNT_X
  }
  return ret;
}

// Same API for drop table, drop index and drop view.
// drop table process (after add temporary table featrue)
// drop table t1; The temporary table is matched first, and the ordinary table cannot be found to be matched again;
// drop temporary table t1; must by temp table;
// drop tables in session 123456; --> collect all temp table in 23456, and drop
int ObDDLService::drop_table(const ObDropTableArg &drop_table_arg, const obcall::ObDDLRes &ddl_res)
{
  int ret = OB_SUCCESS;
  // Record whether the reason for the drop table failure is due to foreign key constraints
  bool fail_for_fk_cons = false;
  ObSqlString err_table_list;
  ObSchemaGetterGuard schema_guard;
  bool check_tmp_table_only = false; //drop temporary table
  schema_guard.set_session_id(drop_table_arg.session_id_);
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObArray<ObTabletID> tablet_autoinc_cache_ids;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else {
    bool is_db_in_recyclebin = false;
    int64_t refreshed_schema_version = 0;
    ObDDLSQLTransaction trans(schema_service_);
    DropTableIdHashSet drop_table_set;
    const int64_t drop_table_count = drop_table_arg.tables_.count();
    if (OB_FAIL(drop_table_set.create(drop_table_count))) {
    } else if (TMP_TABLE == drop_table_arg.table_type_
        || TMP_TABLE_ALL == drop_table_arg.table_type_) {
      if (drop_table_arg.tables_.count() == 0) {
        if (OB_FAIL(collect_temporary_tables_in_session(drop_table_arg))) {
        } else {
          LOG_INFO("collect temporary tables to be dropped succeed", K(drop_table_arg));
        }
      } else {
        check_tmp_table_only = true;
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      // lock table when drop data table
      for (int64_t i = 0; OB_SUCC(ret) && i < drop_table_arg.tables_.count(); ++i) {
        const ObTableItem &table_item = drop_table_arg.tables_.at(i);
        const ObTableSchema *table_schema = NULL;

        //ensure use the newest schema of each table
        if (OB_FAIL(check_table_exists(
            table_item,
            drop_table_arg.table_type_,
            schema_guard,
            &table_schema))) {
          if (OB_TABLE_NOT_EXIST == ret || OB_ERR_BAD_DATABASE == ret) {
            ret = OB_SUCCESS;
          }
        } else if (OB_ISNULL(table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(drop_table_set.set_refactored(table_schema->get_table_id()))) {
        } else if (OB_FAIL(lock_table(trans, *table_schema))) {
        }
      }
    }

    ObMockFKParentTableSchema mock_fk_parent_table_schema;
    SMART_VAR(ObTableSchema, tmp_table_schema) {
      for (int64_t i = 0; OB_SUCC(ret) && i < drop_table_arg.tables_.count(); ++i) {
        ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL; // will use it when drop a fk_parent_table
        mock_fk_parent_table_schema.reset();
        const ObTableItem &table_item = drop_table_arg.tables_.at(i);
        const ObTableSchema *table_schema = nullptr;
        const ObTableSchema *data_table_schema = nullptr;
        tmp_table_schema.reset();
        is_db_in_recyclebin = false;
        const bool is_drop_index = USER_INDEX == drop_table_arg.table_type_;
        //ensure use the newest schema of each table
        if (OB_FAIL(check_table_exists(table_item,
                                      drop_table_arg.table_type_,
                                      schema_guard,
                                      &table_schema))) {
        } else if (OB_ISNULL(table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (check_tmp_table_only && false == table_schema->is_tmp_table()) {
          ret = OB_ERR_UNEXPECTED;
        } else if (!drop_table_arg.force_drop_ && table_schema->is_in_recyclebin()) {
          ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
        } else if (OB_FAIL(tmp_table_schema.assign(*table_schema))) {
        } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(table_schema->get_database_id(), is_db_in_recyclebin))) {
        } else if (!drop_table_arg.force_drop_ && is_db_in_recyclebin) {
          ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
        } else if (OB_FAIL(check_enable_sys_table_ddl(*table_schema, OB_DDL_DROP_TABLE))) {
        } else if (is_drop_index && OB_FAIL(schema_guard.get_table_schema( tmp_table_schema.get_data_table_id(), data_table_schema))) {
        } else if (is_drop_index && OB_ISNULL(data_table_schema)) {
          ret = OB_TABLE_NOT_EXIST;
        } else if (FALSE_IT(tmp_table_schema.set_in_offline_ddl_white_list(table_item.is_hidden_ ||
            (nullptr != data_table_schema && ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL == data_table_schema->get_table_state_flag())))) {
        // to drop a data table, in_offline_ddl_white_list is decided by the `table_item.is_hidden_`.
          // to drop a index table, in_offline_ddl_white_list is decided by the `table_item.is_hidden_` or data tables' state flag.
        } else if (!tmp_table_schema.check_can_do_ddl()) {
          ret = OB_NOT_SUPPORTED;
        }
        if (OB_SUCC(ret)) {
          ObString ddl_stmt_str;
          ObSqlString drop_sql;
          const bool is_offline_ddl_hidden_data_table =
              ObTableStateFlag::TABLE_STATE_HIDDEN_OFFLINE_DDL == table_schema->get_table_state_flag();
          const bool use_drop_table_stmt_in_arg = (is_drop_index || is_offline_ddl_hidden_data_table);
          bool is_cascade_constrains = false;
          if (OB_FAIL(ret)) {
          } else if (use_drop_table_stmt_in_arg) {
            ddl_stmt_str = drop_table_arg.ddl_stmt_str_;
          } else if (OB_FAIL(construct_drop_sql(table_item,
                                                drop_table_arg.table_type_,
                                                is_cascade_constrains,
                                                drop_sql))) {
          } else {
            ddl_stmt_str = drop_sql.string();
          }
          // Check foreign key constraints
          if (OB_SUCC(ret)) {
            // If it is the parent table in the foreign key constraint, drop is not allowed
            if (OB_FAIL(ret)) {
            } else if (!is_cascade_constrains && table_schema->is_parent_table()) {
              int64_t violated_fk_index = -1;
              const ObIArray<ObForeignKeyInfo> &foreign_key_infos = table_schema->get_foreign_key_infos();
              if (table_schema->is_child_table()) { // deal with self reference fk
                for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
                  const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
                  if (OB_HASH_EXIST == drop_table_set.exist_refactored(foreign_key_info.child_table_id_)) {
                    // do-nothing, Because multiple transactions update the schema, but the schema cache is not refreshed,
                    // you need to check that the filter sub-table has been dropped, and the current table can be dropped
                  } else if (table_schema->get_table_id() != foreign_key_info.child_table_id_) {
                    violated_fk_index = i;
                    ret = OB_ERR_TABLE_IS_REFERENCED;
                  } else { } // do-nothing This table is only a child table, not a parent table of any table, can drop
                }
              } else {
                // Check whether the sub-tables are all drop
                for (int64_t i = 0; OB_SUCC(ret) && i < foreign_key_infos.count(); i++) {
                  const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(i);
                  if (OB_HASH_EXIST == drop_table_set.exist_refactored(foreign_key_info.child_table_id_)) {
                    // do-nothing
                  } else {
                    violated_fk_index = i;
                    ret = OB_ERR_TABLE_IS_REFERENCED;
                  }
                }
              }
              if (OB_ERR_TABLE_IS_REFERENCED == ret) {
                const ObForeignKeyInfo &foreign_key_info = foreign_key_infos.at(violated_fk_index);
                if (OB_FAIL(gen_mock_fk_parent_table_for_drop_table(
                    schema_service, schema_guard, drop_table_arg, drop_table_set, foreign_key_infos,
                    foreign_key_info, table_schema, mock_fk_parent_table_schema))) {
                } else {
                  mock_fk_parent_table_ptr = &mock_fk_parent_table_schema;
                }
              }
            } else {
              // normal table or table_schema->is_child_table()
              // do-nothing
            }
          }
          if (OB_SUCC(ret)) {
            // The temporary table only cleans up the data of the session unless you explicitly drop the table
            {
              bool to_recyclebin = drop_table_arg.to_recyclebin_;
              bool has_conflict_ddl = false;
              if (table_schema->is_tmp_table()) {
                to_recyclebin = false;
              }
              if (drop_table_arg.table_type_ == USER_TABLE && OB_FAIL(ObDDLTaskRecordOperator::check_has_conflict_ddl(
                      sql_proxy_,
                      table_schema->get_table_id(),
                      drop_table_arg.task_id_,
                      ObDDLType::DDL_DROP_TABLE,
                      has_conflict_ddl))) {
              } else if (has_conflict_ddl) {
                ret = OB_EAGAIN;
                LOG_ERROR("failed to drop table that has conflict ddl", K(ret), K(table_schema->get_table_id()));
              } else if (OB_FAIL(drop_table_in_trans(schema_guard,
                          tmp_table_schema,
                          false,
                          USER_INDEX == drop_table_arg.table_type_,
                          to_recyclebin,
                          &ddl_stmt_str,
                          &trans,
                          &drop_table_set,
                          mock_fk_parent_table_ptr /* will use it when drop a fk_parent_table */))) {
              } else if (drop_table_arg.task_id_ != 0 && is_drop_index) {
                ObTableLockOwnerID owner_id;
                if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                               drop_table_arg.task_id_))) {
                } else if (OB_FAIL(ObDDLLock::unlock_for_add_drop_index(*data_table_schema,
                                                                        tmp_table_schema.get_table_id(),
                                                                        tmp_table_schema.is_global_index_table(),
                                                                        owner_id,
                                                                        trans))) {
                }
              }
            }
          }
        }

        if (OB_SUCC(ret)) {
          int tmp_ret = OB_SUCCESS;
          ObITabletAutoincrementAdmin *admin =
              ::oceanbase::share::server_service<::oceanbase::share::ObITabletAutoincrementAdmin>();
          if (OB_ISNULL(admin)) {
            tmp_ret = OB_ERR_UNEXPECTED;
          } else if (OB_TMP_FAIL(admin->collect_table_cache_invalidation(
                         schema_guard, *table_schema,
                         tablet_autoinc_cache_ids))) {
          }
        }

        LOG_INFO("finish drop table", K(table_item), K(ret));
        if (OB_ERR_TABLE_IS_REFERENCED == ret) {
          fail_for_fk_cons = true;
          ret = OB_SUCCESS;
        } else if (OB_TABLE_NOT_EXIST == ret || OB_ERR_BAD_DATABASE == ret) {
          int tmp_ret = OB_SUCCESS;
          ret = OB_SUCCESS;
          if (OB_SUCCESS != (tmp_ret = log_drop_warn_or_err_msg(table_item,
                                                                drop_table_arg.if_exist_,
                                                                err_table_list))) {
            ret = tmp_ret;
          } else {
            ret = OB_SUCCESS;
          }
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (fail_for_fk_cons || (!err_table_list.empty())) {
      if ((!fail_for_fk_cons) && drop_table_arg.if_exist_) {
        //should produce warning //todo
      } else {
        switch(drop_table_arg.table_type_) {
          case TMP_TABLE:
          case USER_TABLE:
          case USER_VIEW: {
            if (fail_for_fk_cons) {
              ret = OB_ERR_TABLE_IS_REFERENCED;
            } else {
              ret = OB_ERR_BAD_TABLE;
              LOG_USER_ERROR(OB_ERR_BAD_TABLE, (int32_t)err_table_list.length() - 1, err_table_list.ptr());
            }
            break;
          }
          case USER_INDEX: {
            ret = OB_TABLE_NOT_EXIST;
            break;
          }
          default: {
            ret = OB_ERR_UNEXPECTED;
            SQL_RESV_LOG(WARN, "Unknown table type", K(drop_table_arg), K(ret));
          }
        }
      }
    }

    // to avoid drop table again in some scenarios like succeed to drop table but RPC timeout,
    // drop table and update ddl task status should be done in single trans.
    if (OB_FAIL(ret)) {
    } else if (drop_table_arg.task_id_ > 0 && drop_table_arg.table_type_ != USER_INDEX
      && OB_FAIL(ObDDLRetryTask::update_task_status_wait_child_task_finish(trans, drop_table_arg.task_id_))) {
    }
    //no matter success or not, we should publish schema
    //drop table t1, __all_table, may be t1 has been dropped successfully
    //but __all_table failed, and we should refresh schema to see t1 dropped
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      bool commit = OB_SUCC(ret);
      if (OB_SUCCESS != (temp_ret = trans.end(commit))) {
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
        LOG_ERROR("trans end failed", K(commit), K(temp_ret));
      }
    }
    int tmp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (tmp_ret = publish_schema())) {
      ret = tmp_ret;
    }

    if (OB_SUCC(ret)) {
      ObITabletAutoincrementAdmin *admin =
          ::oceanbase::share::server_service<::oceanbase::share::ObITabletAutoincrementAdmin>();
      if (OB_ISNULL(admin)) {
        tmp_ret = OB_ERR_UNEXPECTED;
      } else if (OB_TMP_FAIL(admin->invalidate_caches(
                     tablet_autoinc_cache_ids))) {
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_vec_index(const ObRebuildIndexArg &arg, obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  LOG_INFO("RS start to rebuild vec index", K(arg));
  
  if (OB_FAIL(check_inner_stat())) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSchemaGetterGuard schema_guard;
    schema_guard.set_session_id(arg.session_id_);
    bool is_db_in_recyclebin = false;
    int64_t refreshed_schema_version = 0;
    const bool is_index = false;
    
    const ObTableSchema *table_schema = NULL;
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);

    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_, arg.table_name_, is_index, table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
    } else if (table_schema->is_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(table_schema->get_database_id(),
                                                                 is_db_in_recyclebin))) {
    } else if (is_db_in_recyclebin) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else {
      const uint64_t data_table_id = table_schema->get_table_id();
      const ObTableSchema *index_table_schema = NULL;
      ObIndexBuilder index_builder(*this);
      const uint64_t data_format_version = DATA_CURRENT_VERSION;
      if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_, arg.index_name_, true/*index*/, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        // In rebuild path, old index may disappear after concurrent schema switch.
        // Return EAGAIN so upper layer can retry/convert to user-friendly message
        // instead of exposing "Can't DROP ...".
        ret = OB_EAGAIN;
      } else if (arg.is_need_check_based_schema_objects() && 
                 OB_FAIL(check_based_schema_objects(schema_guard, arg))) {
      } else if (index_table_schema->is_in_recyclebin()) {
        ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
      } else if (index_table_schema->get_data_table_id() != data_table_id) { // if data table id not match, rebuild_index lock will not free normally
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObDDLTaskRecord task_record;
        ObDDLSQLTransaction trans(schema_service_);
        SMART_VAR(ObRebuildIndexArg, rebuild_index_arg) {
          if (OB_FAIL(rebuild_index_arg.assign(arg))) {
          } else if (OB_FAIL(ObVectorIndexUtil::generate_new_index_name(allocator, rebuild_index_arg.index_name_))) {
          } else if (OB_FAIL(trans.start(GCTX.sql_proxy_, refreshed_schema_version))) {
          } else if (OB_FAIL(index_builder.submit_rebuild_index_task(trans,
                                                                    rebuild_index_arg,
                                                                    table_schema,
                                                                    nullptr/*inc_data_tablet_ids*/,
                                                                    nullptr/*del_data_tablet_ids*/,
                                                                    index_table_schema,
                                                                    rebuild_index_arg.parallelism_,
                                                                    data_format_version,
                                                                    allocator,
                                                                    task_record))) {
          } else {
            res.task_id_ = task_record.task_id_;
            LOG_INFO("succ submit rebuild task", K(res.task_id_));
          }
          if (trans.is_started()) {
            int temp_ret = OB_SUCCESS;
            if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
              LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(ret), K(temp_ret));
              ret = OB_SUCC(ret) ? temp_ret : ret;
            }
          }
          if (OB_SUCC(ret)) {
            int tmp_ret = OB_SUCCESS;
            if (OB_FAIL(publish_schema())) {
            } else if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
            }
          }
        }
      }
    }

    ObSqlString err_table_list;
    if (OB_TABLE_NOT_EXIST == ret || OB_ERR_BAD_DATABASE == ret) {
      int tmp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (tmp_ret = log_rebuild_warn_or_err_msg(arg, err_table_list))) {
        ret = tmp_ret;
      } else {
        ret = OB_TABLE_NOT_EXIST;
      }
    }
  }
  return ret;
}

int ObDDLService::rebuild_index(const ObRebuildIndexArg &arg, obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  

  const bool is_index = false;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  const ObTableSchema *table_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  // bool to_recyclebin = arg.to_recyclebin();
  bool is_db_in_recyclebin = false;
  int64_t refreshed_schema_version = 0;
  schema_guard.set_session_id(arg.session_id_);

  if (check_inner_stat()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_, arg.table_name_,
                         is_index, table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
    ObCStringHelper helper;
    LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
  } else if (table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(table_schema->get_database_id(),
                                                               is_db_in_recyclebin))) {
  } else if (is_db_in_recyclebin) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else {
    const uint64_t table_id = table_schema->get_table_id();
    const ObTableSchema *index_table_schema = NULL;
    ObString index_table_name;
    ObIndexBuilder index_builder(*this);
    const uint64_t data_format_version = DATA_CURRENT_VERSION;

    if (OB_FAIL(ObTableSchema::build_index_table_name(  // index name
      allocator, table_id, arg.index_name_, index_table_name))) {
    } else if (OB_FAIL(schema_guard.get_table_schema(
                                                     table_schema->get_database_id(),
                                                     index_table_name,
                                                     true,
                                                     index_table_schema))) {
    } else if (OB_ISNULL(index_table_schema)) {
      ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
      LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, arg.index_name_.length(), arg.index_name_.ptr());
    } else {
      ObString ddl_stmt_str = arg.ddl_stmt_str_;
      ObTableSchema new_table_schema;
      SMART_VAR(ObCreateIndexArg, create_index_arg) {
        ObDDLTaskRecord task_record;
        ObDDLSQLTransaction trans(schema_service_);
        if (OB_ISNULL(GCTX.sql_proxy_)) {
          ret = OB_INVALID_ARGUMENT;
        } else if (OB_FAIL(trans.start(GCTX.sql_proxy_, refreshed_schema_version))) {
        } else if (OB_FAIL(new_table_schema.assign(*index_table_schema))) {
        } else if (OB_FAIL(drop_directly_and_create_index_schema_(schema_guard,
                                                  *table_schema,
                                                  new_table_schema,
                                                  &ddl_stmt_str,
                                                  &trans,
                                                  data_format_version))) {
        } else if (OB_FAIL(index_builder.submit_build_index_task(trans,
                                                                 create_index_arg,
                                                                 table_schema,
                                                                 nullptr/*inc_data_tablet_ids*/,
                                                                 nullptr/*del_data_tablet_ids*/,
                                                                 &new_table_schema,
                                                                 arg.parallelism_,
                                                                 data_format_version,
                                                                 allocator,
                                                                 task_record))) {
        } else {
          res.index_table_id_ = new_table_schema.get_table_id();
          res.schema_version_ = new_table_schema.get_schema_version();
        }
        if (trans.is_started()) {
          int temp_ret = OB_SUCCESS;
          if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
            LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(ret), K(temp_ret));
            ret = OB_SUCC(ret) ? temp_ret : ret;
          }
        }
        if (OB_SUCC(ret)) {
          int tmp_ret = OB_SUCCESS;
          if (OB_FAIL(publish_schema())) {
          } else if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
          }
        }
      }
    }
  }

  ObSqlString err_table_list;
  if (OB_TABLE_NOT_EXIST == ret || OB_ERR_BAD_DATABASE == ret) {
    int tmp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (tmp_ret = log_rebuild_warn_or_err_msg(arg, err_table_list))) {
      ret = tmp_ret;
    } else {
      ret = OB_TABLE_NOT_EXIST;
    }
  }
  LOG_INFO("finish rebuild index", K(arg), KR(ret));
  return ret;
}

int ObDDLService::drop_directly_and_create_index_schema_(
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &data_table_schema,
    ObTableSchema &index_schema,
    const ObString *ddl_stmt_str,
    ObMySQLTransaction *sql_trans,
    const uint64_t data_format_version)
{
  int ret = OB_SUCCESS;
  uint64_t new_table_id = index_schema.get_table_id();
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLSQLTransaction tmp_trans(schema_service_);
  ObMySQLTransaction &trans = OB_ISNULL(sql_trans) ? tmp_trans : *sql_trans;
  
  int64_t refreshed_schema_version = 0;

  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_ISNULL(sql_trans)
      && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    LOG_ERROR("start transaction failed", KR(ret), K(refreshed_schema_version));
  } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index_in_trans(data_table_schema, index_schema, trans))) {
  } else if (OB_FAIL(drop_table_in_trans(
                              schema_guard, index_schema, true, true,
                              false, ddl_stmt_str, &trans, NULL, NULL))) {
  } else if (FALSE_IT(new_table_id = OB_INVALID_ID)) {
  } else if (OB_FAIL(schema_service->fetch_new_table_id(new_table_id))) {
  } else {
    index_schema.set_index_status(INDEX_STATUS_UNAVAILABLE);
    index_schema.set_table_id(new_table_id);
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(generate_tablet_id(index_schema))) {
  } else if (OB_FAIL(create_index_table_in_trans(index_schema,
                              ddl_stmt_str, &trans, schema_guard,
                              false/*need_check_tablet_cnt*/, data_format_version, false/*is_table_empty*/))) {
  }
  if (OB_ISNULL(sql_trans) && trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }

  return ret;
}

int ObDDLService::update_index_status(const obcall::ObUpdateIndexStatusArg &arg)
{
  int ret = OB_SUCCESS;
  const ObTableSchema *table = NULL;
  ObSchemaGetterGuard schema_guard;
  share::schema::ObIndexStatus new_status = arg.status_;
  const uint64_t table_id = arg.index_table_id_;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == table_id
             || new_status <= INDEX_STATUS_NOT_FOUND
             || new_status >= INDEX_STATUS_MAX) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid arugment", KT(table_id), K(new_status));
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( table_id, table))) {
  } else if (NULL == table) {
    // maybe table has already been deleted, do-nothing
  } else if (INDEX_STATUS_INDEX_ERROR == new_status && arg.convert_status_) {
    // Distinguish the failure of the physical recovery index rebuild
    const ObSimpleServerRuntimeSchema *runtime_schema = NULL;
    if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema))) {
    } else if (OB_ISNULL(runtime_schema)) {
      ret = OB_RUNTIME_SCHEMA_NOT_READY;
    } else if (runtime_schema->is_restore()) {
      new_status = INDEX_STATUS_RESTORE_INDEX_ERROR;
      LOG_INFO("convert error index status", KR(ret), K(new_status));
    }
  }

  if (OB_SUCC(ret) && NULL != table) {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    int64_t refreshed_schema_version = 0;
    const ObString *ddl_stmt_str = arg.ddl_stmt_str_.empty() ? nullptr : &arg.ddl_stmt_str_;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (is_available_index_status(new_status) && !table->is_unavailable_index()) {
      ret = OB_EAGAIN;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(ddl_operator.update_index_status(
               table->get_data_table_id(), table_id,
               new_status, arg.in_offline_ddl_white_list_, trans, ddl_stmt_str))) {
    }

    if (OB_SUCC(ret) && arg.task_id_ != 0) {
      if (table->get_index_status() != new_status && new_status == INDEX_STATUS_AVAILABLE) {
        const ObTableSchema *data_table_schema = nullptr;
        ObTableLockOwnerID owner_id;
        if (OB_FAIL(schema_guard.get_table_schema( table->get_data_table_id(), data_table_schema))) {
        } else if (nullptr == data_table_schema) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                       arg.task_id_))) {
        } else if (OB_FAIL(ObDDLLock::unlock_for_add_drop_index(*data_table_schema,
                                                                table->get_table_id(),
                                                                table->is_global_index_table(),
                                                                owner_id,
                                                                trans))) {
        }
      }
    }

    if (trans.is_started()) {
      int commit_ret = trans.end(OB_SUCC(ret));
      if (OB_SUCCESS != commit_ret) {
        LOG_WARN("end transaction failed", KR(ret), K(commit_ret));
        ret = OB_SUCC(ret) ? commit_ret : ret;
      }
    }
    DEBUG_SYNC(AFTER_UPDATE_INDEX_STATUS);
    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }
  return ret;
}


int ObDDLService::modify_system_variable(const ObModifySysVarArg &arg)
{
  LOG_INFO("receive modify system variable request", K(arg));
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObServerRuntimeSchema *runtime_schema = NULL;
  const ObSysVariableSchema *sys_variable_schema = NULL;
  
  bool value_changed = false;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_server_runtime_info(runtime_schema)) || NULL == runtime_schema) {
    ret = OB_RUNTIME_SCHEMA_NOT_READY;
  } else if (OB_FAIL(schema_guard.get_sys_variable_schema( sys_variable_schema))) {
  } else if (OB_ISNULL(sys_variable_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else  {
    const ObSysVarSchema *old_schema = NULL;
    ObSysVarSchema new_schema;
    SMART_VAR(ObSysVariableSchema, new_sys_variable_schema) {
      if (OB_FAIL(new_sys_variable_schema.assign(*sys_variable_schema))) {
      } else if (OB_UNLIKELY(!new_sys_variable_schema.is_valid())) {
        ret = new_sys_variable_schema.get_err_ret();
      } else {
        new_sys_variable_schema.reset_sysvars();
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < arg.sys_var_list_.count(); ++i) {
        const ObSysVarSchema &modify_var = arg.sys_var_list_.at(i);
        bool found = false;
        for (int64_t j = i + 1; !found && OB_SUCC(ret) && j < arg.sys_var_list_.count(); ++j) {
          const ObSysVarSchema &tmp_var = arg.sys_var_list_.at(j);
          if (modify_var.get_name() == tmp_var.get_name()) {
            found = true;
          }
        }
        if (OB_SUCC(ret) && !found) {
          if (OB_FAIL(sys_variable_schema->get_sysvar_schema(modify_var.get_name(), old_schema))) {
          } else if (OB_ISNULL(old_schema)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(new_schema.assign(*old_schema))) {
          } else if (OB_UNLIKELY(!new_schema.is_valid())) {
            ret = OB_ERR_UNEXPECTED;
            LOG_WARN("new schema is invalid", K(new_schema));
          } else if(new_schema.get_value() != modify_var.get_value()) {
            value_changed = true;
            if(OB_FAIL(new_schema.set_value(modify_var.get_value()))) {
            } else if (OB_FAIL(new_sys_variable_schema.add_sysvar_schema(new_schema))) {
            }
          } else {
            //new value == old value, no need to update sys var schema
            //do nothing
          }
        }
      }
      if (OB_SUCC(ret) && value_changed == true) {
        int64_t schema_version = OB_INVALID_VERSION;
        const ObSchemaOperationType operation_type = OB_DDL_ALTER_SYS_VAR;
        ObDDLSQLTransaction trans(schema_service_);
        ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
        int64_t refreshed_schema_version = 0;
        if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
        } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
        } else if (OB_FAIL(schema_service_->gen_new_schema_version(schema_version))) {
        } else if (OB_FAIL(ddl_operator.replace_sys_variable(new_sys_variable_schema, schema_version, trans, operation_type, &arg.ddl_stmt_str_))) {
        }
        if (trans.is_started()) {
          int temp_ret = OB_SUCCESS;
          if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
            LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
            ret = (OB_SUCC(ret)) ? temp_ret : ret;
          }
        }
      }
    }
  }

  if (OB_SUCC(ret) && value_changed) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::create_database(const bool if_not_exist,
                                  share::schema::ObDatabaseSchema &database_schema,
                                  const ObString *ddl_stmt_str,
                                  ObMySQLTransaction *ora_user_trans)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  bool is_exist = false;
  uint64_t database_id = OB_INVALID_ID;
  
  ObSchemaGetterGuard schema_guard;
  ObCollationType runtime_collation_type = CS_TYPE_INVALID;
  ObCharsetType runtime_charset_type = CHARSET_INVALID;
  int64_t refreshed_schema_version = 0;
  LOG_INFO("database schema received", K(database_schema));
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_service_->check_database_exist(database_schema.get_database_name_str(), database_id, is_exist))) {
  } else {
    const ObString database_name = database_schema.get_database_name_str();
    if (is_exist) {
      if (if_not_exist) {
        ret = OB_SUCCESS;
        database_schema.set_database_id(database_id);
        LOG_USER_NOTE(OB_DATABASE_EXIST, database_name.length(), database_name.ptr());
        LOG_WARN("database already exists, not need to create",  "database_name",
            database_schema.get_database_name());
      } else {
        ret = OB_DATABASE_EXIST;
        LOG_USER_ERROR(OB_DATABASE_EXIST, database_name.length(), database_name.ptr());
      }
    } else if (OB_FAIL(check_create_with_db_id(database_schema))) {
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(ora_user_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("start transaction failed", KR(ret), K(refreshed_schema_version));
    } else {

      if (OB_SUCC(ret)) {
        const ObSysVarSchema *collation_var = NULL;
        ObObj collation_obj;
        ObMalloc alloc(ObModIds::OB_TEMP_VARIABLES);
        if (OB_FAIL(schema_guard.get_system_variable(SYS_VAR_COLLATION_SERVER,
                                                                   collation_var))) {
        } else if (OB_ISNULL(collation_var)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(collation_var->get_value(&alloc, NULL, collation_obj))) {
        } else {
          runtime_collation_type = static_cast<ObCollationType>(collation_obj.get_int());
          runtime_charset_type = ObCharset::charset_type_by_coll(runtime_collation_type);
        }
      }

      if (OB_SUCC(ret)) {
        if (OB_FAIL(ObSchema::set_charset_and_collation_options(runtime_charset_type,
                                                                runtime_collation_type,
                                                                database_schema))) {
        }

        if (OB_SUCC(ret)) {
          ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
          if (OB_FAIL(ddl_operator.create_database(database_schema,
                                             OB_ISNULL(ora_user_trans) ? trans : *ora_user_trans,
                                             ddl_stmt_str))) {
          }
          if (trans.is_started()) {
            int temp_ret = OB_SUCCESS;
            if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
              LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
              ret = (OB_SUCC(ret)) ? temp_ret : ret;
            }
          }
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    // Specify ora_user_trans, create user ddl, publish schema when create_user is completed
    if (NULL == ora_user_trans) {
      ret = publish_schema();
      if (OB_FAIL(ret)) {
      }
    }
  }

  return ret;
}

//set new database options to new database schema
int ObDDLService::set_new_database_options(const ObAlterDatabaseArg &arg,
                                           ObDatabaseSchema &new_database_schema)
{
  int ret = OB_SUCCESS;
  const ObDatabaseSchema &alter_database_schema = arg.database_schema_;
  //replace alter options
  for (int32_t i = ObAlterDatabaseArg::CHARSET_TYPE;
       ret == OB_SUCCESS && i < ObAlterDatabaseArg::MAX_OPTION; ++i) {
    if (arg.alter_option_bitset_.has_member(i)) {
      switch (i) {
        case ObAlterDatabaseArg::CHARSET_TYPE:
        case ObAlterDatabaseArg::COLLATION_TYPE: {
          new_database_schema.set_charset_type(alter_database_schema.get_charset_type());
          new_database_schema.set_collation_type(alter_database_schema.get_collation_type());
          break;
        }
        case ObAlterDatabaseArg::READ_ONLY: {
          new_database_schema.set_read_only(alter_database_schema.is_read_only());
          break;
        }
        default: {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("Unknown option!", K(i));
        }
      }
    }
  }
  return ret;
}

int ObDDLService::alter_database(const ObAlterDatabaseArg &arg)
{
  int ret = OB_SUCCESS;
  const ObDatabaseSchema *origin_database_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    if (OB_FAIL(schema_guard.get_database_schema( arg.database_schema_.get_database_name_str(), origin_database_schema)) ||
        NULL == origin_database_schema) {
      ret = OB_ERR_BAD_DATABASE;
    } else if (origin_database_schema->is_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    }
  }

  if (OB_SUCC(ret)) {
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      ObDatabaseSchema new_database_schema;
      if (OB_FAIL(new_database_schema.assign(*origin_database_schema))) {
      } else if (OB_FAIL(set_new_database_options(arg, new_database_schema))) {
      }
      if (OB_SUCC(ret)) {
        ret = ddl_operator.alter_database(new_database_schema, trans,
                                          OB_DDL_ALTER_DATABASE,
                                          &arg.ddl_stmt_str_);
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }

    // publish schema
    if (OB_SUCC(ret) && OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::drop_database(const ObDropDatabaseArg &arg,
                                obcall::ObDropDatabaseRes &res,
                                ObDDLSQLTransaction *ora_user_trans)
{
  int ret = OB_SUCCESS;
  const bool if_exist = arg.if_exist_;
  
  const ObString &database_name = arg.database_name_;
  UInt64 &affected_row = res.affected_row_;
  ObDDLSQLTransaction trans(schema_service_);
  uint64_t table_count = 0;
  ObArray<uint64_t> table_ids;
  ObSchemaGetterGuard schema_guard;
  const ObDatabaseSchema *db_schema = NULL;
  ObArray<ObTabletID> tablet_autoinc_cache_ids;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (database_name.length() <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_database_schema( database_name, db_schema))) {
  } else if (OB_ISNULL(db_schema)) {
    if (if_exist) {
      LOG_USER_NOTE(OB_ERR_DB_DROP_EXISTS, database_name.length(), database_name.ptr());
      LOG_INFO("database not exist, no need to delete it", K(database_name));
    } else {
      ret = OB_ERR_DB_DROP_EXISTS;
      LOG_USER_ERROR(OB_ERR_DB_DROP_EXISTS, database_name.length(), database_name.ptr());
    }
  } else if (db_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else {
    uint64_t database_id = db_schema->get_database_id();
    int64_t refreshed_schema_version = 0;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    if (OB_FAIL(schema_guard.get_table_ids_in_database(database_id,
                                                       table_ids))) {
    } else if (FALSE_IT(table_count = table_ids.count())) {
      //nothing to do
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_ISNULL(ora_user_trans)
        && OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      LOG_ERROR("start transaction failed", KR(ret), K(1UL), K(refreshed_schema_version));
    } else {
      ObDDLSQLTransaction &actual_trans = OB_ISNULL(ora_user_trans) ? trans : *ora_user_trans;
      // lock table when drop data table
      if (OB_FAIL(lock_tables_of_database_for_drop(*db_schema, actual_trans))) {
      } else if (!arg.to_recyclebin_ && OB_FAIL(lock_tables_in_recyclebin(*db_schema, actual_trans))) {
      }

      if (OB_SUCC(ret) && arg.to_recyclebin_ && !is_inner_db(db_schema->get_database_id())) {
        if (OB_FAIL(ddl_operator.drop_database_to_recyclebin(*db_schema,
                                                             actual_trans,
                                                             &arg.ddl_stmt_str_))) {
        }
      } else {
        if (OB_FAIL(ret)) {
          // FAIL
        } else if (OB_FAIL(ddl_operator.drop_database(*db_schema,
                                                      actual_trans,
                                                      &arg.ddl_stmt_str_))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (arg.task_id_ > 0 && OB_FAIL(ObDDLRetryTask::update_task_status_wait_child_task_finish(
                 actual_trans, arg.task_id_))) {
      }
      if (OB_SUCC(ret)) {
        int tmp_ret = OB_SUCCESS;
        ObITabletAutoincrementAdmin *admin =
            ::oceanbase::share::server_service<::oceanbase::share::ObITabletAutoincrementAdmin>();
        if (OB_ISNULL(admin)) {
          tmp_ret = OB_ERR_UNEXPECTED;
        } else if (OB_TMP_FAIL(admin->collect_database_cache_invalidation(
                       *db_schema, tablet_autoinc_cache_ids))) {
        }
      }
    }
  }

  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }

  if (OB_SUCC(ret)) {
    affected_row = table_count;
    // Specify ora_user_trans, create user ddl, publish schema when create_user is completed
    if (OB_ISNULL(ora_user_trans)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    int tmp_ret = OB_SUCCESS;
    ObITabletAutoincrementAdmin *admin =
        ::oceanbase::share::server_service<::oceanbase::share::ObITabletAutoincrementAdmin>();
    if (OB_ISNULL(admin)) {
      tmp_ret = OB_ERR_UNEXPECTED;
    } else if (OB_TMP_FAIL(admin->invalidate_caches(
                   tablet_autoinc_cache_ids))) {
    }
  }

  LOG_INFO("finish drop database", K(arg), K(ret));
  return ret;
}

template <typename Func, typename... Args>
int ObDDLService::schema_retry_to_die(Func retry_func, Args&&... args)
{
  int ret = OB_SUCCESS;
  bool need_stop = !ObDDLServiceLauncher::is_ddl_service_started();
  if (FAILEDx(check_inner_stat())) {
  } else {
    int64_t refresh_count = 0;
    int64_t original_timeout_us = THIS_WORKER.get_timeout_ts();
    THIS_WORKER.set_timeout_ts(INT64_MAX);
    while (!need_stop) {
      common::ObTimeoutCtx ctx;
      ctx.reset_timeout_us();
      if (OB_FAIL((this->*retry_func)(std::forward<Args>(args)...))) {
      }
      if (OB_SUCC(ret)) {
        break;
      } else {
        ++refresh_count;
        if (refresh_count > 2 && REACH_TIME_INTERVAL_NO_INSTANT(10 * 60 * 1000 * 1000L)) { /*10 min*/
          LOG_DBA_ERROR(OB_ERR_REFRESH_SCHEMA_TOO_LONG,
                        "msg", "refresh schema failed", KR(ret), K(refresh_count));
        }
        ob_usleep<ObWaitEventIds::WAIT_REFRESH_SCHEMA>(REFRESH_SCHEMA_INTERVAL_US);
      }
      need_stop = !ObDDLServiceLauncher::is_ddl_service_started();
    }
    THIS_WORKER.set_timeout_ts(original_timeout_us);
  }
  if (need_stop) {
    ret = OB_CANCELED;
  }
  return ret;
}


int ObDDLService::retry_to_refresh_schema_(ObArray<uint64_t> &tids,
                                           common::ObIArray<share::schema::ObTableSchema> *table_schemas)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service_->refresh_and_add_schema(false/*check_bootstrap*/, table_schemas))) {
  }
  return ret;
}

int ObDDLService::retry_to_get_schema_version_(const ObRefreshSchemaStatus &schema_status, int64_t &schema_version)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service_->get_schema_version_in_inner_table(
                     *sql_proxy_, schema_status, schema_version))) {
  }
  return ret;
}


int ObDDLService::refresh_schema(const bool inc_sequence_id, int64_t *refreshed_schema_version,
                                 common::ObIArray<share::schema::ObTableSchema> *table_schemas)
{
  int ret = OB_SUCCESS;
  ObArray<uint64_t> tids;
  ObRefreshSchemaInfo schema_info;
  if (OB_FAIL(tids.push_back(1UL))) {
  } else if (OB_FAIL(schema_retry_to_die(&ObDDLService::retry_to_refresh_schema_, tids, table_schemas))) {
  }
  bool need_stop = !ObDDLServiceLauncher::is_ddl_service_started();
  if (OB_SUCC(ret) && !need_stop) {
    int64_t schema_version = OB_INVALID_VERSION;
    if (OB_FAIL(schema_service_->get_runtime_refreshed_schema_version(
                       schema_version))) {
    } else {
      ObSchemaService *schema_service = schema_service_->get_schema_service();
      ObRefreshSchemaInfo schema_info;
      
      schema_info.set_schema_version(schema_version);
      bool runtime_schema_refreshed = false;
      if (OB_ISNULL(schema_service)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (inc_sequence_id && OB_FAIL(schema_service->inc_sequence_id())) {
      } else if (FALSE_IT(schema_info.set_sequence_id(schema_service->get_sequence_id()))) {
      } else if (OB_FAIL(schema_service->set_refresh_schema_info(schema_info))) {
      } else if (OB_FAIL(schema_service_->check_runtime_schema_ready(runtime_schema_refreshed))) {
      }
      // Publish the local sequence only after the runtime schema has caught up.
      else if (runtime_schema_refreshed && OB_FAIL(schema_service_->set_last_refreshed_schema_info(schema_info))) {
        LOG_ERROR("fail to set last refreshed schema info", KR(ret));
      } else if (OB_NOT_NULL(refreshed_schema_version)) {
        *refreshed_schema_version = schema_version;
      }
    }
  }
  return ret;
}

int ObDDLService::refresh_schema_and_get_published_version(int64_t &published_schema_version)
{
  int ret = OB_SUCCESS;
  ObRefreshSchemaStatus schema_status;
  int64_t target_schema_version = OB_INVALID_VERSION;
  int64_t refreshed_schema_version = OB_INVALID_VERSION;
  published_schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_retry_to_die(&ObDDLService::retry_to_get_schema_version_,
                                         schema_status, target_schema_version))) {
  } else if (OB_FAIL(refresh_schema(true /* inc_sequence_id */, &refreshed_schema_version))) {
  } else if (OB_UNLIKELY(refreshed_schema_version < target_schema_version)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    published_schema_version = target_schema_version;
  }
  LOG_INFO("refresh local schema finished", KR(ret), K(refreshed_schema_version), K(published_schema_version));
  return ret;
}

// force return OB_SUCCESS
// this function is only used in ddl service, the caller don't care
// the result of publish_schema in whole procedure of DDL process.
int ObDDLService::publish_schema()
{
  int ret = OB_SUCCESS;
  int64_t published_schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(refresh_schema_and_get_published_version(published_schema_version))) {
  }
  return OB_SUCCESS;
}

int ObDDLService::publish_schema_and_get_schema_version(int64_t &published_schema_version)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(refresh_schema_and_get_published_version(published_schema_version))) {
  }
  return ret;
}

int ObDDLService::create_user(ObCreateUserArg &arg,
                              ObIArray<int64_t> &failed_index)
{
  int ret = OB_SUCCESS;
  uint64_t creator_id = arg.creator_id_;
  if (arg.is_create_role_) {
    if (OB_FAIL(create_mysql_roles_in_trans(arg.if_not_exist_, arg.user_infos_))) {
    }
  } else {
  for (int64_t i = 0; OB_SUCC(ret) && i < arg.user_infos_.count(); ++i) {
    ObUserInfo &user_info = arg.user_infos_.at(i);
    uint64_t user_id = OB_INVALID_ID;
    if (OB_FAIL(create_user(user_info, creator_id, user_id))) {
      const ObString &user_name = user_info.get_user_name_str();
      const ObString &host_name = user_info.get_host_name_str();
      // mysql mode
      if (OB_ERR_USER_EXIST == ret && true == arg.if_not_exist_) {
        ret = OB_SUCCESS;
        LOG_USER_WARN(OB_ERR_USER_EXIST);
      } else {
        // in mysql mode, if creating a user failed, try next one and recover error code
        ret = OB_SUCCESS;
        if (OB_FAIL(failed_index.push_back(i))) {
        }
      }
    }
  }
  } //end if
  return ret;
}

int ObDDLService::create_user(ObUserInfo &user_info,
                              uint64_t creator_id,
                              uint64_t &user_id)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service_impl = NULL;
  
  ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    schema_service_impl = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service_impl)) {
      ret = OB_ERR_SYS;
      LOG_ERROR("schema_service_impl must not be null", K(schema_service_impl), K(ret));
    } else if (OB_FAIL(check_user_exist(user_info))) {
      if (OB_ERR_USER_EXIST == ret) {
      } else {
      }
    }
  }

  if (OB_SUCC(ret)) {
    // if user_id is valid, don't fetch new table id, in case of create user with user_id
    uint64_t new_user_id = user_info.get_user_id();
    if (OB_FAIL(schema_service_impl->fetch_new_user_id(new_user_id))) {
    } else {
      user_info.set_user_id(new_user_id);
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(create_user_in_trans(user_info, creator_id, user_id, schema_guard))) {
      }
    }
  } else if (OB_ERR_USER_EXIST == ret) {
  }
  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::drop_user(const ObDropUserArg &arg,
                            ObIArray<int64_t> &failed_index)
{
  int ret = OB_SUCCESS;
  
  uint64_t user_id = OB_INVALID_ID;
  ObSqlString ddl_stmt_str;
  ObAccountArg account;
  ObString ddl_sql;
  ObSchemaGetterGuard schema_guard;
  ObArray<uint64_t> user_ids;

  if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    ret = OB_ERR_SYS;
  } else if (arg.is_role_) {
    //mysql drop roles in one trans
    //either succeeds for all named roles or rolls back and has no effect if any error occurs
    bool has_any_role_not_exist = false;
    if (OB_FAIL(ddl_stmt_str.append("DROP ROLE "))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.users_.count(); ++i) {
      const ObUserInfo *user_info = NULL;
      if (OB_FAIL(schema_guard.get_user_info(arg.users_.at(i), arg.hosts_.at(i), user_info))) {
      } else if (NULL == user_info) {
        has_any_role_not_exist = true;
        if (OB_FAIL(failed_index.push_back(i))) {
        }
      } else if (OB_FAIL(user_ids.push_back(user_info->get_user_id()))) {
      } else if (OB_FAIL(ddl_stmt_str.append_fmt("`%.*s`@`%.*s`,",
                                                 arg.users_.at(i).length(), arg.users_.at(i).ptr(),
                                                 arg.hosts_.at(i).length(), arg.hosts_.at(i).ptr()))) {
      }
    }
    if (OB_SUCC(ret) && arg.users_.count() > 0 && !has_any_role_not_exist) {
      ddl_sql = ObString(ddl_stmt_str.string().length() - 1, ddl_stmt_str.string().ptr());
      if (OB_FAIL(drop_user_in_trans( user_ids, &ddl_sql))) {
      }
    }
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.users_.count(); ++i) {
      user_ids.reuse();
      ddl_stmt_str.reuse();
      ddl_sql.reset();
      account.user_name_ = arg.users_.at(i);
      account.host_name_ = arg.hosts_.at(i);
      const bool is_role = arg.is_role_;
      account.is_role_ = is_role;
      const ObUserInfo *user_info = NULL;
      if (OB_FAIL(schema_guard.get_user_info(account.user_name_, account.host_name_, user_info))) {
      } else if (NULL == user_info) {
        if (is_role) {
          ret = OB_ROLE_NOT_EXIST;
          LOG_USER_ERROR(OB_ROLE_NOT_EXIST, account.user_name_.length(), account.user_name_.ptr());
        } else {
          ret = OB_SUCCESS; //no such user, recover
          LOG_WARN("Try to drop non-exist user or role", K(account));
          if (OB_FAIL(failed_index.push_back(i))) {
          }
        }
      } else if (OB_FAIL(ObDDLSqlGenerator::gen_drop_user_sql(account, ddl_stmt_str))) {
      } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
      } else if (OB_FAIL(user_ids.push_back(user_info->get_user_id()))) {
      } else if (OB_FAIL(drop_user_in_trans( user_ids, &ddl_sql))) {
        ret = OB_SUCCESS; //drop fail, try next, recover
        if (OB_FAIL(failed_index.push_back(i))) {
        }
      }
    }
  } //end if
  return ret;
}

int ObDDLService::drop_user_in_trans(const common::ObIArray<uint64_t> &user_ids,
                                     const ObString *ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  ObSchemaGetterGuard schema_guard;
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
  }

  for (int i = 0; OB_SUCC(ret) && i < user_ids.count(); i++) {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    uint64_t user_id = user_ids.at(i);
    if (OB_INVALID_ID == user_id) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(ObPLDDLService::drop_trigger_in_drop_user(trans,
                                                                 ddl_operator,
                                                                 schema_guard,
                                                                 user_id))) {
    } else if (OB_FAIL(ddl_operator.drop_user(user_id, (0 == i) ? ddl_stmt_str : NULL, trans))) {
    }
  }

  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }
  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::alter_role(const ObAlterRoleArg &arg)
{
  int ret = OB_SUCCESS;
  
  uint64_t role_id = OB_INVALID_ID;
  const ObString &role_name = arg.role_name_;
  const ObString &host_name = arg.host_name_;
  const ObString &passwd = arg.pwd_enc_;
  const ObUserInfo *role_info = NULL;

  ObSchemaGetterGuard schema_guard;
  if(OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_user_info(role_name, host_name, role_info))) {
  } else if (OB_ISNULL(role_info) || OB_UNLIKELY(false == role_info->is_role())) {
    ret = OB_ROLE_NOT_EXIST;
    LOG_USER_ERROR(OB_ROLE_NOT_EXIST, role_name.length(), role_name.ptr());
  } else {
    ObSqlString ddl_stmt_str;
    ObString ddl_sql;
    role_id = role_info->get_user_id();
    if (OB_UNLIKELY(OB_INVALID_ID == role_id)) {
      ret = OB_ROLE_NOT_EXIST;
      LOG_USER_ERROR(OB_ROLE_NOT_EXIST, role_name.length(), role_name.ptr());
    } else if (OB_FAIL(ObDDLSqlGenerator::gen_alter_role_sql(ObAccountArg(role_name, host_name),
                                                            passwd,
                                                            ddl_stmt_str))) {
    } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
    } else if (OB_FAIL(alter_role_in_trans( role_id, passwd, &ddl_sql, schema_guard))) {
    }
  }
  return ret;
}

int ObDDLService::alter_role_in_trans(const uint64_t role_id,
                                      const common::ObString &new_passwd,
                                      const common::ObString *ddl_stmt_str,
                                      share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(OB_INVALID_ID == role_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else {
    if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.alter_role(role_id,
                                          new_passwd,
                                          ddl_stmt_str,
                                          trans))) {
      }
    }
    if (trans.is_started()) {
      int tmp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (tmp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(tmp_ret));
        ret = (OB_SUCC(ret)) ? tmp_ret : ret;
      }
    }

  }
  // publish schema
  if(OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::rename_user(const ObRenameUserArg &arg,
                              ObIArray<int64_t> &failed_index)
{
  int ret = OB_SUCCESS;
  
  uint64_t user_id = OB_INVALID_ID;
  ObSqlString ddl_stmt_str;
  ObString ddl_sql;
  ObAccountArg old_account;
  ObAccountArg new_account;
  const ObUserInfo *user_info = NULL;
  for (int64_t i = 0; OB_SUCC(ret) && i < arg.old_users_.count(); ++i) {
    ObSchemaGetterGuard schema_guard;
    ddl_stmt_str.reuse();
    ddl_sql.reset();
    user_info = NULL;
    old_account.user_name_ = arg.old_users_.at(i);
    old_account.host_name_ = arg.old_hosts_.at(i);
    new_account.user_name_ = arg.new_users_.at(i);
    new_account.host_name_ = arg.new_hosts_.at(i);
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_user_info(new_account.user_name_,
                                           new_account.host_name_,
                                           user_info))) {
    } else if (NULL != user_info) {
      // don't need to set ret
      LOG_WARN("target user name already in use", K(new_account));
      if (OB_FAIL(failed_index.push_back(i))) {
      }
    } else if (OB_FAIL(schema_guard.get_user_id(old_account.user_name_,
                                                old_account.host_name_,
                                                user_id))) {
    } else if (OB_INVALID_ID == user_id) {
      ret = OB_SUCCESS; //no such user, recover
      LOG_WARN("Try to rename non-exist user", K(1UL), K(old_account));
      if (OB_FAIL(failed_index.push_back(i))) {
      }
    } else if (OB_FAIL(ObDDLSqlGenerator::gen_rename_user_sql(old_account,
                                                              new_account,
                                                              ddl_stmt_str))) {
    } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
    } else if (OB_FAIL(rename_user_in_trans(user_id, new_account, &ddl_sql, schema_guard))) {
      ret = OB_SUCCESS; //rename fail, try next, recover
      if (OB_FAIL(failed_index.push_back(i))) {
      }
    }
  }
  return ret;
}

int ObDDLService::rename_user_in_trans(const uint64_t user_id,
    const ObAccountArg &new_account,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.rename_user(user_id, new_account, ddl_stmt_str, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::set_passwd(const ObSetPasswdArg &arg)
{
  int ret = OB_SUCCESS;
  
  uint64_t user_id = OB_INVALID_ID;
  const ObString &user_name = arg.user_;
  const ObString &host_name = arg.host_;
  const ObString &passwd = arg.passwd_;
  const bool modify_max_connections = arg.modify_max_connections_;
  const uint64_t max_connections_per_hour = arg.max_connections_per_hour_;
  const uint64_t max_user_connections = arg.max_user_connections_;
  const share::schema::ObSSLType ssl_type = arg.ssl_type_;

  ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObSqlString ddl_stmt_str;
    ObString ddl_sql;
    if (OB_FAIL(schema_guard.get_user_id(user_name, host_name, user_id))) {
    } else if (OB_INVALID_ID == user_id) {
      ret = OB_USER_NOT_EXIST; //no such user
      LOG_WARN("Try to set password for non-exist user", K(user_name), K(host_name), K(ret));
    } else if (share::schema::ObSSLType::SSL_TYPE_NOT_SPECIFIED == ssl_type) {
      if (modify_max_connections) {
        if (OB_FAIL(ObDDLSqlGenerator::gen_set_max_connections_sql(
              ObAccountArg(user_name, host_name), max_connections_per_hour, max_user_connections,
              ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(set_max_connection_in_trans(user_id,
                                        max_connections_per_hour, max_user_connections,
                                        &ddl_sql, schema_guard))) {
        }
      } else {
        if (OB_FAIL(ObDDLSqlGenerator::gen_set_passwd_sql(ObAccountArg(user_name, host_name),
              passwd, ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(set_passwd_in_trans(user_id, passwd,
                                        &ddl_sql, schema_guard))) {
        }
      }
    } else {
      if (OB_FAIL(ObDDLSqlGenerator::gen_alter_user_require_sql(
          ObAccountArg(user_name, host_name), arg, ddl_stmt_str))) {
      } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
      } else if (OB_FAIL(alter_user_require_in_trans(user_id, arg, &ddl_sql, schema_guard))) {
      }
    }
  }
  return ret;
}

int ObDDLService::set_passwd_in_trans(const uint64_t user_id,
    const common::ObString &new_passwd,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.set_passwd(user_id,
                                          new_passwd,
                                          ddl_stmt_str,
                                          trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::set_max_connection_in_trans(const uint64_t user_id,
    const uint64_t max_connections_per_hour,
    const uint64_t max_user_connections,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.set_max_connections(user_id,
                                                   max_connections_per_hour,
                                                   max_user_connections,
                                                   ddl_stmt_str,
                                                   trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::alter_user_require_in_trans(const uint64_t user_id,
    const obcall::ObSetPasswdArg &arg,
    const common::ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.alter_user_require(user_id, arg, ddl_stmt_str, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

/* grant sys privs to grantee
   grantee info is in roles[0], roles[1] and remain_roles*/

/* Check whether there is role_id information in user_info, recursively */
int ObDDLService::exists_role_grant_cycle(
    ObSchemaGetterGuard &schema_guard,
    const ObUserInfo &role_info,
    const ObUserInfo *user_info)
{
  int ret = OB_SUCCESS;
  bool found = false;
  CK (user_info != NULL);
  uint64_t role_id = role_info.get_user_id();
  ObSEArray<uint64_t, 8> role_id_array = user_info->get_role_id_array();
  for (int j = 0; OB_SUCC(ret) && !found && j < role_id_array.count(); ++j) {
    if (role_id == role_id_array.at(j)) {
      found = true;
    } else {
      const ObUserInfo *tmp_role_info = NULL;
      OZ (schema_guard.get_user_info(role_id_array.at(j), tmp_role_info));
      if (OB_SUCC(ret) && tmp_role_info != NULL) {
        OZ (exists_role_grant_cycle(schema_guard, role_info, tmp_role_info));
      }
    }
  }
  if (OB_SUCC(ret) && found) {
    ret = OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED;
    LOG_USER_ERROR(OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED,
                   role_info.get_user_name_str().length(), role_info.get_user_name_str().ptr(),
                   role_info.get_host_name_str().length(), role_info.get_host_name_str().ptr(),
                   user_info->get_user_name_str().length(), user_info->get_user_name_str().ptr(),
                   user_info->get_host_name_str().length(), user_info->get_host_name_str().ptr());
  }
  return ret;
}


int ObDDLService::grant(const ObGrantArg &arg)
{
  int ret = OB_SUCCESS;
  
  ObSchemaGetterGuard schema_guard;
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(check_based_schema_objects(schema_guard, arg))) {
  } else {
    const ObIArray<ObString> &roles = arg.roles_;
    // The user_name and host_name of the first user are stored in role[0] and role[1] respectively
    // The user_name and host_name of the remaining users are stored in remain_role
    const ObIArray<ObString> &remain_roles = arg.remain_roles_;
    const bool is_grant_sys_or_role = roles.count() >= GRANT_SYS_ROLE_NUM;
    const bool is_grant_role = roles.count() > GRANT_SYS_ROLE_NUM;
    if (is_grant_sys_or_role) {
      // grant role and sys_privs to user_list
      ObSArray<ObString> users_name;
      ObSArray<ObString> hosts_name;
      ObArray<ObUserInfo> users_info;
      // Start transaction at beginning
      ObDDLSQLTransaction trans(schema_service_);
      if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else {
        // Save all user names in array
        const ObUserInfo *user_info = NULL;
        OZ (users_name.push_back(roles.at(0)));
        OZ (hosts_name.push_back(roles.at(1)));
        CK (OB_LIKELY(remain_roles.count() % 2 == 0));
        for (int i = 0; OB_SUCC(ret) && i < remain_roles.count(); i += 2) {
          OZ (users_name.push_back(remain_roles.at(i)));
          OZ (hosts_name.push_back(remain_roles.at(i + 1)));
        }
        CK (OB_LIKELY(users_name.count() == hosts_name.count()));
        // Save all user infos
        for (int i = 0; OB_SUCC(ret) && i < users_name.count(); ++i) {
          const ObString &user_name = users_name.at(i);
          const ObString &host_name = hosts_name.at(i);
          if (OB_FAIL(schema_guard.get_user_info(user_name,
                                                 host_name,
                                                 user_info))) {
          } else if (OB_UNLIKELY(NULL == user_info)) {
            ret = OB_ERR_USER_OR_ROLE_DOES_NOT_EXIST;
            LOG_USER_ERROR(OB_ERR_USER_OR_ROLE_DOES_NOT_EXIST, user_name.length(), user_name.ptr());
          } else if (OB_FAIL(users_info.push_back(*user_info))) {
          }
        }
      }
      // Grant role
      if (OB_SUCC(ret)) {
        if (is_grant_role) {
          // grant roles to user
          // 1. Get the specified user granted
          // 2. Get all permissions owned by each role (three levels: user/db/table)
          // 3. All permissions of compatible role are appended to the specified user
          /* resolve grantee, priv info stored in roles[0], roles[1],
                    grantee info stored in roles[2], roles[3], ... */
          ObArray<uint64_t> role_ids;
          ObArray<ObUserInfo> roles_info;
          // Resolve each role id and role info
          int64_t step = 2;
          for (int64_t i = GRANT_ROLE_MIN_ROLE_NUM - 1; OB_SUCC(ret) && i + step <= roles.count(); i+=step) {
            const ObString host_name = roles.at(i+1);
            const ObString role = roles.at(i);
            const ObUserInfo *role_info = NULL;
            if (OB_FAIL(schema_guard.get_user_info(role, host_name, role_info))) {
            } else if (NULL == role_info) {
              ret = OB_ROLE_NOT_EXIST;
              LOG_USER_ERROR(OB_ROLE_NOT_EXIST, role.length(), role.ptr());
            } else if (OB_FAIL(role_ids.push_back(role_info->get_user_id()))) {
            } else if (OB_FAIL(roles_info.push_back(*role_info))) {
            }
          }
          // Operate on each user_name
          for (int i = 0; OB_SUCC(ret) && i < users_info.count(); ++i) {
            const ObUserInfo &user_info = users_info.at(i);
            // Check if there is a cyclic grant
            for (int j = 0; OB_SUCC(ret) && j < roles_info.count(); ++j) {
              if (OB_FAIL(exists_role_grant_cycle(schema_guard,
                                                  user_info,
                                                  &roles_info.at(j)))) {
              }
            }
            // Do the operation
            if (OB_SUCC(ret) && role_ids.count() > 0) {
              ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
              bool log_operation = true;
              if (true == arg.sys_priv_array_.empty()) {
                // No sys_priv granted toghther, log grant role operation
                log_operation = true;
              } else {
                // "grant role" will be logged with "grant sys_priv" later
                log_operation = false;
              }
              if (OB_FAIL(ddl_operator.grant_revoke_role(user_info,
                  role_ids,
                  NULL, /*Single specified role info*/
                  trans,
                  log_operation,
                  true /*is_grant*/,
                  arg.option_))) {
              }
            }
          }
        }
      }
      // Grant sys_privs
      if (OB_SUCC(ret)) {
        if (false == arg.sys_priv_array_.empty()) {
          ObSysPriv *sys_priv = NULL;
          for (int i = 0; OB_SUCC(ret) && i < users_info.count(); ++i) {
            const ObUserInfo &user_info = users_info.at(i);
            uint64_t grantee_id = user_info.get_user_id();
            OZ (schema_guard.get_sys_priv_with_grantee_id(grantee_id,
                                                          sys_priv));
            if (OB_SUCC(ret)) {
              ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
              OZ (ddl_operator.grant_sys_priv_to_ur(grantee_id,
                                                    sys_priv,
                                                    arg.option_,
                                                    arg.sys_priv_array_,
                                                    trans,
                                                    true /*is_grant*/,
                                                    &arg.ddl_stmt_str_,
                                                    schema_guard));
            }
          }
        }
      }
      // End transaction
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      // publish schema
      if (FAILEDx(publish_schema())) {
      }
    } else {
      const ObSArray<ObString> &users_passwd = arg.users_passwd_;
      const ObSArray<ObString> &hosts = arg.hosts_;
      if (OB_UNLIKELY(users_passwd.count() % 2 != 0)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObString user_name;
        ObString host_name;
        ObString pwd;
        int tmp_ret = OB_SUCCESS;
        for (int64_t i = 0; OB_SUCC(ret) && i < users_passwd.count(); i += 2) {
          bool is_user_exist = false;
          uint64_t user_id = OB_INVALID_ID;
          if (OB_FAIL(users_passwd.at(i, user_name))) {
            SQL_ENG_LOG(WARN, "Get string from ObSArray error", "count",
                users_passwd.count(), K(i), K(ret));
          } else if (OB_FAIL(hosts.at(i / 2, host_name))) {
            SQL_ENG_LOG(WARN, "Get string from ObSArray error", "count",
                hosts.count(), K(i), K(ret));
          } else if (OB_FAIL(users_passwd.at(i + 1, pwd))) {
            SQL_ENG_LOG(WARN, "Get string from ObSArray error", "count",
                users_passwd.count(), K(i), K(ret));
          } else if (OB_FAIL(schema_service_->check_user_exist(user_name, host_name,
                  user_id, is_user_exist))) {
          } else if (is_user_exist) {
            if (!pwd.empty()) { //change password
              ObSqlString ddl_stmt_str;
              ObString ddl_sql;
              if (OB_FAIL(ObDDLSqlGenerator::gen_set_passwd_sql(ObAccountArg(user_name, host_name), pwd, ddl_stmt_str))) {
              } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
              } else if (OB_FAIL(set_passwd_in_trans(user_id, pwd, &ddl_sql, schema_guard))) {
              }
            }
          } else if (!is_user_exist) {
            if (arg.need_create_user_ || !pwd.empty()) {
              if (!arg.has_create_user_priv_) {
                tmp_ret = OB_ERR_CREATE_USER_WITH_GRANT;
              } else {
                ObUserInfo user_info;
                
                user_info.set_passwd(pwd);
                if (OB_FAIL(user_info.set_user_name(user_name))) {
                } else if (OB_FAIL(user_info.set_host(host_name))) {
                } else if (OB_FAIL(user_info.set_passwd(pwd))) {
                } else if (OB_FAIL(create_user(user_info,
                                               OB_INVALID_ID,
                                               user_id))) {
                } else {
                  is_user_exist = true;
                }
              }
            } else {
              {
                tmp_ret = OB_PASSWORD_WRONG;
                LOG_USER_ERROR(OB_PASSWORD_WRONG,
                               user_name.length(), user_name.ptr(), host_name.length(), host_name.ptr(), "NO");
              }
            }
          }

          if (OB_SUCC(ret) && is_user_exist) {
            ObNeedPriv need_priv(arg.db_, arg.table_, arg.priv_level_, arg.priv_set_, false,
                                 arg.object_type_, false, OB_PRIV_CHECK_ALL);
            bool is_owner = false;
            if (!is_owner) {
              /* No column level permissions */
              if (arg.column_names_priv_.count() == 0 &&
                  arg.ins_col_ids_.count() +
                  arg.upd_col_ids_.count() +
                  arg.ref_col_ids_.count() == 0) {
                ObObjPrivSortKey obj_priv_key(arg.object_id_,
                                              static_cast<uint64_t>(arg.object_type_),
                                              OB_COMPACT_COLUMN_INVALID_ID,
                                              arg.grantor_id_,
                                              user_id);
                if (OB_FAIL(grant_priv_to_user(user_id,
                                               user_name,
                                               host_name,
                                               need_priv,
                                               arg.obj_priv_array_,
                                               arg.option_,
                                               arg.is_inner_,
                                               obj_priv_key,
                                               schema_guard,
                                               arg.grantor_,
                                               arg.grantor_host_))) {
                }
              } else {
                OZ (grant_table_and_column_mysql(arg,
                                                 user_id,
                                                 user_name,
                                                 host_name,
                                                 need_priv,
                                                 schema_guard));
              }
            }
          }
        }
        if (OB_SUCC(ret) && tmp_ret != OB_SUCCESS) {
          ret = tmp_ret;
        }
      }
    }
  }
  return ret;
}

int ObDDLService::revoke(const ObRevokeUserArg &arg)
{
  int ret = OB_SUCCESS;
  const ObUserInfo *user_info = NULL;
  const bool grant = false;
  
  ObSchemaGetterGuard schema_guard;
  const bool is_revoke_role = arg.role_ids_.count() > 0;
  uint64_t user_id = OB_INVALID_ID;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_INVALID_ID == arg.user_id_) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_user_info(arg.user_id_, user_info))) {
  } else if (OB_ISNULL(user_info)) {
    ret = OB_USER_NOT_EXIST;
  } else if (is_revoke_role) {
    // this process include revoke role
    user_id = user_info->get_user_id();
    ObArray<uint64_t> role_ids;
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.role_ids_.count(); ++i) {
      const uint64_t role_id = arg.role_ids_.at(i);
      const ObUserInfo *role_info = NULL;
      if (OB_FAIL(schema_guard.get_user_info(role_id, role_info))) {
      } else if (NULL == role_info) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        // Determine whether the current role is granted to the user; otherwise, it will not be processed
        ObSEArray<uint64_t, 8> role_id_array = user_info->get_role_id_array();
        for (int j = 0; OB_SUCC(ret) && j < role_id_array.count(); ++j) {
          if (role_info->get_user_id() == role_id_array.at(j)) {
            if (OB_FAIL(role_ids.push_back(role_id_array.at(j)))) {
            }
            break;
          }
        }
      }
    }

    // need revoke role
    if (OB_SUCC(ret) && role_ids.count() > 0) {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      ObDDLSQLTransaction trans(schema_service_);
      ObUserInfo user;
      int64_t refreshed_schema_version = 0;
      if (OB_FAIL(user.assign(*user_info))) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (OB_FAIL(ddl_operator.grant_revoke_role(user,
              role_ids,
              NULL /*Single specified role info*/,
              trans,
              true /*log_operation*/,
              false /*is_grant*/,
              NO_OPTION))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      // publish schema
      if (FAILEDx(publish_schema())) {
      }
    }
  } else if (!arg.revoke_all_) {
    ObSqlString ddl_stmt_str;
    ObString ddl_sql;
    ObNeedPriv need_priv;
    need_priv.priv_set_ = arg.priv_set_;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    if (OB_FAIL(ObDDLSqlGenerator::gen_user_priv_sql(ObAccountArg(user_info->get_user_name_str(), user_info->get_host_name_str()),
                                                     need_priv, grant, ddl_stmt_str))) {
    } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
    } else if (OB_FAIL(grant_revoke_user(arg.user_id_,
                                         arg.priv_set_, grant,
                                         false,
                                         &ddl_sql,
                                         schema_guard))) {
    }
  } else {
    if (OB_FAIL(revoke_all(user_info->get_user_name_str(),
                           user_info->get_host_name_str(), arg.user_id_,
                           schema_guard))) {
    }
  }
  return ret;
}

int ObDDLService::grant_priv_to_user(const uint64_t user_id,
                                     const ObString &user_name,
                                     const ObString &host_name,
                                     const ObNeedPriv &need_priv,
                                     const share::ObRawObjPrivArray &obj_priv_array,
                                     const uint64_t option,
                                     const bool is_from_inner_sql,
                                     ObObjPrivSortKey &obj_priv_key,
                                     share::schema::ObSchemaGetterGuard &schema_guard,
                                     const common::ObString &grantor,
                                     const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObSqlString ddl_stmt_str;
    ObString ddl_sql;
    switch (need_priv.priv_level_) {
      case OB_PRIV_USER_LEVEL: {
        if (OB_FAIL(ObDDLSqlGenerator::gen_user_priv_sql(ObAccountArg(user_name, host_name), need_priv,
                                                         true, ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(grant_revoke_user(user_id, need_priv.priv_set_,
                                             true, is_from_inner_sql, &ddl_sql, schema_guard))) {
        }
        break;
      }
      case OB_PRIV_DB_LEVEL: {
        ObOriginalDBKey db_key(user_id, need_priv.db_);
        if (OB_FAIL(ObDDLSqlGenerator::gen_db_priv_sql(ObAccountArg(user_name, host_name), need_priv,
                                                       true, ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(grant_database(db_key, need_priv.priv_set_, &ddl_sql, schema_guard))) {
        }
        break;
      }
      case OB_PRIV_TABLE_LEVEL: {
        ObTablePrivSortKey table_key(user_id, need_priv.db_, need_priv.table_);
        if (OB_FAIL(ObDDLSqlGenerator::gen_table_priv_sql(ObAccountArg(user_name, host_name), need_priv, true, ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(grant_table(table_key,
                                       need_priv.priv_set_,
                                       &ddl_sql,
                                       obj_priv_array,
                                       option,
                                       obj_priv_key,
                                       schema_guard,
                                       grantor,
                                       grantor_host))) {
        }
        break;
      }
      case OB_PRIV_ROUTINE_LEVEL: {
        ObRoutinePrivSortKey routine_key(user_id, need_priv.db_, need_priv.table_,
                                      obj_priv_key.obj_type_ == (int)ObObjectType::PROCEDURE ? ObRoutineType::ROUTINE_PROCEDURE_TYPE :
                                      obj_priv_key.obj_type_ == (int)ObObjectType::FUNCTION ? ObRoutineType::ROUTINE_FUNCTION_TYPE :
                                      ObRoutineType::INVALID_ROUTINE_TYPE);
        if (OB_FAIL(ObDDLSqlGenerator::gen_routine_priv_sql(ObAccountArg(user_name, host_name), need_priv, true, ddl_stmt_str))) {
        } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
        } else if (OB_FAIL(grant_routine(routine_key,
                                       need_priv.priv_set_,
                                       &ddl_sql,
                                       option,
                                       schema_guard,
                                       grantor,
                                       grantor_host))) {
        }
        break;
      }
      case OB_PRIV_OBJECT_LEVEL: {
        ObObjMysqlPrivSortKey object_key(user_id, need_priv.table_, obj_priv_key.obj_type_);
        ObObjPrivMysqlDDLService objpriv_mysql_ddl_service(this);
        if (OB_FAIL(objpriv_mysql_ddl_service.grant_object(object_key,
                                                     need_priv.priv_set_,
                                                     option,
                                                     schema_guard,
                                                     grantor,
                                                     grantor_host))) {
        }
        break;
      }
      default: {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("Unexpected grant level", "GrantLevel", need_priv.priv_level_);
      }
    }
  }
  return ret;
}

int ObDDLService::grant_table_and_column_mysql(const obcall::ObGrantArg &arg,
                                               uint64_t user_id,
                                               const ObString &user_name,
                                               const ObString &host_name,
                                               const ObNeedPriv &need_priv,
                                               share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( user_id)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      ObTablePrivSortKey table_key(user_id, need_priv.db_, need_priv.table_);
      const share::ObRawObjPrivArray obj_priv_array;
      const share::schema::ObObjPrivSortKey obj_key;
      uint64_t option = 0;
      ObSqlString ddl_stmt_str;
      ObString ddl_stmt;
      if (OB_FAIL(ObDDLSqlGenerator::gen_table_priv_sql(ObAccountArg(user_name, host_name),
                                                        need_priv, true, ddl_stmt_str))) {
      } else if (OB_FALSE_IT(ddl_stmt = ddl_stmt_str.string())) {
      } else if (OB_FAIL(ddl_operator.grant_table(table_key,
                                                  arg.priv_set_,
                                                  &ddl_stmt,
                                                  trans,
                                                  obj_priv_array,
                                                  option,
                                                  obj_key,
                                                  arg.grantor_,
                                                  arg.grantor_host_))) {
      } else if (OB_FAIL(grant_or_revoke_column_priv_mysql( arg.object_id_, user_id,
                                                            user_name, host_name, need_priv.db_,
                                                            need_priv.table_, arg.column_names_priv_,
                                                            ddl_operator, trans, schema_guard, true))) {
      }

      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::grant_or_revoke_column_priv_mysql(const uint64_t table_id,
                                                    const uint64_t user_id,
                                                    const ObString& user_name,
                                                    const ObString& host_name,
                                                    const ObString& db,
                                                    const ObString& table,
                                                    const ObIArray<std::pair<ObString, ObPrivType>> &column_names_priv,
                                                    ObDDLOperator &ddl_operator,
                                                    ObDDLSQLTransaction &trans,
                                                    ObSchemaGetterGuard &schema_guard,
                                                    const bool is_grant)
{
  int ret = OB_SUCCESS;
  common::hash::ObHashMap<ObColumnSchemaHashWrapper, ObPrivSet> col_privs;
  if (OB_FAIL(col_privs.create(OB_MAX_COLUMN_NUMBER, lib::ObLabel("ColPriv")))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < column_names_priv.count(); i++) {
      ObColumnSchemaHashWrapper column_key(column_names_priv.at(i).first);
      ObPrivSet priv_set = 0;
      int hash_ret = col_privs.get_refactored(column_key, priv_set);
      if (hash_ret == OB_HASH_NOT_EXIST || hash_ret == OB_SUCCESS) {
        priv_set |= column_names_priv.at(i).second;
        if (OB_FAIL(col_privs.set_refactored(column_key, priv_set, 1))) {
        }
      } else {
        ret = hash_ret;
      }
    }
  }

  for (common::hash::ObHashMap<ObColumnSchemaHashWrapper, ObPrivSet>::iterator it = col_privs.begin();
       OB_SUCC(ret) && it != col_privs.end(); it++)  {
    ObColumnPrivSortKey column_key(user_id, db, table, it->first.column_name_);
    ObSqlString ddl_stmt_str;
    ObString ddl_stmt;
    ObNeedPriv need_priv;
    need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
    need_priv.priv_set_ = it->second;
    need_priv.db_ = db;
    need_priv.table_ = table;
    if (OB_FAIL(need_priv.columns_.push_back(it->first.column_name_))) {
    } else if (OB_FAIL(ObDDLSqlGenerator::gen_column_priv_sql(ObAccountArg(user_name, host_name),
                                                        need_priv, is_grant, ddl_stmt_str))) {
    } else if (OB_FALSE_IT(ddl_stmt = ddl_stmt_str.string())) {
    } else if (OB_FAIL(ddl_operator.grant_column(schema_guard,
                                          column_key,
                                          it->second,
                                          &ddl_stmt,
                                          trans,
                                          is_grant))) {
    }
  }
  return ret;
}

int ObDDLService::revoke_all(
    const ObString &user_name,
    const ObString &host_name,
    const uint64_t user_id,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id
      || user_name.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      ObSqlString ddl_stmt_str;
      ObString ddl_sql;
      if (OB_FAIL(ObDDLSqlGenerator::gen_revoke_all_sql(ObAccountArg(user_name, host_name), ddl_stmt_str))) {
      } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
      } else if (OB_FAIL(ddl_operator.grant_revoke_user(user_id,
                                                        OB_PRIV_ALL|OB_PRIV_GRANT,
                                                        false, false, &ddl_sql, trans))) {
      } else if (OB_FAIL(ddl_operator.drop_db_table_privs(user_id, trans))) {
      } else { }

      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }
  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::grant_revoke_user(
    const uint64_t user_id,
    const ObPrivSet priv_set,
    const bool grant,
    const bool is_from_inner_sql,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.grant_revoke_user(user_id, priv_set, grant, is_from_inner_sql, ddl_stmt_str, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

#define PUSH_BACK_ROLE_ID_INFO(target_disable_flag) \
        OZ (role_id_array.push_back(role_id));             \
        OZ (disable_flag_array.push_back(target_disable_flag));   \
        OX (need_flush = true);

int ObDDLService::build_need_flush_role_array(
  ObSchemaGetterGuard &schema_guard,
  const ObUserInfo *user_info,
  const ObAlterUserRoleArg &arg,
  bool &need_flush,
  ObIArray<uint64_t> &role_id_array,
  ObIArray<uint64_t> &disable_flag_array)
{
  int ret = OB_SUCCESS;
  uint64_t role_id = 0;
  uint64_t target_disable_flag = 0;
  uint64_t org_disable_flag = 0;
  ObSEArray<uint64_t, 8> org_role_id_array;
  ObSEArray<uint64_t, 8> org_disable_flag_array;
  UNUSED(schema_guard);
  need_flush = false;
  CK (OB_NOT_NULL(user_info));
  switch (arg.default_role_flag_) {
  case OB_DEFAULT_ROLE_ALL:
  case OB_DEFAULT_ROLE_NONE:
    if (OB_DEFAULT_ROLE_ALL == arg.default_role_flag_) {
      target_disable_flag = 0;
    } else {
      target_disable_flag = 1;
    }
    CK (user_info->get_role_count() == user_info->get_role_id_option_array().count());
    for (int i = 0; OB_SUCC(ret) && i < user_info->get_role_count(); i++) {
      role_id = user_info->get_role_id_array().at(i);
      OX (org_disable_flag = user_info->get_disable_option(
                                        user_info->get_role_id_option_array().at(i)));
      if (OB_SUCC(ret) && org_disable_flag != target_disable_flag) {
        PUSH_BACK_ROLE_ID_INFO(target_disable_flag);
      }
    }
    break;
  case OB_DEFAULT_ROLE_LIST:
  case OB_DEFAULT_ROLE_ALL_EXCEPT:
    uint64_t invited_target_disable_flag;
    uint64_t black_target_disable_flag;
    if (arg.default_role_flag_ == OB_DEFAULT_ROLE_LIST) {
      invited_target_disable_flag = 0;
      black_target_disable_flag = 1;
    } else {
      invited_target_disable_flag = 1;
      black_target_disable_flag = 0;
    }

    CK (user_info->get_role_count() == user_info->get_role_id_option_array().count());
    for (int i = 0; OB_SUCC(ret) && i < user_info->get_role_count(); i++) {
      role_id = user_info->get_role_id_array().at(i);
      OX (org_disable_flag = user_info->get_disable_option(
                                      user_info->get_role_id_option_array().at(i)));
      if (OB_SUCC(ret)) {
        if (has_exist_in_array(arg.role_id_array_, role_id)) {
          // If it is in the whitelist and the original has been disabled, update is required
          if (org_disable_flag != invited_target_disable_flag) {
            PUSH_BACK_ROLE_ID_INFO(invited_target_disable_flag);
          }
        } else {
          // If it is not in the whitelist and the original has been enabled, update is required
          if (org_disable_flag != black_target_disable_flag) {
            PUSH_BACK_ROLE_ID_INFO(black_target_disable_flag);
          }
        }
      }
    }
    break;
  default:
    ret = OB_INVALID_ARGUMENT;
    break;
  }
  return ret;
}

int ObDDLService::alter_user_default_role(const ObAlterUserRoleArg &arg)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  ObSEArray<uint64_t, 8> role_id_array;
  ObSEArray<uint64_t, 8> disable_flag_array;
  const ObUserInfo *user_info = NULL;
  bool need_publish = false;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(arg.user_ids_.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.user_ids_.count(); ++i) {
      const uint64_t user_id = arg.user_ids_.at(i);
      bool need_flush = false;
      role_id_array.reuse();
      disable_flag_array.reuse();
      if (OB_FAIL(schema_guard.get_user_info(user_id, user_info))) {
      } else if (OB_ISNULL(user_info)) {
        ret = OB_ERR_USER_NOT_EXIST;
      } else if (OB_FAIL(build_need_flush_role_array(schema_guard,
                                                     user_info,
                                                     arg,
                                                     need_flush,
                                                     role_id_array,
                                                     disable_flag_array))) {
      } else if (need_flush) {
        if (!trans.is_started()) {
          int64_t refreshed_schema_version = 0;
          if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
          } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
          }
        }
        if (OB_SUCC(ret)
            && OB_FAIL(ddl_operator.alter_user_default_role(arg.ddl_stmt_str_,
                                                            *user_info,
                                                            role_id_array,
                                                            disable_flag_array,
                                                            trans))) {
        } else if (OB_SUCC(ret)) {
          need_publish = true;
        }
      }
    }

    if (trans.is_started()) {
      const int tmp_ret = trans.end(OB_SUCC(ret));
      if (OB_SUCCESS != tmp_ret) {
        LOG_WARN("transaction end failed", K(tmp_ret), K(ret));
        if (OB_SUCC(ret)) {
          ret = tmp_ret;
        }
      }
    }
    if (OB_SUCC(ret) && need_publish && OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}


int ObDDLService::lock_user(const obcall::ObLockUserArg &arg,
                            ObIArray<int64_t> &failed_index)
{
  int ret = OB_SUCCESS;
  
  failed_index.reset();
  ObSqlString ddl_stmt_str;
  ObString ddl_sql;
  uint64_t user_id = OB_INVALID_ID;
  ObAccountArg account;
  for (int64_t i = 0; OB_SUCC(ret) && i < arg.users_.count(); ++i) {
    ObSchemaGetterGuard schema_guard; //FIXME@xiyu: inside for ?
    ddl_stmt_str.reuse();
    ddl_sql.reset();
    user_id = OB_INVALID_ID;
    account.user_name_ = arg.users_.at(i);
    account.host_name_ = arg.hosts_.at(i);;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else {
      if (OB_FAIL(schema_guard.get_user_id(account.user_name_, account.host_name_, user_id))) {
      } else if (OB_INVALID_ID == user_id) {
        ret = OB_SUCCESS; //no such user, recover
        LOG_WARN("Try to lock/unlock non-exist user", K(account));
        if (OB_FAIL(failed_index.push_back(i))) {
        }
      } else if (OB_FAIL(ObDDLSqlGenerator::gen_lock_user_sql(account, arg.locked_, ddl_stmt_str))) {
      } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
      } else if (OB_FAIL(lock_user_in_trans(user_id, arg.locked_, &ddl_sql, schema_guard))) {
        ret = OB_SUCCESS; //lock fail, try next, recover
        if (OB_FAIL(failed_index.push_back(i))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::lock_user_in_trans(const uint64_t user_id,
                                     const bool locked,
                                     const ObString *ddl_stmt_str,
                                     share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.lock_user(user_id, locked, ddl_stmt_str, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}


int ObDDLService::grant_database(
    const share::schema::ObOriginalDBKey &db_key,
    const ObPrivSet priv_set,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if(!db_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (!is_user_exist( db_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.grant_database(db_key, priv_set, ddl_stmt_str, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::revoke_database(
    const share::schema::ObOriginalDBKey &db_key,
    const ObPrivSet priv_set)
{
  int ret = OB_SUCCESS;
  
  ObSchemaGetterGuard schema_guard;
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (!db_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( db_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.revoke_database(db_key, priv_set, trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::revoke_role_inner_trans(
    ObDDLOperator &ddl_operator,
    ObMySQLTransaction &trans,
    ObSchemaGetterGuard &schema_guard,
    const uint64_t user_id,
    const common::ObSArray<uint64_t> &role_ids,
    const bool log_operation)
{
  int ret = OB_SUCCESS;
  const ObUserInfo *user_info = NULL;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_user_info(user_id, user_info))) {
  } else if (OB_ISNULL(user_info)) {
    ret = OB_USER_NOT_EXIST;
  } else if (role_ids.count() > 0) {
    ObArray<uint64_t> role_id_array;
    for (int64_t i = 0; OB_SUCC(ret) && i < role_ids.count(); ++i) {
      const uint64_t role_id = role_ids.at(i);
      const ObUserInfo *role_info = NULL;
      if (OB_FAIL(schema_guard.get_user_info(role_id, role_info))) {
      } else if (NULL == role_info) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        // Determine whether the current role is granted to the user; otherwise, it will not be processed
        ObSEArray<uint64_t, 8> role_id_array_from_user = user_info->get_role_id_array();
        for (int j = 0, found_role = 0;
             OB_SUCC(ret) && 0 == found_role && j < role_id_array_from_user.count(); ++j) {
          if (role_info->get_user_id() == role_id_array_from_user.at(j)) {
            if (OB_FAIL(role_id_array.push_back(role_id_array_from_user.at(j)))) {
            }
            found_role = 1;
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      if (role_id_array.count() > 0) {
        if (OB_FAIL(ddl_operator.grant_revoke_role(*user_info,
                                      role_id_array,
                                      NULL, /*Single specified role info*/
                                      trans,
                                      log_operation, /*log_operation*/
                                      false, /*is_grant*/
                                      NO_OPTION))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::grant_table(
    const share::schema::ObTablePrivSortKey &table_key,
    const ObPrivSet priv_set,
    const ObString *ddl_stmt_str,
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (!table_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( table_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);

      if (OB_FAIL(ddl_operator.grant_table(table_key,
                                           priv_set,
                                           ddl_stmt_str,
                                           trans,
                                           share::ObRawObjPrivArray(),
                                           0,
                                           ObObjPrivSortKey()))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::grant_table(
    const share::schema::ObTablePrivSortKey &table_key,
    const ObPrivSet priv_set,
    const ObString *ddl_stmt_str,
    const share::ObRawObjPrivArray &obj_priv_array,
    const uint64_t option,
    const share::schema::ObObjPrivSortKey &obj_key,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (!table_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( table_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.grant_table(table_key,
                                           priv_set,
                                           ddl_stmt_str,
                                           trans,
                                           obj_priv_array,
                                           option,
                                           obj_key,
                                           grantor,
                                           grantor_host))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::revoke_table_and_column_mysql(const obcall::ObRevokeTableArg& arg)
{
  int ret = OB_SUCCESS;
  
  ObSchemaGetterGuard schema_guard;
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObPrivSet priv_set = arg.priv_set_;
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      ObTablePrivSortKey table_priv_key(arg.user_id_, arg.db_, arg.table_);
      ObObjPrivSortKey obj_priv_key(arg.obj_id_,
                                    arg.obj_type_,
                                    OBJ_LEVEL_FOR_TAB_PRIV,
                                    arg.grantor_id_,
                                    arg.user_id_);
      share::ObRawObjPrivArray obj_priv_array; //useless
      if (priv_set != 0 && OB_FAIL(ddl_operator.revoke_table(table_priv_key, priv_set, trans,
                                                             obj_priv_key, obj_priv_array, false,
                                                             arg.grantor_, arg.grantor_host_))) {
      } else {
        ObSEArray<std::pair<ObString, ObPrivType>, 4> column_names_priv;
        if (OB_FAIL(append(column_names_priv, arg.column_names_priv_))) {
        } else if ((priv_set & OB_PRIV_SELECT) != 0
           || (priv_set & OB_PRIV_INSERT) != 0
           || (priv_set & OB_PRIV_UPDATE) != 0
           || (priv_set & OB_PRIV_REFERENCES) != 0) {
          ObSEArray<const ObColumnPriv *, 4> column_privs;
          if (OB_FAIL(schema_guard.get_column_priv_in_table(arg.user_id_, arg.db_, arg.table_, column_privs))) {
          } else {
            for (int64_t i = 0; OB_SUCC(ret) && i < column_privs.count(); i++) {
              if (OB_ISNULL(column_privs.at(i))) {
                ret = OB_ERR_UNEXPECTED;
              } else if ((priv_set & OB_PRIV_SELECT) != 0
                          && (column_privs.at(i)->get_priv_set() & OB_PRIV_SELECT) != 0) {
                if (OB_FAIL(column_names_priv.push_back(
                                          std::make_pair(column_privs.at(i)->get_column_name_str(), OB_PRIV_SELECT)))) {
                }
              }
              if (OB_FAIL(ret)) {
              } else if ((priv_set & OB_PRIV_INSERT) != 0
                          && (column_privs.at(i)->get_priv_set() & OB_PRIV_INSERT) != 0) {
                if (OB_FAIL(column_names_priv.push_back(
                                          std::make_pair(column_privs.at(i)->get_column_name_str(), OB_PRIV_INSERT)))) {
                }
              }
              if (OB_FAIL(ret)) {
              } else if ((priv_set & OB_PRIV_UPDATE) != 0
                        && (column_privs.at(i)->get_priv_set() & OB_PRIV_UPDATE) != 0) {
                if (OB_FAIL(column_names_priv.push_back(
                                          std::make_pair(column_privs.at(i)->get_column_name_str(), OB_PRIV_UPDATE)))) {
                }
              }
              if (OB_FAIL(ret)) {
              } else if ((priv_set & OB_PRIV_REFERENCES) != 0
                          && (column_privs.at(i)->get_priv_set() & OB_PRIV_REFERENCES) != 0) {
                if (OB_FAIL(column_names_priv.push_back(
                                          std::make_pair(column_privs.at(i)->get_column_name_str(), OB_PRIV_REFERENCES)))) {
                }
              }
            }
          }
        }
        if (OB_SUCC(ret)) {
          const ObUserInfo *user_info = NULL;
          if (OB_FAIL(schema_guard.get_user_info(arg.user_id_, user_info))) {
          } else if (OB_ISNULL(user_info)) {
            ret = OB_USER_NOT_EXIST;
          } else if (OB_FAIL(grant_or_revoke_column_priv_mysql( arg.obj_id_, arg.user_id_,
                                                              user_info->get_user_name_str(),
                                                              user_info->get_host_name_str(),
                                                              arg.db_, arg.table_, column_names_priv,
                                                              ddl_operator, trans, schema_guard, false))) {
          }
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
  }
    // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}
int ObDDLService::revoke_table(
    const obcall::ObRevokeTableArg &arg,
    const share::schema::ObTablePrivSortKey &table_key,
    const ObPrivSet priv_set,
    const share::schema::ObObjPrivSortKey &obj_key,
    const share::ObRawObjPrivArray &obj_priv_array,
    const bool revoke_all_ora)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;
  ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (!table_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(check_based_schema_objects(schema_guard, arg))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( table_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.revoke_table(table_key, priv_set, trans,
          obj_key, obj_priv_array, revoke_all_ora))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

int ObDDLService::revoke_routine(
    const share::schema::ObRoutinePrivSortKey &routine_key,
    const ObPrivSet priv_set,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;
  ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (!routine_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( routine_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.revoke_routine(routine_key, priv_set, trans, true, true, grantor, grantor_host))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}


int ObDDLService::grant_routine(
    const share::schema::ObRoutinePrivSortKey &routine_key,
    const ObPrivSet priv_set,
    const ObString *ddl_stmt_str,
    const uint64_t option,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
  } else if (!routine_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDDLSQLTransaction trans(schema_service_);
    if (!is_user_exist( routine_key.user_id_)) {
      ret = OB_USER_NOT_EXIST;
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.grant_routine(routine_key,
                                           priv_set,
                                           trans,
                                           option,
                                           true,
                                           grantor,
                                           grantor_host))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
    }
  }

  // publish schema
  if (OB_SUCC(ret)) {
    ret = publish_schema();
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObDDLService::check_outline_exist(share::schema::ObOutlineInfo &outline_info,
                                      const bool create_or_replace, bool &is_update)
{
  //can not create same signature with different name, so we must check if signature
  //exists first
  int ret = OB_SUCCESS;
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(OB_INVALID_ID == outline_info.get_database_id()
                         || outline_info.get_name_str().empty()
                         || (!outline_info.is_format() && outline_info.get_signature_str().empty() &&
                            !ObOutlineInfo::is_sql_id_valid(outline_info.get_sql_id_str()))
                         || (outline_info.is_format() && outline_info.get_format_sql_text_str().empty() &&
                            !ObOutlineInfo::is_sql_id_valid(outline_info.get_format_sql_id_str())))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    is_update = false;
    bool is_outline_exist_with_name = false;
    bool is_outline_exist_with_signature_or_sql_id = false;
    uint64_t outline_id = OB_INVALID_ID;
    if (OB_FAIL(schema_service_->check_outline_exist_with_name(outline_info.get_database_id(),
                outline_info.get_name_str(),
                outline_id,
                outline_info.is_format(),
                is_outline_exist_with_name))) {
    } else {
      if (!outline_info.get_signature_str().empty()) {
        if (OB_FAIL(schema_service_->check_outline_exist_with_sql(outline_info.get_database_id(),
                 outline_info.get_signature_str(),
                 outline_info.is_format(),
                 is_outline_exist_with_signature_or_sql_id))) {
        }
      } else {
        if (OB_FAIL(schema_service_->check_outline_exist_with_sql_id(outline_info.get_database_id(),
                 (outline_info.is_format() ? outline_info.get_format_sql_id_str() : outline_info.get_sql_id_str()),
                 outline_info.is_format(),
                 is_outline_exist_with_signature_or_sql_id))) {
        }
      }
    }

    if (OB_SUCCESS != ret) {
    } else if (create_or_replace && is_outline_exist_with_name && is_outline_exist_with_signature_or_sql_id) {
      const ObOutlineInfo *orig_outline = NULL;
      ObSchemaGetterGuard schema_guard;
      if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_outline_info_with_name(outline_info.get_database_id(),
                  outline_info.get_name_str(),
                  outline_info.is_format(),
                  orig_outline))) {
      } else if (OB_ISNULL(orig_outline)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_UNLIKELY(orig_outline->get_signature_str() != outline_info.get_signature_str())) {
        ret = OB_INVALID_OUTLINE;
        LOG_USER_ERROR(OB_INVALID_OUTLINE,
                       "create or replace outline with same name, but sql signatures are different");
      } else {
        outline_info.set_outline_id(orig_outline->get_outline_id());
        is_update = true;//create or replace and the outline with same name and same paramlized sql exists
      }
    } else if (is_outline_exist_with_name) {
      ret = OB_ERR_OUTLINE_EXIST;
      LOG_USER_ERROR(OB_ERR_OUTLINE_EXIST, outline_info.get_name_str().length(), outline_info.get_name_str().ptr());
    } else if (is_outline_exist_with_signature_or_sql_id) {
      ObString outline_name;
      outline_name = outline_info.is_format() ? outline_info.get_format_sql_text_str() : outline_info.get_sql_text_str();
      ret = OB_ERR_OUTLINE_EXIST;
      LOG_USER_ERROR(OB_ERR_OUTLINE_EXIST, outline_name.length(),
                     outline_name.ptr());
    } else {/*do nothing*/}
  }
  return ret;
}

int ObDDLService::create_outline(share::schema::ObOutlineInfo &outline_info,
                                 const bool is_update,
                                 const common::ObString *ddl_stmt_str,
                                 share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  if (OB_FAIL(check_inner_stat())) {
  } // else if (!outline_info.is_valid()) {
  //   ret = OB_INVALID_ARGUMENT;
  //   LOG_WARN("invalid argument", K(outline_info), K(is_update), K(ret));
  // }
  else {
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      if (!is_update) {
        ret = ddl_operator.create_outline(outline_info, trans, ddl_stmt_str);
      } else {
        ret = ddl_operator.replace_outline(outline_info, trans, ddl_stmt_str);
      }
      if (OB_FAIL(ret)) {
      }
    }

    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(publish_schema())) {
      }
    }
  }

  LOG_INFO("finish create outline", K(outline_info), K(is_update), K(ret));
  return ret;
}

int ObDDLService::alter_outline_in_trans(const obcall::ObAlterOutlineArg &arg)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    const ObAlterOutlineInfo &alter_outline_info = arg.alter_outline_info_;
    ObOutlineInfo new_outline_info;
    

    ObSchemaGetterGuard schema_guard;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else {
      const ObString &database_name = arg.db_name_;
      const ObString &outline_name = alter_outline_info.get_name_str();
      const ObOutlineInfo *orig_outline_info = NULL;
      bool is_format = alter_outline_info.is_format();
      if (database_name.empty() || outline_name.empty()) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(schema_guard.get_outline_info_with_name(database_name,
                                                                 outline_name,
                                                                 is_format,
                                                                 orig_outline_info))) {
      } else if (NULL == orig_outline_info) {
          ret = OB_OUTLINE_NOT_EXIST;
          LOG_USER_ERROR(OB_OUTLINE_NOT_EXIST, database_name.length(), database_name.ptr(),
                         outline_name.length(), outline_name.ptr());
      } else if (OB_UNLIKELY(
              orig_outline_info->get_signature_str() != alter_outline_info.get_signature_str())) {
        ret = OB_INVALID_OUTLINE;
        LOG_USER_ERROR(OB_INVALID_OUTLINE, "cannot change existing outline using a different SQL text");
      } else {
        //copy from the old outline info
        new_outline_info = *orig_outline_info;
        const ObString &outline_name = new_outline_info.get_name_str();
        if (OB_FAIL(new_outline_info.get_err_ret())) {
        } else if (alter_outline_info.get_alter_option_bitset().has_member(
                obcall::ObAlterOutlineArg::ADD_OUTLINE_CONTENT))  {
          //add outline_content
          const ObString &orig_outline_content = orig_outline_info->get_outline_content_str();
          if (!orig_outline_content.empty()) {
            ret = OB_ERR_OUTLINE_CONTENT_EXIST;
            LOG_USER_ERROR(OB_ERR_OUTLINE_CONTENT_EXIST, orig_outline_content.length(),
                           orig_outline_content.ptr(), outline_name.length(),
                           outline_name.ptr());
          } else if (alter_outline_info.get_outline_content_str().empty()) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            new_outline_info.set_outline_content(alter_outline_info.get_outline_content_str());
            // Only this place is set to sql_text, to ensure that if there is an outline on the sql statement,
            // the content in sql_text is the sql that created the outline
            new_outline_info.set_sql_text(alter_outline_info.get_sql_text_str());
          }
        } else {/*do nothing*/}

        if (OB_SUCC(ret)) {
          ObDDLSQLTransaction trans(schema_service_);
          ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
          int64_t refreshed_schema_version = 0;
          if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
          } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
          } else if (OB_FAIL(ddl_operator.alter_outline(new_outline_info, trans, &arg.ddl_stmt_str_))) {
          } else {/*do nothing*/}

          if (trans.is_started()) {
            int temp_ret = OB_SUCCESS;
            if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
              LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
              ret = (OB_SUCC(ret)) ? temp_ret : ret;
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::alter_outline(const obcall::ObAlterOutlineArg &alter_outline_arg)
{
  int ret = OB_SUCCESS;
  int64_t start_usec = 0;
  int64_t end_usec = 0;
  int64_t cost_usec = 0;
  
  start_usec = ObTimeUtility::current_time();
  if (OB_FAIL(check_inner_stat())) {
  }
  //do alter table in transaction
  if (OB_SUCC(ret)) {
    if (OB_FAIL(alter_outline_in_trans(alter_outline_arg))) {
    }
    end_usec = ObTimeUtility::current_time();
    cost_usec = end_usec - start_usec;
    start_usec = end_usec;
    LOG_INFO("alter_outline_in_trans cost: ", K(cost_usec));
  }
  //refresh table schema
  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
    end_usec = ObTimeUtility::current_time();
    cost_usec = end_usec - start_usec;
    LOG_INFO("publish_schema cost: ", K(cost_usec));
  }
  return ret;
}

int ObDDLService::drop_outline(const obcall::ObDropOutlineArg &arg)
{
  int ret = OB_SUCCESS;
  
  const ObString &database_name = arg.db_name_;
  const ObString &outline_name = arg.outline_name_;
  uint64_t outline_id = OB_INVALID_ID;
  ObDDLSQLTransaction trans(schema_service_);
  ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(check_inner_stat())) {
  } else if (database_name.empty() || outline_name.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else {
    //check database
    uint64_t database_id = OB_INVALID_ID;
    if (OB_SUCC(ret)) {
      bool database_exist = false;
      if (database_name == OB_MOCK_DEFAULT_DATABASE_NAME) {
        database_id = OB_MOCK_DEFAULT_DATABASE_ID;
        database_exist = true;
      } else if (OB_FAIL(schema_service_->check_database_exist(database_name,
                                                        database_id,
                                                        database_exist))) {
      } else if (!database_exist) {
        ret = OB_ERR_BAD_DATABASE;
        LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
      } else if (OB_INVALID_ID == database_id) {
        ret = OB_ERR_BAD_DATABASE;
        LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
      }
    }

    bool outline_exist = false;
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(ret)) {
      //do nothing
    } else if (OB_FAIL(schema_service_->check_outline_exist_with_name(database_id,
                                                                      outline_name, outline_id,
                                                                      arg.is_format_, outline_exist))) {
    } else if (!outline_exist) {
      ret = OB_OUTLINE_NOT_EXIST;
      LOG_USER_ERROR(OB_OUTLINE_NOT_EXIST, database_name.length(), database_name.ptr(), outline_name.length(), outline_name.ptr());
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else {
      ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
      if (OB_FAIL(ddl_operator.drop_outline(database_id,
                                            outline_id,
                                            trans,
                                            &arg.ddl_stmt_str_))) {
      } else {/*do nothing*/}
    }
  }

  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(publish_schema())) {
    }
  }

  LOG_INFO("finish drop outline", K(database_name), K(outline_name), K(ret));
  return ret;
}


int ObDDLService::recompile_view(const ObTableSchema &view_schema, const bool reset_view_column_infos, ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  
  int64_t refreshed_schema_version = 0;
  ObSchemaService *schema_service = nullptr;
  CK (OB_NOT_NULL(schema_service_) && OB_NOT_NULL(schema_service = schema_service_->get_schema_service()));
  LOG_TRACE("recompile view", K(view_schema.get_table_id()), K(view_schema.get_table_name()), K(ret), K(reset_view_column_infos));
  ObSchemaGetterGuard schema_guard;
  const ObSimpleTableSchemaV2 *view_schema_in_guard = nullptr;
  if (OB_FAIL(ret)) {
  } else if (!view_schema.is_view_table()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_simple_table_schema( view_schema.get_table_id(), view_schema_in_guard))) {
  } else if (nullptr == view_schema_in_guard) {
  } else if (view_schema_in_guard->get_schema_version() > view_schema.get_schema_version()) {
    // view is deleted or modified before, ignore this recompile task
    LOG_TRACE("task is ignore", K(view_schema_in_guard->get_schema_version()), K(view_schema.get_schema_version()));
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObTableSchema new_view_schema;
    ObObjectStatus new_status = reset_view_column_infos ? ObObjectStatus::INVALID : ObObjectStatus::VALID;
    const bool update_object_status_ignore_version = false;
    if (OB_FAIL(schema_service_->gen_new_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(new_view_schema.assign(view_schema))) {
    } else if (FALSE_IT(new_view_schema.set_schema_version(refreshed_schema_version))) {
    } else if (view_schema.get_column_count() > 0
               && OB_FAIL(ddl_operator.update_view_columns(new_view_schema, trans))) {
    } else if (OB_FAIL(ddl_operator.update_table_status(new_view_schema, refreshed_schema_version,
                                                        new_status, update_object_status_ignore_version,
                                                        trans))) {
    }
  }
  return ret;
}

int ObDDLService::check_user_exist(const share::schema::ObUserInfo &user_info) const
{
  int ret = OB_SUCCESS;
  bool is_user_name_exist = false;
  bool is_user_id_exist = false;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_FAIL(schema_service_->check_user_exist(user_info.get_user_name_str(), user_info.get_host_name_str(), is_user_name_exist))) {
  } else if (OB_INVALID_ID != user_info.get_user_id()
      && OB_FAIL(schema_service_->check_user_exist(
      user_info.get_user_id(), is_user_id_exist))) {
  } else if (is_user_name_exist || is_user_id_exist) {
    ret = OB_ERR_USER_EXIST;
  }
  return ret;
}

bool ObDDLService::is_user_exist(const uint64_t user_id) const
{
  bool is_user_id_exist = false;
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_INVALID_ID == user_id) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_service_->check_user_exist(user_id, is_user_id_exist))) {
  }
  return is_user_id_exist;
}


int ObDDLService::create_mysql_roles_in_trans(const bool if_not_exist,
                                              ObIArray<share::schema::ObUserInfo> &user_infos)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  ObDDLSQLTransaction trans(schema_service_);
  ObSqlString ddl_stmt_str;
  ObSqlString exist_user_str;
  bool role_exist_error = false;
  ObSchemaService *schema_service_impl = NULL;
  ObArray<int> skip_index;

  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service_impl = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  }

  for (int i = 0; OB_SUCC(ret) && i < user_infos.count(); i++) {
    share::schema::ObUserInfo &user_info = user_infos.at(i);
    if (!user_info.is_role()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(check_user_exist(user_info))) {
      if (OB_ERR_USER_EXIST == ret) {
        ret = OB_SUCCESS;
        if (if_not_exist) {
          LOG_USER_NOTE(OB_ERR_USER_ALREADY_EXISTS,
                        user_infos.at(i).get_user_name_str().length(),
                        user_infos.at(i).get_user_name_str().ptr(),
                        user_infos.at(i).get_host_name_str().length(),
                        user_infos.at(i).get_host_name_str().ptr());
          if (OB_FAIL(skip_index.push_back(i))) {
          }
        } else {
          role_exist_error = true;
          if (OB_FAIL(exist_user_str.append_fmt("'%.*s'@'%.*s',",
                                                user_info.get_user_name_str().length(),
                                                user_info.get_user_name_str().ptr(),
                                                user_info.get_host_name_str().length(),
                                                user_info.get_host_name_str().ptr()))) {
          }
        }
      } else {
      }
    }
  }

  if (OB_SUCC(ret) && role_exist_error) {
    ret = OB_CANNOT_USER;
    if (exist_user_str.length() > 0) {
      exist_user_str.set_length(exist_user_str.length() - 1);
    }
    LOG_USER_ERROR(OB_CANNOT_USER, (int)strlen("CREATE ROLE"), "CREATE ROLE",
                    exist_user_str.string().length(), exist_user_str.string().ptr());
  }

  if (OB_SUCC(ret) && skip_index.count() < user_infos.count()) {

    if (OB_SUCC(ret)) {
      if (OB_FAIL(ddl_stmt_str.append("CREATE ROLE "))) {
      }
      for (int i = 0; OB_SUCC(ret) && i < user_infos.count(); i++) {
        share::schema::ObUserInfo &user_info = user_infos.at(i);
        if (has_exist_in_array(skip_index, i)) {
          //skip
        } else if (OB_FAIL(ddl_stmt_str.append_fmt("`%.*s`@`%.*s`,",
                                            user_info.get_user_name_str().length(),
                                            user_info.get_user_name_str().ptr(),
                                            user_info.get_host_name_str().length(),
                                            user_info.get_host_name_str().ptr()))) {
        }
      }
      if (OB_SUCC(ret) && ddl_stmt_str.length() > 0) {
        ddl_stmt_str.set_length(ddl_stmt_str.length() - 1);
      }
    }

    if (OB_SUCC(ret)) {
      int64_t refreshed_schema_version = 0;
      if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      }
    }

    for (int i = 0; OB_SUCC(ret) && i < user_infos.count(); i++) {
      share::schema::ObUserInfo &user_info = user_infos.at(i);
      if (has_exist_in_array(skip_index, i)) {
        //skip
      } else {
        uint64_t new_user_id = user_info.get_user_id();
        if (OB_FAIL(schema_service_impl->fetch_new_user_id(new_user_id))) {
        } else {
          user_info.set_user_id(new_user_id);
        }
        if (OB_SUCC(ret)) {
          ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
          ObString ddl_sql = ddl_stmt_str.string();
          if (OB_FAIL(ddl_operator.create_user(user_info, (0 == i) ? &ddl_sql : NULL, trans))) {
          }
        }
      }
    }

    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }

    // publish schema
    if (OB_SUCC(ret)) {
      ret = publish_schema();
      if (OB_FAIL(ret)) {
      }
    }
  }
  return ret;
}

int ObDDLService::create_user_in_trans(share::schema::ObUserInfo &user_info,
                                       uint64_t creator_id,
                                       uint64_t &user_id,
                                       share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_);
  
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObSqlString ddl_stmt_str;
    ObString ddl_sql;
    const bool is_role = user_info.is_role();
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
    } else if (OB_FAIL(ObDDLSqlGenerator::gen_create_user_sql(
        ObAccountArg(user_info.get_user_name_str(), user_info.get_host_name_str(), is_role),
        user_info.get_passwd_str(),
        ddl_stmt_str))) {
    } else if (OB_FAIL(ObDDLSqlGenerator::append_ssl_info_sql(user_info.get_ssl_type(),
        user_info.get_ssl_cipher_str(), user_info.get_x509_issuer_str(),
        user_info.get_x509_subject_str(), ddl_stmt_str))) {
    } else if (FALSE_IT(ddl_sql = ddl_stmt_str.string())) {
    } else if (OB_FAIL(ddl_operator.create_user(user_info, &ddl_sql, trans))) {
    } else {
      LOG_INFO("Succeed in inserting user in user table",
               "user_id", user_info.get_user_id(),
               "user_name", user_info.get_user_name_str(),
               K(user_info));
      user_id = user_info.get_user_id();
    }
  }

  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }
  return ret;
}
//----End of functions for managing privileges----





int ObDDLService::reconstruct_table_schema_from_recyclebin(ObTableSchema &index_table_schema,
                                                            const ObRecycleObject &recycle_obj,
                                                            ObSchemaGetterGuard &guard) {
  int ret = OB_SUCCESS;
  
  const ObDatabaseSchema *db_schema = NULL;
  if (OB_FAIL(guard.get_database_schema(
          recycle_obj.get_database_id(),
          db_schema))) {
  } else if (NULL == db_schema) {
    ret = OB_ERR_UNEXPECTED;
  } else if (db_schema->is_in_recyclebin()) {
    ret = OB_OP_NOT_ALLOW;
  } else if (OB_FAIL(index_table_schema.set_table_name(recycle_obj.get_original_name()))) {
  } else {
    index_table_schema.set_database_id(recycle_obj.get_database_id());
  }
  return ret;
}

int ObDDLService::get_database_id(ObSchemaGetterGuard &schema_guard,
                                   const ObString &database_name,
                                   uint64_t &database_id)
{
  int ret = OB_SUCCESS;
  const ObDatabaseSchema *db_schema = NULL;
  if (OB_FAIL(schema_guard.get_database_schema( database_name, db_schema))) {
  } else if (NULL == db_schema) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database_name.length(), database_name.ptr());
  } else if (db_schema->is_or_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_INVALID_ID == (database_id = db_schema->get_database_id())) {
    ret = OB_ERR_BAD_DATABASE;
  }
  return ret;
}

ObDDLSQLTransaction::~ObDDLSQLTransaction()
{
  if (is_started()) {
    int ret = end(false);
    if (OB_FAIL(ret)) {
    }
  }
}

int ObDDLService::set_dbms_job_exec_env(const obcall::ObCreateIndexArg &create_index_arg,
                                        ObTableSchema& vidx_table_schema)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(!vidx_table_schema.is_vec_delta_buffer_type())) {
    // do nothing
  } else if (OB_UNLIKELY(create_index_arg.index_type_ != INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(vidx_table_schema.set_exec_env(create_index_arg.vidx_refresh_info_.exec_env_))) {
  }
  return ret;
}

/*
 * @description:
 * start transaction for DDL, lock and check schema has refreshed
 * @param[in] proxy
 * @param[in] runtime_refreshed_schema_version : the schema of runtime refreshed, if is 0, no need to lock and check.
 * @param[in] with_snapshot
 * */
int ObDDLSQLTransaction::start(ObISQLClient *proxy,
                               const int64_t &runtime_refreshed_schema_version,
                               bool with_snapshot /*= false*/)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(proxy)
      || OB_UNLIKELY(OB_INVALID_VERSION == runtime_refreshed_schema_version)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(schema_service_)
      || OB_ISNULL(schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    
    auto *tsi_oper = GET_TSI(share::schema::TSILastOper);
    if (OB_ISNULL(tsi_oper)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      start_operation_schema_version_ = tsi_oper->last_operation_schema_version_;
      
    }

    if (FAILEDx(common::ObMySQLTransaction::start(proxy, with_snapshot))) {
    } else if (0 == runtime_refreshed_schema_version) {
      //maybe in bootstrap or second transaction of create runtime
      LOG_INFO("no need to lock and check schema is newest", KR(ret),
               K(runtime_refreshed_schema_version));
    } else if (OB_FAIL(lock_all_ddl_operation(*this))) {
    } else if (enable_check_newest_schema_) {
      //double check, after lock success, check schema_version is newest before lock
      ObRefreshSchemaStatus schema_status;
      
      int64_t version_in_inner_table = 0;
      if (OB_FAIL(schema_service_->get_schema_version_in_inner_table(*proxy, schema_status, version_in_inner_table))) {
      } else if (runtime_refreshed_schema_version != version_in_inner_table) {
        ret = OB_EAGAIN;
      }
    }
  }
  return ret;
}

int ObDDLSQLTransaction::start(
    ObISQLClient *proxy,
    bool with_snapshot /*= false*/,
    const int32_t group_id /* = 0*/)
{
  int ret = OB_NOT_SUPPORTED;
  UNUSEDx(proxy, with_snapshot, group_id);
  return ret;
}

int ObDDLSQLTransaction::lock_ddl_epoch_(common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_service_->get_ddl_epoch_mgr().check_and_lock_ddl_epoch(
             trans, trans_start_ddl_epoch_))) {
  }
  return ret;
}

int ObDDLSQLTransaction::end(const bool commit)
{
  int ret = OB_SUCCESS;

  int tmp_ret = OB_SUCCESS;
  auto *tsi_oper = GET_TSI(share::schema::TSILastOper);
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(tsi_oper)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (commit && enable_check_ddl_epoch_ && OB_FAIL(lock_ddl_epoch_(*this))) {
    // compare ddl_epoch promise execute on master
  } else if (commit && need_end_signal_) {
    share::schema::ObSchemaService *schema_service_impl = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service_impl)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (start_operation_schema_version_ == tsi_oper->last_operation_schema_version_
               && 1UL == 1UL) {
      LOG_INFO("ddl operation is same, just skip", K(ret),
               K_(start_operation_schema_version));
    } else {
      int64_t new_schema_version = OB_INVALID_VERSION;
      obcall::ObDDLNopOpreatorArg arg;
      arg.schema_operation_.op_type_ = OB_DDL_END_SIGN;
      share::schema::ObDDLSqlService ddl_sql_service(*schema_service_impl);
      
      if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else if (OB_FAIL(ddl_sql_service.log_nop_operation(arg.schema_operation_,
                                                           new_schema_version,
                                                           arg.ddl_stmt_str_,
                                                           *this))) {
      }
    }
  }

  if (OB_SUCC(ret) && commit) {
    if (FAILEDx(register_ddl_trans_signal())) {
    }
  }

  // Publish the schema version atomically with the schema records.
  if (OB_SUCC(ret)
      && commit
      && start_operation_schema_version_ != tsi_oper->last_operation_schema_version_) {
    const int64_t final_schema_version = tsi_oper->last_operation_schema_version_;
    if (OB_UNLIKELY(final_schema_version <= 0)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ObGlobalStatProxy proxy(*this);
      if (OB_FAIL(proxy.set_normal_schema_version(final_schema_version))) {
      }
    }
  }

  if (OB_SUCCESS != (tmp_ret = common::ObMySQLTransaction::end(commit && OB_SUCC(ret)))) {
  }

  ret = OB_SUCC(ret) ? tmp_ret : ret;
  // Clear runtime_ for success or failure
  
  return ret;
}

int ObDDLSQLTransaction::register_ddl_trans_signal()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_started())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const char signal = '\0';
    if (OB_FAIL(register_tx_data(transaction::ObTxDataSourceType::DDL_TRANS,
                                &signal,
                                sizeof(signal)))) {
    }
  }
  return ret;
}

// bugfix:
// In order to avoid the problem that log_id and schema_version cannot maintain the partial order relationship
// caused by concurrent submission of DDL transactions of different sessions of inner_sql.
// Before the DDL transaction is submitted, lock the same row of __all_ddl_operation (non-partitioned table)
// to provide a table lock-like function to keep RS serially submitting DDL transactions.
//
// Lock the min(schema_version) row in __all_ddl_operation so concurrent internal DDL
// transactions preserve the log-id/schema-version ordering.
// 1. __all_ddl_operation is currently unclear about history,
//  and it can ensure that min (schema_version) corresponding lines are not deleted.
// 2. Only bootstrap, and when building runtime transaction 2, __all_ddl_operation is empty,
//  and the DDL of other runtimes can guarantee that the corresponding row of min (schema_version) can be locked.
//  However, the two scenarios either cause bootstrap to fail, or runtime creation fails.
//  You can restart bootstrap or rebuild the runtime to avoid this problem.

int ObDDLSQLTransaction::lock_all_ddl_operation(
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;

  ObTimeoutCtx ctx;
  if (OB_FAIL(ObShareUtil::set_default_timeout_ctx(ctx, config::rpc_timeout()))) {
  } else {
    // ddl service init after RS master start service
    // we don't want ddl service grab lock block RS master start
    // so trigger ddl epoch load delay
    int64_t ddl_epoch_tmp = 0;
    if (enable_check_ddl_epoch_) {
      if (OB_FAIL(schema_service_->get_ddl_epoch_mgr().get_ddl_epoch(ddl_epoch_tmp))) {
        if (OB_ENTRY_NOT_EXIST == ret) {
          ret = OB_SUCCESS;
          if (OB_FAIL(check_local_is_sys_leader())) {
          } else if (OB_FAIL(schema_service_->get_ddl_epoch_mgr().promote_ddl_epoch( ctx.get_timeout(), ddl_epoch_tmp))) {
          } else {
            trans_start_ddl_epoch_ = ddl_epoch_tmp;
          }
        } else {
        }
      } else {
        trans_start_ddl_epoch_ = ddl_epoch_tmp;
      }
    }
  }
  if (OB_SUCC(ret)) {
    common::sqlclient::ObISQLConnection *conn = trans.get_connection();
    if (OB_ISNULL(conn)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ObLockObjRequest lock_arg;
      lock_arg.obj_type_ = ObLockOBJType::OBJ_TYPE_RUNTIME;
      lock_arg.obj_id_ = 1UL;
      lock_arg.owner_id_.set_default();
      lock_arg.lock_mode_ = EXCLUSIVE;
      lock_arg.op_type_ = ObTableLockOpType::IN_TRANS_COMMON_LOCK;
      lock_arg.timeout_us_ = ctx.get_timeout();
      if (OB_FAIL(ObInnerConnectionLockUtil::lock_obj(lock_arg,
                                                      conn))) {
      }
    }
  }
  return ret;
}

int ObDDLService::add_sys_table_lob_aux(
    const uint64_t table_id,
    ObTableSchema &meta_schema,
    ObTableSchema &data_schema)
{
  int ret = OB_SUCCESS;
  meta_schema.reset();
  data_schema.reset();
  if (OB_ALL_CORE_TABLE_TID == table_id) {
    // do nothing
  } else if (OB_FAIL(get_sys_table_lob_aux_schema(table_id, meta_schema, data_schema))) {
  } else if (OB_FAIL(ObSchemaUtils::construct_runtime_space_full_table(
              meta_schema))) {
  } else if (OB_FAIL(ObSchemaUtils::construct_runtime_space_full_table(
              data_schema))) {
  }
  return ret;
}

int ObDDLService::check_has_multi_autoinc(ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  ObTableSchema::const_column_iterator it_begin = table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = table_schema.column_end();
  ObColumnSchemaV2 *new_column_schema = nullptr;
  bool has_autoinc_col = false;
  for (; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
    if (OB_ISNULL(new_column_schema = static_cast<ObColumnSchemaV2 *>(*it_begin))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (new_column_schema->is_autoincrement()) {
      if (has_autoinc_col) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "More than one auto increment column");
      } else {
        table_schema.set_autoinc_column_id(new_column_schema->get_column_id());
        has_autoinc_col = true;
      }
    }
  }
  return ret;
}

int ObDDLService::recompile_all_views_batch(const ObIArray<uint64_t > &view_ids)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_->get_schema_service();
  ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObSchemaGetterGuard schema_guard;
    int64_t refreshed_schema_version = 0;
    if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
    } else {
      ObDDLSQLTransaction trans(schema_service_);
      if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else {
        for (int64_t i = 0; OB_SUCC(ret) && i < view_ids.count(); ++i) {
          const ObTableSchema *table = nullptr;
          if (OB_FAIL(schema_guard.get_table_schema( view_ids.at(i), table))) {
          } else if (OB_ISNULL(table)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(ddl_operator.reset_view_status(trans, table))) {
          }
        }
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(publish_schema())) {
      }
    }
  }
  return ret;
}

int ObDDLService::pre_rename_mysql_columns_online(
                           const ObTableSchema &origin_table_schema,
                           const AlterTableSchema &alter_table_schema,
                           ObTableSchema &new_table_schema,
                           obcall::ObAlterTableArg &alter_table_arg,
                           ObSchemaChecker &schema_checker,
                           ObDDLOperator &ddl_operator,
                           common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set,
                           common::ObMySQLTransaction &trans,
                           ObSchemaGetterGuard &schema_guard,
                           ObIArray<ObTableSchema> &idx_schema_array,
                           ObIArray<ObTableSchema> *global_idx_schema_array)
{
  int ret = OB_SUCCESS;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
  const ObCollationType cur_extended_type_info_collation = ObCharset::get_system_collation();
  AlterColumnSchema *alter_column_schema = nullptr;
  ObSEArray<ObColumnSchemaV2, 16> new_col_schemas;
  ObSEArray<ObString, 16> orig_col_names;
  const bool need_del_stats = false;
  for (; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
    if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
      const ObString &dst_column_name = alter_column_schema->get_column_name_str();
      ObColumnSchemaV2 new_column_schema;
      /* rename column, no need to check gen col dup */
      ObSEArray<ObString, 4> empty_expr_arr;
      if (alter_column_schema->alter_type_ != OB_DDL_CHANGE_COLUMN
          || !is_rename_column(*alter_column_schema)) {
        continue;
      } else if (OB_FAIL(prepare_change_modify_column_online(
                   *alter_column_schema, origin_table_schema, alter_table_schema,
                   alter_table_arg, new_table_schema, schema_checker, ddl_operator, trans,
                   schema_guard, global_idx_schema_array, update_column_name_set,
                   new_column_schema))) {
      } else if (OB_FAIL(new_col_schemas.push_back(new_column_schema))) {
      } else if (OB_FAIL(orig_col_names.push_back(orig_column_name))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (new_col_schemas.empty()) { // do nothing
  } else if (OB_FAIL(new_table_schema.alter_mysql_table_columns(
               new_col_schemas, orig_col_names, ObTableSchema::CHECK_MODE_ONLINE))) {
  } else if (OB_FAIL(check_new_columns_for_index(idx_schema_array, origin_table_schema,
                                                 new_col_schemas))) {
  } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
  } else {
    for (int i = 0; OB_SUCC(ret) && i < new_col_schemas.count(); i++) {
      if (OB_FAIL(ddl_operator.update_single_column(trans, origin_table_schema, new_table_schema,
                                                                     new_col_schemas.at(i), need_del_stats))) {
      } else if (OB_FAIL(alter_table_update_index_and_view_column(
                   new_table_schema, new_col_schemas.at(i), ddl_operator, trans,
                   global_idx_schema_array))) {
      } else {
        ObColumnNameHashWrapper orig_col_name_key(orig_col_names.at(i));
        if (OB_FAIL(update_column_name_set.exist_refactored(orig_col_name_key))) {
          if (ret == OB_HASH_EXIST) {
          } else if (ret == OB_HASH_NOT_EXIST) {
            ret = OB_SUCCESS;
          } else {
          }
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(update_column_name_set.set_refactored(orig_col_name_key))) {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::prepare_change_modify_column_online(AlterColumnSchema &alter_column_schema,
                           const ObTableSchema &origin_table_schema,
                           const AlterTableSchema &alter_table_schema,
                           obcall::ObAlterTableArg &alter_table_arg,
                           ObTableSchema &new_table_schema,
                           sql::ObSchemaChecker &schema_checker,
                           ObDDLOperator &ddl_operator,
                           common::ObMySQLTransaction &trans,
                           ObSchemaGetterGuard &schema_guard,
                           ObIArray<ObTableSchema> *global_idx_schema_array,
                           common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set,
                           ObColumnSchemaV2 &new_column_schema)
{
  int ret = OB_SUCCESS;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  const ObString &orig_column_name = alter_column_schema.get_origin_column_name();
  const ObColumnSchemaV2 *orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
  ObColumnNameHashWrapper orig_column_key(orig_column_name);
  /* rename column, no need to check gen col dup */
  ObSEArray<ObString, 4> empty_expr_arr;
  if (OB_ISNULL(orig_column_schema)) {
    ret = OB_ERR_BAD_FIELD_ERROR;
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, orig_column_name.length(), orig_column_name.ptr(),
                    origin_table_schema.get_table_name_str().length(),
                    origin_table_schema.get_table_name_str().ptr());
  } else if (OB_FAIL(ObDDLResolver::check_default_value(
        alter_column_schema.get_cur_default_value(), tz_info_wrap,
        orig_column_schema->is_generated_column() ? &orig_column_schema->get_local_session_var() : NULL, allocator,
        new_table_schema, alter_column_schema, empty_expr_arr, alter_table_schema.get_sql_mode(),
        &schema_checker, nullptr, nullptr))) {
  } else if (OB_FAIL(pre_check_orig_column_schema(alter_column_schema, origin_table_schema,
                                                  update_column_name_set))) {
  } else if (orig_column_schema->has_generated_column_deps()) {
    if (OB_FAIL(update_generated_column_schema(alter_column_schema, *orig_column_schema,
                                               origin_table_schema, tz_info_wrap, NULL,
                                               new_table_schema, true, false, &ddl_operator, &trans))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (alter_column_schema.is_primary_key_) {
      if (new_table_schema.get_rowkey_column_num() > 0) {
        if (new_table_schema.is_table_without_pk()) {
          ret = OB_NOT_SUPPORTED;
        } else {
          ret = OB_ERR_MULTIPLE_PRI_KEY;
        }
      }
    }
    if (OB_SUCC(ret) && alter_column_schema.is_autoincrement_) {
      if (alter_column_schema.is_autoincrement()) {
        if (orig_column_schema->get_column_id() != new_table_schema.get_autoinc_column_id()) {
          // not supported now; from non-auto-increment column to auto-increment column
          ret = OB_NOT_SUPPORTED;
          RS_LOG(WARN, "from non-auto-increment column to auto-increment column", "alter_column_id",
                 alter_column_schema.get_column_id(), "auto_inc_column_id",
                 new_table_schema.get_autoinc_column_id(), K(ret));
        }
      }
    }
  }
  if (OB_SUCC(ret)
      && orig_column_schema->get_column_name_str() != alter_column_schema.get_column_name_str()) {
     if (OB_FAIL(modify_part_func_expr(origin_table_schema,
                                       *orig_column_schema,
                                       alter_column_schema,
                                       new_table_schema,
                                       *tz_info_wrap.get_time_zone_info(),
                                       allocator))) {
    } else if (OB_FAIL(modify_part_func_expr_for_global_index(
                 *orig_column_schema, alter_column_schema, new_table_schema,
                 *tz_info_wrap.get_time_zone_info(), allocator, &ddl_operator, &trans,
                 global_idx_schema_array))) {
    } else if (OB_FAIL(modify_constraint_check_expr(
                 *orig_column_schema, alter_column_schema, new_table_schema, alter_table_arg,
                 *tz_info_wrap.get_time_zone_info(), allocator, &ddl_operator,
                 &trans))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(check_can_alter_column_type(*orig_column_schema, alter_column_schema,
                                            origin_table_schema))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(new_column_schema.assign(*orig_column_schema))) {
    } else if (OB_FAIL(fill_new_column_attributes(alter_column_schema, new_column_schema))) {
    } else if (OB_FAIL(resolve_timestamp_column(&alter_column_schema, new_table_schema,
                                                new_column_schema, tz_info_wrap,
                                                allocator))) {
    }
  }
  return ret;
}

int ObDDLService::drop_column_online(
    ObSchemaGetterGuard &schema_guard,
    const ObTableSchema &origin_table_schema,
    const ObString &origin_column_name,
    const int64_t new_tbl_visible_cols_cnt_after_alter,
    const int64_t last_drop_column_id,
    ObDDLOperator &ddl_operator,
    common::ObMySQLTransaction &trans,
    ObTableSchema &new_table_schema,
    common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set)
{
  int ret = OB_SUCCESS;

  ObColumnSchemaV2 *new_column_schema = nullptr;
  const ObColumnSchemaV2 *orig_column_schema = nullptr;
  ObColumnNameHashWrapper orig_column_key(origin_column_name);
  
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_UNLIKELY(!origin_table_schema.is_valid() || origin_column_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(orig_column_schema = origin_table_schema.get_column_schema(origin_column_name))
    || OB_ISNULL(new_column_schema = new_table_schema.get_column_schema(origin_column_name))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_can_drop_column(origin_column_name, orig_column_schema, origin_table_schema,
                                           new_table_schema, new_tbl_visible_cols_cnt_after_alter, last_drop_column_id, schema_guard))) {
  } else if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
    ret = OB_ERR_BAD_FIELD_ERROR;
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, origin_column_name.length(), origin_column_name.ptr(),
                    origin_table_schema.get_table_name_str().length(),
                    origin_table_schema.get_table_name_str().ptr());
  } else if (OB_FAIL(ddl_operator.update_prev_id_for_delete_column(
                origin_table_schema, new_table_schema, *orig_column_schema, trans))) {
  } else {
    char new_col_name[OB_MAX_COLUMN_NAME_BUF_LENGTH] = {0};
    ObObj default_value;
    if (new_column_schema->is_virtual_generated_column()
        || new_column_schema->is_stored_generated_column()
        || new_column_schema->is_default_expr_v2_column()) {
      // generated column expression, generated alway as (null), generated column retrieve needed.
      default_value.set_varchar("NULL");
      default_value.set_collation_type(ObCharset::get_system_collation());
    } else {
      default_value.set_null();
    }
    uint64_t col_id = orig_column_schema->get_column_id();
    struct timeval t;
    gettimeofday(&t, nullptr);
    struct tm tm;
#ifdef _WIN32
    time_t tv_sec = static_cast<time_t>(t.tv_sec);
    ::localtime_s(&tm, &tv_sec);
#else
    ::localtime_r(&t.tv_sec, &tm);
#endif
    new_column_schema->set_unused();
    new_column_schema->set_prev_column_id(new_column_schema->get_column_id());
    new_column_schema->set_next_column_id(new_column_schema->get_column_id());
    new_column_schema->drop_not_null_cst(); // change column to null.
    new_column_schema->set_nullable(true);
    if (OB_FAIL(databuff_printf(new_col_name, OB_MAX_COLUMN_NAME_BUF_LENGTH,
      "SYS_C%05" PRIu64 "_%02d%02d%02d%02d:%02d:%02d$", orig_column_schema->get_column_id(),
      (tm.tm_year + 1900) % 100, (tm.tm_mon + 1), tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec))) {
    } else if (OB_UNLIKELY(nullptr != new_table_schema.get_column_schema(new_col_name))) {
      ret = OB_ERR_COLUMN_DUPLICATE;
    } else if (OB_FAIL(new_column_schema->set_column_name(new_col_name))) {
    } else if (OB_FAIL(new_column_schema->set_cur_default_value(default_value, new_column_schema->is_default_expr_v2_column()))) {
    } else if (OB_FAIL(ddl_operator.update_single_column(trans, origin_table_schema, new_table_schema,
                                                                   *new_column_schema, true/*need_del_stats*/))) {
    } else if (OB_FAIL(alter_table_update_index_and_view_column(new_table_schema, *new_column_schema, ddl_operator, trans))) {
    }
  }
  return ret;
}

int ObDDLService::drop_column_offline(const ObTableSchema &origin_table_schema,
                                      ObTableSchema &new_table_schema,
                                      ObSchemaGetterGuard &schema_guard,
                                      const ObString &orig_column_name,
                                      const int64_t new_tbl_visible_cols_cnt_after_alter,
                                      const int64_t last_drop_column_id)
{
  int ret = OB_SUCCESS;
  const ObColumnSchemaV2 *orig_column_schema =
    origin_table_schema.get_column_schema(orig_column_name);
  ObColumnNameHashWrapper orig_column_key(orig_column_name);
  if (OB_FAIL(check_can_drop_column(orig_column_name, orig_column_schema,
                                    origin_table_schema,
                                    new_table_schema,
                                    new_tbl_visible_cols_cnt_after_alter,
                                    last_drop_column_id,
                                    schema_guard))) {
  } else if (OB_FAIL(drop_column_update_new_table(orig_column_schema->get_column_name_str(), new_table_schema))) {
  } else {
    // do nothing
  }
  return ret;
}

int ObDDLService::prepare_change_modify_column_offline(AlterColumnSchema &alter_column_schema,
                           const ObTableSchema &origin_table_schema,
                           const AlterTableSchema &alter_table_schema,
                           obcall::ObAlterTableArg &alter_table_arg,
                           ObTableSchema &new_table_schema,
                           sql::ObSchemaChecker &schema_checker,
                           ObSchemaGetterGuard &schema_guard,
                           common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set,
                           ObColumnSchemaV2 &new_column_schema,
                           bool &is_contain_part_key)
{
  int ret = OB_SUCCESS;
  const common::ObTimeZoneInfoWrap &tz_info_wrap = alter_table_arg.tz_info_wrap_;
  common::ObIAllocator &allocator = alter_table_arg.allocator_;
  const ObString &orig_column_name = alter_column_schema.get_origin_column_name();
  ObColumnNameHashWrapper orig_column_key(orig_column_name);
  ObColumnSchemaV2 *orig_column_schema = new_table_schema.get_column_schema(orig_column_name);
  bool need_update_default = OB_DDL_CHANGE_COLUMN == alter_column_schema.alter_type_;
  bool need_update_local_var = OB_DDL_CHANGE_COLUMN == alter_column_schema.alter_type_
                               || OB_DDL_MODIFY_COLUMN == alter_column_schema.alter_type_;
  if (OB_ISNULL(orig_column_schema)) {
    ret = OB_ERR_BAD_FIELD_ERROR;
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, orig_column_name.length(), orig_column_name.ptr(),
                   origin_table_schema.get_table_name_str().length(),
                   origin_table_schema.get_table_name_str().ptr());
  } else if (!is_contain_part_key) {
    if (OB_FAIL(origin_table_schema.is_tbl_partition_key(*orig_column_schema, is_contain_part_key))) {
    } else if (is_contain_part_key
                && OB_FAIL(new_table_schema.assign_partition_schema(alter_table_schema))) {
    }
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (alter_column_schema.is_generated_column()
             && OB_FAIL(ObDDLResolver::reformat_generated_column_expr(
               alter_column_schema.get_cur_default_value(), tz_info_wrap, alter_table_arg.local_session_var_,
               allocator, new_table_schema, alter_column_schema, alter_table_schema.get_sql_mode(),
               &schema_checker))) {
  } else if (OB_FAIL(pre_check_orig_column_schema(alter_column_schema, origin_table_schema,
                                                  update_column_name_set))) {
  } else if ((need_update_default || need_update_local_var)
             && orig_column_schema->has_generated_column_deps()) {
    if (OB_FAIL(update_generated_column_schema(alter_column_schema, *orig_column_schema,
                                               origin_table_schema, tz_info_wrap,
                                               &alter_table_arg.local_session_var_,
                                               new_table_schema,
                                               need_update_default,
                                               need_update_local_var))) {
    }
  }
  if (OB_SUCC(ret)) {
    /* rename column, no need to check gen col dup */
    ObSEArray<ObString, 4> empty_expr_arr;
    if (OB_FAIL(ObDDLResolver::check_default_value(
          alter_column_schema.get_cur_default_value(), tz_info_wrap, &alter_table_arg.local_session_var_,
          allocator, new_table_schema, alter_column_schema, empty_expr_arr, alter_table_schema.get_sql_mode(),
          &schema_checker, nullptr, nullptr))) {
    }
  }
  if (OB_SUCC(ret)
      && orig_column_schema->get_column_name_str() != alter_column_schema.get_column_name_str()) {
     if (OB_FAIL(modify_part_func_expr(origin_table_schema,
                                       *orig_column_schema,
                                       alter_column_schema,
                                       new_table_schema,
                                       *tz_info_wrap.get_time_zone_info(),
                                       allocator))) {
    } else if (OB_FAIL(modify_part_func_expr_for_global_index(
                         *orig_column_schema,
                         alter_column_schema,
                         new_table_schema,
                         *tz_info_wrap.get_time_zone_info(),
                         allocator,
                         nullptr/* ddl_operator */,
                         nullptr/* trans */,
                         nullptr/* global_idx_schema_array */))) {
    } else if (OB_FAIL(modify_constraint_check_expr(
                         *orig_column_schema,
                         alter_column_schema,
                         new_table_schema,
                         alter_table_arg,
                         *tz_info_wrap.get_time_zone_info(),
                         allocator,
                         nullptr/* ddl_operator */,
                         nullptr/* trans */))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(new_column_schema.assign(*orig_column_schema))) {
    } else if (alter_column_schema.is_primary_key_) {
      if (new_table_schema.is_table_with_pk()) {
        ret = OB_ERR_MULTIPLE_PRI_KEY;
      }
    }
    if (OB_FAIL(ret)) {
      // do nothing
    } else if (OB_FAIL(fill_new_column_attributes(alter_column_schema, new_column_schema))) {
    } else if (OB_FAIL(new_column_schema.set_orig_default_value(
                 alter_column_schema.get_orig_default_value()))) {
    } else if (OB_FAIL(resolve_timestamp_column(&alter_column_schema, new_table_schema,
                                                new_column_schema, tz_info_wrap,
                                                allocator))) {
    }
  }
  return ret;
}

int ObDDLService::pre_rename_mysql_columns_offline(
    const ObTableSchema &origin_table_schema, AlterTableSchema &alter_table_schema,
    obcall::ObAlterTableArg &alter_table_arg, ObTableSchema &new_table_schema,
    sql::ObSchemaChecker &schema_checker,
    ObSchemaGetterGuard &schema_guard,
    common::hash::ObHashSet<ObColumnNameHashWrapper> &update_column_name_set,
    bool &need_redistribute_column_id, bool &is_contain_part_key)
{
  int ret = OB_SUCCESS;
  AlterColumnSchema *alter_column_schema;
  ObTableSchema::const_column_iterator it_begin = alter_table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = alter_table_schema.column_end();
  ObSEArray<ObColumnSchemaV2, 16> new_column_schemas;
  ObSEArray<ObString, 8> new_pk_column;
  ObSEArray<AlterColumnSchema *, 16> alter_column_schemas;
  ObSEArray<const ObColumnSchemaV2 *, 16> orig_column_schemas;
  ObSEArray<ObString, 16> orig_column_names;
  for (; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
    if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (alter_column_schema->alter_type_ != OB_DDL_CHANGE_COLUMN
               || !is_rename_column(*alter_column_schema)) {
      // do nothing
    } else {
      const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
      ObColumnNameHashWrapper orig_column_key(orig_column_name);
      ObColumnSchemaV2 new_column_schema;
      const ObColumnSchemaV2 *orig_column_schema =
        new_table_schema.get_column_schema(orig_column_name);
      if (OB_FAIL(alter_column_schemas.push_back(alter_column_schema))) {
      } else if (OB_FAIL(orig_column_schemas.push_back(orig_column_schema))) {
      } else {
        if (OB_FAIL(prepare_change_modify_column_offline(
              *alter_column_schema, origin_table_schema, alter_table_schema,
              alter_table_arg, new_table_schema, schema_checker, schema_guard,
              update_column_name_set, new_column_schema, is_contain_part_key))) {
        } else if (alter_column_schema->is_primary_key_) {
          if (OB_FAIL(new_pk_column.push_back(alter_column_schema->get_column_name_str()))) {
          }
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(new_column_schemas.push_back(new_column_schema))) {
        } else if (OB_FAIL(
                     orig_column_names.push_back(alter_column_schema->get_origin_column_name()))) {
        } else {
          if (OB_HASH_EXIST == update_column_name_set.exist_refactored(orig_column_key)) {
            ret = OB_HASH_EXIST;
            RS_LOG(WARN, "duplicate index name", K(ret), K(orig_column_name));
          } else if (OB_FAIL(update_column_name_set.set_refactored(orig_column_key))) {
          }
        }
      }
    }
  } // end for
  if (OB_FAIL(ret)) {
  } else if (alter_column_schemas.empty()) { // do nothing
  } else if (OB_FAIL(new_table_schema.alter_mysql_table_columns(
               new_column_schemas, orig_column_names, ObTableSchema::CHECK_MODE_OFFLINE))) {
  } else if (!new_pk_column.empty() && OB_FAIL(add_primary_key(new_pk_column, new_table_schema))) {
  } else if (OB_FAIL(new_table_schema.check_primary_key_cover_partition_column())) {
  }

  for (int i = 0; OB_SUCC(ret) && i < alter_column_schemas.count(); i++) {
    bool is_change_column_order = false;
    if (OB_FAIL(check_is_change_column_order(new_table_schema, *alter_column_schemas.at(i), is_change_column_order))) {
    } else if (is_change_column_order) {
      //in add column instant, same column name's column id is not the same
      //no need to check column schema's column id
      if (OB_FAIL(new_table_schema.reorder_column(
                   alter_column_schemas.at(i)->get_column_name_str(),
                   alter_column_schemas.at(i)->is_first_,
                   alter_column_schemas.at(i)->get_prev_column_name(),
                   alter_column_schemas.at(i)->get_next_column_name()))) {
      } else {
        need_redistribute_column_id = true;
      }
    }
  }

  return ret;
}

int ObDDLService::check_new_columns_for_index(ObIArray<ObTableSchema> &idx_schemas,
                                              const ObTableSchema &orig_table_schema,
                                              ObIArray<ObColumnSchemaV2> &new_column_schemas)
{
  int ret = OB_SUCCESS;
  ObTableSchema *index_table_schema = NULL;
  hash::ObHashSet<uint64_t> main_table_rowkeys;
  if (OB_FAIL(main_table_rowkeys.create(32))) {
  } else {
    ObTableSchema::const_column_iterator iter = orig_table_schema.column_begin();
    ObTableSchema::const_column_iterator end = orig_table_schema.column_end();
    ObColumnSchemaV2 *col = nullptr;
    for(; OB_SUCC(ret) && iter != end; iter++) {
      if (OB_ISNULL(col = static_cast<ObColumnSchemaV2 *>(*iter))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col->is_rowkey_column()) {
        if (OB_FAIL(main_table_rowkeys.set_refactored(col->get_column_id()))) {
        }
      }
    }
  }
  for (int i = 0; OB_SUCC(ret) && i < idx_schemas.count(); i++) {
    index_table_schema = &idx_schemas.at(i);
    ObSEArray<ObColumnSchemaV2, 8> copy_index_column_schemas;
    ObSEArray<ObString , 8> orig_column_names;
    for (int j = 0; OB_SUCC(ret) && j < new_column_schemas.count(); j++) {
      const ObColumnSchemaV2 *orig_idx_col_schema =
        index_table_schema->get_column_schema(new_column_schemas.at(j).get_column_id());
      bool is_main_table_rowkey = false;
      int tmp_ret = main_table_rowkeys.exist_refactored(new_column_schemas.at(j).get_column_id());
      if (tmp_ret == OB_HASH_EXIST) {
        is_main_table_rowkey = true;
      }
      if (OB_ISNULL(orig_idx_col_schema)) {
        RS_LOG(INFO, "index table do not contain this column", "column_name",
               new_column_schemas.at(j).get_column_name_str(), "index_table",
               index_table_schema->get_table_name_str());
        continue;
      } else if (!orig_idx_col_schema->is_rowkey_column()
                 && !is_main_table_rowkey) {
        RS_LOG(INFO, "ingore not rowkey column", "column_name",
               new_column_schemas.at(j).get_column_name_str(), "index_table",
               index_table_schema->get_table_name_str());
      } else if (OB_FAIL(orig_column_names.push_back(orig_idx_col_schema->get_column_name_str()))) {
      } else {
        ObColumnSchemaV2 copy_index_column_schema;
        if (OB_FAIL(copy_index_column_schema.assign(new_column_schemas.at(j)))) {
        } else {
          copy_index_column_schema.set_rowkey_position(orig_idx_col_schema->get_rowkey_position());
          copy_index_column_schema.set_index_position(orig_idx_col_schema->get_index_position());
          copy_index_column_schema.set_tbl_part_key_pos(orig_idx_col_schema->get_tbl_part_key_pos());
          if (OB_FAIL(copy_index_column_schemas.push_back(copy_index_column_schema))) {
          }
        }
      }
    } // end for
    if (OB_SUCC(ret)) {
      if (OB_FAIL(index_table_schema->alter_mysql_table_columns(
            copy_index_column_schemas, orig_column_names, ObTableSchema::CHECK_MODE_ONLINE))) {
      } else if (!index_table_schema->is_valid()) {
        ret = OB_SCHEMA_ERROR;
      }
    }
  }
  return ret;
}

// if alter stmt contains column renaming request and dst column name already exists in table,
// renaming needs to execute first.
int ObDDLService::check_rename_first(const AlterTableSchema &alter_table_schema,
                                     const ObTableSchema &table_schema,
                                     bool &is_rename_first)
{
  int ret = OB_SUCCESS;
  AlterColumnSchema *alter_column_schema = nullptr;
  const ObColumnSchemaV2 *column_schema = nullptr;
  is_rename_first = false;
  {
    hash::ObHashSet<ObColumnNameHashWrapper> orig_keys;
    if (OB_FAIL(orig_keys.create(32))) {
    } else {
      for (auto col_iter = table_schema.column_begin(); OB_SUCC(ret) && col_iter != table_schema.column_end(); col_iter++) {
        if (OB_ISNULL(column_schema = static_cast<const ObColumnSchemaV2 *>(*col_iter))) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObColumnNameHashWrapper orig_key(column_schema->get_column_name_str());
          if (OB_FAIL(orig_keys.set_refactored(orig_key))) {
          }
        }
      } // end for
      for (auto col_iter = alter_table_schema.column_begin();
           !is_rename_first && OB_SUCC(ret) && col_iter != alter_table_schema.column_end();
           col_iter++) {
        alter_column_schema = static_cast<AlterColumnSchema *>(*col_iter);
        if (OB_ISNULL(alter_column_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObColumnNameHashWrapper orig_key(alter_column_schema->get_origin_column_name());
          ObColumnNameHashWrapper new_key(alter_column_schema->get_column_name_str());
          if (alter_column_schema->alter_type_ == OB_DDL_DROP_COLUMN) {
            ret = orig_keys.erase_refactored(orig_key);
            if (OB_FAIL(ret)) {
              if (ret == OB_HASH_NOT_EXIST) {
                ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
                LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY,
                               alter_column_schema->get_origin_column_name().length(),
                               alter_column_schema->get_origin_column_name().ptr());
                LOG_WARN("invalid drop column", K(*alter_column_schema));
              } else {
              }
            }
          } else if (!(orig_key == new_key)) {
            ret = orig_keys.exist_refactored(new_key);
            if (ret == OB_HASH_EXIST || ret == OB_HASH_NOT_EXIST) {
              is_rename_first = (ret == OB_HASH_EXIST);
              ret = OB_SUCCESS;
            } else if (OB_FAIL(ret)) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::fix_local_idx_part_name_for_add_part_(const ObSimpleTableSchemaV2 &ori_table_schema,
                                          ObSimpleTableSchemaV2 &inc_table_schema)
{
  int ret = OB_SUCCESS;

  const int64_t inc_partition_num = inc_table_schema.get_partition_num();
  ObPartition **inc_part_array = inc_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  char buf[OB_MAX_PARTITION_NAME_LENGTH];
  ObString part_name;
  if (OB_UNLIKELY(ori_table_schema.get_table_id() != inc_table_schema.get_table_id())) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("ori table id not equal to inc table schema id");
  } else if (!ori_table_schema.is_aux_table()) {
    //no need to fix
  } else if (OB_ISNULL(inc_part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; i < inc_partition_num && OB_SUCC(ret); i++) {
      inc_part = inc_part_array[i];
      if (OB_ISNULL(inc_part)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ori_table_schema.check_partition_duplicate_with_name(inc_part->get_part_name()))) {
        if (OB_DUPLICATE_OBJECT_NAME_EXIST == ret) {
          MEMSET(buf, 0, OB_MAX_PARTITION_NAME_LENGTH);
          if (OB_FAIL(ObPartitionSchema::gen_hash_part_name(
              inc_part->get_part_id(), FIRST_PART, false, buf, OB_MAX_PARTITION_NAME_LENGTH, NULL, NULL))) {
          } else if (FALSE_IT(part_name.assign_ptr(buf, static_cast<int32_t>(strlen(buf))))) {
          } else if (OB_FAIL(inc_part->set_part_name(part_name))) {
          }
        } else {
        }
      }
    }
  }
  return ret;
}

int ObDDLService::fix_local_idx_part_name_for_add_subpart_(const ObSimpleTableSchemaV2 &ori_table_schema,
                                          ObSimpleTableSchemaV2 &inc_table_schema)
{
  int ret = OB_SUCCESS;

  const int64_t inc_partition_num = inc_table_schema.get_partition_num();
  ObPartition **inc_part_array = inc_table_schema.get_part_array();
  ObPartition *inc_part = nullptr;
  char buf[OB_MAX_PARTITION_NAME_LENGTH];
  ObString part_name;
  if (OB_UNLIKELY(ori_table_schema.get_table_id() != inc_table_schema.get_table_id())) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("ori table id not equal to inc table schema id");
  } else if (!ori_table_schema.is_aux_table()) {
    //no need to fix
  } else if (OB_ISNULL(inc_part_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; i < inc_partition_num && OB_SUCC(ret); i++) {
      inc_part = inc_part_array[i];
      if (OB_ISNULL(inc_part)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const int64_t inc_subpartition_num = inc_part->get_subpartition_num();
        ObSubPartition **inc_subpart_array = inc_part->get_subpart_array();
        ObSubPartition *inc_subpart = nullptr;
        for (int64_t j = 0; j < inc_subpartition_num && OB_SUCC(ret); j++) {
          inc_subpart = inc_subpart_array[j];
          if (OB_ISNULL(inc_subpart)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(ori_table_schema.check_partition_duplicate_with_name(inc_subpart->get_part_name()))) {
            if (OB_DUPLICATE_OBJECT_NAME_EXIST == ret) {
              MEMSET(buf, 0, OB_MAX_PARTITION_NAME_LENGTH);
              if (OB_FAIL(ObPartitionSchema::gen_hash_part_name(
                  inc_subpart->get_sub_part_id(), TEMPLATE_SUB_PART, false, buf, OB_MAX_PARTITION_NAME_LENGTH, NULL, NULL))) {
              } else if (FALSE_IT(part_name.assign_ptr(buf, static_cast<int32_t>(strlen(buf))))) {
              } else if (OB_FAIL(inc_subpart->set_part_name(part_name))) {
              }
            } else {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLService::check_same_partition(const ObPartition &left, const ObPartition &right,
                                       const ObPartitionFuncType type, bool &matched) const
{
  using Comparison = sql::command::LocalIndexPartitionComparison;
  const auto comparison = sql::command::compare_local_index_partition_layout(
      sql::command::local_index_parent_facts(left, right, type));
  matched = comparison == Comparison::Equal;
  return comparison == Comparison::CompareValues
      ? schema::ObPartitionUtils::check_partition_value(left, right, type, matched) : OB_SUCCESS;
}

int ObDDLService::check_same_subpartition(const ObSubPartition &left, const ObSubPartition &right,
                                          const ObPartitionFuncType type, bool &matched) const
{
  using Comparison = sql::command::LocalIndexPartitionComparison;
  const auto comparison = sql::command::compare_local_index_partition_layout(
      sql::command::local_index_child_facts(left, right, type));
  matched = comparison == Comparison::Equal;
  return comparison == Comparison::CompareValues
      ? schema::ObPartitionUtils::check_partition_value(left, right, type, matched) : OB_SUCCESS;
}

int ObDDLService::drop_lob(const ObDropLobArg &arg)
{
  int ret = OB_SUCCESS;
  if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(schema_service_) || OB_ISNULL(sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObSchemaGetterGuard schema_guard;
    schema_guard.set_session_id(arg.session_id_);
    const ObTableSchema *data_table_schema_ptr = nullptr;
    ObDDLSQLTransaction trans(schema_service_);
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    int64_t refreshed_schema_version = 0;
    const ObTableSchema *tmp_lob_table_schema_ptr = nullptr;
    
    uint64_t data_table_id = arg.data_table_id_;

    ObTableLockOwnerID owner_id;
    HEAP_VAR(ObTableSchema, tmp_lob_table_schema) {
      if (OB_FAIL(get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      }
      // 1. get data table schema
      else if (OB_FAIL(schema_guard.get_table_schema( data_table_id, data_table_schema_ptr))) {
      } else if (OB_ISNULL(data_table_schema_ptr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!share::schema::check_can_drop_column_instant()) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "drop lob's data version");
      } else if (arg.aux_lob_meta_table_id_ != data_table_schema_ptr->get_aux_lob_meta_tid()) {
        // lob_meta_table and lob_piece_table will be deleted at same time.
        LOG_INFO("lob table has been drop", KR(ret), KPC(data_table_schema_ptr));
      }
      // 2. drop aux_lob_piece_table
      else if (OB_FAIL(schema_guard.get_table_schema(
              data_table_schema_ptr->get_aux_lob_piece_tid(), tmp_lob_table_schema_ptr))) {
      } else if (OB_ISNULL(tmp_lob_table_schema_ptr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tmp_lob_table_schema.assign(*tmp_lob_table_schema_ptr))) {
      } else if (OB_FAIL(ddl_operator.drop_table(tmp_lob_table_schema, trans))) {
      }
      // 3. reset tmp variable
      else if (FALSE_IT(tmp_lob_table_schema_ptr = NULL)) {
      } else if (FALSE_IT(tmp_lob_table_schema.reset())) {
      }
      // 4. drop aux_lob_meta_table
      else if (OB_FAIL(schema_guard.get_table_schema(
              data_table_schema_ptr->get_aux_lob_meta_tid(), tmp_lob_table_schema_ptr))) {
      } else if (OB_ISNULL(tmp_lob_table_schema_ptr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tmp_lob_table_schema.assign(*tmp_lob_table_schema_ptr))) {
      } else if (OB_FAIL(ddl_operator.drop_table(tmp_lob_table_schema, trans))) {
      }
      // 5. drop clear data_tablet binding_info
      else if (OB_FAIL(unbind_lob_tablets(*data_table_schema_ptr, trans))) {
      } else if (arg.task_id_ != 0
                 && OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                        arg.task_id_))) {
      }
      // 6. unlock data_table
      else if (arg.task_id_ != 0 && OB_FAIL(ObDDLLock::unlock_for_drop_lob(*data_table_schema_ptr,
              owner_id, trans))) {
      }
    }

    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR_RET(temp_ret, "trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(publish_schema())) {
    }
  }
  return ret;
}

bool ObDDLService::is_dec_table_lob_inrow_threshold(
    const obcall::ObAlterTableArg &alter_table_arg,
    const AlterTableSchema &alter_table_schema,
    const ObTableSchema *orig_table_schema) const
{
  return OB_NOT_NULL(orig_table_schema)
        && alter_table_arg.is_alter_options_
        && alter_table_schema.alter_option_bitset_.has_member(ObAlterTableArg::LOB_INROW_THRESHOLD)
        && alter_table_schema.get_lob_inrow_threshold() < orig_table_schema->get_lob_inrow_threshold();
}

int ObDDLService::check_fts_index_conflict(const uint64_t table_id) {
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator(lib::ObLabel("DdlTasRecord"));
  ObArray<ObDDLTaskRecord> task_records;
  if (OB_FAIL(ObDDLTaskRecordOperator::get_ddl_task_record_by_table_id( table_id, get_sql_proxy(), allocator, task_records))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < task_records.count(); ++i) {
      const ObDDLTaskRecord &cur_record = task_records.at(i);
      if (cur_record.ddl_type_ == ObDDLType::DDL_CREATE_FTS_INDEX
          || cur_record.ddl_type_ == ObDDLType::DDL_DROP_FTS_INDEX
          || cur_record.ddl_type_ == ObDDLType::DDL_CREATE_MULTIVALUE_INDEX
          || cur_record.ddl_type_ == ObDDLType::DDL_DROP_MULVALUE_INDEX
          || cur_record.ddl_type_ == ObDDLType::DDL_CREATE_VEC_SPIV_INDEX
          || cur_record.ddl_type_ == ObDDLType::DDL_DROP_VEC_SPIV_INDEX) {
        LOG_INFO("cur_record.ddl_type is: ", K(cur_record.ddl_type_));
        ret = OB_EAGAIN;
      }
    }
  }
  return ret;
}

int ObDDLService::check_vec_index_conflict(const uint64_t table_id) {
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator(lib::ObLabel("DdlTasRecord"));
  ObArray<ObDDLTaskRecord> task_records;
  if (OB_FAIL(ObDDLTaskRecordOperator::get_ddl_task_record_by_table_id( table_id, get_sql_proxy(), allocator, task_records))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < task_records.count(); ++i) {
      const ObDDLTaskRecord &cur_record = task_records.at(i);
      if (cur_record.ddl_type_ == ObDDLType::DDL_CREATE_VEC_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_CREATE_VEC_IVFFLAT_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_CREATE_VEC_IVFSQ8_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_CREATE_VEC_IVFPQ_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_DROP_VEC_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_DROP_VEC_IVFFLAT_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_DROP_VEC_IVFSQ8_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_DROP_VEC_IVFPQ_INDEX ||
          cur_record.ddl_type_ == ObDDLType::DDL_REBUILD_INDEX) {
        ret = OB_EAGAIN;
      }
    }
  }
  return ret;
}

int ObDDLService::drop_index_to_scheduler_(ObMySQLTransaction &trans,
                                           ObSchemaGetterGuard &schema_guard,
                                           ObIAllocator &allocator,
                                           const ObTableSchema &orig_table_schema,
                                           const common::ObIArray<common::ObTabletID> *inc_data_tablet_ids,
                                           const common::ObIArray<common::ObTabletID> *del_data_tablet_ids,
                                           obcall::ObDropIndexArg *drop_index_arg,
                                           ObDDLOperator &ddl_operator,
                                           obcall::ObAlterTableRes &res,
                                           ObIArray<ObDDLTaskRecord> &ddl_tasks)
{
  int ret = OB_SUCCESS;
  ObDDLRes ddl_res;
  ObDDLTaskRecord task_record;
  const ObTableSchema *index_table_schema = nullptr;
  ObIndexBuilder index_builder(*this);
  ObIArray<obcall::ObDDLRes> &ddl_res_array = res.ddl_res_array_;
  if (OB_ISNULL(drop_index_arg)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (drop_index_arg->index_name_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObString &index_name = drop_index_arg->index_name_;
    if (OB_FAIL(get_index_schema_by_name(
                orig_table_schema.get_table_id(),
                orig_table_schema.get_database_id(),
                *drop_index_arg,
                schema_guard,
                index_table_schema))) {
    } else if (OB_ISNULL(index_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      const bool is_fts_or_multivalue_or_vec_index = (index_table_schema->is_fts_or_multivalue_index() || index_table_schema->is_vec_index());
      const bool is_inner_and_domain_index = drop_index_arg->is_inner_ && is_fts_or_multivalue_or_vec_index;
      const bool need_check_fts_index_conflict = !drop_index_arg->is_inner_ && index_table_schema->is_fts_or_multivalue_index();
      const bool need_check_vec_index_conflict = !drop_index_arg->is_inner_ && index_table_schema->is_vec_index();
      bool has_index_task = false;
      typedef common::ObSEArray<share::schema::ObTableSchema, 4> TableSchemaArray;
      SMART_VAR(TableSchemaArray, new_index_schemas) {
      if (need_check_fts_index_conflict && OB_FAIL(check_fts_index_conflict( orig_table_schema.get_table_id()))) {
        if (OB_EAGAIN != ret) {
        }
      } else if (need_check_vec_index_conflict && OB_FAIL(check_vec_index_conflict( orig_table_schema.get_table_id()))) {
        if (OB_EAGAIN != ret) {
        }
      } else if (!drop_index_arg->is_inner_ && !index_table_schema->can_read_index() && OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(
          trans, *index_table_schema, orig_table_schema.get_table_id(), has_index_task))) {
      } else if (has_index_task) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping a building or dropping index is");
      } else if (OB_FAIL(rename_dropping_index_name(*index_table_schema,
                                                    is_inner_and_domain_index,
                                                    *drop_index_arg,
                                                    schema_guard,
                                                    ddl_operator,
                                                    trans,
                                                    new_index_schemas))) {
      } else {
        const int64_t NORMAL_INDEX_COUNT = 1;
        const int64_t VEC_INDEX_COUNT = 5;
        const int64_t VEC_INDEX_VID_OPT_COUNT = 3;
        const int64_t FTS_INDEX_COUNT = 4;
        const int64_t FTS_INDEX_DOCID_OPT_COUNT = 2;
        const int64_t MULTIVALUE_INDEX_COUNT = 3;
        const int64_t MULTIVALUE_INDEX_DOCID_OPT_COUNT = 1;

        // normal index has 1 index schema
        const bool normal_index_count_invalid = (!is_fts_or_multivalue_or_vec_index && new_index_schemas.count() != NORMAL_INDEX_COUNT);

        // vec index aux has 5 index schemas for now
        const bool vec_index_count_invalid = (!drop_index_arg->is_inner_
                                              && index_table_schema->is_vec_delta_buffer_type()
                                              && new_index_schemas.count() != VEC_INDEX_COUNT
                                              && new_index_schemas.count() != VEC_INDEX_VID_OPT_COUNT);

        // fts index aux has 4 index schemas for now, but can be 2 index schemas when doc id optimization is enabled
        //  schemas: (docid_rowkey, rowkey_docid, doc_word, word_doc) / (doc_word, word_doc)
        const bool fts_index_count_invalid = (index_table_schema->is_fts_index_aux()
                                              && new_index_schemas.count() != FTS_INDEX_COUNT
                                              && new_index_schemas.count() != FTS_INDEX_DOCID_OPT_COUNT);

        // multivalue index aux has 3 index schemas for now, but can be 1 index schemas when doc id optimization is enabled
        const bool multivalue_index_count_invalid = index_table_schema->is_multivalue_index_aux()
                                                    && new_index_schemas.count() != 3
                                                    && new_index_schemas.count() != 1;

        if (OB_UNLIKELY(normal_index_count_invalid || vec_index_count_invalid || fts_index_count_invalid || multivalue_index_count_invalid)) {
          ret = OB_ERR_UNEXPECTED;
        }
      }

      if (OB_FAIL(ret)) {
      } else {
        const ObTableSchema &new_index_schema = new_index_schemas.at(new_index_schemas.count() - 1);
        drop_index_arg->index_table_id_ = new_index_schema.get_table_id();
        if (OB_FAIL(submit_drop_index_task_and_fill_ddl_result_(allocator, trans, new_index_schemas,
                                                                orig_table_schema, drop_index_arg,
                                                                inc_data_tablet_ids, del_data_tablet_ids, has_index_task,
                                                                ddl_tasks, ddl_res_array))) {
        }
      }
      } // end smart var
    }
  }
  return ret;
}

template <class TTableSchema>
int ObDDLService:: get_tablets_with_table_id_(const ObArray<TTableSchema *> &table_schemas,
                                              const int table_id,
                                              ObArray<ObTabletID> &tablet_ids)
{
  int ret = OB_SUCCESS;
  tablet_ids.reset();
  for (int64_t i = 0; OB_SUCC(ret) && i < table_schemas.count(); i++) {
    ObTableSchema *table_schema = table_schemas[i];
    if (OB_ISNULL(table_schema)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (table_schema->get_table_id() == table_id) {
      // Some metadata-only table types do not have tablets.
      if (table_schema->has_tablet()
          && OB_FAIL(table_schema->get_tablet_ids(tablet_ids))) {
      }
      break;
    }
  }
  return ret;
}

int ObDDLService::unbind_lob_tablets(
    const ObTableSchema &data_table_schema,
    ObDDLSQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObArray<ObTabletID> data_tablet_ids;
  ObArray<ObTabletID> tablets;
  if (OB_FAIL(data_table_schema.get_tablet_ids(data_tablet_ids))) {
  } else if (OB_FAIL(get_tablets(data_tablet_ids, tablets, trans))) {
  }

  if (OB_SUCC(ret) && !tablets.empty()) {
    ObBatchUnbindLobTabletArg arg;
    if (OB_FAIL(arg.data_tablet_ids_.assign(tablets))) {
    } else {
      ObArenaAllocator allocator("DropLob");
      int64_t pos = 0;
      int64_t size = arg.get_serialize_size();
      char *buf = nullptr;
      if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(arg.serialize(buf, size, pos))) {
      } else if (OB_FAIL(trans.register_tx_data(transaction::ObTxDataSourceType::UNBIND_LOB_TABLET, buf, pos))) {
      }
    }
  }
  return ret;
}

int ObDDLService::submit_drop_lob_task_(ObMySQLTransaction &trans,
    const ObTableSchema &data_table_schema,
    const obcall::ObDDLArg &arg,
    common::ObIAllocator &allocator,
    ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  ObCreateDDLTaskParam param(ObDDLType::DDL_DROP_LOB,
                             nullptr /* src_table_schema */,
                             &data_table_schema,
                             data_table_schema.get_table_id(),
                             data_table_schema.get_schema_version(),
                             0 /* parallelism*/,
                             &allocator,
                             &arg);
  ObTableLockOwnerID owner_id;
  if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
  } else if (OB_FAIL(owner_id.convert_from_value(ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                 task_record.task_id_))) {
  } else if (OB_FAIL(ObDDLLock::lock_for_drop_lob(data_table_schema,
                                                  owner_id,
                                                  trans))) {
  }
  return ret;
}









} // end namespace rootserver
} // end namespace oceanbase

namespace oceanbase
{
namespace rootserver
{

int check_local_is_sys_leader()
{
  int ret = OB_SUCCESS;
  common::ObRole role = common::INVALID_ROLE;
  int64_t proposal_id = 0;
  if (OB_FAIL(ObDDLServiceLauncher::get_sys_wal_role_and_epoch(role, proposal_id))) {
  } else if (OB_UNLIKELY(!common::is_leader_like(role))) {
    ret = OB_LS_NOT_LEADER;
  }
  return ret;
}

}  // namespace rootserver
}  // namespace oceanbase
