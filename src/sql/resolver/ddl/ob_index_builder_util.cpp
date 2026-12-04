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
#include "ob_index_builder_util.h"
#include "rust/sql_command.h"
#include <inttypes.h>
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"

#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/session/ob_local_session_var.h"
namespace oceanbase
{
using namespace common;
using namespace common::sqlclient;
using namespace obcall;
using namespace share::schema;
using namespace sql;
namespace share
{

bool ObIndexBuilderUtil::is_do_create_dense_vec_index(const ObIndexType index_type) 
{
  return share::schema::is_vec_index(index_type) && !share::schema::is_built_in_vec_spiv_index(index_type);
}

static sql::command::IndexGeneratedColumnFacts read_index_generated_column_facts(const ObColumnSchemaV2 &column)
{
  return {
      column.is_generated_column(),
      column.is_virtual_generated_column(),
      column.is_stored_generated_column(),
      column.is_fulltext_column(),
      column.is_vec_index_column(),
      column.is_spatial_generated_column(),
      column.is_multivalue_generated_column(),
      column.is_multivalue_generated_array_column(),
  };
}

static void apply_index_column_default_cleanup(
    ObColumnSchemaV2 &column, sql::command::IndexColumnDefaultCleanup cleanup)
{
  using Cleanup = sql::command::IndexColumnDefaultCleanup;
  switch (cleanup) {
    case Cleanup::Preserve:
      return;
    case Cleanup::ClearVirtual:
      column.del_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
      break;
    case Cleanup::ClearStored:
      column.del_column_flag(STORED_GENERATED_COLUMN_FLAG);
      break;
    case Cleanup::ClearValue:
      break;
  }
  ObObj value;
  value.set_null();
  column.set_cur_default_value(value, column.is_default_expr_v2_column());
  column.set_orig_default_value(value);
}

void ObIndexBuilderUtil::del_column_flags_and_default_value(ObColumnSchemaV2 &column)
{
  apply_index_column_default_cleanup(column,
      sql::command::choose_index_column_default_cleanup(read_index_generated_column_facts(column)));
}

static int normalize_index_column_default(ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  ObObj value;
  if (OB_FAIL(column.set_orig_default_value(value))) {
  } else if (OB_FAIL(column.set_cur_default_value(value, column.is_default_expr_v2_column()))) {
  }
  return ret;
}

static int apply_physical_index_column_plan(
    ObColumnSchemaV2 &column, const ObColumnSchemaV2 &source, ObOrderType order_type,
    const sql::command::IndexColumnWritePlan &plan)
{
  int ret = OB_SUCCESS;
  column.set_table_id(OB_INVALID_ID);
  column.set_autoincrement(false);
  column.set_tbl_part_key_pos(0);
  column.set_prev_column_id(UINT64_MAX);
  column.set_next_column_id(UINT64_MAX);
  if (plan.set_hidden) {
    column.set_is_hidden(true);
  }

  apply_index_column_default_cleanup(column, plan.cleanup);
  column.set_rowkey_position(plan.rowkey_position);
  column.set_index_position(plan.index_position);
  if (plan.set_order) {
    column.set_order_in_rowkey(order_type);
  }
  if (plan.mark_storing) {
    column.add_column_flag(USER_SPECIFIED_STORING_COLUMN_FLAG);
  }
  if (plan.copy_spatial_id) {
    column.set_geo_col_id(source.get_geo_col_id());
  }
  if (plan.normalize_auxiliary) {
    column.del_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
    if (plan.set_word_length) {
      column.set_data_length(plan.word_length);
    }
    column.set_is_hidden(false);
    ret = normalize_index_column_default(column);
  }
  if (plan.normalize_vector) {
    column.del_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
    column.set_is_hidden(false);
    if (OB_SUCC(ret)) {
      ret = normalize_index_column_default(column);
    }
  }
  return ret;
}

int ObIndexBuilderUtil::add_column(
    const ObColumnSchemaV2 *data_column,
    const bool is_index,
    const bool is_rowkey,
    const ObOrderType order_type,
    ObRowDesc &row_desc,
    ObTableSchema &table_schema,
    const bool is_hidden,
    const bool is_specified_storing_col)
{
  using Action = sql::command::IndexColumnWriteAction;
  const bool registered = data_column != nullptr
      && OB_INVALID_INDEX != row_desc.get_idx(data_column->get_table_id(), data_column->get_column_id());
  const auto action = sql::command::choose_index_column_write(
      data_column != nullptr, registered, is_index, is_specified_storing_col);
  switch (action) {
    case Action::InvalidColumn:
      return OB_INVALID_ARGUMENT;
    case Action::DuplicateKey: {
      const ObString &name = data_column->get_column_name_str();
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, name.length(), name.ptr());
      return OB_ERR_COLUMN_DUPLICATE;
    }
    case Action::MarkStoring: {
      auto *column = table_schema.get_column_schema(data_column->get_column_id());
      if (column == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      column->add_column_flag(USER_SPECIFIED_STORING_COLUMN_FLAG);
      return OB_SUCCESS;
    }
    case Action::KeepExisting:
      return OB_SUCCESS;
    case Action::Insert:
      break;
  }

  int ret = OB_SUCCESS;
  if (OB_FAIL(row_desc.add_column_desc(data_column->get_table_id(), data_column->get_column_id()))) {
  } else {
    ObColumnSchemaV2 column;
    if (OB_FAIL(column.assign(*data_column))) {
    } else {
      // The write plan owns scalar attributes only. The clone remains local until add_column.
      const auto plan = sql::command::plan_physical_index_column_write({
          read_index_generated_column_facts(column),
          is_index,
          is_rowkey,
          is_hidden,
          is_specified_storing_col,
          row_desc.get_column_num(),
          table_schema.is_fts_index(),
          table_schema.is_multivalue_index(),
          table_schema.is_vec_spiv_index(),
          column.is_word_segment_column(),
          column.get_data_length(),
          MIN(OB_MAX_ROW_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH),
      });
      if (OB_FAIL(apply_physical_index_column_plan(column, *data_column, order_type, plan))) {
      } else if (OB_FAIL(table_schema.add_column(column))) {
      }
    }
  }
  return ret;
}
int ObIndexBuilderUtil::set_shadow_column_info(
    const ObString &src_column_name,
    const uint64_t src_column_id,
    ObColumnSchemaV2 &shadow_column_schema) {
  int ret = OB_SUCCESS;
  shadow_column_schema.set_nullable(true);
  //the shadow pk is an independent column
  //so it should not inherit the column flags of the original pk
  shadow_column_schema.set_column_flags(0);
  ObObj default_obj;
  default_obj.set_null();
  shadow_column_schema.set_cur_default_value(
      default_obj, shadow_column_schema.is_default_expr_v2_column());
  shadow_column_schema.set_orig_default_value(default_obj);
  shadow_column_schema.set_tbl_part_key_pos(0);
  shadow_column_schema.set_column_id(src_column_id);
  shadow_column_schema.set_is_hidden(true);
  if (OB_FAIL(shadow_column_schema.set_column_name(src_column_name))) {
  } 
  return ret; 
}
int ObIndexBuilderUtil::add_shadow_pks(
    const ObTableSchema &data_schema,
    ObRowDesc &row_desc,
    ObTableSchema &schema,
    bool check_data_schema /*=true*/)
{
  int ret = OB_SUCCESS;
  if (check_data_schema && !data_schema.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const bool is_index_column = false;
    const bool is_rowkey = true;
    const ObColumnSchemaV2 *const_data_column = NULL;
    ObColumnSchemaV2 data_column;
    const ObRowkeyInfo &rowkey_info = data_schema.get_rowkey_info();
    const ObPartitionKeyInfo &partition_keys = data_schema.get_partition_key_info();
    const ObPartitionKeyInfo &subpartition_keys = data_schema.get_subpartition_key_info();
    char shadow_pk_name[OB_MAX_COLUMN_NAME_BUF_LENGTH];
    ObSEArray<uint64_t, 2> column_ids;
    if (data_schema.is_table_without_pk() && schema.is_global_unique_index_table()) {
      if (partition_keys.is_valid() && OB_FAIL(partition_keys.get_column_ids(column_ids))) {
      } else if (subpartition_keys.is_valid() && OB_FAIL(subpartition_keys.get_column_ids(column_ids))) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(rowkey_info.get_column_ids(column_ids))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < column_ids.count(); ++i) {
        uint64_t column_id = column_ids.at(i);
        int n = snprintf(shadow_pk_name, OB_MAX_COLUMN_NAME_BUF_LENGTH, "shadow_pk_%" PRId64, i);
        if (n < 0 || n > OB_MAX_COLUMN_NAME_LENGTH) {
          ret = OB_BUF_NOT_ENOUGH;
          LOG_ERROR("failed to generate shadow_pk_name", K(i), K(n),
              "buffer size", OB_MAX_COLUMN_NAME_BUF_LENGTH, K(ret));
        } else if (NULL == (const_data_column = (data_schema.get_column_schema(column_id)))) {
          ret = OB_ERR_BAD_FIELD_ERROR;
        } else if (const_data_column->is_key_forbid_lob()) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
        } else {
          if (OB_FAIL(data_column.assign(*const_data_column))) {
          } else if (OB_FAIL(set_shadow_column_info(shadow_pk_name, common::OB_MIN_SHADOW_COLUMN_ID + const_data_column->get_column_id(), data_column))) {
          } else {
            // primary key(uk2, uk1)
            if (data_column.get_column_id() > schema.get_max_used_column_id()) {
              schema.set_max_used_column_id(data_column.get_column_id());
            }

            if (OB_FAIL(add_column(&data_column, is_index_column, is_rowkey,
                data_column.get_order_in_rowkey(), row_desc, schema, 
                false /* is_hidden */, false /* is_specified_storing_col */))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObIndexBuilderUtil::add_shadow_partition_keys(
  const ObTableSchema &data_schema,
  ObRowDesc &row_desc,
  ObTableSchema &schema)
{
  int ret = OB_SUCCESS;
  if (!data_schema.is_table_without_pk()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const bool is_index_column = false;
    const bool is_rowkey = !schema.is_unique_index();
    const ObPartitionKeyInfo &partition_keys = data_schema.get_partition_key_info();
    const ObPartitionKeyInfo &subpartition_keys = data_schema.get_subpartition_key_info();
    const ObColumnSchemaV2 *const_data_column = NULL;
    ObColumnSchemaV2 data_column;
    ObSEArray<uint64_t, 2> column_ids;
    if (data_schema.is_table_without_pk()) {
      if (partition_keys.is_valid() && OB_FAIL(partition_keys.get_column_ids(column_ids))) {
      } else if (subpartition_keys.is_valid() && OB_FAIL(subpartition_keys.get_column_ids(column_ids))) {
      }
    }
    if (OB_SUCC(ret)) {
      for (int64_t i = 0; OB_SUCC(ret) && i < column_ids.count(); ++i) {
        uint64_t column_id = column_ids.at(i);
        if (NULL == (const_data_column = (data_schema.get_column_schema(column_id)))) {
          ret = OB_ERR_BAD_FIELD_ERROR;
        } else if (const_data_column->is_key_forbid_lob()) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
        } else if (ob_is_extend(const_data_column->get_data_type())) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
        } else if (ob_is_json_tc(const_data_column->get_data_type())) {
          ret = OB_ERR_JSON_USED_AS_KEY;
        } else {
          if (OB_FAIL(data_column.assign(*const_data_column))) {
          } else if (data_column.get_column_id() > schema.get_max_used_column_id()) {
            schema.set_max_used_column_id(data_column.get_column_id());
          }

          if (FAILEDx(add_column(&data_column, is_index_column, is_rowkey,
              data_column.get_order_in_rowkey(), row_desc, schema, 
              false /* is_hidden */, false /* is_specified_storing_col */))) {
          } else if (data_column.is_generated_column()) {
            ObSEArray<uint64_t, 5> cascaded_columns;
            if (OB_FAIL(data_column.get_cascaded_column_ids(cascaded_columns))) {
            }
            // need to add cascaded columns in global index table for the partition key
            for (int64_t i = 0; OB_SUCC(ret) && i < cascaded_columns.count(); ++i) {
              uint64_t column_id = cascaded_columns.at(i);
              const ObColumnSchemaV2 *cascaded_col_schema = data_schema.get_column_schema(column_id);
              if (OB_ISNULL(cascaded_col_schema)) {
                ret = OB_ERR_UNEXPECTED;
              } else if (OB_INVALID_INDEX == row_desc.get_idx(
                        cascaded_col_schema->get_table_id(), cascaded_col_schema->get_column_id())) {
                if (cascaded_col_schema->get_column_id() > schema.get_max_used_column_id()) {
                    schema.set_max_used_column_id(cascaded_col_schema->get_column_id());
                }
                if (OB_FAIL(add_column(cascaded_col_schema, is_index_column, is_rowkey,
                    cascaded_col_schema->get_order_in_rowkey(), row_desc, schema,
                    false /* is_hidden */, false /* is_specified_storing_col */))) {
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

}  // namespace share

namespace sql::command
{
struct IndexTableColumnWriter
{
  const ObCreateIndexArg &arg;
  const ObTableSchema &data_schema;
  ObTableSchema &index_schema;
  ObRowDesc &row_desc;
  bool check_data_schema;
  // Only the synchronous append for the current Rust slot uses this catalog pointer.
  const ObColumnSchemaV2 *column = nullptr;
  ObString column_name;
  ObOrderType order = ObOrderType::DESC;

  int finalize(IndexColumnFinalize step);
};

PhysicalIndexColumn read_physical_index_column(IndexTableColumnWriter &ctx, IndexColumnRole role, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  ctx.column = nullptr;
  ctx.column_name.reset();
  ctx.order = ObOrderType::DESC;
  switch (role) {
    case IndexColumnRole::Key: {
      const auto &key = ctx.arg.index_columns_.at(slot);
      ctx.column_name = key.column_name_;
      ctx.order = key.order_type_;
      break;
    }
    case IndexColumnRole::BaseRowkey: {
      uint64_t id = OB_INVALID_ID;
      if (OB_FAIL(ctx.data_schema.get_rowkey_info().get_column_id(slot, id))) {
      } else if (nullptr != (ctx.column = ctx.data_schema.get_column_schema(id))) {
        ctx.order = ctx.column->get_order_in_rowkey();
      }
      break;
    }
    case IndexColumnRole::Storing:
      ctx.column_name = ctx.arg.store_columns_.at(slot);
      break;
    case IndexColumnRole::HiddenStoring:
      ctx.column_name = ctx.arg.hidden_store_columns_.at(slot);
      break;
  }

  if (OB_SUCC(ret) && role != IndexColumnRole::BaseRowkey) {
    ctx.column = ctx.data_schema.get_column_schema(ctx.column_name);
  }
  PhysicalIndexColumn result{};
  result.code = ret;
  if (ctx.column != nullptr) {
    const auto type = ctx.column->get_data_type();
    result.found = true;
    result.forbid_lob = ctx.column->is_key_forbid_lob();
    result.functional = ctx.column->is_func_idx_column();
    result.extension = ob_is_extend(type);
    result.json = ob_is_json_tc(type);
    result.collection = ob_is_collection_sql_type(type);
    result.geometry = ob_is_geometry_tc(type);
  }
  return result;
}

int32_t append_physical_index_column(IndexTableColumnWriter &ctx, IndexColumnRole role, bool rowkey) noexcept
{
  return share::ObIndexBuilderUtil::add_column(ctx.column, role == IndexColumnRole::Key, rowkey,
      ctx.order, ctx.row_desc, ctx.index_schema, role == IndexColumnRole::HiddenStoring, role == IndexColumnRole::Storing);
}

int IndexTableColumnWriter::finalize(IndexColumnFinalize step)
{
  switch (step) {
    case IndexColumnFinalize::RecordKeyCounts:
      index_schema.set_index_column_num(row_desc.get_column_num());
      index_schema.set_rowkey_column_num(row_desc.get_column_num());
      return OB_SUCCESS;
    case IndexColumnFinalize::AppendShadowPrimaryKeys:
      return share::ObIndexBuilderUtil::add_shadow_pks(data_schema, row_desc, index_schema, check_data_schema);
    case IndexColumnFinalize::RecordRowkeyCount:
      index_schema.set_rowkey_column_num(row_desc.get_column_num());
      return OB_SUCCESS;
    case IndexColumnFinalize::AppendHeapPartitionKeys:
      return share::ObIndexBuilderUtil::add_shadow_partition_keys(data_schema, row_desc, index_schema);
    case IndexColumnFinalize::SortById:
      return index_schema.sort_column_array_by_column_id();
  }
  return OB_ERR_UNEXPECTED;
}

int32_t finalize_physical_index_columns(IndexTableColumnWriter &ctx, IndexColumnFinalize step) noexcept
{
  return ctx.finalize(step);
}

int32_t report_physical_index_column_error(const IndexTableColumnWriter &ctx, IndexColumnRole role,
    IndexColumnDiagnostic diagnostic) noexcept
{
  const auto &name = ctx.column_name;
  switch (diagnostic) {
    case IndexColumnDiagnostic::MissingKey:
      LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, name.length(), name.ptr());
      return OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    case IndexColumnDiagnostic::MissingColumn:
      return OB_ERR_BAD_FIELD_ERROR;
    case IndexColumnDiagnostic::WrongColumn:
      if (role != IndexColumnRole::BaseRowkey) {
        LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, name.length(), name.ptr());
      }
      return OB_ERR_WRONG_KEY_COLUMN;
    case IndexColumnDiagnostic::FunctionalLob:
      return OB_ERR_FUNCTIONAL_INDEX_ON_LOB;
    case IndexColumnDiagnostic::FunctionalJson:
      return OB_ERR_FUNCTIONAL_INDEX_ON_JSON_OR_GEOMETRY_FUNCTION;
    case IndexColumnDiagnostic::Json:
      if (role != IndexColumnRole::BaseRowkey) {
        LOG_USER_ERROR(OB_ERR_JSON_USED_AS_KEY, name.length(), name.ptr());
      }
      return OB_ERR_JSON_USED_AS_KEY;
  }
  return OB_ERR_UNEXPECTED;
}
}  // namespace sql::command

namespace share
{
int ObIndexBuilderUtil::set_index_table_columns(
    const ObCreateIndexArg &arg,
    const ObTableSchema &data_schema,
    ObTableSchema &index_schema,
    bool check_data_schema)
{
  using namespace sql::command;
  const auto type = arg.index_type_;
  const auto route = choose_index_column_route({
      check_data_schema,
      data_schema.is_valid(),
      is_vec_index(type),
      is_fts_index(type) || is_multivalue_index(type),
      is_doc_rowkey_aux(type),
      is_rowkey_doc_aux(type),
      is_fts_index_aux(type) || is_fts_doc_word_aux(type),
      is_multivalue_index(type),
  });
  switch (route) {
    case IndexColumnRoute::InvalidDataSchema:
      return OB_INVALID_ARGUMENT;
    case IndexColumnRoute::InvalidAuxiliary:
      return OB_ERR_UNEXPECTED;
    case IndexColumnRoute::Vector:
      return ObVecIndexBuilderUtil::set_vec_aux_table_columns(arg, data_schema, index_schema);
    case IndexColumnRoute::DocRowkey:
      return ObFtsIndexBuilderUtil::set_fts_doc_rowkey_table_columns(arg, data_schema, index_schema);
    case IndexColumnRoute::RowkeyDoc:
      return ObFtsIndexBuilderUtil::set_fts_rowkey_doc_table_columns(arg, data_schema, index_schema);
    case IndexColumnRoute::Fulltext:
      return ObFtsIndexBuilderUtil::set_fts_index_table_columns(arg, data_schema, index_schema);
    case IndexColumnRoute::Multivalue:
      return ObMulValueIndexBuilderUtil::set_multivalue_index_table_columns(arg, data_schema, index_schema);
    case IndexColumnRoute::Ordinary: {
      int ret = OB_SUCCESS;
      HEAP_VAR(ObRowDesc, row_desc) {
        IndexTableColumnWriter writer{arg, data_schema, index_schema, row_desc, check_data_schema, nullptr, {}, ObOrderType::DESC};
        ret = assemble_ordinary_index_columns(writer, {
            index_schema.is_unique_index(),
            data_schema.is_table_without_pk(),
            index_schema.is_global_index_table(),
            static_cast<size_t>(arg.index_columns_.count()),
            static_cast<size_t>(data_schema.get_rowkey_info().get_size()),
            static_cast<size_t>(arg.store_columns_.count()),
            static_cast<size_t>(arg.hidden_store_columns_.count()),
        });
      }
      return ret;
    }
  }
  return OB_ERR_UNEXPECTED;
}
}  // namespace share

namespace sql::command
{
struct IndexKeyStorageWriter
{
  ObCreateIndexArg &arg;
  ObTableSchema &data_schema;
  ObIAllocator &allocator;
  ObIArray<ObColumnSchemaV2 *> &generated_columns;
  ObSEArray<ObColumnSchemaV2 *, 2> spatial_columns;

  int apply(IndexKeyStorageWrite step);
};

int IndexKeyStorageWriter::apply(IndexKeyStorageWrite step)
{
  switch (step) {
    case IndexKeyStorageWrite::BuildSpatial:
      return share::ObIndexBuilderUtil::adjust_spatial_args(arg, data_schema, allocator, spatial_columns);
    case IndexKeyStorageWrite::CheckVector:
      return share::ObVecIndexBuilderUtil::check_vec_index_allowed(arg.index_type_, data_schema);
    case IndexKeyStorageWrite::BuildVector:
      return share::ObVecIndexBuilderUtil::adjust_vec_args(arg, data_schema, allocator, generated_columns);
    case IndexKeyStorageWrite::BuildFulltext:
      return share::ObFtsIndexBuilderUtil::adjust_fts_args(arg, data_schema, allocator, generated_columns);
    case IndexKeyStorageWrite::BuildMultivalue:
      return share::ObMulValueIndexBuilderUtil::adjust_mulvalue_index_args(
          arg, data_schema, allocator, generated_columns, true);
    case IndexKeyStorageWrite::BuildOrdinary:
      return share::ObIndexBuilderUtil::adjust_ordinary_index_column_args(
          arg, data_schema, allocator, generated_columns);
  }
  return OB_ERR_UNEXPECTED;
}

uint64_t index_key_max_column_id(const IndexKeyStorageWriter &ctx) noexcept
{
  return ctx.data_schema.get_max_used_column_id();
}

SpatialIndexColumnIds spatial_index_column_ids(const IndexKeyStorageWriter &ctx) noexcept
{
  return {ctx.spatial_columns.at(0)->get_column_id(), ctx.spatial_columns.at(1)->get_column_id()};
}

int32_t remember_spatial_index_column(IndexKeyStorageWriter &ctx, size_t slot) noexcept
{
  return ctx.generated_columns.push_back(ctx.spatial_columns.at(slot));
}

int32_t write_index_key_storage(IndexKeyStorageWriter &ctx, IndexKeyStorageWrite step) noexcept
{
  return ctx.apply(step);
}

struct OrdinaryIndexKeyWriter
{
  ObCreateIndexArg &arg;
  ObTableSchema &data_schema;
  ObIAllocator &allocator;
  ObIArray<ObColumnSchemaV2 *> &generated_columns;
  ObArray<ObColumnSortItem> new_sort_items;
  ObColumnSortItem new_sort_item;
  ObColumnSchemaV2 *gen_col = nullptr;
  int64_t initial_column_count = 0;

  int materialize_prefix();
  int require_named_column() const;
  int materialize_expression();
  int append_key();
};

static int validate_expression(const ObRawExpr &expr)
{
  const auto type = expr.get_result_type().get_type();
  const auto status = validate_ordinary_index_expression({
      expr.is_column_ref_expr(), ob_is_geometry(type), ob_is_json_tc(type),
      ob_is_collection_sql_type(type), ob_is_text_tc(type),
  });
  switch (status) {
    case OrdinaryIndexExpressionStatus::Ok: return OB_SUCCESS;
    case OrdinaryIndexExpressionStatus::Field: return OB_ERR_FUNCTIONAL_INDEX_ON_FIELD;
    case OrdinaryIndexExpressionStatus::Geometry: return OB_ERR_SPATIAL_FUNCTIONAL_INDEX;
    case OrdinaryIndexExpressionStatus::Json: return OB_ERR_FUNCTIONAL_INDEX_ON_JSON_OR_GEOMETRY_FUNCTION;
    case OrdinaryIndexExpressionStatus::Lob: return OB_ERR_FUNCTIONAL_INDEX_ON_LOB;
  }
  return OB_ERR_UNEXPECTED;
}

int OrdinaryIndexKeyWriter::materialize_prefix()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(share::ObIndexBuilderUtil::generate_prefix_column(new_sort_item, arg.sql_mode_, data_schema, gen_col))) {
  } else {
    new_sort_item.column_name_ = gen_col->get_column_name_str();
    new_sort_item.prefix_len_ = 0;
  }
  return ret;
}

int OrdinaryIndexKeyWriter::require_named_column() const
{
  int ret = OB_SUCCESS;
  const auto &name = new_sort_item.column_name_;
  if (OB_ISNULL(data_schema.get_column_schema(name))) {
    ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, name.length(), name.ptr());
  }
  return ret;
}

int OrdinaryIndexKeyWriter::materialize_expression()
{
  int ret = OB_SUCCESS;
  const ObString &index_expr_def = new_sort_item.column_name_;
  ObArenaAllocator allocator(ObModIds::OB_SQL_EXPR);
  ObRawExprFactory expr_factory(allocator);
  SMART_VAR(sql::ObSQLSessionInfo, session) {
    SMART_VARS_2((sql::ObExecContext, exec_ctx, allocator), (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
      const ObServerRuntimeSchema *runtime_schema = NULL;
      ObSchemaGetterGuard guard;
      ObSchemaChecker schema_checker;
      ObRawExpr *expr = NULL;
      LinkExecCtxGuard link_guard(session, exec_ctx);
      ObObj sql_mode_obj;
      exec_ctx.set_my_session(&session);
      exec_ctx.set_is_ps_prepare_stage(false);
      exec_ctx.set_physical_plan_ctx(&phy_plan_ctx);
      sql_mode_obj.set_uint64(arg.sql_mode_);
      if (OB_FAIL(session.init(0 /*default session id*/, &allocator))) {
      } else if (OB_FAIL(session.set_default_database(arg.database_name_))) {
      } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(guard))) {
      } else if (OB_FAIL(schema_checker.init(guard))) {
      } else if (OB_FAIL(guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(session.load_all_sys_vars(guard))) {
      } else if (OB_FAIL(session.load_default_configs_in_pc())) {
      } else if (OB_FAIL(ObLocalSessionVarHelper::update_session_vars_with_local(arg.local_session_var_, session))) {
      } else if (OB_FAIL(session.update_sys_variable(share::SYS_VAR_SQL_MODE, sql_mode_obj))) {
      } else if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(&arg,
                                                    index_expr_def,
                                                    expr_factory,
                                                    session,
                                                    data_schema,
                                                    expr,
                                                    &schema_checker,
                                                    ObResolverUtils::CHECK_FOR_FUNCTION_INDEX,
                                                    NULL))) {
      } else if (OB_FAIL(validate_expression(*expr))) {
      } else {
        if (OB_ISNULL(GCTX.schema_service_)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(guard))) {
        } else if (OB_FAIL(share::ObIndexBuilderUtil::generate_ordinary_generated_column(
            *expr, session, data_schema, gen_col, &guard))) {
        } else if (OB_FAIL(ObRawExprUtils::check_generated_column_expr_str(
            gen_col->get_cur_default_value().get_string(), session, data_schema))) {
        } else {
          new_sort_item.column_name_ = gen_col->get_column_name_str();
          new_sort_item.is_func_index_ = false;
        }
        if (OB_SUCC(ret)) {
          ObSEArray<ObRawExpr*, 4> dep_columns;
          if (OB_FAIL(ObRawExprUtils::extract_column_exprs(expr, dep_columns))) {
          } else {
            for (int64_t j = 0; OB_SUCC(ret) && j < dep_columns.count(); ++j) {
              const ObRawExpr *dep_column = dep_columns.at(j);
              if (OB_ISNULL(dep_column)) {
                ret = OB_ERR_UNEXPECTED;
              } else if (!dep_column->is_column_ref_expr()) {
                ret = OB_ERR_UNEXPECTED;
              } else if (dep_column->is_auto_increment()) {
                ret = OB_ERR_FUNCTIONAL_INDEX_REF_AUTO_INCREMENT;
                LOG_USER_ERROR(OB_ERR_FUNCTIONAL_INDEX_REF_AUTO_INCREMENT, arg.index_name_.length(), arg.index_name_.ptr());
              }
            }
          }
        }
      }
      exec_ctx.set_physical_plan_ctx(NULL);
    }
  }
  return ret;
}

int OrdinaryIndexKeyWriter::append_key()
{
  int ret = OB_SUCCESS;
  const ObString name = new_sort_item.column_name_;
  if (OB_FAIL(ob_write_string(allocator, name, new_sort_item.column_name_))) {
  } else if (OB_FAIL(new_sort_items.push_back(new_sort_item))) {
  }
  return ret;
}

OrdinaryIndexKey begin_ordinary_index_key(OrdinaryIndexKeyWriter &ctx, size_t slot) noexcept
{
  ctx.initial_column_count = ctx.data_schema.get_column_count();
  ctx.new_sort_item = ctx.arg.index_columns_.at(slot);
  ctx.gen_col = nullptr;
  return {ctx.new_sort_item.prefix_len_, ctx.new_sort_item.is_func_index_, ctx.initial_column_count};
}

int64_t ordinary_index_schema_column_count(const OrdinaryIndexKeyWriter &ctx) noexcept
{
  return ctx.data_schema.get_column_count();
}

int32_t write_ordinary_index_key(OrdinaryIndexKeyWriter &ctx, OrdinaryIndexKeyWrite step) noexcept
{
  switch (step) {
    case OrdinaryIndexKeyWrite::Prefix: return ctx.materialize_prefix();
    case OrdinaryIndexKeyWrite::Named: return ctx.require_named_column();
    case OrdinaryIndexKeyWrite::Expression: return ctx.materialize_expression();
    case OrdinaryIndexKeyWrite::Append: return ctx.append_key();
    case OrdinaryIndexKeyWrite::RememberGenerated: {
      const auto *gen_col = ctx.gen_col;
      const int64_t old_cnt = ctx.initial_column_count;
      LOG_INFO("column info", KPC(gen_col), K(old_cnt), K(ctx.data_schema.get_column_count()));
      return ctx.generated_columns.push_back(ctx.gen_col);
    }
    case OrdinaryIndexKeyWrite::Publish:
      ctx.arg.index_columns_.reset();
      return ctx.arg.index_columns_.assign(ctx.new_sort_items);
  }
  return OB_ERR_UNEXPECTED;
}
}  // namespace sql::command

namespace share
{
int ObIndexBuilderUtil::adjust_expr_index_args(
    ObCreateIndexArg &arg,
    ObTableSchema &data_schema,
    ObIAllocator &allocator,
    ObIArray<ObColumnSchemaV2*> &gen_columns)
{
  const auto type = arg.index_type_;
  sql::command::IndexKeyStorageWriter writer{arg, data_schema, allocator, gen_columns, {}};
  return sql::command::materialize_index_key_storage(writer, {
      ObSimpleTableSchemaV2::is_spatial_index(type),
      is_do_create_dense_vec_index(type) || is_vec_spiv_index_aux(type),
      is_fts_index(type),
      is_multivalue_index(type),
  });
}

int ObIndexBuilderUtil::adjust_ordinary_index_column_args(
    ObCreateIndexArg &arg,
    ObTableSchema &data_schema,
    ObIAllocator &allocator,
    ObIArray<ObColumnSchemaV2 *> &gen_columns)
{
  sql::command::OrdinaryIndexKeyWriter writer{arg, data_schema, allocator, gen_columns, {}, {}, nullptr, 0};
  return sql::command::materialize_ordinary_index_keys(writer, arg.index_columns_.count());
}

int ObIndexBuilderUtil::generate_ordinary_generated_column(
    ObRawExpr &expr,
    const sql::ObSQLSessionInfo &session,
    ObTableSchema &data_schema,
    ObColumnSchemaV2 *&gen_col,
    ObSchemaGetterGuard *schema_guard,
    const uint64_t index_id)
{
  int ret = OB_SUCCESS;
  ObColumnSchemaV2 tmp_gen_col;
  uint64_t data_format_version = 0;
  SMART_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], expr_def_buf) {
    MEMSET(expr_def_buf, 0, sizeof(expr_def_buf));
    int64_t pos = 0;
    ObRawExprPrinter expr_printer(expr_def_buf, OB_MAX_DEFAULT_VALUE_LENGTH, &pos, schema_guard);
    const bool is_invalid = (index_id < OB_APP_MIN_COLUMN_ID || index_id > OB_MIN_SHADOW_COLUMN_ID);
    if (OB_FAIL(expr_printer.do_print(&expr, T_NONE_SCOPE, true))) {
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObRawExprUtils::extract_local_vars_for_gencol(&expr, &session, tmp_gen_col))) {
      }
    }
    if (OB_SUCC(ret)) {
      // add check
      ObString expr_def(pos, expr_def_buf);
      ObColumnSchemaV2 *old_gen_col = NULL;
      if (OB_FAIL(data_schema.get_generated_column_by_define(expr_def,
                                                             true/*only hidden column*/,
                                                             old_gen_col))) {
      } else if (old_gen_col != NULL
                && tmp_gen_col.get_local_session_var() == old_gen_col->get_local_session_var()) {
        //got it
        gen_col = old_gen_col;
      } else {
        //need to add new generated column
        ObObj default_value;
        char col_name_buf[OB_MAX_COLUMN_NAMES_LENGTH] = {'\0'};
        pos = 0;
        default_value.set_varchar(expr_def);
        tmp_gen_col.set_rowkey_position(0); //non-primary key column
        tmp_gen_col.set_index_position(0); //non-index column
        tmp_gen_col.set_tbl_part_key_pos(0); //not partition key
        
        tmp_gen_col.set_table_id(data_schema.get_table_id());
        tmp_gen_col.set_column_id(data_schema.get_max_used_column_id() + 1);
        tmp_gen_col.add_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
        if (is_pad_char_to_full_length(session.get_sql_mode())) {
          tmp_gen_col.add_column_flag(PAD_WHEN_CALC_GENERATED_COLUMN_FLAG);
        }
        tmp_gen_col.set_is_hidden(true);
        if (expr.get_result_type().is_null()) {
          const ObAccuracy varchar_accuracy(0);
          tmp_gen_col.set_data_type(ObVarcharType);
          tmp_gen_col.set_collation_type(data_schema.get_collation_type());
          tmp_gen_col.set_accuracy(varchar_accuracy);
        } else {
          tmp_gen_col.set_data_type(expr.get_data_type());
          tmp_gen_col.set_collation_type(expr.get_collation_type());
          tmp_gen_col.set_accuracy(expr.get_accuracy());
        }
        tmp_gen_col.set_prev_column_id(UINT64_MAX);
        tmp_gen_col.set_next_column_id(UINT64_MAX);
        ObSEArray<ObRawExpr*, 4> dep_columns;
        if (OB_FAIL(ObRawExprUtils::extract_column_exprs(&expr, dep_columns))) {
        }
        for (int64_t i = 0; OB_SUCC(ret) && i < dep_columns.count(); ++i) {
          const ObRawExpr *dep_column = dep_columns.at(i);
          if (OB_ISNULL(dep_column)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (!dep_column->is_column_ref_expr()) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(tmp_gen_col.add_cascaded_column_id(
              static_cast<const ObColumnRefRawExpr*>(dep_column)->get_column_id()))) {
          }
        }

        if (OB_SUCC(ret) && OB_INVALID_ID != index_id) {
          if (index_id != gen_col->get_column_id()) {
            ret = OB_ERR_INVALID_COLUMN_ID;
          } else {
            ObColumnSchemaV2 *tmp_col = data_schema.get_column_schema(index_id);
            if (is_invalid || nullptr != tmp_col) {
              ret = OB_ERR_INVALID_COLUMN_ID;
            } else {
              tmp_gen_col.set_column_id(index_id);
            }
          }
        }
        if (OB_FAIL(ret)) {
          //do nothing
        } else if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH, pos,
                                           "SYS_NC%" PRId64 "$", /*internal generated column name*/
                                           tmp_gen_col.get_column_id()))) {
        } else if (OB_FAIL(tmp_gen_col.set_column_name(col_name_buf))) {
        } else if (OB_FAIL(tmp_gen_col.set_orig_default_value(default_value))) {
        } else if (OB_FAIL(tmp_gen_col.set_cur_default_value(
                       default_value,
                       tmp_gen_col.is_default_expr_v2_column()))) {
        } else if (OB_FAIL(data_schema.add_column(tmp_gen_col))) {
        } else {
          gen_col = data_schema.get_column_schema(tmp_gen_col.get_column_id());
        }
      }
    }
  }
  return ret;
}

