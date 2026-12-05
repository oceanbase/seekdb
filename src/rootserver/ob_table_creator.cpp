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
#include "rootserver/ob_table_creator.h"
#include "common/ob_timeout_ctx.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "rust/config.h"
#include "rust/table_access.h"
#include "storage/tx/ob_trans_service.h"
#include "share/ob_core_table_cells.h"
#include "share/ob_share_util.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_schema_service.h"
#include <algorithm>

namespace oceanbase
{
namespace rootserver
{

namespace
{
// The original callers still own the DDL transaction. The Rust catalog
// borrows it and uses a storage savepoint for each statement-sized batch.
int write_tablet_catalog(ObMySQLTransaction &trans, const common::ObIArray<share::ObTabletTablePair> &mappings,
    int64_t history_version, int64_t batch_size)
{
  int ret = OB_SUCCESS;
  for (int64_t first = 0; OB_SUCC(ret) && first < mappings.count(); first += batch_size) {
    const int64_t end = std::min(first + batch_size, mappings.count());
    common::ObSEArray<table_access::TabletMapping, 16> rows;
    for (int64_t i = first; OB_SUCC(ret) && i < end; ++i) {
      const auto &pair = mappings.at(i);
      if (!pair.is_valid() || !pair.get_tablet_id().is_valid()) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        const uint64_t table = history_version > 0
            ? share::schema::ObSchemaUtils::get_extract_schema_id(pair.get_table_id()) : pair.get_table_id();
        ret = rows.push_back({pair.get_tablet_id().id(), table});
      }
    }
    common::ObTimeoutCtx timeout;
    transaction::ObTxDesc *tx = nullptr;
    auto *connection = trans.get_connection();
    if (OB_FAIL(ret)) {
    } else if (!trans.check_inner_stat() || connection == nullptr) {
      ret = OB_INNER_STAT_ERROR;
    } else if (OB_FAIL(share::ObShareUtil::set_default_timeout_ctx(timeout, config::internal_sql_execute_timeout()))) {
    } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::catalog_transaction(*connection, tx))) {
    } else if (tx == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const rust::Slice<const table_access::TabletMapping> batch(rows.get_data(), rows.count());
      const auto write_batch = [&]() {
        return share::with_catalog_statement(*tx, timeout.get_abs_timeout(), [&](table_access::EngineStatement &statement) {
          return history_version > 0
              ? table_access::append_tablet_mapping_history(statement, history_version, batch)
              : table_access::upsert_tablet_mappings(statement, batch);
        });
      };
      ret = write_batch();
      if (history_version == 0 && (ret == OB_ERR_PRIMARY_KEY_DUPLICATE || ret == OB_TRANSACTION_SET_VIOLATION)
          && !timeout.is_timeouted()) {
        // A concurrent commit can invalidate the point read. The Rust batch
        // rolled back to its savepoint, so retry using a new storage snapshot.
        ret = write_batch();
      }
      trans.record_direct_write(ret);
    }
  }
  return ret;
}
} // namespace

int ObTableCreator::write_tablet_mapping_history(ObMySQLTransaction &trans, int64_t schema_version,
    const common::ObIArray<share::ObTabletTablePair> &mappings)
{
  if (mappings.empty() || schema_version <= 0 || !share::schema::ObSchemaService::is_formal_version(schema_version)) {
    return OB_INVALID_ARGUMENT;
  }
  return write_tablet_catalog(trans, mappings, schema_version, 10000);
}

ObTableCreator::~ObTableCreator()
{
}

int ObTableCreator::init(const bool need_tablet_cnt_check)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(tablet_creator_.init(need_tablet_cnt_check))) {
  } else {
    inited_ = true;
  }
  return ret;
}

int ObTableCreator::init_with_fork_table_info(
    const share::ObForkTableInfo &main_fork_table_info,
    const common::ObIArray<uint64_t> &dest_table_ids,
    share::schema::ObSchemaGetterGuard &schema_guard,
    const bool need_tablet_cnt_check)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(tablet_creator_.init(need_tablet_cnt_check))) {
  } else if (OB_FAIL(fork_table_info_builder_.init_with_fork_table_info(
              main_fork_table_info, dest_table_ids, schema_guard))) {
  } else {
    inited_ = true;
  }
  return ret;
}


int ObTableCreator::execute()
{
  int ret = OB_SUCCESS;
  auto *conn = nullptr == trans_ ? nullptr : trans_->get_connection();
  if (OB_ISNULL(conn)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(tablet_creator_.execute([&](transaction::ObTxDataSourceType type,
          const char *data, int64_t size) {
        return query::ObInnerSQLConnectionAccess::register_multi_data_source(conn, type, data, size);
      }))) {
  } else if (tablet_infos_.count() > 0
             && OB_FAIL(write_tablet_catalog(*trans_, tablet_infos_, 0, share::ObTabletMappingTableOperator::MAX_BATCH_COUNT))) {
    LOG_ERROR("fail to batch update tablet info", KR(ret));
  }
  return ret;
}

