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
#include "storage/tablelock/ob_table_lock_owner_id.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "rust/config.h"
#include "ob_index_builder.h"
#include "rootserver/ddl_task/ob_ddl_task_util.h"

#include "sql/resolver/ddl/ob_index_builder_util.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"
#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "ob_local_management_service.h"
#include "storage/ddl/ob_ddl_lock.h"
#include "rootserver/ddl_task/ob_sys_ddl_util.h" // for ObSysDDLSchedulerUtil
#include "rootserver/ob_create_index_on_empty_table_helper.h"

namespace oceanbase
{
using namespace common;
using namespace common::sqlclient;
using namespace obcall;
using namespace share;
using namespace share::schema;
using namespace sql;
using namespace wal;
namespace rootserver
{

ObIndexBuilder::ObIndexBuilder(ObDDLService &ddl_service)
  : ddl_service_(ddl_service)
{
}

ObIndexBuilder::~ObIndexBuilder()
{
}

int ObIndexBuilder::create_index(
    const ObCreateIndexArg &arg,
    obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  LOG_INFO("start create index", K(arg));
  if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(do_create_index(arg, res))) {
  }
  if (OB_ERR_TABLE_EXIST == ret) {
    if (true == arg.if_not_exist_) {
      ret = OB_SUCCESS;
      LOG_USER_WARN(OB_ERR_KEY_NAME_DUPLICATE, arg.index_name_.length(), arg.index_name_.ptr());
    } else {
      ret = OB_ERR_KEY_NAME_DUPLICATE;
      LOG_USER_ERROR(OB_ERR_KEY_NAME_DUPLICATE, arg.index_name_.length(), arg.index_name_.ptr());
    }
  }
  LOG_INFO("finish create index", K(arg), K(ret));
  return ret;
}

int ObIndexBuilder::drop_index_on_failed(const ObDropIndexArg &arg, obcall::ObDropIndexRes &res)
{
  int ret = OB_SUCCESS;
  
  const bool is_index = false;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  const ObTableSchema *data_table_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  bool is_db_in_recyclebin = false;
  const bool retire_in_catalog = data_plane::local_transaction_engine_selected()
      && arg.is_inner_ && !arg.is_hidden_
      && (arg.is_parent_task_dropping_fts_index_ || arg.is_parent_task_dropping_multivalue_index_);
  if (OB_FALSE_IT(schema_guard.set_session_id(arg.session_id_))) {
  } else if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_service_.get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_,
             arg.table_name_, is_index, data_table_schema, arg.is_hidden_))) {
  } else if (NULL == data_table_schema) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (arg.is_in_recyclebin_) {
    // internal delete index
  } else if (data_table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(data_table_schema->get_database_id(), is_db_in_recyclebin))) {
  } else if (is_db_in_recyclebin) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (!arg.is_add_to_scheduler_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (arg.index_ids_.count() <= 0) {
    res.task_id_ = -1; // no need to drop
    LOG_INFO("target indexes to be drop is empty", K(ret));
  } else {
    ObDDLOperator ddl_operator(ddl_service_.get_schema_service(), ddl_service_.get_sql_proxy());
    ObDDLSQLTransaction trans(&ddl_service_.get_schema_service());
    int64_t refreshed_schema_version = 0;
    ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
    ObDDLTaskRecord task_record;

    bool has_index_task = false;
    typedef common::ObSEArray<share::schema::ObTableSchema, 4> TableSchemaArray;
    SMART_VAR(TableSchemaArray, new_index_schemas) {
      for (int64_t i = 0; OB_SUCC(ret) && i < arg.index_ids_.count(); ++i) {
        bool is_index_exist = false;
        const int64_t index_id = arg.index_ids_.at(i);
        const share::schema::ObTableSchema *index_table_schema= nullptr;
        if (OB_FAIL(schema_guard.check_table_exist(index_id, is_index_exist))) {
        } else if (!is_index_exist) { // skip
          LOG_INFO("vec index schema is nullptr", K(ret), K(index_id));
        } else if (OB_FAIL(schema_guard.get_table_schema( index_id, index_table_schema))) {
        } else if (OB_ISNULL(index_table_schema)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (new_index_schemas.count() <= 0) {
        res.task_id_ = -1; // no need to drop
        LOG_INFO("target indexes to be drop is empty", K(ret));
      } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
      } else if (OB_FAIL(trans.start(&ddl_service_.get_sql_proxy(), refreshed_schema_version))) {
      } else if (retire_in_catalog) {
        const uint64_t data_table_id = data_table_schema->get_table_id();
        ObArray<ObDDLTaskRecord> records;
        bool found_parent = false;
        bool has_child = false;
        if (OB_FAIL(ObDDLTaskRecordOperator::get_ddl_task_record_by_table_id(
            data_table_id, ddl_service_.get_sql_proxy(), allocator, records))) {
        }
        for (int64_t i = 0; OB_SUCC(ret) && i < records.count(); ++i) {
          const auto &record = records.at(i);
          if (record.task_id_ == arg.task_id_) {
            const auto parent_type = arg.is_parent_task_dropping_multivalue_index_
                ? DDL_CREATE_MULTIVALUE_INDEX : DDL_CREATE_FTS_INDEX;
            found_parent = record.ddl_type_ == parent_type && record.task_status_ == ObDDLTaskStatus::FAIL;
          } else if (record.parent_task_id_ == arg.task_id_) {
            has_child = true;
          }
        }
        int64_t status = 0;
        int64_t execution_id = 0;
        int64_t ret_code = 0;
        int64_t snapshot_version = 0;
        SMART_VAR(ObTableSchema, new_data_schema) {
          if (OB_FAIL(ret)) {
          } else if (!found_parent || arg.task_id_ <= 0) {
            ret = OB_STATE_NOT_MATCH;
          } else if (has_child) {
            ret = OB_EAGAIN;
          } else if (OB_FAIL(ObDDLTaskRecordOperator::select_for_update(
              trans, arg.task_id_, status, execution_id, ret_code, snapshot_version))) {
          } else if (status != ObDDLTaskStatus::FAIL) {
            ret = OB_STATE_NOT_MATCH;
          } else if (OB_FAIL(new_data_schema.assign(*data_table_schema))) {
          } else if (OB_FAIL(ddl_service_.retire_document_index_tables(
              new_index_schemas, new_data_schema, schema_guard, ddl_operator, trans))) {
          } else {
            res.task_id_ = -1;
          }
        }
      } else {
        bool has_exist = false;
        const ObTableSchema &new_index_schema = new_index_schemas.at(new_index_schemas.count() - 1);
        if (OB_FAIL(submit_drop_index_task(trans, *data_table_schema, new_index_schemas, arg, nullptr/*inc_data_tablet_ids*/,
                                           nullptr/*del_data_tablet_ids*/, allocator, has_exist, task_record))) {
        } else if (has_exist) {
          res.task_id_ = task_record.task_id_;
        } else {
        
          
          res.schema_version_ = new_index_schema.get_schema_version();
          res.task_id_ = task_record.task_id_;
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(arg.task_id_, new_index_schemas.at(0), res.task_id_, res.task_id_,
            ObDDLUpdateParentTaskIDType::UPDATE_DROP_INDEX_TASK_ID, allocator, trans))) {
        }
      }
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR_RET(temp_ret, "trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      int tmp_ret = OB_SUCCESS;
      if (OB_FAIL(ddl_service_.publish_schema())) {
      } else if (!retire_in_catalog && OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
      }
    }
  }
  LOG_INFO("finish drop index on failed", K(ret), K(arg));
  return ret;
}

ObIndexBuilder::DropIndexMode ObIndexBuilder::choose_drop_index_mode(
    const ObTableSchema &table, const ObTableSchema &index, const ObDropIndexArg &arg)
{
  const DropIndexMode fallback = arg.is_add_to_scheduler_ ? DropIndexMode::SCHEDULED
                                                          : DropIndexMode::DIRECT_TABLE_DROP;
  if (!data_plane::local_transaction_engine_selected() || arg.is_inner_ || arg.only_set_status_
      || arg.task_id_ != 0 || !table.is_user_table() || table.is_offline_ddl_table()
      || !index.can_read_index()) {
    return fallback;
  } else if (is_multivalue_index_aux(index.get_index_type())) {
    return DropIndexMode::CATALOG_DOCUMENT_INDEX;
  } else if (is_ordinary_local_storage_index(index.get_index_type())
             || index.is_global_normal_index_table() || index.is_global_unique_index_table()) {
    return DropIndexMode::CATALOG_INDEX;
  } else {
    // Full-text DROP and RENAME coordinate through the FTS scheduler task.
    return fallback;
  }
}

int ObIndexBuilder::prepare_index_retirement(const ObDropIndexArg &arg,
    const ObTableSchema &table, ObTableSchema &index,
    ObSchemaGetterGuard &schema_guard, ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  bool has_conflict_ddl = false;
  bool supports_foreign_key = false;
  ObDDLOperator ddl_operator(ddl_service_.get_schema_service(), ddl_service_.get_sql_proxy());
  ObSEArray<ObTableSchema, 1> renamed;
  if (choose_drop_index_mode(table, index, arg) != DropIndexMode::CATALOG_INDEX) {
    ret = OB_EAGAIN;
  } else if (OB_FAIL(ObDDLTaskRecordOperator::check_has_long_running_ddl(
      trans, table.get_table_id(), ObCheckExistedDDLMode::DOUBLE_TABLE_RUNNING_DDL, has_conflict_ddl))) {
  } else if (OB_FAIL(ddl_service_.check_index_on_foreign_key(&index, table.get_foreign_key_infos(), supports_foreign_key))) {
  } else if (has_conflict_ddl || supports_foreign_key) {
    ret = OB_EAGAIN;
  } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index_in_trans(table, index, trans))) {
  } else if (OB_FAIL(ddl_service_.rename_dropping_index_name(
      index, false, arg, schema_guard, ddl_operator, trans, renamed))) {
  } else if (renamed.count() != 1 || renamed.at(0).get_table_id() != index.get_table_id()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(index.assign(renamed.at(0)))) {
  } else if (OB_FAIL(ddl_operator.update_index_status(
      table.get_table_id(), index.get_table_id(), INDEX_STATUS_UNUSABLE,
      index.get_in_offline_ddl_white_list(), trans, nullptr))) {
  } else {
    index.set_index_status(INDEX_STATUS_UNUSABLE);
  }
  return ret;
}

