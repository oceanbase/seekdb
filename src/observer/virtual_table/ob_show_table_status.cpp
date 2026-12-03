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

#define USING_LOG_PREFIX SERVER
#include "observer/virtual_table/ob_show_table_status.h"
#include <inttypes.h>
#include "sql/printer/ob_schema_printer.h"
#include "share/ob_autoincrement_service.h"
#include "share/ob_sql_client_decorator.h"

using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
namespace oceanbase
{
namespace observer
{
/*ObShowTableStatus is deprecated, please modify NEW_TABLE_STATUS_SQL or NEW_TABLE_STATUS_SQL_ORA directly*/
#define TABLE_STATUS_SQL  "select /*+ leading(a) no_use_nl(ts)*/" \
                    "cast( coalesce(ts.row_cnt,0) as unsigned) as table_rows," \
                    "cast( coalesce(ts.data_size,0) as unsigned) as data_length," \
                    "a.gmt_create as create_time," \
                    "a.gmt_modified as update_time " \
                    "from " \
                    "(" \
                    "select " \
                           "database_id," \
                           "table_id," \
                           "table_name," \
                           "table_type," \
                           "gmt_create," \
                           "gmt_modified " \
                    "from oceanbase.__all_table) a " \
                    "join oceanbase.__all_database b " \
                    "on a.database_id = b.database_id " \
                    "left join (" \
                      "select " \
                             "table_id," \
                             "row_cnt," \
                             "avg_row_len," \
                             "row_cnt * avg_row_len as data_size " \
                      "from oceanbase.__all_table_stat " \
                      "where partition_id = -1 or partition_id = table_id) ts " \
                    "on a.table_id = ts.table_id " \
                    "and a.table_type in (0, 1, 2, 3, 4) " \
                    "and b.database_name != '__recyclebin' " \
                    "and b.in_recyclebin = 0 " \
                    "and 0 = sys_privilege_check('table_acc', b.database_name, a.table_name) " \
                    "where a.table_id = %" PRId64 " "

ObShowTableStatus::ObShowTableStatus()
    : ShowTableIterator(),
      sql_proxy_(NULL),
      database_id_(OB_INVALID_ID),
      table_schemas_(),
      table_schema_idx_(0),
      seq_values_(),
      tables_statistics_(),
      option_buf_(NULL)
{
}

ObShowTableStatus::~ObShowTableStatus()
{
}

int ObShowTableStatus::inner_open()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(NULL == schema_guard_
                  || NULL == allocator_)) {
    ret = OB_NOT_INIT;
    SERVER_LOG(WARN, "data member doesn't init", K(ret), K(schema_guard_), K(allocator_));
  } else if (OB_UNLIKELY(NULL == (option_buf_ = static_cast<char *>(allocator_->alloc(MAX_TABLE_STATUS_CREATE_OPTION_LENGTH))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    SERVER_LOG(ERROR, "fail to alloc memory", K(ret));
  } else {
    //get database_id
    ObRowkey start_key;
    ObRowkey end_key;
    for (int64_t i = 0; OB_SUCC(ret) && !is_valid_id(database_id_) && i < key_ranges_.count(); ++i) {
      start_key.reset();
      end_key.reset();
      start_key = key_ranges_.at(i).start_key_;
      end_key = key_ranges_.at(i).end_key_;
      const ObObj *start_key_obj_ptr = start_key.get_obj_ptr();
      const ObObj *end_key_obj_ptr = end_key.get_obj_ptr();
      if (start_key.get_obj_cnt() > 0 && start_key.get_obj_cnt() == end_key.get_obj_cnt()) {
        if (OB_UNLIKELY(NULL == start_key_obj_ptr || NULL == end_key_obj_ptr)) {
          ret = OB_ERR_UNEXPECTED;
          SERVER_LOG(ERROR, "key obj ptr is NULL", K(ret), K(start_key_obj_ptr), K(end_key_obj_ptr));
        } else if (start_key_obj_ptr[0] == end_key_obj_ptr[0]
                   && ObIntType == start_key_obj_ptr[0].get_type()) {
          database_id_ = start_key_obj_ptr[0].get_int();
        }
      }
    }//for
    if (OB_SUCC(ret)) {
      if (OB_UNLIKELY(!is_valid_id(database_id_))) {
        // FIXME(tingshuai.yts): Temporarily set to display this error message, which will only occur when directly querying this virtual table
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "select a table which is used for show clause");
      } else {
        if (OB_FAIL(schema_guard_->get_table_schemas_in_database(database_id_,
                                                               table_schemas_))) {
        } else if (table_schemas_.empty()) {
          // do nothing
        } else if (OB_FAIL(seq_values_.create(FETCH_SEQ_NUM_ONCE,
                                              ObModIds::OB_AUTOINCREMENT,
                                              ObModIds::OB_AUTOINCREMENT))) {
        } else if (OB_FAIL(tables_statistics_.create(table_schemas_.count(), "TableStat", "TableStat"))) {
        } else {
          bool fetch_inc = false;
          bool fetch_stat = false;
          for (int64_t i = 0; OB_SUCC(ret) && (!fetch_inc || !fetch_stat) && i < output_column_ids_.count(); ++i) {
            uint64_t col_id = output_column_ids_.at(i);
            switch(col_id) {
              case AUTO_INCREMENT: {
                if (!fetch_inc) {
                  if (OB_FAIL(get_sequence_value())) {
                  } else {
                    fetch_inc = true;
                  }
                }
                break;
              }
              case TABLE_VERSION:
              case ROWS:
              case AVG_ROW_LENGTH:
              case DATA_LENGTH:
              case CREATE_TIME:
              case UPDATE_TIME:
              case CHECKSUM: {
                if (!fetch_stat) {
                  if (OB_FAIL(get_table_stats())) {
                  }
                  fetch_stat = true;
                }
                break;
              }
              default: {
                break;//do nothing
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObShowTableStatus::get_sequence_value()
{
  int ret = OB_SUCCESS;
  ObArray<AutoincKey> autoinc_keys;
  ObArray<int64_t> autoinc_versions;
  int64_t autoinc_version = OB_INVALID_VERSION;
  AutoincKey key;
  for(int64_t i = 0; OB_SUCC(ret) && i < table_schemas_.count(); ++i) {
    const ObTableSchema *table_schema = table_schemas_.at(i);
    if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "table schema is NULL", K(ret), K(i), K(database_id_));
    } else if (table_schema->get_autoinc_column_id() != 0) {
      key.reset();
      key.table_id_  = table_schema->get_table_id();
      key.column_id_ = table_schema->get_autoinc_column_id();
      autoinc_version = table_schema->get_truncate_version();
      if (OB_FAIL(autoinc_keys.push_back(key))) {
      } else if (OB_FAIL(autoinc_versions.push_back(autoinc_version))) {
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (autoinc_keys.count() != autoinc_versions.count()) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "autokeys count is not equal to truncate versions count", KR(ret),
          K(autoinc_keys.count()), K(autoinc_versions.count()));
    } else if (OB_FAIL(share::ObAutoincrementService::get_instance().get_sequence_values(
              autoinc_keys, autoinc_versions, seq_values_))) {
    }
  }
  return ret;
}

int ObShowTableStatus::get_table_stats()
{
  int ret = OB_SUCCESS;
  for(int64_t i = 0; OB_SUCC(ret) && i < table_schemas_.count(); ++i) {
    const ObTableSchema *table_schema = table_schemas_.at(i);
    if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "table schema is NULL", K(ret), K(i), K(database_id_));
    } else {
      TableStatistics tab_stat;
      ObSqlString sql;
      if (OB_ISNULL(session_) || OB_ISNULL(sql_proxy_) || !sql_proxy_->is_inited()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(sql.append_fmt(TABLE_STATUS_SQL, table_schema->get_table_id()))) {
      } else {
        SMART_VAR(ObMySQLProxy::MySQLResult, res) {
          sqlclient::ObMySQLResult *result = NULL;
          if (OB_FAIL(sql_proxy_->read(res, sql.ptr()))) {
          } else if (OB_ISNULL(result = res.get_result())) {
            ret = OB_ERR_UNEXPECTED;
          }
          while (OB_SUCC(ret)) {
            if (OB_FAIL(result->next())) {
              if (OB_ITER_END == ret) {
                ret = OB_SUCCESS;
                break;
              } else {
              }
            } else {
              int64_t default_time = 0;
              int64_t time = 0;
              common::ObTimeZoneInfoWrap tz_info_wrap;
              GET_TIMESTAMP_COL_BY_NAME_IGNORE_NULL_WITH_DEFAULT_VALUE(
                    result->get_timestamp, "create_time", time,
                    default_time, tz_info_wrap.get_time_zone_info());
              tab_stat.set_create_time(time);
              GET_TIMESTAMP_COL_BY_NAME_IGNORE_NULL_WITH_DEFAULT_VALUE(
                    result->get_timestamp, "update_time", time,
                    default_time, tz_info_wrap.get_time_zone_info());
              tab_stat.set_update_time(time);
              EXTRACT_UINT_FIELD_TO_CLASS_MYSQL(*result, table_rows, tab_stat, int64_t);
              EXTRACT_UINT_FIELD_TO_CLASS_MYSQL(*result, data_length, tab_stat, int64_t);
            }
          }
        }
        if (OB_SUCC(ret)) {
          if (OB_FAIL(tables_statistics_.set_refactored(table_schema->get_table_id(), tab_stat))) {
            if (ret == OB_HASH_EXIST) {
              ret = OB_SUCCESS;
              LOG_WARN("the table stat is already fetched", K(table_schema->get_table_id()), K(tab_stat));
            } else {
            }
          }
        }
        LOG_TRACE("succeed to get table stats", K(table_schema->get_table_id()), K(tab_stat));
      }
    }
  }
  return ret;
}

void ObShowTableStatus::reset()
{
  session_ = NULL;
  sql_proxy_ = NULL;
  database_id_ = OB_INVALID_ID;
  table_schemas_.reset();
  table_schema_idx_ = 0;
  seq_values_.reuse();
  tables_statistics_.reuse();
  option_buf_ = NULL;
  ObVirtualTableIterator::reset();
}

int ObShowTableStatus::read_next_visible_table()
{
  int ret = OB_SUCCESS;
  ObObj *cells = NULL;
  const int64_t col_count = output_column_ids_.count();
  ObString database_name;
  if (OB_UNLIKELY(NULL == allocator_
                  || NULL == schema_guard_
                  || NULL == session_
                  || NULL == (cells = cur_row_.cells_)
                  || NULL == option_buf_
                  || !is_valid_id(database_id_))) {
    ret = OB_NOT_INIT;
    SERVER_LOG(WARN, "data member dosen't init", K(ret), K(allocator_), K(schema_guard_),
               K(session_), K(cells), K(option_buf_), K(database_id_));
  } else {
    ObSchemaPrinter schema_printer(*schema_guard_);
    const ObDatabaseSchema *db_schema = NULL;
    if (OB_FAIL(schema_guard_->get_database_schema( database_id_, db_schema))) {
    } else if (OB_ISNULL(db_schema)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "db_schema should not be null", K(ret), K_(database_id));
    } else {
      database_name = db_schema->get_database_name_str();
      TableStatistics tstat;
      AutoincKey key;
      ret = next_visible_table(table_schemas_, table_schema_idx_, database_id_, database_name, false,
          [&](const ObTableSchema &table) {
        int ret = OB_SUCCESS;
        int stat_ret = OB_SUCCESS;
        tstat.reset();
        if (tables_statistics_.created()) {
          stat_ret = tables_statistics_.get_refactored(table.get_table_id(), tstat);
          if (OB_UNLIKELY(OB_SUCCESS != stat_ret && OB_HASH_NOT_EXIST != stat_ret)) {
            ret = stat_ret;
            SERVER_LOG(WARN, "fail to get table stat", K(stat_ret), K(ret), "table_schema->get_table_id()", table.get_table_id());
          }
        }
        if (OB_SUCC(ret)) {
          ret = fill_show_table_columns(cells, col_count, database_id_, table,
              [&](uint64_t col_id, ObObj &cell, int64_t index) {
            int ret = OB_SUCCESS;
            switch (col_id) {
              case ENGINE: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  // ENGINE is accepted only as MySQL-compatible syntax. Keep
                  // SHOW TABLE STATUS consistent with the historical server
                  // behavior instead of exposing a per-table engine value.
                  cell.set_varchar(ObString::make_string("oceanbase"));
                  cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                }
                break;
              }
              case TABLE_VERSION: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_uint64(0);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case ROW_FORMAT: {//use compress function instead
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (ObStoreFormat::is_store_format_valid(table.get_store_format())) {
                    cell.set_varchar(ObString::make_string(ObStoreFormat::get_store_format_name(table.get_store_format())));
                    cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case ROWS: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_int(tstat.row_count_);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case AVG_ROW_LENGTH: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    if (0 == tstat.row_count_) {
                      cell.set_int(0);
                    } else {
                      cell.set_int(tstat.data_size_ / tstat.row_count_);
                    }
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case DATA_LENGTH: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_int(tstat.data_size_);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case MAX_DATA_LENGTH: {//TODO
                cell.set_null();
                break;
              }
              case INDEX_LENGTH: {//TODO
                cell.set_null();
                break;
              }
              case DATA_FREE: {//TODO
                cell.set_null();
                break;
              }
              case AUTO_INCREMENT: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  uint64_t auto_increment = 0;
                  int err = OB_SUCCESS;
                  key.reset();


                  key.table_id_  = table.get_table_id();
                  key.column_id_ = table.get_autoinc_column_id();
                  err = seq_values_.get_refactored(key, auto_increment);
                  if (OB_UNLIKELY(OB_SUCCESS != err && OB_HASH_NOT_EXIST != err)) {
                    ret = OB_ERR_UNEXPECTED;
                    SERVER_LOG(WARN, "failed to get seq value", K(ret));
                  } else {
                    if (OB_HASH_NOT_EXIST == err) {
                      cell.set_null();
                    } else {
                      cell.set_uint64(auto_increment);
                    }
                  }
                }
                break;
              }
              case CREATE_TIME: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_timestamp(tstat.create_time_);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case UPDATE_TIME: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_timestamp(tstat.update_time_);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case CHECK_TIME: {
                cell.set_null();
                break;
              }
              case COLLATION: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (CS_TYPE_INVALID != table.get_collation_type()) {
                    cell.set_varchar(ObString::make_string(ObCharset::collation_name(table.get_collation_type())));
                    cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case CHECKSUM: {
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_SUCCESS == stat_ret) {
                    cell.set_int(0);
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case CREATE_OPTIONS: {
                int64_t pos = 0;
                memset(option_buf_, 0, MAX_TABLE_STATUS_CREATE_OPTION_LENGTH);
                if (table.is_user_view()) {
                  cell.set_null();
                } else {
                  if (OB_FAIL(schema_printer.print_table_definition_table_options(table,
                                                                                  option_buf_,
                                                                                  MAX_TABLE_STATUS_CREATE_OPTION_LENGTH,
                                                                                  pos,
                                                                                  true))) {
                  } else if (strlen(option_buf_) > 0) {
                    cell.set_varchar(ObString::make_string(option_buf_));
                    cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                  } else {
                    cell.set_null();
                  }
                }
                break;
              }
              case COMMENT: {
                //For the comment column, MySQL displays normally for both system view and base table; while user view only displays VIEW
                if (table.is_user_view()) {
                  cell.set_varchar(ObString::make_string("VIEW"));
                  cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                } else {
                  if (table.get_comment_str().length() > 0) {
                    cell.set_varchar(table.get_comment_str());
                    cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                  } else {
                    cell.set_varchar(ObString::make_string(""));
                    cell.set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
                  }
                }
                break;
              }
              default:
                ret = invalid_show_table_column(col_id, index);
                break;
            }
            return ret;
          });
        }
        return ret;
      });
    }
  }
  return ret;
}

}/* ns observer*/
}/* ns oceanbase */