int ObTableCreator::execute_system(transaction::ObTxDesc &tx)
{
  int ret = OB_SUCCESS;
  auto *service = share::server_service<transaction::ObTransService>();
  if (nullptr != trans_ || !tablet_infos_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else {
    ret = tablet_creator_.execute([&](transaction::ObTxDataSourceType type, const char *data, int64_t size) {
      return service->register_mds_into_tx(tx, type, data, size);
    });
  }
  return ret;
}

int ObTableCreator::add_create_tablets_of_local_aux_tables_arg(
                    const common::ObIArray<const share::schema::ObTableSchema*> &schemas,
                    const share::schema::ObTableSchema *data_table_schema,
                    const uint64_t data_format_version,
                    const common::ObIArray<bool> &need_create_empty_majors)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(data_table_schema)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!data_table_schema->has_tablet() ||
      data_table_schema->is_index_table() ||
      data_table_schema->is_aux_lob_table()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(data_format_version <= 0 || need_create_empty_majors.count() != schemas.count())) {
    ret = OB_INVALID_ARGUMENT;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < schemas.count(); ++i) {
    const share::schema::ObTableSchema *aux_schema = schemas.at(i);
    if (OB_ISNULL(aux_schema)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (!aux_schema->is_index_local_storage()
        && !aux_schema->is_aux_lob_table()) {
      ret = OB_INVALID_ARGUMENT;
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(add_create_tablets_of_tables_arg_(
          schemas, data_table_schema, data_format_version, need_create_empty_majors))) {
  }
  return ret;
}

int ObTableCreator::add_create_bind_tablets_of_hidden_table_arg(
                    const share::schema::ObTableSchema &orig_table_schema,
                    const share::schema::ObTableSchema &hidden_table_schema,
                    const uint64_t data_format_version)
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObTableSchema *, 1> schemas;
  ObSEArray<bool, 1> need_create_empty_majors;
  if (OB_UNLIKELY(!orig_table_schema.has_tablet()
      || orig_table_schema.is_index_table()
      || hidden_table_schema.is_index_table()
      || !hidden_table_schema.is_user_hidden_table())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schemas.push_back(&hidden_table_schema)) || OB_FAIL(need_create_empty_majors.push_back(false))) {
  } else if (OB_FAIL(add_create_tablets_of_tables_arg_(
          schemas, &orig_table_schema, data_format_version, need_create_empty_majors))) {
  }
  return ret;
}

int ObTableCreator::add_create_tablets_of_table_arg(
                    const share::schema::ObTableSchema &table_schema,
                    const uint64_t data_format_version,
                    const bool need_create_empty_major_sstable,
                    share::schema::ObSchemaGetterGuard *schema_guard)
{
  int ret = OB_SUCCESS;
  ObSEArray<const share::schema::ObTableSchema*, 1> schemas;
  ObSEArray<bool, 1> need_create_empty_majors;
  if (!table_schema.has_tablet() || table_schema.is_index_local_storage() || table_schema.is_aux_lob_table()
    || data_format_version <= 0) {
  } else if (OB_FAIL(schemas.push_back(&table_schema))
    || OB_FAIL(need_create_empty_majors.push_back(need_create_empty_major_sstable))) {
  } else if (OB_FAIL(add_create_tablets_of_tables_arg_(
          schemas, NULL, data_format_version, need_create_empty_majors, schema_guard))) {
  }
  return ret;
}