int ObIndexBuilder::drop_index(const ObDropIndexArg &const_arg, obcall::ObDropIndexRes &res)
{
  int ret = OB_SUCCESS;
  
  const bool is_index = false;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  const ObTableSchema *table_schema = NULL;
  ObSchemaGetterGuard schema_guard;
  bool is_db_in_recyclebin = false;
  bool ignore_for_domain_index = false;
  ObDropIndexArg arg;
  if (OB_FAIL(arg.assign(const_arg))) {
  } else if (OB_FALSE_IT(schema_guard.set_session_id(arg.session_id_))) {
  } else if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_service_.get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_, arg.table_name_,
                         is_index, table_schema, arg.is_hidden_))) {
  } else if (NULL == table_schema) {
    ret = OB_TABLE_NOT_EXIST;
    if (!(ignore_for_domain_index = ignore_error_code_for_domain_index(ret, arg))) {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
    }
  } else if (arg.is_in_recyclebin_) {
    // internal delete index
  } else if (table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(schema_guard.check_database_in_recyclebin(table_schema->get_database_id(), is_db_in_recyclebin))) {
  } else if (is_db_in_recyclebin) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (OB_FAIL(ddl_service_.check_fk_related_table_ddl(*table_schema, ObDDLType::DDL_DROP_INDEX))) {
  }
  // get vector rebuild drop index table id
  if (OB_SUCC(ret) && arg.is_add_to_scheduler_ && (arg.is_vec_inner_drop_ || arg.is_drop_in_rebuild_task_)) {
    if (arg.is_drop_in_rebuild_task_) {
      const ObTableSchema *new_index_schema = nullptr;
      if (OB_FAIL(schema_guard.get_table_schema(arg.table_id_, new_index_schema))) {
        LOG_WARN("fail to check new index schema existence", K(ret), K(arg.table_id_));
      } else if (OB_ISNULL(new_index_schema)) {
        ret = OB_TABLE_NOT_EXIST;
        ignore_for_domain_index = true;
        LOG_INFO("new index schema not exist, already cleaned up by child task, skip drop",
            K(arg.table_id_), K(arg.index_table_id_));
      } else if (OB_FAIL(ObVectorIndexUtil::get_rebuild_drop_index_id_and_name(schema_guard, arg))) {
      }
    } else if (OB_FAIL(ObVectorIndexUtil::get_rebuild_drop_index_id_and_name(schema_guard, arg))) {
    }
  }
  if (OB_SUCC(ret)) {
    ObString index_table_name;
    const uint64_t data_table_id = table_schema->get_table_id();
    const ObTableSchema *index_table_schema = NULL;
    if (OB_INVALID_ID != arg.index_table_id_) {
      if (OB_FAIL(schema_guard.get_table_schema( arg.index_table_id_, index_table_schema))) {
      } else if (OB_ISNULL(index_table_schema)) {
        ignore_for_domain_index = ignore_error_code_for_domain_index(OB_TABLE_NOT_EXIST, arg);
      }
    } else {
      if (OB_FAIL(ObTableSchema::build_index_table_name(
          allocator, data_table_id, arg.index_name_, index_table_name))) {
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(schema_guard.get_table_schema(
            table_schema->get_database_id(),
            index_table_name,
            true,/*is_index*/
            index_table_schema))) {
        }
      }
    }
    bool have_index = false;
    const DropIndexMode drop_mode = index_table_schema == nullptr ? DropIndexMode::DIRECT_TABLE_DROP
        : choose_drop_index_mode(*table_schema, *index_table_schema, arg);
    const common::ObIArray<ObForeignKeyInfo> &foreign_key_infos = table_schema->get_foreign_key_infos();
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(index_table_schema)) {
      ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
      if (!ignore_for_domain_index) {
        LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, arg.index_name_.length(), arg.index_name_.ptr());
      }
    } else if (!arg.is_inner_ && ObIndexType::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == index_table_schema->get_index_type()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping index with a name reserved by the heap table is");
    } else if (OB_FAIL(ddl_service_.check_index_on_foreign_key(index_table_schema,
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
    } else if (!arg.is_inner_ && index_table_schema->is_unavailable_index()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping a building index is");
    } else if (drop_mode == DropIndexMode::CATALOG_DOCUMENT_INDEX) {
      ObDDLSQLTransaction trans(&ddl_service_.get_schema_service());
      ObDDLOperator ddl_operator(ddl_service_.get_schema_service(), ddl_service_.get_sql_proxy());
      int64_t schema_version = 0;
      SMART_VAR(ObTableSchema, new_data_schema) {
        if (OB_FAIL(new_data_schema.assign(*table_schema))) {
        } else if (OB_FAIL(schema_guard.get_schema_version(schema_version))) {
        } else if (OB_FAIL(trans.start(&ddl_service_.get_sql_proxy(), schema_version))) {
        } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index_in_trans(
            *table_schema, *index_table_schema, trans))) {
        } else if (OB_FAIL(ddl_service_.retire_document_index(
            *index_table_schema, new_data_schema, schema_guard, ddl_operator, trans,
            arg.ddl_stmt_str_.empty() ? nullptr : &arg.ddl_stmt_str_))) {
        }
      }
      if (trans.is_started()) {
        const int end_ret = trans.end(OB_SUCC(ret));
        ret = OB_SUCC(ret) ? end_ret : ret;
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ddl_service_.publish_schema())) {
      } else {
        res.index_table_id_ = index_table_schema->get_table_id();
        res.task_id_ = 0;
      }
    } else if (drop_mode == DropIndexMode::SCHEDULED) {
      ObDDLOperator ddl_operator(ddl_service_.get_schema_service(), ddl_service_.get_sql_proxy());
      ObDDLSQLTransaction trans(&ddl_service_.get_schema_service());
      int64_t refreshed_schema_version = 0;
      ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
      ObDDLTaskRecord task_record;
      bool has_other_domain_index = false;
      const bool is_vec_spiv_index = index_table_schema->is_vec_spiv_index_aux();
      const bool is_vec_or_fts_or_multivalue_index = index_table_schema->is_fts_or_multivalue_index() || index_table_schema->is_vec_index();
      const bool is_inner_and_fts_index = arg.is_inner_ && !arg.is_parent_task_dropping_fts_index_ && index_table_schema->is_fts_index();
      const bool need_check_fts_index_conflict = !arg.is_inner_ && (index_table_schema->is_fts_or_multivalue_index() || is_vec_spiv_index);
      const bool is_inner_and_multivalue_index = arg.is_inner_ && index_table_schema->is_multivalue_index();
      const bool is_inner_and_vec_index = arg.is_inner_ && !arg.is_vec_inner_drop_ && index_table_schema->is_vec_index();
      const bool need_check_vec_index_conflict = !arg.is_inner_ && index_table_schema->is_vec_index();
      const bool is_inner_and_fts_or_mulvalue_or_vector_index = is_inner_and_fts_index || is_inner_and_multivalue_index || is_inner_and_vec_index;
      bool has_index_task = false;
      typedef common::ObSEArray<share::schema::ObTableSchema, 4> TableSchemaArray;
      SMART_VAR(TableSchemaArray, new_index_schemas) {
        if (need_check_fts_index_conflict && OB_FAIL(ddl_service_.check_fts_index_conflict( table_schema->get_table_id()))) {
          if (OB_EAGAIN != ret) {
          }
        } else if (need_check_vec_index_conflict && OB_FAIL(ddl_service_.check_vec_index_conflict( table_schema->get_table_id()))) {
          if (OB_EAGAIN != ret) {
          }
        } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
        } else if ((index_table_schema->is_doc_id_rowkey() ||
                    index_table_schema->is_rowkey_doc_id())
            && OB_FAIL(check_has_none_shared_index_tables_for_fts_or_multivalue_index_(index_table_schema->get_data_table_id(), schema_guard,
                has_other_domain_index))) {
        } else if ((index_table_schema->is_vec_rowkey_vid_type() ||
                   index_table_schema->is_vec_vid_rowkey_type())
            && OB_FAIL(check_has_none_shared_index_tables_for_vector_index_(index_table_schema->get_data_table_id(), schema_guard,
                has_other_domain_index))) {
        } else if (has_other_domain_index) {
          LOG_INFO("there are some other none share index table, and don't need to drop share index table",
              K(index_table_schema->get_index_type()), KPC(index_table_schema));
        } else if (OB_FAIL(trans.start(&ddl_service_.get_sql_proxy(), refreshed_schema_version))) {
        } else if (!arg.is_inner_ && !index_table_schema->can_read_index() &&
                   OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(trans, *index_table_schema, data_table_id, has_index_task))) {
        } else if (has_index_task) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "dropping a building or dropping index is");
        } else if (index_table_schema->is_doc_id_rowkey() || index_table_schema->is_rowkey_doc_id()) {
          if (OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(trans, *index_table_schema, data_table_id,
              has_other_domain_index))) {
          } else if (has_other_domain_index) {
            ret = OB_EAGAIN;
          }
        } else if (index_table_schema->is_vec_rowkey_vid_type() || index_table_schema->is_vec_vid_rowkey_type()) {
          if (OB_FAIL(ObDDLTaskRecordOperator::check_has_index_task(trans, *index_table_schema, data_table_id,
              has_other_domain_index))) {
          } else if (has_other_domain_index) {
            ret = OB_EAGAIN;
          }
        }

        uint64_t fts_aux_index_schema_count = 4; // default value
        uint64_t multivalue_aux_index_schema_count = 3;  // default value
        uint64_t spiv_aux_index_schema_count = 3;  // default value
        uint64_t hnsw_aux_index_schema_count = 5;  // default value
        uint64_t hybrid_hnsw_aux_index_schema_count = 6;  // default value
        uint64_t docid_col_id = OB_INVALID_ID;
        if (OB_FAIL(ret)) {
        } else if (!arg.is_inner_ && (index_table_schema->is_fts_index_aux()
                                      || index_table_schema->is_multivalue_index()
                                      || index_table_schema->is_vec_spiv_index_aux())
                   && OB_FAIL(index_table_schema->get_docid_col_id(docid_col_id))) {
          if (OB_ERR_INDEX_KEY_NOT_FOUND == ret) {
            ret = OB_SUCCESS;
            fts_aux_index_schema_count = 2;
            multivalue_aux_index_schema_count = 1;
            spiv_aux_index_schema_count = 1;
          } else {
          }
        } else if (index_table_schema->is_vec_delta_buffer_type() && OB_FAIL(index_table_schema->get_vec_index_vid_col_id(docid_col_id, false))) {
          if (OB_ERR_INDEX_KEY_NOT_FOUND == ret) {
            ret = OB_SUCCESS;
            hnsw_aux_index_schema_count = 3;
          } else {
          }
        } else if (index_table_schema->is_hybrid_vec_index_log_type() && OB_FAIL(index_table_schema->get_vec_index_vid_col_id(docid_col_id, false))) {
          if (OB_ERR_INDEX_KEY_NOT_FOUND == ret) {
            ret = OB_SUCCESS;
            hybrid_hnsw_aux_index_schema_count = 4;
          } else {
          }
        }

        if (OB_FAIL(ret) || has_other_domain_index) {
        } else if (OB_FAIL(ddl_service_.rename_dropping_index_name(
                                                      *index_table_schema,
                                                      is_inner_and_fts_or_mulvalue_or_vector_index,
                                                      arg,
                                                      schema_guard,
                                                      ddl_operator,
                                                      trans,
                                                      new_index_schemas))) {
        } else if (is_inner_and_fts_or_mulvalue_or_vector_index && 0 == new_index_schemas.count()) {
          if (OB_FAIL(new_index_schemas.push_back(*index_table_schema))) {
          }
        } else if (OB_UNLIKELY(!is_vec_or_fts_or_multivalue_index && new_index_schemas.count() != 1)
                || OB_UNLIKELY(is_inner_and_fts_or_mulvalue_or_vector_index && new_index_schemas.count() != 1)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_hybrid_vec_index_log_type() && new_index_schemas.count() != hybrid_hnsw_aux_index_schema_count) // four or six index assistant table of hybrid vec index
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_vec_ivfflat_centroid_index() && new_index_schemas.count() != 3)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_vec_delta_buffer_type() && new_index_schemas.count() != hnsw_aux_index_schema_count)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_vec_ivfsq8_centroid_index() && new_index_schemas.count() != 4)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_vec_ivfpq_centroid_index() && new_index_schemas.count() != 4)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_fts_index_aux() && new_index_schemas.count() != fts_aux_index_schema_count)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_multivalue_index_aux() && new_index_schemas.count() != multivalue_aux_index_schema_count)
                || OB_UNLIKELY(!arg.is_inner_ && index_table_schema->is_vec_spiv_index_aux() && new_index_schemas.count() != spiv_aux_index_schema_count)) {
          ret = OB_ERR_UNEXPECTED;
        }
        if (OB_SUCC(ret) && !has_other_domain_index) {
          bool has_exist = false;
          const ObTableSchema *data_table_schema = table_schema;
          const ObTableSchema &new_index_schema = new_index_schemas.at(new_index_schemas.count() - 1);
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(submit_drop_index_task(trans, *data_table_schema, new_index_schemas, arg, nullptr/*inc_data_tablet_ids*/,
                                             nullptr/*del_data_tablet_ids*/, allocator, has_exist, task_record))) {
          } else if (has_exist) {
            res.task_id_ = task_record.task_id_;
          } else {
            
            res.index_table_id_ = new_index_schema.get_table_id();
            res.schema_version_ = new_index_schema.get_schema_version();
            res.task_id_ = task_record.task_id_;
          }
          if (OB_FAIL(ret)) {
          } else if (index_table_schema->is_vec_index() &&
                     arg.is_vec_inner_drop_ &&
                     OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(arg.task_id_, *index_table_schema, res.task_id_, res.task_id_,
                        ObDDLUpdateParentTaskIDType::UPDATE_VEC_REBUILD_DROP_INDEX_TASK_ID, allocator, trans))) {
          } else if (index_table_schema->is_fts_index() &&
                     ObDDLType::DDL_DROP_INDEX == task_record.ddl_type_ &&
                     OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(arg.task_id_, *index_table_schema, 0/*target_table_id*/, res.task_id_,
                                ObDDLUpdateParentTaskIDType::UPDATE_DROP_INDEX_TASK_ID, allocator, trans))) {
          }
        }
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          LOG_ERROR_RET(temp_ret, "trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
        }
      }
      if (OB_SUCC(ret) && !has_other_domain_index) {
        int tmp_ret = OB_SUCCESS;
        if (OB_FAIL(ddl_service_.publish_schema())) {
        } else if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
        }
      }
    } else {
      //construct an arg for drop table
      ObTableItem table_item;
      table_item.database_name_ = arg.database_name_;
      table_item.table_name_ = index_table_schema->get_table_name();
      table_item.is_hidden_ = index_table_schema->is_user_hidden_table();
      const bool retire_in_catalog = drop_mode == DropIndexMode::CATALOG_INDEX;
      table_item.table_id_ = retire_in_catalog ? index_table_schema->get_table_id() : arg.index_table_id_;
      obcall::ObDDLRes ddl_res;
      obcall::ObDropTableArg drop_table_arg;
      
      
      drop_table_arg.if_exist_ = false;
      drop_table_arg.table_type_ = USER_INDEX;
      drop_table_arg.ddl_stmt_str_ = arg.ddl_stmt_str_;
      drop_table_arg.force_drop_ = arg.is_in_recyclebin_;
      drop_table_arg.task_id_ = arg.task_id_;
      if (OB_FAIL(drop_table_arg.tables_.push_back(table_item))) {
      } else if (OB_FAIL(retire_in_catalog ? ddl_service_.retire_index(drop_table_arg, arg, ddl_res)
                                          : ddl_service_.drop_table(drop_table_arg, ddl_res))) {
        if (OB_TABLE_NOT_EXIST == ret) {
          ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
          LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, arg.index_name_.length(), arg.index_name_.ptr());
        } else {
        }
      } else if (retire_in_catalog) {
        res.index_table_id_ = index_table_schema->get_table_id();
        res.task_id_ = 0;
      }
    }
  }
  if (OB_FAIL(ret) && ignore_for_domain_index) {
    // ignore error code and return success for fts index, while data table or index table isn't exist.
    res.task_id_ = -1; // just skip following steps.
    ret = OB_SUCCESS;
  }
  LOG_INFO("finish drop index", K(const_arg), K(arg), K(ret));
  return ret;
}