int ObIndexBuilderUtil::generate_prefix_column(
    const ObColumnSortItem &sort_item,
    const ObSQLMode sql_mode,
    ObTableSchema &data_schema,
    ObColumnSchemaV2 *&prefix_col)
{
  int ret = OB_SUCCESS;
  ObColumnSchemaV2 *old_column = NULL;
  ObColumnSchemaV2 prefix_column;
  char col_name_buf[OB_MAX_COLUMN_NAMES_LENGTH] = {'\0'};
  SMART_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], expr_def) {
    MEMSET(expr_def, 0, sizeof(expr_def));
    int64_t name_pos = 0;
    int64_t def_pos = 0;
    const uint64_t spec_id = sort_item.get_column_id();
    const bool is_invalid = (spec_id < OB_APP_MIN_COLUMN_ID || spec_id > OB_MIN_SHADOW_COLUMN_ID);
    if (OB_ISNULL(old_column = data_schema.get_column_schema(sort_item.column_name_))) {
      ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
      LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, sort_item.column_name_.length(), sort_item.column_name_.ptr());
    } else if (OB_FAIL(sql::ObDDLResolver::check_index_prefix(
        sort_item.prefix_len_, *old_column, old_column->is_generated_column()))) {
    } else if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH, name_pos, "__substr%d_%" PRId64 "",
                                       sort_item.prefix_len_, old_column->get_column_id()))) {
    } else if ((prefix_col = data_schema.get_column_schema(ObString(name_pos, col_name_buf))) != NULL) {
      //The generated column that the index depends on already exists, so we will reference that generated column and not recreate it.
      if (OB_INVALID_ID != spec_id) {
        // Only backup recovery create index will set column id --> ObCreateIndexResolver::resolve_index_column_node
        // This column id specifies the column id of the prefix index generation column
        // Multiple prefix indexes may share a single generated column, the generated column id specified during baseline backup must be consistent
        if (spec_id != prefix_col->get_column_id()) {
          ret = OB_ERR_INVALID_COLUMN_ID;
          LOG_USER_ERROR(OB_ERR_INVALID_COLUMN_ID,
              sort_item.column_name_.length(), sort_item.column_name_.ptr());
        }
      }
    } else if (OB_FAIL(databuff_printf(expr_def, OB_MAX_DEFAULT_VALUE_LENGTH, def_pos, "SUBSTR(`%s`, 1, %d)",
                                       old_column->get_column_name(), sort_item.prefix_len_))) {
    } else {
      ObObj default_value;
      default_value.set_varchar(expr_def, static_cast<int32_t>(def_pos));
      if (OB_FAIL(prefix_column.assign(*old_column))) {
      } else if (FALSE_IT(prefix_column.del_column_flag(HEAP_ALTER_ROWKEY_FLAG))) { // clear flag
      } else if (!prefix_column.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(prefix_column.set_column_name(col_name_buf))) {
      } else if (OB_FAIL(prefix_column.set_orig_default_value(default_value))) {
      } else if (OB_FAIL(prefix_column.set_cur_default_value(
                     default_value,
                     prefix_column.is_default_expr_v2_column()))) {
      } else if (OB_FAIL(prefix_column.add_cascaded_column_id(old_column->get_column_id()))) {
      } else {
        if (ob_is_text_tc(prefix_column.get_data_type())) {
          prefix_column.set_data_type(ObVarcharType);
          prefix_column.set_data_scale(0);
        }
        prefix_column.set_rowkey_position(0); //non-primary key column
        prefix_column.set_index_position(0); //non-index column
        prefix_column.set_tbl_part_key_pos(0); //not partition key
        //The length of the generated column for prefix index should be the minimum value between the dependent column and the prefix length
        int32_t data_len = static_cast<int32_t>(min(sort_item.prefix_len_, old_column->get_data_length()));
        prefix_column.set_data_length(data_len);
        prefix_column.add_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
        if (is_pad_char_to_full_length(sql_mode)) {
          prefix_column.add_column_flag(PAD_WHEN_CALC_GENERATED_COLUMN_FLAG);
        }
        if (old_column->is_generated_column_using_udf()) {
          prefix_column.add_column_flag(GENERATED_COLUMN_UDF_EXPR);
        }
        prefix_column.set_is_hidden(true); //for debug
        old_column->add_column_flag(GENERATED_DEPS_CASCADE_FLAG);
        prefix_column.set_prev_column_id(UINT64_MAX);
        prefix_column.set_next_column_id(UINT64_MAX);
        if (OB_INVALID_ID != spec_id) {
          // Only backup recovery create index will set column id --> ObCreateIndexResolver::resolve_index_column_node
          // This column id specifies the column id of the prefix index generation column
          ObColumnSchemaV2 *tmp_col = data_schema.get_column_schema(spec_id);
          if (is_invalid || NULL != tmp_col) {
          				ret = OB_ERR_INVALID_COLUMN_ID;
          				LOG_USER_ERROR(OB_ERR_INVALID_COLUMN_ID,
                sort_item.column_name_.length(), sort_item.column_name_.ptr());
          } else {
            prefix_column.set_column_id(spec_id);
          }
        } else {
          prefix_column.set_column_id(data_schema.get_max_used_column_id() + 1);
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(data_schema.add_column(prefix_column))) {
        } else {
          prefix_col = data_schema.get_column_schema(prefix_column.get_column_id());
        }
      }
    }
  }
  return ret;
}

