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

#define USING_LOG_PREFIX SQL_ENG
#include "sql/engine/cmd/ob_partition_executor_utils.h"
#include "share/schema/legacy_ddl.h"
#include "lib/hash/ob_hashset.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/resolver/ddl/ob_create_table_stmt.h"
#include "share/schema/ob_schema_struct.h"  // relocated-definition owner
#include "sql/code_generator/ob_expr_generator_impl.h"  // needed by relocated functions(free within sql)
#include "sql/resolver/expr/ob_raw_expr_util.h"  // needed by relocated functions(free within sql)

namespace oceanbase
{
using namespace common;
using namespace share::schema;
namespace sql
{


int ObPartitionExecutorUtils::calc_values_exprs(
    ObExecContext &ctx,
    ObCreateTableStmt &stmt) {
  int ret = OB_SUCCESS;
  ObArray<ObTableSchema *> table_schema_array;

  if (OB_FAIL(table_schema_array.push_back(&(stmt.get_create_table_arg().schema_)))) {
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < table_schema_array.count(); i ++) {
    ObTableSchema &table_schema = *(table_schema_array.at(i));
    ObPartitionLevel level = table_schema.get_part_level();
    if (PARTITION_LEVEL_ONE == level) {
      if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_TABLE, table_schema, stmt, false))) {
      }
    } else if (PARTITION_LEVEL_TWO == level) {
      if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_TABLE, table_schema, stmt, false))) {
      } else if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_TABLE, table_schema, stmt, true))) {
      }
    }
    if (OB_SUCC(ret) && table_schema.is_partitioned_table()) {
      if (OB_FAIL(sort_list_paritition_if_need(table_schema))) {
      }
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::calc_values_exprs_for_alter_table(ObExecContext &ctx,
                                                                ObTableSchema &table_schema,
                                                                ObPartitionedStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObPartitionLevel level = table_schema.get_part_level();
  if (PARTITION_LEVEL_ONE == level) {
    if (OB_FAIL(calc_values_exprs(ctx, stmt::T_ALTER_TABLE, table_schema, stmt, false))) {
    }
  } else if (PARTITION_LEVEL_TWO == level) {
    if (OB_FAIL(calc_values_exprs(ctx, stmt::T_ALTER_TABLE, table_schema, stmt, false))) {
    } else if (OB_FAIL(calc_values_exprs(ctx, stmt::T_ALTER_TABLE, table_schema, stmt, true))) {
    }
  }
  if (OB_SUCC(ret) && table_schema.is_partitioned_table()) {
    if (OB_FAIL(sort_list_paritition_if_need(table_schema))) {
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::calc_values_exprs(ObExecContext &ctx,
                                                const stmt::StmtType stmt_type,
                                                ObTableSchema &table_schema,
                                                ObPartitionedStmt &stmt,
                                                bool is_subpart)
{
  int ret = OB_SUCCESS;
  const int64_t fun_expr_num = is_subpart ?
      stmt.get_subpart_fun_exprs().count() : stmt.get_part_fun_exprs().count();

  if (fun_expr_num <= 0) {
    // do nothing
  } else if (is_subpart) {
    if (table_schema.is_list_subpart()) {
      if (stmt.use_def_sub_part()) {
        if (OB_FAIL(set_list_part_rows(ctx, stmt, stmt_type, table_schema, stmt.get_subpart_fun_exprs(),
                                       stmt.get_template_subpart_values_exprs() ,is_subpart))) {
        }
      } else if (OB_FAIL(set_individual_list_part_rows(ctx, stmt, stmt_type, table_schema,
                                                       stmt.get_subpart_fun_exprs(),
                                                       stmt.get_individual_subpart_values_exprs()))) {
      }
    } else if (table_schema.is_range_subpart()) {
      if (stmt.use_def_sub_part()) {
        if (OB_FAIL(set_range_part_high_bound(ctx, stmt_type, table_schema, stmt, is_subpart))) {
        } else if (OB_FAIL(check_increasing_range_value(table_schema.get_def_subpart_array(),
                                                        table_schema.get_def_sub_part_num(),
                                                        stmt_type))) {
        }
      } else if (OB_FAIL(set_individual_range_part_high_bound(ctx, stmt_type, table_schema, stmt))) {
      }
    }
  } else {
    if (table_schema.is_list_part()) {
      if (OB_FAIL(set_list_part_rows(ctx, stmt, stmt_type, table_schema, stmt.get_part_fun_exprs(),
                                     stmt.get_part_values_exprs(), is_subpart))) {
      }
    } else if (table_schema.is_range_part()) {
      if (OB_FAIL(set_range_part_high_bound(ctx, stmt_type, table_schema, stmt, is_subpart))) {
      } else if (OB_FAIL(check_increasing_range_value(table_schema.get_part_array(),
                                                      table_schema.get_first_part_num(),
                                                      stmt_type))) {
      }
    } 
  }
  return ret;
}

int ObPartitionExecutorUtils::calc_values_exprs(ObExecContext &ctx,
                                                ObCreateIndexStmt &stmt) {
  int ret = OB_SUCCESS;
  ObTableSchema &index_schema = stmt.get_create_index_arg().index_schema_;
  ObPartitionLevel level = index_schema.get_part_level();
  if (PARTITION_LEVEL_ONE == level) {
    if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_INDEX, index_schema, stmt, false))) {
    }
  } else if (PARTITION_LEVEL_TWO == level) {
    if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_INDEX, index_schema, stmt, false))) {
    } else if (OB_FAIL(calc_values_exprs(ctx, stmt::T_CREATE_INDEX, index_schema, stmt, true))) {
    }
  }
  if (OB_SUCC(ret) && index_schema.is_partitioned_table()) {
    if (OB_FAIL(sort_list_paritition_if_need(index_schema))) {
    }
  }
  return ret;
}