int ObIndexBuilder::do_create_global_index(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const obcall::ObCreateIndexArg &arg,
    const share::schema::ObTableSchema &table_schema,
    obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  const uint64_t data_format_version = DATA_CURRENT_VERSION;
  ObArray<ObColumnSchemaV2 *> gen_columns;
  const bool global_index_without_column_info = false;
  ObDDLTaskRecord task_record;
  ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
  HEAP_VARS_2((ObTableSchema, new_table_schema),
              (obcall::ObCreateIndexArg, new_arg)) {
    ObTableSchema &index_schema = new_arg.index_schema_;
    ObDDLSQLTransaction trans(&ddl_service_.get_schema_service());
    int64_t refreshed_schema_version = 0;
    
    bool create_index_on_empty_table_opt = false;
    const ObString &database_name = arg.database_name_;
    const ObSysVariableSchema *sys_var_schema = nullptr;
    if (database_name.empty()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(trans.start(&ddl_service_.get_sql_proxy(), refreshed_schema_version))) {
    } else if (OB_FAIL(new_table_schema.assign(table_schema))) {
    } else if (!new_table_schema.is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(new_arg.assign(arg))) {
    } else if (!new_arg.is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_sys_variable_schema( sys_var_schema))) {
    } else if (OB_ISNULL(sys_var_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObCreateIndexOnEmptyTableHelper::check_create_index_on_empty_table_opt(ddl_service_,
                                                                                              trans,
                                                                                              *sys_var_schema,
                                                                                              database_name,
                                                                                              table_schema,
                                                                                              new_arg.index_type_,
                                                                                              new_arg.data_version_,
                                                                                              new_arg.sql_mode_,
                                                                                              create_index_on_empty_table_opt))) {
    } else if (create_index_on_empty_table_opt && FALSE_IT(new_arg.index_option_.index_status_ = INDEX_STATUS_AVAILABLE)) {
    } else if (OB_FAIL(ObIndexBuilderUtil::adjust_expr_index_args(
            new_arg, new_table_schema, allocator, gen_columns))) {
    } else if (OB_FAIL(generate_schema(
        new_arg, new_table_schema, global_index_without_column_info,
        true/*generate_id*/, index_schema))) {
    } else {
      if (gen_columns.empty()) {
        if (OB_FAIL(ddl_service_.create_global_index(
                trans, new_arg, new_table_schema, data_format_version, create_index_on_empty_table_opt, index_schema))) {
        }
      } else {
        if (OB_FAIL(ddl_service_.create_global_inner_expr_index(
              trans, table_schema, data_format_version, new_arg, create_index_on_empty_table_opt, new_table_schema, gen_columns, index_schema))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (create_index_on_empty_table_opt) {
        if OB_FAIL(ObTabletBindingHelper::build_single_table_write_defensive(new_table_schema,
                                                                             index_schema.get_schema_version(),
                                                                             trans)) {
        } else {
          res.index_table_id_ = index_schema.get_table_id();
          res.schema_version_ = index_schema.get_schema_version();
          res.task_id_ = 0;
        }
      } else if (OB_FAIL(submit_build_index_task(trans,
                                                 new_arg,
                                                 &new_table_schema,
                                                 nullptr/*inc_data_tablet_ids*/,
                                                 nullptr/*del_data_tablet_ids*/,
                                                 &index_schema,
                                                 arg.parallelism_,
                                                 data_format_version,
                                                 allocator,
                                                 task_record))) {
      }
    }
    if (OB_SUCC(ret)) {
      res.index_table_id_ = index_schema.get_table_id();
      res.schema_version_ = index_schema.get_schema_version();
      res.task_id_ = task_record.task_id_;
    }
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      int tmp_ret = OB_SUCCESS;
      if (OB_FAIL(ddl_service_.publish_schema())) {
      } else if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
      }
    }
  }
  return ret;
}

int ObIndexBuilder::submit_build_index_task(
    ObMySQLTransaction &trans,
    const obcall::ObCreateIndexArg &create_index_arg,
    const ObTableSchema *data_schema,
    const ObIArray<ObTabletID> *inc_data_tablet_ids,
    const ObIArray<ObTabletID> *del_data_tablet_ids,
    const ObTableSchema *index_schema,
    const int64_t parallelism,
    const uint64_t data_format_version,
    common::ObIAllocator &allocator,
    ObDDLTaskRecord &task_record,
    const int64_t new_fetched_snapshot)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == data_schema || nullptr == index_schema || data_format_version <= 0)) {
    return OB_INVALID_ARGUMENT;
  }
  transaction::tablelock::ObTableLockOwnerID owner_id;
  ObCreateDDLTaskParam param(get_create_index_type(data_format_version, *index_schema),
                             data_schema,
                             index_schema,
                             0/*object_id*/,
                             index_schema->get_schema_version(),
                             parallelism,
                             &allocator,
                             &create_index_arg);
  param.data_format_version_ = data_format_version;
  param.new_snapshot_version_ = new_fetched_snapshot;
  const bool is_fts_or_multivalue = share::schema::is_fts_or_multivalue_index(create_index_arg.index_type_);
  const bool is_vec_rowkey_vid_aux = share::schema::is_vec_rowkey_vid_type(create_index_arg.index_type_);
  param.ddl_need_retry_at_executor_ = (is_fts_or_multivalue || is_vec_rowkey_vid_aux) && !create_index_arg.is_offline_rebuild_;
  const auto type = index_schema->get_index_type();
  const bool native_document_index = data_plane::local_transaction_engine_selected()
      && (create_index_arg.index_type_ == INDEX_TYPE_FTS_INDEX_LOCAL || is_multivalue_index_aux(create_index_arg.index_type_))
      && !create_index_arg.is_offline_rebuild_
      && (type == INDEX_TYPE_ROWKEY_DOC_ID_LOCAL || type == create_index_arg.index_type_);
  if (((index_schema->is_rowkey_doc_id() && !native_document_index) || index_schema->is_vec_rowkey_vid_type())
      && new_fetched_snapshot <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    bool is_create_fts_index = share::schema::is_fts_index(create_index_arg.index_type_);
    if (is_create_fts_index) {
      param.type_ = ObDDLType::DDL_CREATE_FTS_INDEX;
    } else if (is_multivalue_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_MULTIVALUE_INDEX;
    } else if (share::schema::is_vec_hnsw_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_VEC_INDEX;
    } else if (share::schema::is_vec_ivfflat_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_VEC_IVFFLAT_INDEX;
    } else if (share::schema::is_vec_ivfsq8_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_VEC_IVFSQ8_INDEX;
    } else if (share::schema::is_vec_ivfpq_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_VEC_IVFPQ_INDEX;
    } else if (share::schema::is_vec_spiv_index(create_index_arg.index_type_)) {
      param.type_ = ObDDLType::DDL_CREATE_VEC_SPIV_INDEX;
    }
    const bool native_index = data_plane::local_transaction_engine_selected()
        && is_index_support_empty_table_opt(type);
    const bool native_spatial_index = data_plane::local_transaction_engine_selected()
        && index_schema->is_spatial_index() && !create_index_arg.is_offline_rebuild_
        && (param.type_ == DDL_CREATE_INDEX || param.type_ == DDL_CREATE_PARTITIONED_LOCAL_INDEX);
    if (native_index) {
      const auto requested_type = create_index_arg.index_type_;
      const bool same_index = requested_type == type
          || (requested_type == INDEX_TYPE_NORMAL_GLOBAL && type == INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE)
          || (requested_type == INDEX_TYPE_UNIQUE_GLOBAL && type == INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE);
      const bool rebuild_after_partition_change =
          create_index_arg.index_action_type_ == ObIndexArg::REBUILD_INDEX
          && index_schema->is_global_index_table()
          && del_data_tablet_ids != nullptr && !del_data_tablet_ids->empty();
      const bool has_partition_changes =
          (inc_data_tablet_ids != nullptr && !inc_data_tablet_ids->empty())
          || (del_data_tablet_ids != nullptr && !del_data_tablet_ids->empty());
      if ((param.type_ != DDL_CREATE_INDEX && param.type_ != DDL_CREATE_PARTITIONED_LOCAL_INDEX)
          || !data_schema->is_user_table()
          || data_schema->is_offline_ddl_table()
          || !same_index
          || create_index_arg.is_offline_rebuild_
          || create_index_arg.is_rebuild_index_
          || (!rebuild_after_partition_change
              && (create_index_arg.index_action_type_ == ObIndexArg::REBUILD_INDEX || has_partition_changes))
          || new_fetched_snapshot != 0) {
        ret = OB_NOT_SUPPORTED;
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < create_index_arg.index_columns_.count(); ++i) {
        const auto &key = create_index_arg.index_columns_.at(i);
        if (key.order_type_ != ObOrderType::ASC) {
          ret = OB_NOT_SUPPORTED;
        }
      }
      // The DDL SQL computes generated columns, including index expressions
      // and prefixes. Validate the resolved index rowkeys consumed by storage.
      const auto &rowkey = index_schema->get_rowkey_info();
      for (int64_t i = 0; OB_SUCC(ret) && i < rowkey.get_size(); ++i) {
        const auto *column = rowkey.get_column(i);
        if (column == nullptr || column->order_ != ObOrderType::ASC
            || !data_plane::supports_local_transaction_key_type(column->type_)) {
          ret = OB_NOT_SUPPORTED;
        }
      }
      bool has_table_rewrite = false;
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObDDLTaskRecordOperator::check_has_long_running_ddl(trans, data_schema->get_table_id(),
          ObCheckExistedDDLMode::DOUBLE_TABLE_RUNNING_DDL, has_table_rewrite))) {
      } else if (has_table_rewrite) {
        ret = OB_EAGAIN;
        LOG_WARN("table has a rewrite task", K(ret), "table_id", data_schema->get_table_id());
      }
    }
    if (native_document_index && OB_SUCC(ret)) {
      bool has_table_rewrite = false;
      if (OB_FAIL(ObDDLTaskRecordOperator::check_has_long_running_ddl(trans, data_schema->get_table_id(),
          ObCheckExistedDDLMode::DOUBLE_TABLE_RUNNING_DDL, has_table_rewrite))) {
      } else if (has_table_rewrite) {
        ret = OB_EAGAIN;
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
    } else if (native_document_index || native_index || native_spatial_index) {
      // Check the object's transaction lock before handing off to the catalog task.
      if (!data_schema->is_user_hidden_table()
          && OB_FAIL(ObDDLLock::lock_for_add_drop_index_in_trans(*data_schema, *index_schema, trans))) {
      } else if (native_document_index || native_spatial_index) {
        ret = ObDDLTaskRecordOperator::stage_index_build_snapshot(
            trans, *data_schema, index_schema->get_schema_version(), task_record.task_id_);
      }
    } else if (OB_FAIL(owner_id.convert_from_value(transaction::tablelock::ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                   task_record.task_id_))) {
    } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index(
        *data_schema, inc_data_tablet_ids, del_data_tablet_ids, *index_schema, owner_id, trans))) {
    }
  }
  return ret;
}