int ObIndexBuilderUtil::adjust_spatial_args(
    ObCreateIndexArg &arg,
    ObTableSchema &data_schema,
    ObIAllocator &allocator,
    ObIArray<ObColumnSchemaV2*> &spatial_cols)
{
  int ret = OB_SUCCESS;
  // spatial index needs to create two columns with type of uint64_t, varchar respectively
  // and add index on them
  ObIArray<ObColumnSortItem> &sort_items = arg.index_columns_;
  ObArray<ObColumnSortItem> new_sort_items;
  ObColumnSortItem cellid_sort_item;
  ObColumnSortItem mbr_sort_item;
  if (OB_UNLIKELY(sort_items.empty())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(generate_spatial_columns(sort_items.at(0).column_name_, data_schema, spatial_cols))) {
  } else if (OB_UNLIKELY(spatial_cols.count() != 2) ||
             OB_ISNULL(spatial_cols.at(0)) || OB_ISNULL(spatial_cols.at(1))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ob_write_string(allocator, spatial_cols.at(0)->get_column_name_str(),
                                     cellid_sort_item.column_name_))) {
  } else if (OB_FAIL(ob_write_string(allocator, spatial_cols.at(1)->get_column_name_str(),
                                     mbr_sort_item.column_name_))) {
  } else if (OB_FAIL(new_sort_items.push_back(cellid_sort_item))) {
  } else if (OB_FAIL(new_sort_items.push_back(mbr_sort_item))) {
  } else {
    sort_items.reset();
    if (OB_FAIL(sort_items.assign(new_sort_items))) {
    }
  }

  return ret;
}