namespace command
{
namespace
{
struct ListPartitionGroups
{
  const void *partitions;
  size_t count;
  const ObBasePartition *(*at)(const void *, size_t);

  const ObIArray<ObNewRow> *rows(size_t group) const
  {
    const auto *partition = partitions != nullptr && group < count ? at(partitions, group) : nullptr;
    return partition == nullptr ? nullptr : &partition->get_list_row_values();
  }

  const ObNewRow *row(size_t group, size_t slot) const
  {
    const auto *values = rows(group);
    return values != nullptr && slot < static_cast<size_t>(values->count()) ? &values->at(slot) : nullptr;
  }
};

template<class T>
ListPartitionGroups list_partition_groups(T *const *array, int64_t count)
{
  return {array, count > 0 ? static_cast<size_t>(count) : 0,
          [](const void *partitions, size_t slot) -> const ObBasePartition * {
            return static_cast<T *const *>(partitions)[slot];
          }};
}

ObRowkey list_row_key(const ObNewRow &row)
{
  ObRowkey key;
  key.assign(row.cells_, row.get_count());
  return key;
}
} // namespace

struct ListRowComparison
{
  ListPartitionGroups groups;
  const ObNewRow &candidate;
};

size_t list_comparison_group_count(const ListRowComparison &ctx) noexcept
{
  return ctx.groups.count;
}

ListGroupRelation compare_list_group(const ListRowComparison &ctx, size_t group) noexcept
{
  const auto *rows = ctx.groups.rows(group);
  if (rows == nullptr) {
    return ListGroupRelation::Unexpected;
  }
  for (int64_t i = 0; i < rows->count(); ++i) {
    const auto &row = rows->at(i);
    if (row.get_count() != ctx.candidate.get_count()) {
      return ListGroupRelation::Unexpected;
    }
    for (int64_t column = 0; column < row.get_count(); ++column) {
      const auto &old_cell = row.get_cell(column);
      const auto &new_cell = ctx.candidate.get_cell(column);
      if (!old_cell.is_null() && !new_cell.is_null()
          && !ObSQLUtils::is_same_type_for_compare(old_cell.get_meta(), new_cell.get_meta())) {
        return ListGroupRelation::IncompatibleTypes;
      }
    }
    if (row == ctx.candidate) {
      return ListGroupRelation::Match;
    }
  }
  return ListGroupRelation::Distinct;
}

struct ListAppendComparison
{
  ListPartitionGroups existing;
  ListPartitionGroups proposed;
  hash::ObHashSet<ObRowkey> &keys;
};

size_t list_append_group_count(const ListAppendComparison &ctx, bool proposed) noexcept
{
  return (proposed ? ctx.proposed : ctx.existing).count;
}

int64_t list_append_row_count(const ListAppendComparison &ctx, bool proposed, size_t group) noexcept
{
  const auto *rows = (proposed ? ctx.proposed : ctx.existing).rows(group);
  return rows == nullptr ? -1 : rows->count();
}

ListExistingRow list_existing_row(const ListAppendComparison &ctx, size_t group, size_t row) noexcept
{
  const auto *value = ctx.existing.row(group, row);
  const int64_t width = value == nullptr ? 0 : value->get_count();
  return {width > 0 ? static_cast<size_t>(width) : 0, width > 0 && value->get_cell(0).is_max_value()};
}

int32_t remember_list_row(ListAppendComparison &ctx, size_t group, size_t row) noexcept
{
  const auto *value = ctx.existing.row(group, row);
  return value == nullptr ? OB_ERR_UNEXPECTED : ctx.keys.set_refactored(list_row_key(*value));
}

bool matches_existing_list_row(const ListAppendComparison &ctx, size_t group, size_t row) noexcept
{
  const auto *value = ctx.proposed.row(group, row);
  return value == nullptr || ctx.keys.exist_refactored(list_row_key(*value)) != OB_HASH_NOT_EXIST;
}

namespace
{
int list_bound_error(ListBoundStatus status)
{
  switch (status) {
    case ListBoundStatus::Valid: return OB_SUCCESS;
    case ListBoundStatus::IncompatibleTypes: return OB_ERR_PARTITION_VALUE_ERROR;
    case ListBoundStatus::Duplicate: return OB_ERR_MULTIPLE_DEF_CONST_IN_LIST_PART;
    case ListBoundStatus::DefaultNotLast: return OB_ERR_DEFAULT_NOT_AT_LAST_IN_LIST_PART;
    case ListBoundStatus::AppendAfterDefault: return OB_ERR_ADD_PARTITION_TO_DEFAULT_LIST;
    default: return OB_ERR_UNEXPECTED;
  }
}

int check_list_append(ListPartitionGroups existing, ListPartitionGroups proposed, bool subpartition)
{
  if (existing.partitions == nullptr || proposed.partitions == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  hash::ObHashSet<ObRowkey> keys;
  const auto buckets = hash::cal_next_prime(proposed.count);
  const int code = subpartition ? keys.create(buckets, "ChkAddLstSPar", "ChkAddLstSPar")
                               : keys.create(buckets, ObModIds::OB_SCHEMA, ObModIds::OB_SCHEMA);
  if (code != OB_SUCCESS) {
    return code;
  }
  ListAppendComparison bounds{existing, proposed, keys};
  const auto result = validate_append_list_rows(bounds, subpartition);
  if (result.status == ListBoundStatus::Storage) {
    return result.storage_code;
  }
  const int ret = list_bound_error(result.status);
  if (ret == OB_ERR_MULTIPLE_DEF_CONST_IN_LIST_PART) {
    LOG_USER_ERROR(OB_ERR_MULTIPLE_DEF_CONST_IN_LIST_PART);
  } else if (ret == OB_ERR_ADD_PARTITION_TO_DEFAULT_LIST) {
    LOG_USER_ERROR(OB_ERR_ADD_PARTITION_TO_DEFAULT_LIST);
  }
  return ret;
}
} // namespace
} // namespace command

int ObPartitionExecutorUtils::check_list_partition_append(
    const ObPartitionSchema &existing, const ObPartitionSchema &proposed)
{
  return command::check_list_append(
      command::list_partition_groups(existing.get_part_array(), existing.get_partition_num()),
      command::list_partition_groups(proposed.get_part_array(), proposed.get_partition_num()), false);
}

int ObPartitionExecutorUtils::check_list_partition_append(const ObPartition &existing, const ObPartition &proposed)
{
  return command::check_list_append(
      command::list_partition_groups(existing.get_subpart_array(), existing.get_subpartition_num()),
      command::list_partition_groups(proposed.get_subpart_array(), proposed.get_subpartition_num()), true);
}

int ObPartitionExecutorUtils::cast_list_expr_to_obj(
    ObExecContext &ctx,
    const stmt::StmtType stmt_type,
    const bool is_subpart,
    const int64_t real_part_num,
    ObPartition **partition_array,
    ObSubPartition **subpartition_array,
    ObIArray<ObRawExpr *> &list_fun_expr,
    ObIArray<ObRawExpr *> &list_values_exprs)
{
  int ret = OB_SUCCESS;

  ObRawExpr *row_expr = NULL;
  ObRawExpr *value_expr = NULL;
  ObPartition *part_info = NULL;
  ObSubPartition *subpart_info = NULL;
  if (OB_UNLIKELY(list_values_exprs.count() != real_part_num)) {
    ret = OB_ERR_UNEXPECTED;
  }
  // Check the validity of the default value
  for (int64_t i = 0; OB_SUCC(ret) && i < list_values_exprs.count(); ++i) {
    if (OB_ISNULL(row_expr = list_values_exprs.at(i)) ||
        OB_UNLIKELY(T_OP_ROW != row_expr->get_expr_type())) {
      ret = OB_ERR_UNEXPECTED;
    }
    for (int64_t j = 0; OB_SUCC(ret) && j < row_expr->get_param_count(); ++j) {
      if (OB_ISNULL(value_expr = row_expr->get_param_expr(j))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (ObMaxType == value_expr->get_data_type()) {
        ret = command::list_bound_error(
            command::validate_list_default(i, list_values_exprs.count(), row_expr->get_param_count()));
      }
    }
  }

  ObSEArray<ObObj, OB_DEFAULT_ARRAY_SIZE> list_partition_obj;
  ObSEArray<ObRawExpr*, OB_DEFAULT_ARRAY_SIZE> list_value_exprs;
  for (int64_t i = 0; OB_SUCC(ret) && i < list_values_exprs.count(); ++i) {
    list_partition_obj.reset();
    list_value_exprs.reset();
    row_expr = list_values_exprs.at(i);
    if (OB_ISNULL(row_expr = list_values_exprs.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((is_subpart && OB_ISNULL(subpart_info = subpartition_array[i])) ||
               (!is_subpart && OB_ISNULL(part_info = partition_array[i]))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (row_expr->get_param_count() == 1 && ObMaxType == row_expr->get_param_expr(0)->get_data_type()) {
      // default
      ObNewRow row;
      common::ObIAllocator &allocator = ctx.get_allocator();
      ObObj* obj_array = (ObObj *)allocator.alloc(sizeof(ObObj));
      obj_array[0].set_max_value();
      row.assign(obj_array, 1);
      if (is_subpart) {
        if (OB_FAIL(subpart_info->add_list_row(row))) {
        }
      } else if (OB_FAIL(part_info->add_list_row(row))) {
      }
    } else {
      if (OB_FAIL(row_expr_to_array(row_expr, list_value_exprs))) {
      } else if (OB_FAIL(cast_expr_to_obj(ctx, stmt_type, true, list_fun_expr,
                                          list_value_exprs, list_partition_obj))) {
      } else {
        int64_t fun_expr_num = list_fun_expr.count();
        int64_t element_pair_count = list_partition_obj.count() / list_fun_expr.count();
        ObIAllocator &allocator = ctx.get_allocator();
        for (int64_t j = 0; OB_SUCC(ret) && j < element_pair_count; ++j) {
          ObNewRow row;
          ObObj* obj_array = (ObObj *)allocator.alloc(fun_expr_num * sizeof(ObObj));
          for (int64_t k = 0; OB_SUCC(ret) && k < fun_expr_num; ++k) {
            new (obj_array + k) ObObj();
            obj_array[k] = (&list_partition_obj.at(j * fun_expr_num))[k];
          }
          if (OB_SUCC(ret)) {
            row.assign(obj_array, fun_expr_num);
            const command::ListRowComparison comparison{
                is_subpart ? command::list_partition_groups(subpartition_array, i + 1)
                           : command::list_partition_groups(partition_array, i + 1),
                row};
            if (OB_FAIL(command::list_bound_error(command::validate_new_list_row(comparison)))) {
            } else {
              ret = is_subpart ? subpart_info->add_list_row(row) : part_info->add_list_row(row);
            }
          }
        }
        if (OB_SUCC(ret)) {
          ret = is_subpart
              ? subpartition_array[i]->sort_list_row_values()
              : partition_array[i]->sort_list_row_values();
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    const int64_t array_count = list_values_exprs.count();
    // Here sorting is to normalize the order of list partitions, ensuring that list partitions belonging to the same table group can be iterated in the same order
    // Do not sort the first-level list partition here because for non-templated second-level partitions, sorting will lead to partition array mismatch with
    // individual_subpart_values_exprs do not match.
    if (is_subpart) {
      lib::ob_sort(subpartition_array,
                subpartition_array + array_count,
                ObBasePartition::list_part_func_layout);
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::cast_expr_to_obj(ObExecContext &ctx,
                                               const stmt::StmtType stmt_type,
                                               bool is_list_part,
                                               ObIArray<ObRawExpr *> &partition_fun_expr,
                                               ObIArray<ObRawExpr *> &partition_value_exprs,
                                               ObIArray<ObObj> &partition_value_objs)
{
  int ret = OB_SUCCESS;

  int64_t fun_expr_num = partition_fun_expr.count();
  int64_t values_exprs_num = partition_value_exprs.count();
  if (fun_expr_num <= 0) {
    // do nothing
  } else if (values_exprs_num <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExpr *fun_expr = NULL;
    ObRawExpr *expr = NULL;
    const int64_t partition_num = values_exprs_num / fun_expr_num;
    //calc range values and set high_bound_value rowkey
    for (int64_t i = 0; OB_SUCC(ret) && i < partition_num; i++) {
      for (int64_t j = 0;  OB_SUCC(ret) && j < fun_expr_num; j++) {
        ObObj value_obj;
        if (OB_ISNULL(fun_expr = partition_fun_expr.at(j)) ||
            OB_ISNULL(expr = partition_value_exprs.at(i * fun_expr_num + j))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (ObMaxType == expr->get_data_type()) {
          value_obj = ObObj::make_max_obj();
        } else {
          ObObjType fun_expr_type = fun_expr->get_data_type();
          if ((stmt::T_CREATE_TABLE == stmt_type || stmt::T_ALTER_TABLE == stmt_type) &&
              OB_FAIL(expr_cal_and_cast_with_check_varchar_len(stmt_type,
                                                               is_list_part,
                                                               ctx,
                                                               fun_expr->get_result_type(),
                                                               expr,
                                                               value_obj))) {
          } else if (stmt::T_CREATE_INDEX == stmt_type &&
                     OB_FAIL(expr_cal_and_cast(stmt_type,
                                               is_list_part,
                                               ctx,
                                               fun_expr->get_result_type(),
                                               fun_expr->get_collation_type(),
                                               expr,
                                               value_obj))) {
          } else if ((!value_obj.is_null() || !is_list_part) &&
                     value_obj.get_collation_type() != fun_expr->get_collation_type()) {
            ret = OB_ERR_UNEXPECTED;
          }
        } //end of else
        if (OB_SUCC(ret)) {
          if (OB_FAIL(partition_value_objs.push_back(value_obj))) {
          }
        }
      } //end of for j
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::set_range_part_high_bound(ObExecContext &ctx,
                                                        const stmt::StmtType stmt_type,
                                                        ObTableSchema &table_schema,
                                                        ObPartitionedStmt &stmt,
                                                        bool is_subpart)
{
  int ret = OB_SUCCESS;
  ObPartition **partition_array = table_schema.get_part_array();
  ObSubPartition **subpartition_array = table_schema.get_def_subpart_array();
  ObPartition *part_info = NULL;
  ObSubPartition *subpart_info = NULL;
  ObDDLStmt::array_t &range_fun_exprs = is_subpart ?
      stmt.get_subpart_fun_exprs() : stmt.get_part_fun_exprs();
  ObDDLStmt::array_t &range_values_exprs = is_subpart ?
      stmt.get_template_subpart_values_exprs() : stmt.get_part_values_exprs();
  const int64_t part_num = is_subpart ?
      table_schema.get_def_sub_part_num() : table_schema.get_first_part_num();
  const int64_t fun_expr_num = range_fun_exprs.count();
  ObSEArray<ObObj, OB_DEFAULT_ARRAY_SIZE> range_partition_obj;
  if (is_subpart && OB_UNLIKELY(!stmt.use_def_sub_part())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (is_subpart && (OB_ISNULL(subpartition_array))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!is_subpart && OB_ISNULL(partition_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(cast_expr_to_obj(ctx, stmt_type, false /*is_list_part*/, range_fun_exprs,
                                      range_values_exprs, range_partition_obj))) {
  } else if (part_num * fun_expr_num != range_partition_obj.count()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < part_num; ++i) {
      ObRowkey high_rowkey(&range_partition_obj.at(i * fun_expr_num), fun_expr_num);
      if (is_subpart) {
        if (OB_ISNULL(subpart_info = subpartition_array[i])) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(subpart_info->set_high_bound_val(high_rowkey))) {
        }
      } else if (OB_ISNULL(part_info= partition_array[i])) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(part_info->set_high_bound_val(high_rowkey))) {
      }
    }
  }
  return ret;
}

namespace command
{
struct RangeBoundPair
{
  const ObRowkey &previous;
  const ObRowkey &current;
};

int64_t range_bound_width(const RangeBoundPair &bounds) noexcept
{
  const int64_t width = bounds.current.get_obj_cnt();
  return width == bounds.previous.get_obj_cnt() ? width : -1;
}

RangeBoundColumn range_bound_column(const RangeBoundPair &bounds, size_t slot) noexcept
{
  const int64_t width = range_bound_width(bounds);
  if (width < 0 || slot >= static_cast<size_t>(width)) {
    return {};
  }
  const auto &previous = bounds.previous.get_obj_ptr()[slot];
  const auto &current = bounds.current.get_obj_ptr()[slot];
  return {ObSQLUtils::is_same_type_for_compare(current.get_meta(), previous.get_meta()),
          previous.is_max_value(), current.is_max_value()};
}

int32_t compare_range_bound_rows(const RangeBoundPair &bounds) noexcept
{
  return bounds.current.compare(bounds.previous);
}

int32_t compare_range_bound_columns(const RangeBoundPair &bounds, size_t slot) noexcept
{
  const int64_t width = range_bound_width(bounds);
  return width >= 0 && slot < static_cast<size_t>(width)
      ? bounds.current.get_obj_ptr()[slot].check_collation_free_and_compare(bounds.previous.get_obj_ptr()[slot])
      : 0;
}
} // namespace command

int ObPartitionExecutorUtils::check_range_partition_append(const ObRowkey &previous, const ObRowkey &current)
{
  const command::RangeBoundPair bounds{previous, current};
  return command::validate_range_bound_pair(bounds, command::RangeBoundMode::Append) == command::RangeBoundStatus::Valid
      ? OB_SUCCESS : OB_ERR_ADD_PART_BOUN_NOT_INC;
}

template<typename T>
int ObPartitionExecutorUtils::check_increasing_range_value(T **array,
                                                           int64_t part_num,
                                                           stmt::StmtType stmt_type)
{
  using Status = command::RangeBoundStatus;
  if (array == nullptr || array[0] == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 1; i < part_num; ++i) {
    if (array[i] == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    const auto &previous = *array[i - 1];
    const command::RangeBoundPair bounds{previous.get_high_bound_val(), array[i]->get_high_bound_val()};
    switch (command::validate_range_bound_pair(bounds, command::RangeBoundMode::NewLayout)) {
      case Status::Valid:
        break;
      case Status::WidthMismatch:
        return OB_ERR_UNEXPECTED;
      case Status::IncompatibleTypes:
        return OB_ERR_PARTITION_VALUE_ERROR;
      case Status::NotIncreasing:
        if (stmt_type == stmt::T_ALTER_TABLE) {
          return OB_ERR_ADD_PART_BOUN_NOT_INC;
        }
        LOG_USER_ERROR(OB_ERR_RANGE_NOT_INCREASING_ERROR, 0, previous.get_part_name().ptr());
        return OB_ERR_RANGE_NOT_INCREASING_ERROR;
      default:
        return OB_ERR_UNEXPECTED;
    }
  }
  return OB_SUCCESS;
}

int ObPartitionExecutorUtils::expr_cal_and_cast(
    const stmt::StmtType &stmt_type,
    bool is_list_part,
    ObExecContext &ctx,
    const sql::ObRawExprResType &dst_res_type,
    const ObCollationType fun_collation_type,
    ObRawExpr *expr,
    ObObj &value_obj)
{
  int ret = OB_SUCCESS;
  ObExprCtx expr_ctx;
  ObObj temp_obj;
  ObObjType fun_expr_type = dst_res_type.get_type();
  if (OB_FAIL(ObSQLUtils::wrap_expr_ctx(stmt_type, ctx, ctx.get_allocator(), expr_ctx))) {
  } else {
    //CREATE TABLE t1 (a date) PARTITION BY RANGE (TO_DAYS(a)) (PARTITION p311 VALUES LESS THAN (TO_DAYS('abc')))
    // TO_DAYS('abc') is compatible with MySQL, regardless of what cast_mode is set to in the session, WARN_ON_FAIL is required here
    // Because abc is an invalid parameter, let to_days return NULL
    expr_ctx.cast_mode_ = CM_WARN_ON_FAIL; //always set to WARN_ON_FAIL to allow calculate
    ObNewRow tmp_row;
    RowDesc row_desc;
    ObTempExpr *temp_expr = NULL;
    CK(OB_NOT_NULL(ctx.get_sql_ctx()));
    OZ(ObStaticEngineExprCG::gen_expr_with_row_desc(expr,
       row_desc, ctx.get_allocator(), ctx.get_my_session(),
       ctx.get_sql_ctx()->schema_guard_, temp_expr));
    CK(OB_NOT_NULL(temp_expr));
    OZ(temp_expr->eval(ctx, tmp_row, temp_obj));
    if (OB_FAIL(ret)) {
      // do nothing
    } else if (temp_obj.is_null()) {
      if (!is_list_part) {
        ret = OB_EER_NULL_IN_VALUES_LESS_THAN;
      }
    } else {
      if (ob_is_uint_tc(fun_expr_type)) {
        //create table t1 (a bigint unsigned) partition by range (a) (partition p0 values less than (-1));
        // If range expression is unsigned, then here we need to check if value is uint
        if (ob_is_int_tc(temp_obj.get_type()) && temp_obj.get_int() < 0) {
          ret = OB_ERR_PARTITION_CONST_DOMAIN_ERROR;
        }
      }
    }
    // Convert the calculated obj to the type of partition expression
    if (OB_SUCC(ret)) {
      ObObjType expected_obj_type = fun_expr_type;
      // When casting the value expression type, perform a promotion
      //create table t1 (c1 tinyint) partition by range(c1) (partitions p0 values less than (2500));
      // Although 2500 exceeds the value range of tinyint, MySQL still allows the table creation to succeed
      if (ob_is_integer_type(fun_expr_type)) {
        if (ob_is_integer_type(temp_obj.get_type())) {
          // Promote to int64 or uint64
          expected_obj_type = ob_is_int_tc(fun_expr_type) ? ObIntType : ObUInt64Type;
        } else if (!temp_obj.is_null()) {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      const ObObj *out_val_ptr = NULL;
      EXPR_DEFINE_CAST_CTX(expr_ctx, CM_NONE);
      //cast_ctx.dest_collation_ = temp_obj.get_collation_type();
      cast_ctx.dest_collation_ = fun_collation_type;
      ObAccuracy res_acc;
      if (ObDecimalIntType == expected_obj_type) {
        res_acc = dst_res_type.get_accuracy();
        cast_ctx.res_accuracy_ = &res_acc;
        if (is_list_part) {
          cast_ctx.cast_mode_ |= CM_COLUMN_CONVERT;
        }
      }
      EXPR_CAST_OBJ_V2(expected_obj_type, temp_obj, out_val_ptr);
      if (OB_SUCC(ret)) {
        if (OB_ISNULL(out_val_ptr)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          value_obj = *out_val_ptr;
        }
      } else if (OB_ERR_UNEXPECTED != ret) {
        ret = OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR;
      } else { }//do nothing
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::expr_cal_and_cast_with_check_varchar_len(
    const stmt::StmtType &stmt_type,
    bool is_list_part,
    ObExecContext &ctx,
    const ObRawExprResType &dst_res_type,
    ObRawExpr *expr,
    ObObj &value_obj)
{
  int ret = OB_SUCCESS;
  ObExprCtx expr_ctx;
  ObObj temp_obj;
  const ObObjType fun_expr_type = dst_res_type.get_type();
  const ObCollationType fun_collation_type = dst_res_type.get_collation_type();
  if (OB_FAIL(ObSQLUtils::wrap_expr_ctx(stmt_type, ctx, ctx.get_allocator(), expr_ctx))) {
  } else if (OB_FAIL(ObSQLUtils::get_default_cast_mode(ctx.get_my_session()->get_stmt_type(),
                                                  ctx.get_my_session(), expr_ctx.cast_mode_))) {
  } else {
    //CREATE TABLE t1 (a date) PARTITION BY RANGE (TO_DAYS(a)) (PARTITION p311 VALUES LESS THAN (TO_DAYS('abc')))
    // TO_DAYS('abc') compatible with mysql, regardless of what cast_mode is set in the session, WARN_ON_FAIL is required here
    // Because abc is an invalid parameter, let to_days return NULL
    expr_ctx.cast_mode_ |= CM_WARN_ON_FAIL; //always set to WARN_ON_FAIL to allow calculate
    ObNewRow tmp_row;
    RowDesc row_desc;
    ObTempExpr *temp_expr = NULL;
    CK(OB_NOT_NULL(ctx.get_sql_ctx()));
    OZ(ObStaticEngineExprCG::gen_expr_with_row_desc(expr,
       row_desc, ctx.get_allocator(), ctx.get_my_session(),
       ctx.get_sql_ctx()->schema_guard_, temp_expr));
    CK(OB_NOT_NULL(temp_expr));
    if (OB_SUCC(ret)
        && NULL != temp_expr->rt_exprs_.at(temp_expr->expr_idx_).args_
        && NULL != temp_expr->rt_exprs_.at(temp_expr->expr_idx_).args_[0]) {
      temp_expr->rt_exprs_.at(temp_expr->expr_idx_).args_[0]->extra_ |= CM_WARN_ON_FAIL;
    }
    OZ(temp_expr->eval(ctx, tmp_row, temp_obj));
    if (OB_FAIL(ret)) {
    } else if (temp_obj.is_null()) {
      if (!is_list_part) {
        ret = OB_EER_NULL_IN_VALUES_LESS_THAN;
      }
    } else {
      if (ob_is_uint_tc(fun_expr_type)) {
        //create table t1 (a bigint unsigned) partition by range (a) (partition p0 values less than (-1));
        // If range expression is unsigned, then here we need to check if value is uint
        if (ob_is_int_tc(temp_obj.get_type()) && temp_obj.get_int() < 0) {
          ret = OB_ERR_PARTITION_CONST_DOMAIN_ERROR;
        }
      }
    }
    // Convert the calculated obj to the type of partition expression
    if (OB_SUCC(ret)) {
      ObObjType expected_obj_type = fun_expr_type;
      // When casting the value expression type, perform a promotion
      //create table t1 (c1 tinyint) partition by range(c1) (partitions p0 values less than (2500));
      // Although 2500 exceeds the value range of tinyint, MySQL still allows the table creation to succeed
      if (ob_is_integer_type(fun_expr_type)) {
        if (ob_is_integer_type(temp_obj.get_type())) {
          // Promote to int64 or uint64
          expected_obj_type = ob_is_int_tc(fun_expr_type) ? ObIntType : ObUInt64Type;
        } else if (!temp_obj.is_null()) {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      const ObObj *out_val_ptr = NULL;
      ObCastMode cm = CM_NONE;
      ObAccuracy res_acc;
      EXPR_DEFINE_CAST_CTX(expr_ctx, cm);
      if (ObDecimalIntType == expected_obj_type) {
        // set res accuracy
        res_acc = dst_res_type.get_accuracy();
        cast_ctx.res_accuracy_ = &res_acc;
        if (is_list_part) {
          cast_ctx.cast_mode_ |= CM_COLUMN_CONVERT;
        } else {
          // range columns in mysql mode
          cast_ctx.cast_mode_ |= CM_COLUMN_CONVERT;
        }
      }
      //cast_ctx.dest_collation_ = temp_obj.get_collation_type();
      cast_ctx.dest_collation_ = fun_collation_type;
      EXPR_CAST_OBJ_V2(expected_obj_type, temp_obj, out_val_ptr);
      if (OB_SUCC(ret)) {
        if (OB_ISNULL(out_val_ptr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (!is_list_part && ObDecimalIntType == expected_obj_type) {
          // range columns in mysql mode
          cast_ctx.cast_mode_ &= ~CM_WARN_ON_FAIL;
          if (OB_FAIL(common::obj_accuracy_check(cast_ctx, dst_res_type.get_accuracy(), fun_collation_type, tmp_out_obj, tmp_out_obj, out_val_ptr))) {
            if (ret == OB_ERR_DATA_TOO_LONG) {
               ret = OB_ERR_DATA_TOO_LONG_IN_PART_CHECK;
            }
          } else {
            value_obj = *out_val_ptr;
          }
        } else {
          value_obj = *out_val_ptr;
        }
      } else if (OB_ERR_UNEXPECTED != ret) {
        ret = OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR;
      } else { }//do nothing
    }
  }
  return ret;
}
// FIXME: support non-template secondary partitioning
int ObPartitionExecutorUtils::set_list_part_rows(ObExecContext &ctx,
                                                 ObPartitionedStmt &stmt,
                                                 const stmt::StmtType stmt_type,
                                                 ObTableSchema &table_schema,
                                                 ObIArray<ObRawExpr *> &list_fun_exprs,
                                                 ObIArray<ObRawExpr *> &list_values_exprs,
                                                 bool is_subpart)
{
  int ret = OB_SUCCESS;
  ObPartition **partition_array = table_schema.get_part_array();
  ObSubPartition **subpartition_array = table_schema.get_def_subpart_array();
  const int64_t part_num = is_subpart ?
      table_schema.get_def_sub_part_num() : table_schema.get_first_part_num();
  if (is_subpart && OB_UNLIKELY(!stmt.use_def_sub_part())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (is_subpart && (OB_ISNULL(subpartition_array))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!is_subpart && OB_ISNULL(partition_array)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(cast_list_expr_to_obj(ctx, stmt_type, is_subpart, part_num, partition_array,
                                           subpartition_array, list_fun_exprs, list_values_exprs))) {
  }
  return ret;
}

// for individual range subpart
int ObPartitionExecutorUtils::set_individual_range_part_high_bound(ObExecContext &ctx,
                                                                   const stmt::StmtType stmt_type,
                                                                   ObTableSchema &table_schema,
                                                                   ObPartitionedStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObPartition **partition_array = table_schema.get_part_array();
  ObSubPartition **subpartition_array = NULL;
  ObPartition *partition = NULL;
  ObSubPartition *subpartition = NULL;
  ObSEArray<ObObj, OB_DEFAULT_ARRAY_SIZE> range_partition_obj;

  const int64_t part_num = table_schema.get_part_option().get_part_num();
  ObIArray<ObRawExpr *> &range_fun_expr = stmt.get_subpart_fun_exprs();
  ObDDLStmt::array_array_t &range_values_exprs_array = stmt.get_individual_subpart_values_exprs();
  const int64_t fun_expr_num = range_fun_expr.count();

  if (OB_UNLIKELY(stmt.use_def_sub_part())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(partition_array)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i =0; OB_SUCC(ret) && i < part_num; ++i) {
    range_partition_obj.reset();
    if (OB_ISNULL(partition = partition_array[i]) ||
        OB_ISNULL(subpartition_array = partition->get_subpart_array())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(cast_expr_to_obj(ctx, stmt_type, false, range_fun_expr,
                                        range_values_exprs_array.at(i), range_partition_obj))) {
    } else if (partition->get_sub_part_num() * fun_expr_num != range_partition_obj.count()) {
      ret = OB_ERR_UNEXPECTED;
    }
    for (int64_t j = 0; OB_SUCC(ret) && j < partition->get_sub_part_num(); ++j) {
      ObRowkey high_rowkey(&range_partition_obj.at(j * fun_expr_num), fun_expr_num);
      if (OB_ISNULL(subpartition = subpartition_array[j])) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(subpartition->set_high_bound_val(high_rowkey))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(check_increasing_range_value(subpartition_array,
                                               partition->get_sub_part_num(),
                                               stmt_type))) {
      }
    }
  }
  return ret;
}

// for individual list subpart
int ObPartitionExecutorUtils::set_individual_list_part_rows(ObExecContext &ctx,
                                                            ObPartitionedStmt &stmt,
                                                            const stmt::StmtType stmt_type,
                                                            ObTableSchema &table_schema,
                                                            ObIArray<ObRawExpr *> &list_fun_exprs,
                                                            ObDDLStmt::array_array_t &list_values_exprs_array)
{
  int ret = OB_SUCCESS;
  ObPartition *partition = NULL;
  ObSubPartition *subpartition = NULL;
  ObPartition **partition_array = table_schema.get_part_array();
  const int64_t part_num = table_schema.get_first_part_num();

  if (OB_UNLIKELY(stmt.use_def_sub_part())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(partition_array)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < part_num; ++i) {
    if (OB_ISNULL(partition = partition_array[i])) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(cast_list_expr_to_obj(ctx, stmt_type, true, partition->get_sub_part_num(),
                                             partition_array, partition->get_subpart_array(),
                                             list_fun_exprs, list_values_exprs_array.at(i)))) {
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::row_expr_to_array(ObRawExpr *row_expr,
                                                ObIArray<ObRawExpr *> &list_values_expr_array)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(row_expr) || OB_UNLIKELY(T_OP_ROW != row_expr->get_expr_type())) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < row_expr->get_param_count(); ++i) {
    if (OB_FAIL(list_values_expr_array.push_back(row_expr->get_param_expr(i)))) {
    }
  }
  return ret;
}

int ObPartitionExecutorUtils::sort_list_paritition_if_need(ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  if (table_schema.is_list_part()) {
    ObPartition **partition_array = table_schema.get_part_array();
    const int64_t array_count = table_schema.get_partition_num();
    if (OB_ISNULL(partition_array)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      lib::ob_sort(partition_array,
                partition_array + array_count,
                ObBasePartition::list_part_func_layout);
    }
  }
  return ret;
}

} //end namespace sql
} //end namespace oceanbase
