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

#include "observer/vector_index/delta_checkpoint_identity.h"

#include "common/mysqlclient/ob_mysql_proxy.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "query/vector/ob_vector_index_adaptor.h"
#include "share/ob_server_struct.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_table_schema.h"
#include "share/table/ob_table_util.h"
#include "share/tablet/ob_tablet_mapping_operator.h"

namespace oceanbase
{
namespace share
{
namespace
{
using namespace common;
using table::ObTableUtils;

int resolve_checkpoint_tables(ObPluginVectorIndexAdaptor &candidate)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObTabletID, 4> tablets;
  ObSEArray<ObTabletTablePair, 4> mappings;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(tablets.push_back(candidate.get_data_tablet_id()))) {
  } else if (OB_FAIL(tablets.push_back(candidate.get_inc_tablet_id()))) {
  } else if (OB_FAIL(tablets.push_back(candidate.get_vbitmap_tablet_id()))) {
  } else if (OB_FAIL(tablets.push_back(candidate.get_snap_tablet_id()))) {
  } else if (OB_FAIL(ObTabletMappingTableOperator::batch_get(*GCTX.sql_proxy_, tablets, mappings))) {
  } else {
    // batch_get does not preserve the order of its input.
    for (int64_t i = 0; OB_SUCC(ret) && i < mappings.count(); ++i) {
      const auto &pair = mappings.at(i);
      const auto &tablet = pair.get_tablet_id();
      if (tablet == candidate.get_data_tablet_id()) {
        ret = candidate.set_table_id(VIRT_DATA, pair.get_table_id());
      } else if (tablet == candidate.get_inc_tablet_id()) {
        ret = candidate.set_table_id(VIRT_INC, pair.get_table_id());
      } else if (tablet == candidate.get_vbitmap_tablet_id()) {
        ret = candidate.set_table_id(VIRT_BITMAP, pair.get_table_id());
      } else if (tablet == candidate.get_snap_tablet_id()) {
        ret = candidate.set_table_id(VIRT_SNAP, pair.get_table_id());
      } else {
        ret = OB_ITEM_NOT_MATCH;
      }
    }
  }
  return ret;
}

int bind_checkpoint_partition(ObPluginVectorIndexAdaptor &candidate)
{
  int ret = OB_SUCCESS;
  schema::ObSchemaGetterGuard guard;
  const schema::ObTableSchema *data = nullptr;
  ObVectorIndexSharedTableInfo info;
  info.data_table_id_ = candidate.get_data_table_id();
  int64_t part = 0;
  int64_t subpart = 0;
  ObTabletID tablet;
  if (OB_FAIL(schema::ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_table_schema(info.data_table_id_, data))) {
  } else if (OB_ISNULL(data) || data->is_in_recyclebin() || data->is_in_deleting()) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(ObTableUtils::get_part_idx_by_tablet_id(*data, info.data_table_id_,
                     candidate.get_data_tablet_id(), part, subpart))) {
  } else if (OB_FAIL(ObTableUtils::get_tablet_id_by_part_idx(*data, part, subpart, tablet))) {
  } else if (tablet != candidate.get_data_tablet_id()) {
    ret = OB_ITEM_NOT_MATCH;
  } else if (data->is_heap_organized_table()) {
    candidate.set_is_need_vid(false);
  } else if (OB_FAIL(data->get_rowkey_vid_tid(info.rowkey_vid_table_id_))) {
  } else if (OB_FAIL(data->get_vec_id_rowkey_tid(info.vid_rowkey_table_id_))) {
  } else if (OB_FAIL(ObTableUtils::get_tablet_id_by_part_idx(guard, info.rowkey_vid_table_id_,
                     part, subpart, info.rowkey_vid_tablet_id_))) {
  } else if (OB_FAIL(ObTableUtils::get_tablet_id_by_part_idx(guard, info.vid_rowkey_table_id_,
                     part, subpart, info.vid_rowkey_tablet_id_))) {
  } else if (!info.is_valid()) {
    ret = OB_ITEM_NOT_MATCH;
  } else {
    candidate.set_is_need_vid(true);
    candidate.set_vid_rowkey_info(info);
  }

  // A stale plan during DDL must not combine auxiliary tables from different
  // vector indexes, even when they belong to the same data partition.
  ObString identity;
  const uint64_t ids[] = {candidate.get_inc_table_id(), candidate.get_vbitmap_table_id(),
                          candidate.get_snapshot_table_id()};
  const ObTabletID tablets[] = {candidate.get_inc_tablet_id(), candidate.get_vbitmap_tablet_id(),
                                candidate.get_snap_tablet_id()};
  const schema::ObIndexType types[] = {schema::INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL,
                                       schema::INDEX_TYPE_VEC_INDEX_ID_LOCAL,
                                       schema::INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL};
  for (int64_t i = 0; OB_SUCC(ret) && i < ARRAYSIZEOF(ids); ++i) {
    const schema::ObTableSchema *aux = nullptr;
    ObString prefix;
    if (OB_FAIL(guard.get_table_schema(ids[i], aux))) {
    } else if (OB_ISNULL(aux) || aux->is_in_recyclebin() || aux->is_in_deleting()) {
      ret = OB_TABLE_NOT_EXIST;
    } else if (OB_FAIL(ObTableUtils::get_tablet_id_by_part_idx(*aux, part, subpart, tablet))) {
    } else if (tablet != tablets[i] || aux->get_index_type() != types[i]
               || aux->get_data_table_id() != info.data_table_id_) {
      ret = OB_ITEM_NOT_MATCH;
    } else if (OB_FAIL(ObPluginVectorIndexUtils::get_vector_index_prefix(*aux, prefix))) {
    } else if (i > 0 && identity != prefix) {
      ret = OB_ITEM_NOT_MATCH;
    } else {
      identity = prefix;
    }
  }
  if (OB_SUCC(ret)) {
    ret = candidate.set_index_identity(identity);
  }
  return ret;
}
} // namespace

int resolve_checkpoint_identity(ObPluginVectorIndexAdaptor &source,
                                ObPluginVectorIndexAdaptor &candidate)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(candidate.copy_meta_info(source))) {
  } else if (source.get_create_type() == CreateTypeComplete && candidate.is_complete()
             && candidate.get_data_table_id() != OB_INVALID_ID && !source.get_index_identity().empty()
             && (!candidate.get_is_need_vid() || candidate.is_vid_rowkey_info_valid())) {
    ret = candidate.set_index_identity(source.get_index_identity());
  } else if (OB_FAIL(resolve_checkpoint_tables(candidate))) {
  } else if (OB_FAIL(bind_checkpoint_partition(candidate))) {
  }
  return ret;
}

} // namespace share
} // namespace oceanbase