int ObIndexBuilderUtil::generate_spatial_columns(
    const common::ObString &col_name,
    ObTableSchema &data_schema,
    ObIArray<ObColumnSchemaV2*> &spatial_cols)
{
  int ret = OB_SUCCESS;
  ObColumnSchemaV2 *col_schema = NULL;
  ObColumnSchemaV2 *cellid_col = NULL;
  ObColumnSchemaV2 *mbr_col = NULL;
  if (OB_ISNULL(col_schema = data_schema.get_column_schema(col_name))) {
    ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, col_name.length(), col_name.ptr());
  } else if (OB_FAIL(generate_spatial_cellid_column(*col_schema, data_schema, cellid_col))) {
  } else if (OB_FAIL(generate_spatial_mbr_column(*col_schema, data_schema, mbr_col))) {
  } else if (OB_FAIL(spatial_cols.push_back(cellid_col))) {
  } else if (OB_FAIL(spatial_cols.push_back(mbr_col))) {
  }
  return ret;
}

int ObIndexBuilderUtil::generate_spatial_cellid_column(
    ObColumnSchemaV2 &col_schema,
    ObTableSchema &data_schema,
    ObColumnSchemaV2 *&cellid_col)
{
  cellid_col = NULL;
  int ret = OB_SUCCESS;
  ObColumnSchemaV2 column_schema;
  char col_name_buf[OB_MAX_COLUMN_NAMES_LENGTH] = {'\0'};
  SMART_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], cellid_expr_def) {
    MEMSET(cellid_expr_def, 0, sizeof(cellid_expr_def));
    int64_t name_pos = 0;
    int64_t def_pos = 0;
    uint64_t geo_col_id = col_schema.get_column_id();
    if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH,
        name_pos, "__cellid"))) {
    } else if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH,
        name_pos, "_%" PRId64 "", geo_col_id))) {
    } else if (OB_NOT_NULL(cellid_col = data_schema.get_column_schema(ObString(name_pos, col_name_buf)))) {
      if (!cellid_col->is_hidden() || !cellid_col->is_virtual_generated_column()
          || !cellid_col->is_spatial_cellid_column() || cellid_col->get_geo_col_id() != geo_col_id) {
        ret = OB_ERR_COLUMN_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, static_cast<int32_t>(name_pos), col_name_buf);
      }
    } else if (OB_FAIL(databuff_printf(cellid_expr_def, OB_MAX_DEFAULT_VALUE_LENGTH,
        def_pos, "SPATIAL_CELLID(`%s`)", col_schema.get_column_name()))) {
    } else if (OB_FAIL(column_schema.add_cascaded_column_id(geo_col_id))) {
    } else {
      col_schema.add_column_flag(GENERATED_DEPS_CASCADE_FLAG);
      ObObj default_value;
      default_value.set_varchar(cellid_expr_def, static_cast<int32_t>(def_pos));
      column_schema.set_rowkey_position(0); //non-primary key column
      column_schema.set_index_position(0); // non-index column
      column_schema.set_tbl_part_key_pos(0); // not partition key
      
      column_schema.set_table_id(data_schema.get_table_id());
      column_schema.set_column_id(data_schema.get_max_used_column_id() + 1);
      column_schema.add_column_flag(SPATIAL_INDEX_GENERATED_COLUMN_FLAG);
      column_schema.add_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
      column_schema.set_is_hidden(true);
      column_schema.set_data_type(ObUInt64Type);
      column_schema.set_collation_type(col_schema.get_collation_type());
      column_schema.set_prev_column_id(UINT64_MAX);
      column_schema.set_next_column_id(UINT64_MAX);
      column_schema.set_geo_col_id(geo_col_id);
      if (OB_FAIL(column_schema.set_column_name(col_name_buf))) {
      } else if (OB_FAIL(column_schema.set_orig_default_value(default_value))) {
      } else if (OB_FAIL(column_schema.set_cur_default_value(
                     default_value,
                     column_schema.is_default_expr_v2_column()))) {
      } else if (OB_FAIL(data_schema.add_column(column_schema))) {
      } else {
        cellid_col = data_schema.get_column_schema(column_schema.get_column_id());
      }
    }
  }

  return ret;
}