int ObTableCreator::add_create_tablets_of_tables_arg(
                    const common::ObIArray<const share::schema::ObTableSchema*> &schemas,
                    const uint64_t data_format_version,
                    const common::ObIArray<bool> &need_create_empty_majors,
                    share::schema::ObSchemaGetterGuard *schema_guard)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(data_format_version <= 0
    || schemas.count() != need_create_empty_majors.count())) {
    ret = OB_INVALID_ARGUMENT;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < schemas.count(); ++i) {
    const share::schema::ObTableSchema *table_schema = schemas.at(i);
    if (OB_ISNULL(table_schema)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (0 == i) {
      if (!table_schema->has_tablet()
          || table_schema->is_index_table()
          || table_schema->is_aux_lob_table()) {
        ret = OB_INVALID_ARGUMENT;
      }
    } else {
      if (!table_schema->is_index_local_storage()
          && !table_schema->is_aux_lob_table()) {
        ret = OB_INVALID_ARGUMENT;
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(add_create_tablets_of_tables_arg_(
          schemas, NULL, data_format_version, need_create_empty_majors, schema_guard))) {
  }
  return ret;
}

// data_table_schema != null means to create local index tablets or hidden tablets
// and bind to corresponding data tablets in the tablet meta.
// data_tablet_schema == null means to create normal tablets without any binding.
int ObTableCreator::add_create_tablets_of_tables_arg_(
                    const common::ObIArray<const share::schema::ObTableSchema*> &schemas,
                    const share::schema::ObTableSchema *data_table_schema,
                    const uint64_t data_format_version,
                    const common::ObIArray<bool> &need_create_empty_majors,
                    share::schema::ObSchemaGetterGuard *schema_guard)
{
  int ret = OB_SUCCESS;
  const int64_t schema_cnt = schemas.count();
  if (OB_UNLIKELY(schema_cnt < 1 || data_format_version <= 0
    || schema_cnt != need_create_empty_majors.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(schemas.at(0))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const share::schema::ObTableSchema &table_schema = *schemas.at(0);
    int64_t all_part_num = table_schema.get_all_part_num();
    common::ObArray<share::ObTabletTablePair> pairs;
    bool is_create_bind_hidden_tablets = false;
    if (table_schema.is_index_local_storage()
        || table_schema.is_aux_lob_table()) {
      if (OB_ISNULL(data_table_schema)) {
        ret = OB_INVALID_ARGUMENT;
      }
    } else if (table_schema.is_user_hidden_table()) {
      if (nullptr == data_table_schema) {
        // create as normal hidden table (no bind) if data_table_schema is null
        data_table_schema = &table_schema;
      } else {
        if (OB_UNLIKELY(schemas.count() != 1)) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          is_create_bind_hidden_tablets = true;
        }
      }
    } else {
      if (OB_NOT_NULL(data_table_schema)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        data_table_schema = &table_schema;
      }
    }

    if (FAILEDx(pairs.reserve(all_part_num * schema_cnt))) {
    } else {
      for (int64_t i = 1; OB_SUCC(ret) && i < schema_cnt; ++i) {
        if (OB_ISNULL(schemas.at(i))) {
          ret = OB_INVALID_ARGUMENT;
        } else if (schemas.at(i)->get_part_option().get_part_func_type()
                    != table_schema.get_part_option().get_part_func_type()
                   || schemas.at(i)->get_sub_part_option().get_sub_part_func_type()
                    != table_schema.get_sub_part_option().get_sub_part_func_type()) {
          ret = OB_INVALID_ARGUMENT;
        }
      }
    }

    if (OB_SUCC(ret)) {
      share::schema::ObPartitionLevel part_level = table_schema.get_part_level();
      if (part_level >= share::schema::PARTITION_LEVEL_MAX) {
        ret = OB_INVALID_ARGUMENT;
      } else if (share::schema::PARTITION_LEVEL_ZERO == part_level) {
        if (OB_FAIL(generate_create_tablet_arg_(
                    schemas,
                    *data_table_schema,
                    pairs,
                    OB_INVALID_INDEX,
                    OB_INVALID_INDEX,
                    is_create_bind_hidden_tablets,
                    data_format_version,
                    need_create_empty_majors,
                    schema_guard))) {
        }
      } else {
        share::schema::ObPartition **part_array = table_schema.get_part_array();
        int64_t part_num = table_schema.get_partition_num();
        if (OB_ISNULL(part_array)) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          for (int64_t i = 0; i < part_num && OB_SUCC(ret); ++i) {
            if (OB_ISNULL(part_array[i])) {
              ret = OB_INVALID_ARGUMENT;
            } else if (share::schema::PARTITION_LEVEL_ONE == part_level) {
              if (OB_FAIL(generate_create_tablet_arg_(
                          schemas,
                          *data_table_schema,
                          pairs,
                          i,
                          OB_INVALID_INDEX,
                          is_create_bind_hidden_tablets,
                          data_format_version,
                          need_create_empty_majors,
                          schema_guard))) {
              }
            } else if (share::schema::PARTITION_LEVEL_TWO == part_level) {
              share::schema::ObSubPartition **subpart_array = part_array[i]->get_subpart_array();
              int64_t sub_part_num = part_array[i]->get_subpartition_num();
              if (OB_ISNULL(subpart_array)) {
                ret = OB_INVALID_ARGUMENT;
              } else {
                for (int64_t j = 0; j < sub_part_num && OB_SUCC(ret); j++) {
                  if (OB_ISNULL(subpart_array[j])) {
                    ret = OB_INVALID_ARGUMENT;
                  } else {
                    if (OB_FAIL(generate_create_tablet_arg_(
                                schemas,
                                *data_table_schema,
                                pairs,
                                i,
                                j,
                                is_create_bind_hidden_tablets,
                                data_format_version,
                                need_create_empty_majors,
                                schema_guard))) {
                    }
                  }
                }
              }
            } else {
              ret = OB_INVALID_ARGUMENT;
            }
          }
        }
      }
    }
    if (OB_SUCC(ret) && !is_sys_table(table_schema.get_table_id())) {
      int64_t start_time = ObTimeUtility::current_time();
      int64_t schema_version = table_schema.get_schema_version();
      if (OB_ISNULL(trans_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(write_tablet_mapping_history(
                         *trans_, schema_version, pairs))) {
      }
      int64_t end_time = ObTimeUtility::current_time();
      LOG_INFO("finish create_tablet_to_table_history", KR(ret),
               K(table_schema.get_table_id()), "cost_ts", end_time - start_time);
    }
  }
  return ret;
}

int ObTableCreator::generate_create_tablet_arg_(
                    const common::ObIArray<const share::schema::ObTableSchema*> &schemas,
                    const ObTableSchema &data_table_schema,
                    common::ObIArray<share::ObTabletTablePair> &pairs,
                    const int64_t part_idx,
                    const int64_t subpart_idx,
                    const bool is_create_bind_hidden_tablets,
                    const uint64_t data_format_version,
                    const common::ObIArray<bool> &need_create_empty_majors,
                    ObSchemaGetterGuard *schema_guard)
{
  int ret = OB_SUCCESS;
  ObTabletID data_tablet_id;
  ObTabletCreatorArg create_tablet_arg;
  common::ObArray<ObTabletID> tablet_id_array;
  common::ObArray<share::ObForkTabletInfo> fork_tablet_infos;
  common::ObArray<int64_t> no_create_commit_versions;
  ObTabletID tablet_id;
  share::schema::ObBasePartition *data_part = NULL;
  share::schema::ObBasePartition *part = NULL;
  if (share::schema::PARTITION_LEVEL_ZERO == data_table_schema.get_part_level()) {
    data_tablet_id = data_table_schema.get_tablet_id();
  } else if (OB_FAIL(data_table_schema.get_part_by_idx(part_idx, subpart_idx, data_part))) {
  } else if (OB_ISNULL(data_part)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    data_tablet_id = data_part->get_tablet_id();
  }
  for (int r = 0; r < schemas.count() && OB_SUCC(ret); r++) {
    const share::schema::ObTableSchema *table_schema_ptr = schemas.at(r);
    uint64_t table_id = OB_INVALID_ID;
    if (OB_ISNULL(table_schema_ptr)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (FALSE_IT(table_id = table_schema_ptr->get_table_id())) {
    } else if (share::schema::PARTITION_LEVEL_ZERO == table_schema_ptr->get_part_level()) {
      tablet_id = table_schema_ptr->get_tablet_id();
    } else if (OB_FAIL(table_schema_ptr->get_part_by_idx(part_idx, subpart_idx, part))) {
    } else if (OB_ISNULL(data_part) || OB_ISNULL(part)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_UNLIKELY(!data_part->same_base_partition(*part))) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      tablet_id = part->get_tablet_id();
    }
    share::ObTabletTablePair pair;
    share::ObTabletTablePair tablet_info(tablet_id, table_schema_ptr->get_table_id());
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(tablet_id_array.push_back(tablet_id))) {
    } else if (is_sys_table(table_schema_ptr->get_table_id())) {
    } else if (OB_FAIL(tablet_infos_.push_back(tablet_info))) {
    } else if (OB_FAIL(pair.init(tablet_id, table_id))) {
    } else if (OB_FAIL(pairs.push_back(pair))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (fork_table_info_builder_.has_fork_table()) {
    if (OB_ISNULL(schema_guard)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      if (OB_FAIL(fork_table_info_builder_.build_fork_tablet_infos(
              schemas, part_idx, subpart_idx, *schema_guard, fork_tablet_infos))) {
      }
    }
  }
  if (OB_SUCC(ret) && fork_tablet_infos.count() > 0) {
    LOG_INFO("generate fork tablet infos finished", "fork_tablet_cnt", fork_tablet_infos.count());
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(create_tablet_arg.init(
                        tablet_id_array,
                        data_tablet_id,
                        schemas,
                        is_create_bind_hidden_tablets,
                        data_format_version,
                        need_create_empty_majors,
                        no_create_commit_versions,
                        fork_tablet_infos))) {
    } else if (OB_FAIL(tablet_creator_.add_create_tablet_arg(create_tablet_arg))) {
    }
  }

  return ret;
}

} // rootserver
} // oceanbase
