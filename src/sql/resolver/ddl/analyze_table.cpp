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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ddl/analyze_table.h"
#include "sql/pl/sys_package/ob_dbms_stats.h"

namespace oceanbase::sql
{
using namespace common;

int AnalyzeTableStats::assign(const AnalyzeTableStats &other)
{
  int ret = OB_SUCCESS;
  database = other.database;
  table = other.table;
  database_id = other.database_id;
  table_id = other.table_id;
  table_type = other.table_type;
  partition_level = other.partition_level;
  gather_subpartition_histograms = other.gather_subpartition_histograms;
  OZ(partitions.assign(other.partitions));
  OZ(subpartitions.assign(other.subpartitions));
  OZ(columns.assign(other.columns));
  OZ(column_groups.assign(other.column_groups));
  return ret;
}

int AnalyzeTableStats::fill(ObExecContext &ctx, ObTableStatParam &param) const
{
  int ret = OB_SUCCESS;
  param.db_name_ = database;
  param.db_id_ = database_id;
  param.tab_name_ = table;
  param.table_id_ = table_id;
  param.ref_table_type_ = table_type;
  param.part_level_ = partition_level;
  OZ(param.part_infos_.assign(partitions));
  OZ(param.subpart_infos_.assign(subpartitions));
  OZ(param.column_params_.assign(columns));
  OZ(param.column_group_params_.assign(column_groups));
  OZ(pl::ObDbmsStats::set_param_global_part_id(ctx, param));
  OZ(param.all_part_infos_.assign(partitions));
  OZ(param.all_subpart_infos_.assign(subpartitions));
  if (OB_SUCC(ret)) {
    param.global_stat_param_.need_modify_ = true;
    param.part_stat_param_.need_modify_ = !partitions.empty();
    param.subpart_stat_param_.need_modify_ = !subpartitions.empty();
    param.subpart_stat_param_.gather_histogram_ = gather_subpartition_histograms;
    if (param.part_stat_param_.need_modify_) {
      param.global_stat_param_.gather_approx_ = true;
      if (param.subpart_stat_param_.need_modify_) {
        param.part_stat_param_.can_use_approx_ = true;
      }
    }
  }
  return ret;
}
} // namespace oceanbase::sql