int ObIndexBuilderUtil::generate_spatial_mbr_column(
    ObColumnSchemaV2 &col_schema,
    ObTableSchema &data_schema,
    ObColumnSchemaV2 *&mbr_col)
{
  mbr_col = NULL;
  int ret = OB_SUCCESS;
  ObColumnSchemaV2 column_schema;
  char col_name_buf[OB_MAX_COLUMN_NAMES_LENGTH] = {'\0'};
  SMART_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], mbr_expr_def) {
    MEMSET(mbr_expr_def, 0, sizeof(mbr_expr_def));
    int64_t name_pos = 0;
    int64_t def_pos = 0;
    uint64_t geo_col_id = col_schema.get_column_id();
    if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH,
        name_pos, "__mbr"))) {
    } else if (OB_FAIL(databuff_printf(col_name_buf, OB_MAX_COLUMN_NAMES_LENGTH,
        name_pos, "_%" PRId64 "", geo_col_id))) {
    } else if (OB_NOT_NULL(mbr_col = data_schema.get_column_schema(ObString(name_pos, col_name_buf)))) {
      if (!mbr_col->is_hidden() || !mbr_col->is_virtual_generated_column()
          || !mbr_col->is_spatial_generated_column() || mbr_col->get_data_type() != ObVarcharType
          || mbr_col->get_geo_col_id() != geo_col_id) {
        ret = OB_ERR_COLUMN_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, static_cast<int32_t>(name_pos), col_name_buf);
      }
    } else if (OB_FAIL(databuff_printf(mbr_expr_def, OB_MAX_DEFAULT_VALUE_LENGTH,
        def_pos, "SPATIAL_MBR(`%s`)", col_schema.get_column_name()))) {
    } else if (OB_FAIL(column_schema.add_cascaded_column_id(geo_col_id))) {
    } else {
      col_schema.add_column_flag(GENERATED_DEPS_CASCADE_FLAG);
      ObObj default_value;
      default_value.set_varchar(mbr_expr_def, static_cast<int32_t>(def_pos));
      column_schema.set_rowkey_position(0); //non-primary key column
      column_schema.set_index_position(0); // non-index column
      column_schema.set_tbl_part_key_pos(0); // not partition key
      
      column_schema.set_table_id(data_schema.get_table_id());
      column_schema.set_column_id(data_schema.get_max_used_column_id() + 1);
      column_schema.add_column_flag(SPATIAL_INDEX_GENERATED_COLUMN_FLAG);
      column_schema.add_column_flag(VIRTUAL_GENERATED_COLUMN_FLAG);
      column_schema.set_is_hidden(true);
      column_schema.set_data_type(ObVarcharType);
      column_schema.set_data_length(OB_DEFAULT_MBR_SIZE);
      column_schema.set_collation_type(col_schema.get_collation_type());
      column_schema.set_prev_column_id(UINT64_MAX);
      column_schema.set_next_column_id(UINT64_MAX);
      column_schema.set_geo_col_id(geo_col_id);
      if (OB_FAIL(column_schema.set_column_name(col_name_buf))) {
      } else if (OB_FAIL(column_schema.set_orig_default_value(default_value))) {
      } else if (OB_FAIL(column_schema.set_cur_default_value(
                     default_value,
                     column_schema.is_default_expr_v2_column()))) {
      } else if (OB_FAIL(data_schema.add_column(column_schema))) {
      } else {
        mbr_col = data_schema.get_column_schema(column_schema.get_column_id());
      }
    }
  }

  return ret;
}

}//end namespace rootserver
}//end namespace oceanbase
