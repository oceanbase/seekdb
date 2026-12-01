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

#pragma once

#include "observer/virtual_table/ob_virtual_table_iterator.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_table_schema.h"
#include "sql/session/ob_sql_session_info.h"

namespace oceanbase
{
namespace observer
{

class ShowTableIterator : public common::ObVirtualTableIterator
{
public:
  int inner_get_next_row(common::ObNewRow *&row) override
  {
    return get_current_row(row, [this]() { return read_next_visible_table(); });
  }

protected:
  virtual int read_next_visible_table() = 0;

  template <typename Schemas, typename Fill>
  int next_visible_table(const Schemas &schemas, int64_t &index, uint64_t database_id,
                         const common::ObString &database_name, bool exclude_hidden_tables, Fill fill)
  {
    int ret = common::OB_SUCCESS;
    bool allow = false;
    share::schema::ObSessionPrivInfo priv_info;
    do {
      allow = true;
      if (OB_UNLIKELY(index < 0)) {
        ret = common::OB_ERR_UNEXPECTED;
        SERVER_LOG(WARN, "invalid table_schema_idx_", K(ret), "table_schema_idx_", index);
      } else if (index >= schemas.count()) {
        ret = common::OB_ITER_END;
        index = 0;
      } else {
        const auto *table = schemas.at(index);
        if (OB_ISNULL(table)) {
          ret = common::OB_ERR_UNEXPECTED;
          SERVER_LOG(WARN, "table schema is NULL", K(ret), "table_schema_idx_", index, "database_id_", database_id);
        } else if (OB_FAIL(fill(*table))) {
        } else if (!is_show_table(*table)
                   || (exclude_hidden_tables && (table->is_ctas_tmp_table() || table->is_user_hidden_table()))) {
          allow = false;
        } else {
          priv_info.reset();
          if (OB_FAIL(session_->get_session_priv_info(priv_info))) {
          } else if (OB_FAIL(schema_guard_->check_table_show(priv_info, session_->get_enable_role_array(),
                                                            database_name, table->get_table_name_str(), allow))) {
          }
        }
        ++index;
      }
    } while (!allow && OB_SUCC(ret));
    return ret;
  }

  enum ShowTableColumn {
    DATABASE_ID = common::OB_APP_MIN_COLUMN_ID,
    TABLE_NAME,
    TABLE_TYPE,
  };

  int invalid_show_table_column(uint64_t column_id, int64_t index) const
  {
    const int ret = common::OB_ERR_UNEXPECTED;
    SERVER_LOG(WARN, "invalid column id", K(ret), "cell_idx", static_cast<uint64_t>(index),
               "j", index, K(output_column_ids_), "col_id", column_id);
    return ret;
  }

  template <typename FillExtraColumn>
  int fill_show_table_columns(common::ObObj *cells, int64_t col_count, uint64_t database_id,
                              const share::schema::ObSimpleTableSchemaV2 &table, FillExtraColumn fill_extra)
  {
    int ret = common::OB_SUCCESS;
    for (int64_t i = 0; OB_SUCC(ret) && i < col_count; ++i) {
      const uint64_t column_id = output_column_ids_.at(i);
      common::ObObj &cell = cells[i];
      switch (column_id) {
        case DATABASE_ID:
          cell.set_int(database_id);
          break;
        case TABLE_NAME:
          cell.set_varchar(table.get_table_name_str());
          cell.set_collation_type(common::ObCharset::get_default_collation(common::ObCharset::get_default_charset()));
          break;
        case TABLE_TYPE:
          cell.set_varchar(common::ObString::make_string(common::is_mysql_database_id(table.get_database_id())
              ? (table.is_user_view() ? "VIEW" : "BASE TABLE")
              : share::schema::ob_mysql_table_type_str(table.get_table_type())));
          cell.set_collation_type(common::ObCharset::get_default_collation(common::ObCharset::get_default_charset()));
          break;
        default:
          ret = fill_extra(column_id, cell, i);
          break;
      }
    }
    return ret;
  }

private:
  static bool is_show_table(const share::schema::ObSimpleTableSchemaV2 &table)
  {
    return table.is_user_table() || table.is_sys_table() || table.is_view_table()
        || common::is_information_schema_database_id(table.get_database_id())
        || common::is_mysql_database_id(table.get_database_id());
  }
};

}  // namespace observer
}  // namespace oceanbase