// if index_schemas has delta_buffer_table, than index_ith = domain_index_ith, ohterwide, index_ith = 0;
// ivfflat: centroid_ith, cid_vector_ith, rowkey_cid_ith
// ivfsq8 : centroid_ith, cid_vector_ith, rowkey_cid_ith, sq_meta_ith
// ivfpq  : centroid_ith, rowkey_cid_ith, pq_centroid_ith, pq_code_ith
int ObIndexBuilder::recognize_vec_ivf_index_schemas(
    const common::ObIArray<share::schema::ObTableSchema> &index_schemas,
    const bool is_vec_inner_drop,
    int64_t &index_ith,
    int64_t &centroid_ith,
    int64_t &cid_vector_ith,
    int64_t &rowkey_cid_ith,
    int64_t &sq_meta_ith,
    int64_t &pq_centroid_ith,
    int64_t &pq_code_ith)
{
  int ret = OB_SUCCESS;
  index_ith = 0;
  centroid_ith = -1;
  cid_vector_ith = -1;
  rowkey_cid_ith = -1;
  sq_meta_ith = -1;
  pq_centroid_ith = -1;
  pq_code_ith = -1;

  const int64_t VEC_DOMAIN_INDEX_TABLE_COUNT = 1; // delta_buffer_table
  const int64_t VEC_IVFFLAT_INDEX_TABLE_COUNT = 3;
  const int64_t VEC_IVFSQ8_INDEX_TABLE_COUNT = 4;
  const int64_t VEC_IVFPQ_INDEX_TABLE_COUNT = 4;

  if (OB_UNLIKELY(!is_vec_inner_drop && VEC_DOMAIN_INDEX_TABLE_COUNT != index_schemas.count() &&
                  VEC_IVFFLAT_INDEX_TABLE_COUNT != index_schemas.count() &&
                  VEC_IVFSQ8_INDEX_TABLE_COUNT != index_schemas.count() &&
                  VEC_IVFPQ_INDEX_TABLE_COUNT != index_schemas.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_schemas.count(); ++i) {
      if (index_schemas.at(i).is_vec_ivfflat_centroid_index() ||
          index_schemas.at(i).is_vec_ivfsq8_centroid_index() ||
          index_schemas.at(i).is_vec_ivfpq_centroid_index()) {
        if (OB_UNLIKELY(-1 != centroid_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          centroid_ith = i;
          index_ith = centroid_ith; // if has domain index, index_ith = domain_index_ith
        }
      } else if (index_schemas.at(i).is_vec_ivfflat_cid_vector_index() ||
                 index_schemas.at(i).is_vec_ivfsq8_cid_vector_index()) {
        if (OB_UNLIKELY(-1 != cid_vector_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          cid_vector_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_ivfflat_rowkey_cid_index() ||
                 index_schemas.at(i).is_vec_ivfsq8_rowkey_cid_index() ||
                 index_schemas.at(i).is_vec_ivfpq_rowkey_cid_index()) {
        if (OB_UNLIKELY(-1 != rowkey_cid_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          rowkey_cid_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_ivfsq8_meta_index()) {
        if (OB_UNLIKELY(-1 != sq_meta_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          sq_meta_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_ivfpq_pq_centroid_index()) {
        if (OB_UNLIKELY(-1 != pq_centroid_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          pq_centroid_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_ivfpq_code_index()) {
        if (OB_UNLIKELY(-1 != pq_code_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          pq_code_ith = i;
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

// if index_schemas has delta_buffer_table, than index_ith = domain_index_ith, ohterwide, index_ith = 0;
int ObIndexBuilder::recognize_vec_hnsw_index_schemas(
      const common::ObIArray<share::schema::ObTableSchema> &index_schemas,
      const bool is_vec_inner_drop,
      int64_t &index_ith,
      int64_t &rowkey_vid_ith,
      int64_t &vid_rowkey_ith,
      int64_t &domain_index_ith,
      int64_t &index_id_ith,
      int64_t &snapshot_data_ith,
      int64_t &embedded_vec_ith)
{
  int ret = OB_SUCCESS;
  index_ith = 0;
  rowkey_vid_ith = -1;
  vid_rowkey_ith = -1;
  domain_index_ith = -1;
  index_id_ith = -1;
  snapshot_data_ith = -1;
  embedded_vec_ith = -1;
  const int64_t VEC_DOMAIN_INDEX_TABLE_COUNT = 1; // delta_buffer_table
  const int64_t VEC_INDEX_TABLE_COUNT = 5;
  const int64_t VEC_INDEX_TABLE_COUNT_OPT = 3;
  const int64_t HYBRID_VEC_INDEX_TABLE_COUNT = 6;
  const int64_t HYBRID_VEC_INDEX_TABLE_COUNT_OPT = 4;
  if (OB_UNLIKELY(!is_vec_inner_drop &&
                  VEC_DOMAIN_INDEX_TABLE_COUNT != index_schemas.count() &&
                  VEC_INDEX_TABLE_COUNT != index_schemas.count() &&
                  HYBRID_VEC_INDEX_TABLE_COUNT != index_schemas.count() &&
                  VEC_INDEX_TABLE_COUNT_OPT != index_schemas.count() &&
                  HYBRID_VEC_INDEX_TABLE_COUNT_OPT != index_schemas.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_schemas.count(); ++i) {
      if (index_schemas.at(i).is_vec_rowkey_vid_type()) {
        if (OB_UNLIKELY(-1 != rowkey_vid_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          rowkey_vid_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_vid_rowkey_type()) {
        if (OB_UNLIKELY(-1 != vid_rowkey_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          vid_rowkey_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_delta_buffer_type()) {
        if (OB_UNLIKELY(-1 != domain_index_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          domain_index_ith = i;
          index_ith = domain_index_ith; // if has domain index, index_ith = domain_index_ith
        }
      } else if (index_schemas.at(i).is_hybrid_vec_index_log_type()) {
        if (OB_UNLIKELY(-1 != domain_index_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          domain_index_ith = i;
          index_ith = domain_index_ith; // if has domain index, index_ith = domain_index_ith
        }
      } else if (index_schemas.at(i).is_vec_index_id_type()) {
        if (OB_UNLIKELY(-1 != index_id_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          index_id_ith = i;
        }
      } else if (index_schemas.at(i).is_vec_index_snapshot_data_type()) {
        if (OB_UNLIKELY(-1 != snapshot_data_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          snapshot_data_ith = i;
        }
      } else if (index_schemas.at(i).is_hybrid_vec_index_embedded_type()) {
        if (OB_UNLIKELY(-1 != embedded_vec_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          embedded_vec_ith = i;
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

int ObIndexBuilder::submit_rebuild_index_task(
    ObMySQLTransaction &trans,
    const obcall::ObRebuildIndexArg &rebuild_index_arg,
    const ObTableSchema *data_schema,
    const ObIArray<ObTabletID> *inc_data_tablet_ids,
    const ObIArray<ObTabletID> *del_data_tablet_ids,
    const ObTableSchema *index_schema,
    const int64_t parallelism,
    const uint64_t data_format_version,
    common::ObIAllocator &allocator,
    ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(index_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    transaction::tablelock::ObTableLockOwnerID owner_id;
    const int64_t old_index_table_id = OB_INVALID_ID;
    const int64_t new_index_table_id = OB_INVALID_ID;
    const bool is_global_vector_index = false;
    ObCreateDDLTaskParam param(ObDDLType::DDL_REBUILD_INDEX,
                              index_schema,
                              nullptr,
                              0/*object_id*/,
                              index_schema->get_schema_version(),
                              parallelism,
                              &allocator,
                              &rebuild_index_arg);
    param.data_format_version_ = data_format_version;
    if (OB_UNLIKELY(nullptr == data_schema || nullptr == index_schema || data_format_version <= 0)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
    } else if (OB_FAIL(owner_id.convert_from_value(transaction::tablelock::ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                  task_record.task_id_))) {
    } else if (OB_FAIL(ObDDLLock::lock_for_rebuild_index(*data_schema,
                                                        old_index_table_id,
                                                        new_index_table_id,
                                                        is_global_vector_index,
                                                        owner_id,
                                                        trans))) {
    }
  }
  return ret;
}

int ObIndexBuilder::recognize_fts_or_multivalue_index_schemas(
      const common::ObIArray<share::schema::ObTableSchema> &index_schemas,
      const bool is_parent_task_dropping_fts,
      const bool is_parent_task_dropping_multivalue,
      const bool is_parent_task_dropping_spiv,
      int64_t &index_ith,
      int64_t &aux_doc_word_ith,
      int64_t &aux_rowkey_doc_ith,
      int64_t &domain_index_ith,
      int64_t &aux_doc_rowkey_ith)
{
  int ret = OB_SUCCESS;
  index_ith = 0;
  aux_doc_word_ith = -1;
  aux_rowkey_doc_ith = -1;
  domain_index_ith = -1;
  aux_doc_rowkey_ith = -1;

  if (OB_UNLIKELY(!(is_parent_task_dropping_fts || is_parent_task_dropping_multivalue || is_parent_task_dropping_spiv) && index_schemas.count() < 1
                  && index_schemas.count() > 4)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_schemas.count(); ++i) {
      if (index_schemas.at(i).is_rowkey_doc_id()) {
        if (OB_UNLIKELY(-1 != aux_rowkey_doc_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          aux_rowkey_doc_ith = i;
        }
      } else if (index_schemas.at(i).is_doc_id_rowkey()) {
        if (OB_UNLIKELY(-1 != aux_doc_rowkey_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          aux_doc_rowkey_ith = i;
        }
      } else if (index_schemas.at(i).is_fts_index_aux()) {
        if (OB_UNLIKELY(-1 != domain_index_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          domain_index_ith = i;
          index_ith = domain_index_ith;
        }
      } else if (index_schemas.at(i).is_fts_doc_word_aux()) {
        if (OB_UNLIKELY(-1 != aux_doc_word_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          aux_doc_word_ith = i;
        }
      } else if (index_schemas.at(i).is_multivalue_index_aux()) {
        if (OB_UNLIKELY(-1 != domain_index_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          domain_index_ith = i;
          index_ith = domain_index_ith;
        }
      } else if (index_schemas.at(i).is_vec_spiv_index_aux()) {
        if (OB_UNLIKELY(-1 != domain_index_ith)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          domain_index_ith = i;
          index_ith = domain_index_ith;
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

// better to make it a static function only used here
bool ObIndexBuilder::rowkey_doc_index_valid(const bool has_docid_col,
                                            const int64_t aux_rowkey_doc_ith,
                                            const int64_t aux_doc_rowkey_ith,
                                            const int64_t schema_count)
{
  int bret = false;
  if (has_docid_col) {
    bret = aux_rowkey_doc_ith >= 0 && aux_rowkey_doc_ith < schema_count && aux_doc_rowkey_ith >= 0
        && aux_doc_rowkey_ith < schema_count;
  } else {
    bret = true;
  }
  return bret;
}

int ObIndexBuilder::check_drop_with_docid_indexs_ith_valid(
    const obcall::ObDropIndexArg &arg,
    const share::schema::ObTableSchema &index_schema,
    const int64_t schema_count,
    int64_t &aux_rowkey_doc_ith,
    int64_t &aux_doc_rowkey_ith,
    int64_t &aux_doc_word_ith)
{
  int ret = OB_SUCCESS;

  const bool is_drop_vec_spiv_task = (!arg.is_inner_ && index_schema.is_vec_spiv_index_aux()) || arg.is_parent_task_dropping_spiv_index_;
  const bool is_drop_fts_task = (!arg.is_inner_ && index_schema.is_fts_index_aux()) || arg.is_parent_task_dropping_fts_index_;
  const bool is_drop_multivalue_task = (!arg.is_inner_ && index_schema.is_multivalue_index_aux()) || arg.is_parent_task_dropping_multivalue_index_;
  uint64_t doc_id_col_id = OB_INVALID_ID;
  bool has_docid_col = true;
  if (OB_FAIL(index_schema.get_docid_col_id(doc_id_col_id))) {
    if (OB_ERR_INDEX_KEY_NOT_FOUND == ret) {
      has_docid_col = false;
      ret = OB_SUCCESS;
    } else {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(is_drop_fts_task && !arg.is_parent_task_dropping_fts_index_
                         && (!rowkey_doc_index_valid(has_docid_col, aux_rowkey_doc_ith, aux_doc_rowkey_ith, schema_count)
                             || (aux_doc_word_ith < 0 || aux_doc_word_ith >= schema_count)))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(is_drop_multivalue_task && !arg.is_parent_task_dropping_multivalue_index_
                         && !rowkey_doc_index_valid(has_docid_col, aux_rowkey_doc_ith, aux_doc_rowkey_ith, schema_count))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(is_drop_vec_spiv_task && !arg.is_parent_task_dropping_spiv_index_
                         && !rowkey_doc_index_valid(has_docid_col, aux_rowkey_doc_ith, aux_doc_rowkey_ith, schema_count))) {
    ret = OB_ERR_UNEXPECTED;
  }

  return ret;
}

bool ObIndexBuilder::is_drop_dense_vec_index_task(const obcall::ObDropIndexArg &arg, const share::schema::ObTableSchema &index_schema)
{
  const bool is_drop_vec_spiv_task = (!arg.is_inner_ && index_schema.is_vec_spiv_index_aux());
  const bool is_drop_vec_task = ((!arg.is_inner_ && index_schema.is_vec_domain_index()) || arg.is_vec_inner_drop_);  // inner drop or user drop
  return is_drop_vec_task && !is_drop_vec_spiv_task;
}

// both fts\multivalue\spiv use rowkey-docid/docid-rowkey, use same drop task
bool ObIndexBuilder::is_drop_with_docid_index_task(const obcall::ObDropIndexArg &arg, const share::schema::ObTableSchema &index_schema)
{
  const bool is_drop_vec_spiv_task = (!arg.is_inner_ && index_schema.is_vec_spiv_index_aux()) || arg.is_parent_task_dropping_spiv_index_;
  const bool is_drop_fts_task = (!arg.is_inner_ && index_schema.is_fts_index_aux()) || arg.is_parent_task_dropping_fts_index_;
  const bool is_drop_multivalue_task = (!arg.is_inner_ && index_schema.is_multivalue_index_aux()) || arg.is_parent_task_dropping_multivalue_index_;
  return is_drop_fts_task || is_drop_multivalue_task || is_drop_vec_spiv_task;
}

int ObIndexBuilder::submit_drop_index_task(ObMySQLTransaction &trans,
                                           const ObTableSchema &data_schema,
                                           const common::ObIArray<share::schema::ObTableSchema> &index_schemas,
                                           const obcall::ObDropIndexArg &arg,
                                           const common::ObIArray<common::ObTabletID> *inc_data_tablet_ids,
                                           const common::ObIArray<common::ObTabletID> *del_data_tablet_ids,
                                           common::ObIAllocator &allocator,
                                           bool &task_has_exist,
                                           ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  int64_t index_ith = 0;
  int64_t aux_doc_word_ith = -1;
  int64_t aux_rowkey_doc_ith = -1;
  int64_t domain_index_ith = -1;
  int64_t aux_doc_rowkey_ith = -1;
  int64_t vec_rowkey_vid_ith = -1;
  int64_t vec_vid_rowkey_ith = -1;
  int64_t vec_domain_index_ith = -1;
  int64_t vec_index_id_ith = -1;
  int64_t vec_snapshot_data_ith = -1;
  int64_t embedded_vec_ith = -1;
  int64_t vec_centroid_ith = -1;
  int64_t vec_cid_vector_ith = -1;
  int64_t vec_rowkey_cid_ith = -1;
  int64_t vec_sq_meta_ith = -1;
  int64_t vec_pq_centroid_ith = -1;
  int64_t vec_pq_code_ith = -1;

  const int64_t NORMAL_INDEX_COUNT = 1;
  const int64_t FTS_INDEX_COUNT = 4;
  const int64_t FTS_INDEX_COUNT_WITHOUT_DOCID = 2;
  const int64_t MULTIVALUE_INDEX_COUNT = 3;
  const int64_t MULTIVALUE_INDEX_COUNT_WITHOUT_DOCID = 1;
  const int64_t VEC_HNSW_INDEX_COUNT = 5;
  const int64_t HYBRID_VEC_HNSW_INDEX_COUNT = 6;
  const int64_t VEC_IVFFLAT_INDEX_COUNT = 3;
  const int64_t VEC_IVFSQ8_INDEX_COUNT = 4;
  const int64_t VEC_IVFPQ_INDEX_COUNT = 4;
  const int64_t VEC_SPIV_INDEX_COUNT = 3;
  const int64_t VEC_SPIV_INDEX_COUNT_WITHOUT_DOCID = 1;

  if (OB_UNLIKELY(index_schemas.count() != NORMAL_INDEX_COUNT &&
                  !arg.is_parent_task_dropping_fts_index_ && (index_schemas.count() != FTS_INDEX_COUNT && index_schemas.count() != FTS_INDEX_COUNT_WITHOUT_DOCID) &&
                  !arg.is_parent_task_dropping_multivalue_index_ && (index_schemas.count() != MULTIVALUE_INDEX_COUNT &&
                                                                     index_schemas.count() != MULTIVALUE_INDEX_COUNT_WITHOUT_DOCID) &&
                  !arg.is_parent_task_dropping_spiv_index_ && (index_schemas.count() != VEC_SPIV_INDEX_COUNT &&
                                                                     index_schemas.count() != VEC_SPIV_INDEX_COUNT_WITHOUT_DOCID) &&
                  !arg.is_vec_inner_drop_ && (index_schemas.count() != VEC_HNSW_INDEX_COUNT &&
                                              index_schemas.count() != HYBRID_VEC_HNSW_INDEX_COUNT &&
                                              index_schemas.count() != VEC_IVFFLAT_INDEX_COUNT &&
                                              index_schemas.count() != VEC_IVFSQ8_INDEX_COUNT &&
                                              index_schemas.count() != VEC_IVFPQ_INDEX_COUNT))) {
    ret = OB_INVALID_ARGUMENT;
  } else if ((index_schemas.at(0).is_fts_index() || index_schemas.at(0).is_multivalue_index() || index_schemas.at(0).is_vec_spiv_index())
    && OB_FAIL(recognize_fts_or_multivalue_index_schemas(index_schemas, arg.is_parent_task_dropping_fts_index_, arg.is_parent_task_dropping_multivalue_index_,
      arg.is_parent_task_dropping_spiv_index_, index_ith, aux_doc_word_ith, aux_rowkey_doc_ith, domain_index_ith, aux_doc_rowkey_ith))) {
  } else if (index_schemas.at(0).is_vec_hnsw_index()
    && OB_FAIL(recognize_vec_hnsw_index_schemas(index_schemas, arg.is_vec_inner_drop_, index_ith,
      vec_rowkey_vid_ith, vec_vid_rowkey_ith, vec_domain_index_ith, vec_index_id_ith, vec_snapshot_data_ith, embedded_vec_ith))) {
  } else if (index_schemas.at(0).is_vec_ivf_index()
    && OB_FAIL(recognize_vec_ivf_index_schemas(index_schemas, arg.is_vec_inner_drop_, index_ith,
      vec_centroid_ith, vec_cid_vector_ith, vec_rowkey_cid_ith, vec_sq_meta_ith, vec_pq_centroid_ith, vec_pq_code_ith))) {
  } else if (OB_UNLIKELY(index_ith < 0 || index_ith >= index_schemas.count())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObTableSchema &index_schema = index_schemas.at(index_ith);
    bool is_drop_dense_vec_index = is_drop_dense_vec_index_task(arg, index_schema);
    bool is_drop_with_docid_index = is_drop_with_docid_index_task(arg, index_schema);

    if (OB_UNLIKELY(!index_schema.is_valid())) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_UNLIKELY(is_drop_dense_vec_index && !arg.is_vec_inner_drop_ // if is inner_drop, because drop count no necessary equal to five, so ith maybe equal to -1
        && OB_FAIL(ObVectorIndexUtil::check_drop_vec_indexs_ith_valid(index_schema, index_schemas.count(),
          vec_rowkey_vid_ith, vec_vid_rowkey_ith, vec_domain_index_ith, vec_index_id_ith, vec_snapshot_data_ith, embedded_vec_ith,
          vec_centroid_ith, vec_cid_vector_ith, vec_rowkey_cid_ith, vec_sq_meta_ith, vec_pq_centroid_ith, vec_pq_code_ith)))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (is_drop_with_docid_index && OB_FAIL(check_drop_with_docid_indexs_ith_valid(
                arg, index_schema, index_schemas.count(), aux_rowkey_doc_ith, aux_doc_rowkey_ith, aux_doc_word_ith))) {
    } else if (!is_drop_with_docid_index && !is_drop_dense_vec_index) {
      // this isn't drop fts and isn't vec index task.
      const int64_t parent_task_id = arg.task_id_;
      transaction::tablelock::ObTableLockOwnerID owner_id;
      ObCreateDDLTaskParam param(ObDDLType::DDL_DROP_INDEX,
                                 &index_schema,
                                 nullptr,
                                 0/*object_id*/,
                                 index_schema.get_schema_version(),
                                 0/*parallelism*/,
                                 &allocator,
                                 &arg,
                                 parent_task_id);
      if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
        if (OB_HASH_EXIST == ret || OB_ENTRY_EXIST == ret) {
          task_has_exist = true;
          ret = OB_SUCCESS;
        } else {
        }
      } else if (data_schema.is_user_hidden_table()) {
        // not lock hidden data table
      } else if (OB_FAIL(owner_id.convert_from_value(transaction::tablelock::ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                     task_record.task_id_))) {
      } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index(data_schema, inc_data_tablet_ids,
              del_data_tablet_ids, index_schema, owner_id, trans))) {
      }
    } else if (is_drop_with_docid_index) { // create dropping fts index parent task.
      const bool is_drop_vec_spiv_task = (!arg.is_inner_ && index_schema.is_vec_spiv_index_aux()) || arg.is_parent_task_dropping_spiv_index_;
      const bool is_drop_fts_task = (!arg.is_inner_ && index_schema.is_fts_index_aux()) || arg.is_parent_task_dropping_fts_index_;
      const bool is_drop_multivalue_task = (!arg.is_inner_ && index_schema.is_multivalue_index_aux()) || arg.is_parent_task_dropping_multivalue_index_;
      transaction::tablelock::ObTableLockOwnerID owner_id;
      ObDDLType ddl_type = DDL_INVALID;
      if (is_drop_fts_task) {
        ddl_type = ObDDLType::DDL_DROP_FTS_INDEX;
      } else if (is_drop_multivalue_task) {
        ddl_type = ObDDLType::DDL_DROP_MULVALUE_INDEX;
      } else if (is_drop_vec_spiv_task) {
        ddl_type = ObDDLType::DDL_DROP_VEC_SPIV_INDEX;
      }
      ObCreateDDLTaskParam param(ddl_type,
                                 &index_schema,
                                 nullptr/*dest_table_schema*/,
                                 0/*object_id*/,
                                 index_schema.get_schema_version(),
                                 0/*parallelism*/,
                                 &allocator,
                                 &arg);
      param.aux_rowkey_doc_schema_ = (-1 == aux_rowkey_doc_ith) ? nullptr : &(index_schemas.at(aux_rowkey_doc_ith));
      param.aux_doc_rowkey_schema_ = (-1 == aux_doc_rowkey_ith) ? nullptr : &(index_schemas.at(aux_doc_rowkey_ith));
      param.fts_index_aux_schema_ = (-1 == domain_index_ith) ? nullptr : &(index_schemas.at(domain_index_ith));
      if (index_schema.is_fts_index_aux()) {
        param.aux_doc_word_schema_ = (-1 == aux_doc_word_ith) ? nullptr : &(index_schemas.at(aux_doc_word_ith));
      }
      if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
      } else if (data_schema.is_user_hidden_table()) {
        // not lock hidden data table
      } else if (OB_FAIL(owner_id.convert_from_value(transaction::tablelock::ObLockOwnerType::DEFAULT_OWNER_TYPE,
                                                     task_record.task_id_))) {
      } else if (OB_FAIL(ObDDLLock::lock_for_add_drop_index(data_schema,
                                                            inc_data_tablet_ids,
                                                            del_data_tablet_ids,
                                                            index_schema,
                                                            owner_id,
                                                            trans))) {
      }
    } else if (is_drop_dense_vec_index) {
      ObDDLType ddl_type = DDL_INVALID;
      if (index_schema.is_vec_hnsw_index()) {
        ddl_type = ObDDLType::DDL_DROP_VEC_INDEX;
      } else if (index_schema.is_vec_ivfflat_index()) {
        ddl_type = ObDDLType::DDL_DROP_VEC_IVFFLAT_INDEX;
      } else if (index_schema.is_vec_ivfsq8_index()) {
        ddl_type = ObDDLType::DDL_DROP_VEC_IVFSQ8_INDEX;
      } else if (index_schema.is_vec_ivfpq_index()) {
        ddl_type = ObDDLType::DDL_DROP_VEC_IVFPQ_INDEX;
      }
      ObCreateDDLTaskParam param(ddl_type,
                                 &index_schema,
                                 nullptr/*dest_table_schema*/,
                                 0/*object_id*/,
                                 index_schema.get_schema_version(),
                                 0/*parallelism*/,
                                 &allocator,
                                 &arg);
      param.vec_vid_rowkey_schema_ = vec_vid_rowkey_ith == -1 ? nullptr : &(index_schemas.at(vec_vid_rowkey_ith));
      param.vec_rowkey_vid_schema_ = vec_rowkey_vid_ith == -1 ? nullptr : &(index_schemas.at(vec_rowkey_vid_ith));
      param.vec_domain_index_schema_ = vec_domain_index_ith == -1 ? nullptr : &(index_schemas.at(vec_domain_index_ith));
      param.vec_index_id_schema_ = vec_index_id_ith == -1 ? nullptr : &(index_schemas.at(vec_index_id_ith));
      param.vec_snapshot_data_schema_ = vec_snapshot_data_ith == -1 ? nullptr : &(index_schemas.at(vec_snapshot_data_ith));
      param.hybrid_vec_embedded_schema_ = embedded_vec_ith == -1 ? nullptr : &(index_schemas.at(embedded_vec_ith));
      param.vec_centroid_schema_ = vec_centroid_ith == -1 ? nullptr : &(index_schemas.at(vec_centroid_ith));
      param.vec_cid_vector_schema_ = vec_cid_vector_ith == -1 ? nullptr : &(index_schemas.at(vec_cid_vector_ith));
      param.vec_rowkey_cid_schema_ = vec_rowkey_cid_ith == -1 ? nullptr : &(index_schemas.at(vec_rowkey_cid_ith));
      param.vec_sq_meta_schema_ = vec_sq_meta_ith == -1 ? nullptr : &(index_schemas.at(vec_sq_meta_ith));
      param.vec_pq_centroid_schema_ = vec_pq_centroid_ith == -1 ? nullptr : &(index_schemas.at(vec_pq_centroid_ith));
      param.vec_pq_code_schema_ = vec_pq_code_ith == -1 ? nullptr : &(index_schemas.at(vec_pq_code_ith));
      param.data_format_version_ = DATA_CURRENT_VERSION;

      if (OB_FAIL(ObSysDDLSchedulerUtil::create_ddl_task(param, trans, task_record))) {
        if (OB_HASH_EXIST == ret) {
          task_has_exist = true;
          ret = OB_SUCCESS;
        } else {
        }
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObIndexBuilder::do_create_local_index(
    share::schema::ObSchemaGetterGuard &schema_guard,
    const obcall::ObCreateIndexArg &create_index_arg,
    const share::schema::ObTableSchema &table_schema,
    obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColumnSchemaV2 *, 1> gen_columns;
  ObDDLTaskRecord task_record;
  ObArenaAllocator allocator(lib::ObLabel("DdlTaskTmp"));
  HEAP_VARS_4((ObTableSchema, index_schema),
              (ObTableSchema, new_table_schema),
              (obcall::ObCreateIndexArg, my_arg),
              (obcall::ObCreateIndexArg, tmp_arg)) {
    ObDDLSQLTransaction trans(&ddl_service_.get_schema_service());
    int64_t refreshed_schema_version = 0;
    
    const uint64_t data_format_version = DATA_CURRENT_VERSION;
    bool need_rowkey_doc = false;
    bool need_rowkey_vid = false;
    ObDocIDType type = ObDocIDType::INVALID;
    bool create_index_on_empty_table_opt = false;
    const ObString &database_name = create_index_arg.database_name_;
    const ObSysVariableSchema *sys_var_schema = nullptr;
    if (database_name.empty()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(schema_guard.get_schema_version(refreshed_schema_version))) {
    } else if (OB_FAIL(ObFtsIndexBuilderUtil::determine_docid_type(table_schema, type))) {
    } else if (FALSE_IT(need_rowkey_doc = (type == ObDocIDType::TABLET_SEQUENCE))) {
    } else if (OB_FAIL(ObVectorIndexUtil::determine_vid_type(table_schema, type))) {
    } else if (FALSE_IT(need_rowkey_vid = (type == ObDocIDType::TABLET_SEQUENCE))) {
    } else if (OB_FAIL(trans.start(&ddl_service_.get_sql_proxy(), refreshed_schema_version))) {
    } else if (OB_FAIL(new_table_schema.assign(table_schema))) {
    } else if (!new_table_schema.is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(my_arg.assign(create_index_arg))) {
    } else if (!my_arg.is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard.get_sys_variable_schema( sys_var_schema))) {
    } else if (OB_ISNULL(sys_var_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObCreateIndexOnEmptyTableHelper::check_create_index_on_empty_table_opt(ddl_service_,
                                                                                              trans,
                                                                                              *sys_var_schema,
                                                                                              database_name,
                                                                                              table_schema,
                                                                                              my_arg.index_type_,
                                                                                              my_arg.data_version_,
                                                                                              my_arg.sql_mode_,
                                                                                              create_index_on_empty_table_opt))) {
    } else if (create_index_on_empty_table_opt && FALSE_IT(my_arg.index_option_.index_status_ = INDEX_STATUS_AVAILABLE)) {
    } else {
      const bool global_index_without_column_info = true;
      // build a global index with local storage if both the data table and index table are non-partitioned
      if (INDEX_TYPE_NORMAL_GLOBAL == my_arg.index_type_) {
        my_arg.index_type_ = INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE;
        my_arg.index_schema_.set_index_type(INDEX_TYPE_NORMAL_GLOBAL_LOCAL_STORAGE);
      } else if (INDEX_TYPE_UNIQUE_GLOBAL == my_arg.index_type_) {
        my_arg.index_type_ = INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE;
        my_arg.index_schema_.set_index_type(INDEX_TYPE_UNIQUE_GLOBAL_LOCAL_STORAGE);
      } else if (INDEX_TYPE_SPATIAL_GLOBAL == my_arg.index_type_) {
        my_arg.index_type_ = INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE;
        my_arg.index_schema_.set_index_type(INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE);
      }
      bool rowkey_doc_exist = false;
      bool is_generate_rowkey_doc = false;
      const bool native_rowkey_doc = data_plane::local_transaction_engine_selected()
          && (create_index_arg.index_type_ == INDEX_TYPE_FTS_INDEX_LOCAL || is_multivalue_index_aux(create_index_arg.index_type_))
          && !create_index_arg.is_offline_rebuild_;
      bool is_generate_rowkey_vid = false;
      int64_t new_fetched_snapshot = 0;

      if (OB_FAIL(ret)) {
      } else if (need_rowkey_doc && (share::schema::is_fts_or_multivalue_index(my_arg.index_type_) || share::schema::is_vec_spiv_index(my_arg.index_type_))) {
        if (OB_FAIL(ObFtsIndexBuilderUtil::check_fts_aux_index_schema_exist(new_table_schema,
                                                                            my_arg,
                                                                            INDEX_TYPE_ROWKEY_DOC_ID_LOCAL,
                                                                            schema_guard,
                                                                            ddl_service_,
                                                                            allocator,
                                                                            rowkey_doc_exist))) {
        } else if (!rowkey_doc_exist) {
          // 1. generate rowkey doc schema if not exist
          // 2. otherwise generate fts index aux schema
          my_arg.index_type_ = INDEX_TYPE_ROWKEY_DOC_ID_LOCAL;
          is_generate_rowkey_doc = true;
        }
      }
      bool rowkey_vid_exist = false;
      if (OB_FAIL(ret)) {
      } else if (need_rowkey_vid && ObIndexBuilderUtil::is_do_create_dense_vec_index(my_arg.index_type_)) {
        if (OB_FAIL(ObVectorIndexUtil::check_table_exist(new_table_schema, my_arg.index_name_))) {  // index_name should be domain index name， like 'idx1'
          if (OB_ERR_TABLE_EXIST != ret) {
          }
        } else if (share::schema::is_vec_hnsw_index(my_arg.index_type_)) {
          const ObTableSchema *rowkey_vid_schema = nullptr;
          if (OB_FAIL(tmp_arg.assign(my_arg))) {
          } else if (!tmp_arg.is_valid()) {
            ret = OB_ERR_UNEXPECTED;
          } else if (!create_index_arg.is_rebuild_index_ &&
                    FALSE_IT(tmp_arg.index_type_ = INDEX_TYPE_VEC_ROWKEY_VID_LOCAL)) {
          } else if (OB_FAIL(ObVecIndexBuilderUtil::generate_vec_index_name(&allocator, tmp_arg.index_type_, tmp_arg.index_name_, tmp_arg.index_name_))) {
          } else if (OB_FAIL(ddl_service_.check_aux_index_schema_exist(tmp_arg,
                                                                        schema_guard,
                                                                        &new_table_schema,
                                                                        rowkey_vid_exist,
                                                                        rowkey_vid_schema))) {
          } else if (!rowkey_vid_exist && !create_index_arg.is_rebuild_index_) {
            // 1. generate rowkey vid schema if not exist
            // 2. otherwise generate vec index aux schema
            my_arg.index_type_ = INDEX_TYPE_VEC_ROWKEY_VID_LOCAL;
            is_generate_rowkey_vid = true;
          }
        }
      }
      if (OB_FAIL(ret)) {
      } else if (create_index_arg.is_rebuild_index_) {
        if (ObIndexBuilderUtil::is_do_create_dense_vec_index(my_arg.index_type_)) {
          if (OB_FAIL(ObVectorIndexUtil::generate_index_schema_from_exist_table(trans,
                                                                              schema_guard,
                                                                              ddl_service_,
                                                                              create_index_arg,
                                                                              table_schema,
                                                                              index_schema))) {
          }
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      } else if (share::schema::is_fts_index(my_arg.index_type_) &&
          OB_FAIL(ObFtsIndexBuilderUtil::generate_fts_aux_index_name(my_arg, &allocator))) {
      } else if ((ObIndexBuilderUtil::is_do_create_dense_vec_index(my_arg.index_type_) || is_vec_spiv_index_aux(my_arg.index_type_)) &&
          OB_FAIL(ObVecIndexBuilderUtil::generate_vec_index_name(&allocator, my_arg.index_type_, my_arg.index_name_, my_arg.index_name_))) {
      } else if (OB_FAIL(ObIndexBuilderUtil::adjust_expr_index_args(
             my_arg, new_table_schema, allocator, gen_columns))) {
      } else if (((is_generate_rowkey_doc && !native_rowkey_doc) || is_generate_rowkey_vid) &&
                 OB_FAIL(ObDDLLock::lock_table_in_trans(new_table_schema, transaction::tablelock::EXCLUSIVE, trans))) {
      } else if (OB_FAIL(generate_schema(my_arg, new_table_schema,
                     global_index_without_column_info,
                     true /*generate_id*/, index_schema))) {
      }
      // create empty major for domain table
      if (OB_FAIL(ret)) {
      } else if (index_schema.is_vec_delta_buffer_type() || index_schema.is_hybrid_vec_index_log_type()) {
        index_schema.set_index_status(INDEX_STATUS_AVAILABLE);
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(new_table_schema.check_create_index_on_hidden_primary_key(index_schema))) {
      } else if (gen_columns.empty()) {
        if (OB_FAIL(ddl_service_.create_index_table(my_arg, data_format_version, create_index_on_empty_table_opt, index_schema, trans))) {
        }
      } else {
        if (OB_FAIL(ddl_service_.create_inner_expr_index(trans,
                                                         table_schema,
                                                         data_format_version,
                                                         my_arg,
                                                         create_index_on_empty_table_opt, 
                                                         new_table_schema,
                                                         gen_columns,
                                                         index_schema))) {
        }
      }

      if (OB_SUCC(ret) && ((is_generate_rowkey_doc && !native_rowkey_doc) || is_generate_rowkey_vid)) {
        if (OB_FAIL(ObDDLTaskUtil::write_defensive_and_obtain_snapshot(trans,
                                                                   new_table_schema,
                                                                   index_schema,
                                                                   ddl_service_.get_schema_service().get_schema_service(),
                                                                   new_fetched_snapshot))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (create_index_on_empty_table_opt && OB_FAIL(ObTabletBindingHelper::build_single_table_write_defensive(new_table_schema,
                                                                                                                      index_schema.get_schema_version(),
                                                                                                                      trans))) {
      } else if (create_index_on_empty_table_opt) {
        res.index_table_id_ = index_schema.get_table_id();
        res.schema_version_ = index_schema.get_schema_version();
      } else if (OB_FAIL(submit_build_index_task(trans,
                                                 create_index_arg,
                                                 &new_table_schema,
                                                 nullptr/*inc_data_tablet_ids*/,
                                                 nullptr/*del_data_tablet_ids*/,
                                                 &index_schema,
                                                 create_index_arg.parallelism_,
                                                 data_format_version,
                                                 allocator,
                                                 task_record,
                                                 new_fetched_snapshot))) {
      } else {
        res.index_table_id_ = index_schema.get_table_id();
        res.schema_version_ = index_schema.get_schema_version();
        res.task_id_ = task_record.task_id_;
        res.ddl_need_retry_at_executor_ = task_record.ddl_need_retry_at_executor_;
      }

      if (OB_FAIL(ret)) {
      } else if (share::schema::is_vec_index(create_index_arg.index_type_) &&
                 create_index_arg.is_rebuild_index_ &&
                 OB_FAIL(ObDDLTaskRecordOperator::update_parent_task_message(create_index_arg.task_id_, index_schema, res.index_table_id_, res.task_id_,
                        ObDDLUpdateParentTaskIDType::UPDATE_VEC_REBUILD_CREATE_INDEX_TASK_ID, allocator, trans))) {
      }
    }
    DEBUG_SYNC(CREATE_INDEX_ON_EMPTY_TABLE);
    if (trans.is_started()) {
      int temp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
        LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        ret = (OB_SUCC(ret)) ? temp_ret : ret;
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ddl_service_.publish_schema())) {
      } else if (!create_index_on_empty_table_opt && OB_FAIL(ObSysDDLSchedulerUtil::schedule_ddl_task(task_record))) {
        LOG_ERROR("fail to schedule ddl task", K(ret), K(task_record));
      }
    }
  }
  return ret;
}

// not generate table_id for index, caller will do that
// if we pass the data_schema argument, the create_index_arg can not set database_name
// and table_name, which will used for getting data table schema in generate_schema
int ObIndexBuilder::do_create_index(
    const ObCreateIndexArg &arg,
    obcall::ObAlterTableRes &res)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const bool is_index = false;
  const ObTableSchema *table_schema = NULL;
  uint64_t table_id = OB_INVALID_ID;
  schema_guard.set_session_id(arg.session_id_);
  
  if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_service_.get_runtime_schema_guard_with_version_in_inner_table(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( arg.database_name_, arg.table_name_, is_index, table_schema))) {
  } else if (NULL == table_schema) {
    ret = OB_TABLE_NOT_EXIST;
    ObCStringHelper helper;
    LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
  } else if (FALSE_IT(table_id = table_schema->get_table_id())) {
  } else if (!arg.is_inner_
             && (share::schema::is_fts_or_multivalue_index(arg.index_type_) || share::schema::is_vec_spiv_index(arg.index_type_))
             && OB_FAIL(ddl_service_.check_fts_index_conflict( table_id))) {
    if (OB_EAGAIN != ret) {
    }
  } else if (!arg.is_inner_  && share::schema::is_vec_index(arg.index_type_)
             && OB_FAIL(ddl_service_.check_vec_index_conflict( table_id))) {
    if (OB_EAGAIN != ret) {
    }
  } else if (is_inner_table(table_id)) {
    // FIXME: create index for inner table is not supported yet.
    ret = OB_NOT_SUPPORTED;
  } else if (!arg.is_inner_ && table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (table_schema->get_index_tid_count() >= OB_MAX_AUX_TABLE_PER_MAIN_TABLE
             || table_schema->get_index_count() >= OB_MAX_INDEX_PER_TABLE) {
    ret = OB_ERR_TOO_MANY_KEYS;
    LOG_USER_ERROR(OB_ERR_TOO_MANY_KEYS, OB_MAX_INDEX_PER_TABLE);
    int64_t index_aux_count = table_schema->get_index_tid_count();
    int64_t index_count = table_schema->get_index_count();
  } else if (OB_FAIL(ddl_service_.check_fk_related_table_ddl(*table_schema, ObDDLType::DDL_CREATE_INDEX))) {
  } else if (INDEX_TYPE_NORMAL_LOCAL == arg.index_type_
             || INDEX_TYPE_UNIQUE_LOCAL == arg.index_type_
             || INDEX_TYPE_SPATIAL_LOCAL == arg.index_type_
             || is_fts_index(arg.index_type_)
             || is_multivalue_index(arg.index_type_)
             || is_vec_index(arg.index_type_)) {
    if (OB_FAIL(do_create_local_index(schema_guard, arg, *table_schema, res))) {
    }
  } else if (INDEX_TYPE_NORMAL_GLOBAL == arg.index_type_
             || INDEX_TYPE_UNIQUE_GLOBAL == arg.index_type_
             || INDEX_TYPE_SPATIAL_GLOBAL == arg.index_type_) {
    if (!table_schema->is_partitioned_table()
        && !arg.index_schema_.is_partitioned_table()) {
      // create a global index with local storage when both the data table and index table are non-partitioned
      if (OB_FAIL(do_create_local_index(schema_guard, arg, *table_schema, res))) {
      }
    } else {
      if (OB_FAIL(do_create_global_index(schema_guard, arg, *table_schema, res))) {
      }
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

/* after global index is introducted, the arguments of this interface become complicated
 * if this interface is modified, please update this comments
 * modified by wenduo, 2018/5/15
 *   ObIndexBuilder::generate_schema is invoked in thoe following three circumstances:
 *   1. invoked when Create index to build global index: this interface helps to specifiy partition columns,
 *      the column information of index schema is generated during the resolve stage, no need to generate
 *      column information of the index schema any more in this interface,
 *      the argument global_index_without_column_info is false for this situation
 *   2. invoked when Create table with index: this interface helps to specify partition columns,
 *      the column information of index schema is generated during the resolve stage, need to to generate
 *      column information of the index schema any more in this interface,
 *      the argument global_index_without_column_info is false for this situation
 *   3. invoked when Alter table with index, in this situation only non-partition global index can be build,
 *      column information is not filled in the index schema and the global_index_without_column_info is true.
 *   when generate_schema is invoked to build a local index or a global index with local storage,
 *   global_index_without_column_info is false.
 */
int ObIndexBuilder::generate_schema(
    const ObCreateIndexArg &arg,
    ObTableSchema &data_schema,
    const bool global_index_without_column_info,
    const bool generate_id,
    ObTableSchema &schema)
{
  int ret = OB_SUCCESS;
  // some items in arg may be invalid, don't check arg here(when create table with index, alter
  // table add index)
  if (OB_UNLIKELY(!ddl_service_.is_inited())) {
    ret = OB_INNER_STAT_ERROR;
  } else if (OB_UNLIKELY(!data_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  }

  if (OB_SUCC(ret)) {
    //do some check
    if (OB_SUCC(ret)) {
      if (!config::enable_sys_table_ddl()) {
        if (!data_schema.is_user_table() && !data_schema.is_tmp_table()) {
          ret = OB_ERR_WRONG_OBJECT;
          ObCStringHelper helper;
          LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(arg.database_name_),
                         helper.convert(arg.table_name_), "BASE_TABLE");
          ObTableType table_type = data_schema.get_table_type();
        } else if (OB_INVALID_ID != arg.index_table_id_ || OB_INVALID_ID != arg.data_table_id_) {
          char err_msg[number::ObNumber::MAX_PRINTABLE_SIZE];
          MEMSET(err_msg, 0, sizeof(err_msg));
          // create index specifying index_id can only be used when the configuration is on
          ret = OB_OP_NOT_ALLOW;
          (void)snprintf(err_msg, sizeof(err_msg),
                   "%s", "create index with index_table_id/data_table_id");
          LOG_USER_ERROR(OB_OP_NOT_ALLOW, err_msg);
        }
      }

      if (OB_FAIL(ret)) {
      } else if (arg.index_columns_.count() <= 0) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        // do something
      }

      if (OB_SUCC(ret)
          && (INDEX_TYPE_NORMAL_LOCAL == arg.index_type_
              || INDEX_TYPE_UNIQUE_LOCAL == arg.index_type_
              || INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL == arg.index_type_
              || INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == arg.index_type_)) {
        if (OB_FAIL(sql::ObResolverUtils::check_unique_index_cover_partition_column(
                data_schema, arg))) {
        }
      }
      int64_t index_data_length = 0;
      bool is_ctxcat_added = false;
      bool is_mysql_func_index = false;
      for (int64_t i = 0; OB_SUCC(ret) && i < arg.index_columns_.count(); ++i) {
        const ObColumnSchemaV2 *data_column = NULL;
        const ObColumnSortItem &sort_item = arg.index_columns_.at(i);
        if (NULL == (data_column = data_schema.get_column_schema(sort_item.column_name_))) {
          ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
          LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, sort_item.column_name_.length(), sort_item.column_name_.ptr());
        } else if (OB_INVALID_ID != sort_item.get_column_id()
                   && data_column->get_column_id() != sort_item.get_column_id()) {
          ret = OB_ERR_INVALID_COLUMN_ID;
          LOG_USER_ERROR(OB_ERR_INVALID_COLUMN_ID, sort_item.column_name_.length(), sort_item.column_name_.ptr());
          LOG_WARN("Column ID specified by create index mismatch with data table Column ID",
                   "data_table_column_id", data_column->get_column_id(),
                   "user_specidifed_column_id", sort_item.get_column_id(),
                   K(ret));
        } else if (sort_item.prefix_len_ > 0) {
          if ((index_data_length += sort_item.prefix_len_) > OB_MAX_USER_ROW_KEY_LENGTH) {
            ret = OB_ERR_TOO_LONG_KEY_LENGTH;
            LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
          }
        } else if (FALSE_IT(is_mysql_func_index |= data_column->is_func_idx_column())) {
        } else if (data_column->is_func_idx_column() && ob_is_text_tc(data_column->get_data_type())) {
          ret = OB_ERR_FUNCTIONAL_INDEX_ON_LOB;
        } else if (data_column->is_key_forbid_lob() && !data_column->is_fulltext_column()) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
          LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, sort_item.column_name_.length(), sort_item.column_name_.ptr());
        } else if (data_column->get_meta_type().is_blob() && data_column->is_fulltext_column()) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
          LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, sort_item.column_name_.length(), sort_item.column_name_.ptr());
        } else if (data_column->get_meta_type().is_ext()) {
          ret = OB_ERR_WRONG_KEY_COLUMN;
          LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, sort_item.column_name_.length(), sort_item.column_name_.ptr());
        } else if (ob_is_json_tc(data_column->get_data_type())) {
          if (data_column->is_multivalue_generated_array_column()) {
          } else if (data_column->is_func_idx_column()) {
            ret = OB_ERR_FUNCTIONAL_INDEX_ON_JSON_OR_GEOMETRY_FUNCTION;
          } else {
            ret = OB_ERR_JSON_USED_AS_KEY;
            LOG_USER_ERROR(OB_ERR_JSON_USED_AS_KEY, sort_item.column_name_.length(), sort_item.column_name_.ptr());
          }
        } else if (data_column->is_string_type()) {
          int64_t length = 0;
          if (data_column->is_fulltext_column()) {
            if (!is_ctxcat_added) {
              length = OB_MAX_OBJECT_NAME_LENGTH;
              is_ctxcat_added = true;
            }
          } else if (data_column->is_string_lob()) {
            length = 0;
          } else if (share::schema::is_hybrid_vec_index(arg.index_type_)) {
            length = 0;
          } else if (OB_FAIL(data_column->get_byte_length(length, false))) {
          } else if (length < 0 || (0 == length && !data_column->is_vec_index_column())) {
            ret = OB_ERR_WRONG_KEY_COLUMN;
            LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, sort_item.column_name_.length(), sort_item.column_name_.ptr());
          } else { /*do nothing*/ }

          if (OB_SUCC(ret)) {
            index_data_length += length;
            if (index_data_length > OB_MAX_USER_ROW_KEY_LENGTH) {
              ret = OB_ERR_TOO_LONG_KEY_LENGTH;
              LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, (OB_MAX_USER_ROW_KEY_LENGTH));
            }
          }
        }
      }

    }

    if (OB_SUCC(ret)) {
      // column information of the global index is filled during the resolve stage
      const bool is_index_local_storage = share::schema::is_index_local_storage(arg.index_type_);
      const bool need_generate_index_schema_column = (is_index_local_storage || global_index_without_column_info);
      schema.set_table_mode(data_schema.get_table_mode_flag());
      schema.set_lob_inrow_threshold(data_schema.get_lob_inrow_threshold());
      schema.set_table_state_flag(data_schema.get_table_state_flag());

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(set_basic_infos(arg, data_schema, schema))) {
      } else if (need_generate_index_schema_column
                 && OB_FAIL(set_index_table_columns(arg, data_schema, schema))) {
      } else if (OB_FAIL(set_index_table_options(arg, data_schema, schema))) {
      } else {
        if (!share::schema::is_built_in_vec_index(arg.index_type_) && !share::schema::is_local_vec_hnsw_index(arg.index_type_)) {
          // only ivf centroid_table set vector_index_param
          schema.set_index_params(arg.index_schema_.get_index_params());
        }
        schema.set_name_generated_type(arg.index_schema_.get_name_generated_type());
        LOG_INFO("finish generate index schema", K(schema), K(arg), K(need_generate_index_schema_column), K(global_index_without_column_info));
      }
    }
    if (OB_FAIL(ret)) {
    } else if (schema.is_index_local_storage() &&
               OB_FAIL(set_local_index_partition_schema(data_schema, schema))) {
    } else if (OB_FAIL(ddl_service_.try_format_partition_schema(schema))) {
    } else if (generate_id) {
      if (OB_FAIL(ddl_service_.generate_object_id_for_partition_schema(schema))) {
      } else if (OB_FAIL(ddl_service_.generate_tablet_id(schema))) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    schema.set_micro_index_clustered(data_schema.get_micro_index_clustered());
  }
  if (OB_SUCC(ret) && OB_FAIL(ObDDLService::set_dbms_job_exec_env(arg, schema))) {
  }
  return ret;
}

int ObIndexBuilder::set_basic_infos(const ObCreateIndexArg &arg,
                                    const ObTableSchema &data_schema,
                                    ObTableSchema &schema)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObDatabaseSchema *database = NULL;
  
  if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (OB_FAIL(ddl_service_.get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_database_schema( data_schema.get_database_id(), database))) {
  } else if (OB_ISNULL(database)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!data_schema.is_valid()) {
    // some items in arg may be invalid, don't check arg
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObString index_table_name = arg.index_name_;
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
    const uint64_t table_schema_id = data_schema.get_table_id();
    if (table_schema_id != ((OB_INVALID_ID == arg.data_table_id_) ? table_schema_id : arg.data_table_id_)) {
      // need to check if the data table ids are the same when data table id is specified
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(ObTableSchema::build_index_table_name(
               allocator, table_schema_id, arg.index_name_, index_table_name))) {
    } else if (OB_FAIL(schema.set_table_name(index_table_name))) {
    } else {
      schema.set_name_generated_type(arg.index_schema_.get_name_generated_type());
      schema.set_table_id(arg.index_table_id_);
      schema.set_table_type(USER_INDEX);
      schema.set_index_type(arg.index_type_);
      schema.set_index_status(arg.index_option_.index_status_);
      schema.set_data_table_id(table_schema_id);

      // priority same with data table schema
      
      schema.set_database_id(data_schema.get_database_id());
      schema.set_load_type(data_schema.get_load_type());
      schema.set_def_type(data_schema.get_def_type());
      if (INDEX_TYPE_NORMAL_LOCAL == arg.index_type_
          || INDEX_TYPE_UNIQUE_LOCAL == arg.index_type_
          || INDEX_TYPE_SPATIAL_LOCAL == arg.index_type_
          || INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == arg.index_type_
          || is_fts_index(arg.index_type_)
          || is_multivalue_index(arg.index_type_)
          || is_vec_index(arg.index_type_)) {
        schema.set_part_level(data_schema.get_part_level());
      } else {} // partition level is filled during resolve stage for global index
      schema.set_charset_type(data_schema.get_charset_type());
      schema.set_collation_type(data_schema.get_collation_type());
      schema.set_row_store_type(data_schema.get_row_store_type());
      schema.set_store_format(data_schema.get_store_format());

      if (data_schema.get_max_used_column_id() > schema.get_max_used_column_id()) {
        schema.set_max_used_column_id(data_schema.get_max_used_column_id());
      }
      //index table will not contain auto increment column
      schema.set_autoinc_column_id(0);
      schema.set_progressive_merge_num(data_schema.get_progressive_merge_num());
      schema.set_progressive_merge_round(data_schema.get_progressive_merge_round());
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(schema.set_compress_func_name(data_schema.get_compress_func_name()))) {
      }
    }
  }
  return ret;
}

int ObIndexBuilder::set_index_table_columns(const ObCreateIndexArg &arg,
                                            const ObTableSchema &data_schema,
                                            ObTableSchema &schema)
{
  int ret = OB_SUCCESS;
  if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (OB_FAIL(ObIndexBuilderUtil::set_index_table_columns(arg, data_schema, schema))) {
  } else {} // no more to do
  return ret;
}

int ObIndexBuilder::set_index_table_options(const obcall::ObCreateIndexArg &arg,
                                            const share::schema::ObTableSchema &data_schema,
                                            share::schema::ObTableSchema &schema)
{
  int ret = OB_SUCCESS;
  
  if (!ddl_service_.is_inited()) {
    ret = OB_INNER_STAT_ERROR;
  } else if (!data_schema.is_valid()) {
    // some items in arg may be invalid, don't check arg
    ret = OB_INVALID_ARGUMENT;
  } else {
    schema.set_block_size(arg.index_option_.block_size_);
    schema.set_tablet_size(data_schema.get_tablet_size());
    schema.set_pctfree(data_schema.get_pctfree());
    schema.set_index_attributes_set(arg.index_option_.index_attributes_set_);
    //schema.set_progressive_merge_num(arg.index_option_.progressive_merge_num_);
    schema.set_index_using_type(arg.index_using_type_);
    schema.set_row_store_type(data_schema.get_row_store_type());
    schema.set_store_format(data_schema.get_store_format());
    // set dop for index table
    schema.set_dop(arg.index_schema_.get_dop());
    if (OB_FAIL(schema.set_compress_func_name(data_schema.get_compress_func_name()))) {
    } else if (OB_FAIL(schema.set_comment(arg.index_option_.comment_))) {
    } else if (schema.is_fts_doc_word_aux() || schema.is_fts_index_aux()) {
      if (OB_FAIL(schema.set_parser_name_and_properties(arg.index_option_.parser_name_,
                                                               arg.index_option_.parser_properties_))) {
      }
    } else if (share::ObVectorIndexUtil::should_set_max_lob_inrow_threshold_for_async_index(
                   data_schema, schema.get_index_type(), schema.get_index_params())
               && FALSE_IT(schema.set_lob_inrow_threshold(OB_MAX_LOB_INROW_THRESHOLD_FOR_VEC_ASYNC_INDEX))) {
    } else if (is_vec_ivf_index(schema.get_index_type()) && FALSE_IT(schema.set_lob_inrow_threshold(OB_MAX_LOB_INROW_THRESHOLD))) {
    }
  }
  return ret;
}


int ObIndexBuilder::set_local_index_partition_schema(const share::schema::ObTableSchema &data_schema,
                                                     share::schema::ObTableSchema &index_schema)
{
  int ret = OB_SUCCESS;

  if (!index_schema.is_index_local_storage()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (data_schema.is_partitioned_table()) {
    if (OB_FAIL(index_schema.assign_partition_schema(data_schema))) {
    }
  }
  return ret;
}

int ObIndexBuilder::check_has_none_shared_index_tables_for_fts_or_multivalue_index_(const uint64_t data_table_id,
    share::schema::ObSchemaGetterGuard &schema_guard,
    bool &has_fts_or_multivalue_index)
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObSimpleTableSchemaV2 *, OB_MAX_AUX_TABLE_PER_MAIN_TABLE> indexs;
  has_fts_or_multivalue_index = false;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_index_schemas_with_data_table_id(data_table_id, indexs))) {
  } else {
    bool has_other_fts_index = false;
    for (int64_t i = 0; OB_SUCC(ret) && !has_fts_or_multivalue_index && i < indexs.count(); ++i) {
      const ObSimpleTableSchemaV2 *index_schema = indexs.at(i);
      if (OB_ISNULL(index_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!index_schema->is_fts_index() && !index_schema->is_multivalue_index() && !index_schema->is_vec_spiv_index()) {
        continue; // The index isn't fulltext index / multivalue index, just skip.
      } else if (index_schema->get_index_status() == ObIndexStatus::INDEX_STATUS_INDEX_ERROR) {
        // The index is in drop state
        continue;
      } else if (index_schema->is_fts_index_aux() ||
                 index_schema->is_fts_doc_word_aux() ||
                 index_schema->is_multivalue_index_aux() ||
                 index_schema->is_vec_spiv_index_aux()) {
        // none-shared-index tables still exist. shared-index table for FTS/MULTI-VALUE index should not be deleted
        has_fts_or_multivalue_index = true;
      }
    }
  }
  return ret;
}

int ObIndexBuilder::check_has_none_shared_index_tables_for_vector_index_(const uint64_t data_table_id,
    share::schema::ObSchemaGetterGuard &schema_guard,
    bool &has_none_share_vector_index)
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObSimpleTableSchemaV2 *, OB_MAX_AUX_TABLE_PER_MAIN_TABLE> indexs;
  has_none_share_vector_index = false;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_guard.get_index_schemas_with_data_table_id(data_table_id, indexs))) {
  } else {
    bool has_other_fts_index = false;
    for (int64_t i = 0; OB_SUCC(ret) && !has_none_share_vector_index && i < indexs.count(); ++i) {
      const ObSimpleTableSchemaV2 *index_schema = indexs.at(i);
      if (OB_ISNULL(index_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!index_schema->is_vec_index()) {
        continue; // The index isn't vector index table, just skip.
      } else if (index_schema->is_vec_index_id_type() ||
                 index_schema->is_vec_delta_buffer_type() ||
                 index_schema->is_vec_index_snapshot_data_type()) {
        // none-shared-index tables still exist. shared-index table for VEC index should not be deleted
        has_none_share_vector_index = true;
      }
    }
  }
  return ret;
}

bool ObIndexBuilder::ignore_error_code_for_domain_index(
    const int ret,
    const obcall::ObDropIndexArg &arg,
    const share::schema::ObTableSchema *index_schema/*= nullptr*/)
{
  const bool is_domain_index = nullptr == index_schema ?
    true : (index_schema->is_vec_index() || index_schema->is_fts_index() || index_schema->is_multivalue_index());
  bool ignore = false;
  if (!arg.is_inner_ || !is_domain_index) {
    ignore = false;
  } else if (OB_TABLE_NOT_EXIST == ret) {
    ignore = true;
  }
  return ignore;
}


}//end namespace rootserver
}//end namespace oceanbase
