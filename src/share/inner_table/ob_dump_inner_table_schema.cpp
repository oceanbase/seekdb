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

#include <inttypes.h>
#include "ob_dump_inner_table_schema.h"
#include "common/ob_hex_utils_base.h"
#include "share/inner_table/ob_inner_table_schema.h"
#include "share/schema/ob_schema_utils.h"
#include "share/ob_dml_sql_splicer.h"
#include "share/schema/ob_table_sql_service.h"
#include "rust/table_access.h"

#define USING_LOG_PREFIX RS

namespace oceanbase
{
namespace share
{
using namespace schema;

///////////////////////////////////////////////////////////////////////////////////////////
// the following code should be the same with python code in generate_inner_table_schema.py
int ObDumpInnerTableSchemaUtils::upper(ObSqlString &str)
{
  int ret = OB_SUCCESS;
  ObSqlString tmp;
  ObString raw = str.string();
  for (int64_t i = 0; OB_SUCC(ret) && i < raw.length(); i++) {
    if (raw[i] >= 'a' && raw[i] <= 'z') {
      OZ (tmp.append_fmt("%c", raw[i] - 'a' + 'A'));
    } else {
      OZ (tmp.append_fmt("%c", raw[i]));
    }
  }
  OZ (str.assign(tmp));
  return ret;
}

int ObDumpInnerTableSchemaUtils::replace(ObSqlString &str, const char a, const char b) 
{
  int ret = OB_SUCCESS;
  ObSqlString tmp;
  ObString raw = str.string();
  for (int64_t i = 0; OB_SUCC(ret) && i < raw.length(); i++) {
    if (raw[i] == a) {
      OZ (tmp.append_fmt("%c", b));
    } else {
      OZ (tmp.append_fmt("%c", raw[i]));
    }
  }
  OZ (str.assign(tmp));
  return ret;
}

int ObDumpInnerTableSchemaUtils::lstrip(ObSqlString &str, const char c)
{
  int ret = OB_SUCCESS;
  int remove = true;
  ObSqlString tmp;
  ObString raw = str.string();
  for (int64_t i = 0; OB_SUCC(ret) && i < raw.length(); i++) {
    if (raw[i] == c && remove) {
    } else {
      remove = false;
      OZ (tmp.append_fmt("%c", raw[i]));
    }
  }
  OZ (str.assign(tmp));
  return ret;
}

int ObDumpInnerTableSchemaUtils::rstrip(ObSqlString &str, const char c)
{
  int ret = OB_SUCCESS;
  int remove = true;
  ObSqlString tmp;
  ObString raw = str.string();
  for (int64_t i = 0; OB_SUCC(ret) && i < raw.length() && remove; i++) {
    if (raw[raw.length() - 1 - i] == c) {
    } else {
      OZ (tmp.assign(str.ptr(), raw.length() - i));
      remove = false;
    }
  }
  OZ (str.assign(tmp));
  return ret;
}

int ObDumpInnerTableSchemaUtils::strip(ObSqlString &str, const char c)
{
  int ret = OB_SUCCESS;
  OZ (lstrip(str, c));
  OZ (rstrip(str, c));
  return ret;
}

int ObDumpInnerTableSchemaUtils::table_name2tid(const ObString &table_name, ObSqlString &tid)
{
  int ret = OB_SUCCESS;
  ObSqlString tmp;
  OZ (tmp.assign(table_name));
  OZ (replace(tmp, '$', '_'));
  OZ (upper(tmp));
  OZ (strip(tmp, '_'));
  OZ (tid.append("OB_"));
  OZ (tid.append(tmp.string()));
  OZ (tid.append("_TID"));
  return ret;
}

int ObDumpInnerTableSchemaUtils::table_name2tname(const ObString &table_name, ObSqlString &tname)
{
  int ret = OB_SUCCESS;
  ObSqlString tmp;
  OZ (tmp.assign(table_name));
  OZ (replace(tmp, '$', '_'));
  OZ (upper(tmp));
  OZ (strip(tmp, '_'));
  OZ (tname.append("OB_"));
  OZ (tname.append(tmp.string()));
  OZ (tname.append("_TNAME"));
  return ret;
}

///////////////////////////////////////////////////////////////////////////////////////////

int ObInnerTableSchemaDumper::get_schema_pointers_(
    ObIArray<schema::ObTableSchema *> &schema_ptrs)
{
  int ret = OB_SUCCESS;
  schema_ptrs.reset();
  for (int64_t i = 0; OB_SUCC(ret) && i < schemas_.count(); i++) {
    if (OB_FAIL(schema_ptrs.push_back(&schemas_.at(i)))) {
    }
  }
  return ret;
}

int ObInnerTableSchemaDumper::get_inner_table_schema_info(ObIArray<ObLoadInnerTableSchemaInfo> &infos)
{
  return get_inner_table_schema_info_(infos, nullptr);
}

int ObInnerTableSchemaDumper::get_catalog_row_groups(ObIArray<ObLoadInnerTableSchemaInfo> &infos,
    rust::Slice<const table_access::BuiltinColumnDefaults> defaults)
{
  return get_inner_table_schema_info_(infos, &defaults);
}

int ObInnerTableSchemaDumper::get_inner_table_schema_info_(ObIArray<ObLoadInnerTableSchemaInfo> &infos,
    const rust::Slice<const table_access::BuiltinColumnDefaults> *defaults)
{
  int ret = OB_SUCCESS;
  ObArray<schema::ObTableSchema *> schema_ptrs;
  ObLoadInnerTableSchemaInfo info, info_history;
  auto *legacy_history = nullptr == defaults ? &info_history : nullptr;
  infos.reset();
  if (OB_FAIL(get_schema_pointers_(schema_ptrs))) {
  } else if (nullptr == defaults && (OB_FAIL(get_all_core_table_info_(schema_ptrs, info))
      || OB_FAIL(infos.push_back(info)) || OB_FAIL(get_all_ddl_operation_info_(schema_ptrs, info))
      || OB_FAIL(infos.push_back(info)))) {
  } else if (OB_FAIL(get_all_table_info_(schema_ptrs, info, legacy_history))) {
  } else if (OB_FAIL(infos.push_back(info))) {
  } else if (nullptr != legacy_history && OB_FAIL(infos.push_back(info_history))) {
  } else if (OB_FAIL(get_all_column_info_(schema_ptrs, info, legacy_history, defaults))) {
  } else if (OB_FAIL(infos.push_back(info))) {
  } else if (nullptr != legacy_history && OB_FAIL(infos.push_back(info_history))) {
  }
  return ret;
}

namespace
{
class CatalogLoadInfo
{
public:
  int add(uint64_t source_id, BootstrapCatalogFields &fields)
  {
    int ret = OB_SUCCESS;
    BootstrapCatalogRow row{};
    if (OB_FAIL(fields.copy_row(row))) {
    } else if (OB_FAIL(rows_.push_back(row))) {
    } else if (OB_FAIL(source_ids_.push_back(source_id))) {
    }
    return ret;
  }

  int finish(uint64_t target_id, const ObIArray<ObTableSchema> &schemas,
      ObIAllocator &allocator, ObLoadInnerTableSchemaInfo &info) const
  {
    int ret = OB_SUCCESS;
    const ObTableSchema *target = nullptr;
    ObArrayWrap<uint64_t> source_ids;
    ObArrayWrap<BootstrapCatalogRow> rows;
    for (int64_t i = 0; nullptr == target && i < schemas.count(); ++i) {
      if (schemas.at(i).get_table_id() == target_id) {
        target = &schemas.at(i);
      }
    }
    if (OB_ISNULL(target) || rows_.count() != source_ids_.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(rows.allocate_array(allocator, rows_.count()))) {
    } else if (OB_FAIL(source_ids.allocate_array(allocator, source_ids_.count()))) {
    } else {
      for (int64_t i = 0; i < rows_.count(); ++i) {
        rows.at(i) = rows_.at(i);
        source_ids.at(i) = source_ids_.at(i);
      }
      info = ObLoadInnerTableSchemaInfo(target_id, schemas, *target, source_ids.get_data(), rows.get_data(), rows.count());
    }
    return ret;
  }

private:
  ObArray<uint64_t> source_ids_;
  ObArray<BootstrapCatalogRow> rows_;
};
}

int ObInnerTableSchemaDumper::get_all_table_info_(const ObIArray<ObTableSchema *> &schema_ptrs,
    ObLoadInnerTableSchemaInfo &info, ObLoadInnerTableSchemaInfo *info_history)
{
  int ret = OB_SUCCESS;
  BootstrapCatalogFields fields(allocator_);
  CatalogLoadInfo current;
  CatalogLoadInfo history;
  for (int64_t i = 0; OB_SUCC(ret) && i < schema_ptrs.count(); ++i) {
    const ObTableSchema *table = schema_ptrs.at(i);
    fields.reset();
    if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObTableSqlService::gen_bootstrap_table_fields(*table, fields))) {
    } else if ((nullptr == info_history || !is_core_table(table->get_table_id()))
        && OB_FAIL(current.add(table->get_table_id(), fields))) {
    } else if (nullptr != info_history && (OB_FAIL(fields.add_column("is_deleted", 0))
        || OB_FAIL(history.add(table->get_table_id(), fields)))) {
    }
  }
  if (FAILEDx(current.finish(OB_ALL_TABLE_TID, schemas_, allocator_, info))) {
  } else if (nullptr != info_history && OB_FAIL(history.finish(OB_ALL_TABLE_HISTORY_TID, schemas_, allocator_, *info_history))) {
  }
  return ret;
}

int ObInnerTableSchemaDumper::get_all_column_info_(const ObIArray<ObTableSchema *> &schema_ptrs,
    ObLoadInnerTableSchemaInfo &info, ObLoadInnerTableSchemaInfo *info_history,
    const rust::Slice<const table_access::BuiltinColumnDefaults> *defaults)
{
  int ret = OB_SUCCESS;
  BootstrapCatalogFields fields(allocator_);
  CatalogLoadInfo current;
  CatalogLoadInfo history;
  size_t position = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < schema_ptrs.count(); ++i) {
    const ObTableSchema *table = schema_ptrs.at(i);
    if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (auto iter = table->column_begin(); OB_SUCC(ret) && iter != table->column_end(); ++iter) {
        fields.reset();
        if (OB_ISNULL(iter) || OB_ISNULL(*iter)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (nullptr != defaults && position >= defaults->size()) {
          ret = OB_INVALID_ARGUMENT;
        } else if (OB_FAIL(nullptr == defaults
            ? ObTableSqlService::gen_bootstrap_column_fields(**iter, fields)
            : ObTableSqlService::gen_builtin_column_fields(**iter, (*defaults)[position++], fields))) {
        } else if ((nullptr == info_history || !is_core_table(table->get_table_id()))
            && OB_FAIL(current.add(table->get_table_id(), fields))) {
        } else if (nullptr != info_history && (OB_FAIL(fields.add_column("is_deleted", 0))
            || OB_FAIL(history.add(table->get_table_id(), fields)))) {
        }
      }
    }
  }
  if (OB_SUCC(ret) && nullptr != defaults && position != defaults->size()) {
    ret = OB_INVALID_ARGUMENT;
  }
  if (FAILEDx(current.finish(OB_ALL_COLUMN_TID, schemas_, allocator_, info))) {
  } else if (nullptr != info_history && OB_FAIL(history.finish(OB_ALL_COLUMN_HISTORY_TID, schemas_, allocator_, *info_history))) {
  }
  return ret;
}

int ObInnerTableSchemaDumper::get_all_ddl_operation_info_(const ObIArray<schema::ObTableSchema *> &schema_ptrs,
    ObLoadInnerTableSchemaInfo &info)
{
  int ret = OB_SUCCESS;
  const int64_t count = schema_ptrs.count();
  ObArrayWrap<uint64_t> table_ids;
  ObArrayWrap<DdlOperationBootstrapRow> rows;
  DdlJournalVersions journal_versions;
  if (OB_FAIL(table_ids.allocate_array(allocator_, count))) {
  } else if (OB_FAIL(rows.allocate_array(allocator_, count))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    const ObTableSchema *table = schema_ptrs.at(i);
    if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      journal_versions.observe(*table);
      ObSchemaOperationType op_type;
      if (table->is_index_table()) {
        op_type = table->is_global_index_table() ? OB_DDL_CREATE_GLOBAL_INDEX : OB_DDL_CREATE_INDEX;
      } else if (table->is_view_table()) {
        op_type = OB_DDL_CREATE_VIEW;
      } else {
        op_type = OB_DDL_CREATE_TABLE;
      }
      table_ids.at(i) = table->get_table_id();
      rows.at(i) = {table->get_schema_version(), static_cast<int64_t>(table->get_database_id()),
          static_cast<int64_t>(table->get_table_id()), op_type};
    }
  }
  if (OB_SUCC(ret)) {
    if (!journal_versions.valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      info = ObLoadInnerTableSchemaInfo(journal_versions, table_ids.get_data(), rows.get_data(), count);
    }
  }
  return ret;
}

int ObInnerTableSchemaDumper::get_all_core_table_info_(const ObIArray<schema::ObTableSchema *> &schema_ptrs,
    ObLoadInnerTableSchemaInfo &info)
{
  int ret = OB_SUCCESS;
  ObDMLSqlSplicer dml;
  ObCoreTableLoadInfoConstructor table_constructor(OB_ALL_TABLE_HISTORY_TNAME, allocator_);
  ObCoreTableLoadInfoConstructor column_constructor(OB_ALL_COLUMN_HISTORY_TNAME, allocator_);
  ObMergeLoadInfoConstructor constructor(allocator_);
  for (int64_t i = 0; i < schema_ptrs.count() && OB_SUCC(ret); i++) {
    ObTableSchema *table = nullptr;
    dml.reset();
    if (OB_ISNULL(table = schema_ptrs.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!is_core_table(table->get_table_id())) {
    } else if (OB_FAIL(ObTableSqlService::gen_table_dml_without_check(*table,
            false, dml, true/*is_history*/))) {
    } else if (OB_FAIL(dml.add_column("is_deleted", 0))) {
    } else if (OB_FAIL(table_constructor.add_lines(table->get_table_id(), dml))) {
    } else {
      for (ObTableSchema::const_column_iterator iter = table->column_begin();
          OB_SUCC(ret) && iter != table->column_end(); ++iter) {
        dml.reset();
        if (OB_ISNULL(iter) || OB_ISNULL(*iter)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(ObTableSqlService::gen_column_dml_without_check(**iter,
                dml, true/*is_history*/))) {
        } else if (OB_FAIL(dml.add_column("is_deleted", 0))) {
        } else if (OB_FAIL(column_constructor.add_lines(table->get_table_id(), dml))) {
        }
      }
    }
  }
  if (FAILEDx(constructor.add_constructor(table_constructor))) {
  } else if (OB_FAIL(constructor.add_constructor(column_constructor))) {
  } else if (OB_FAIL(constructor.get_load_info(info))) {
  }
  return ret;
}

int ObLoadInnerTableSchemaInfoConstructor::get_load_info(ObLoadInnerTableSchemaInfo &info)
{
  int ret = OB_SUCCESS;
  ObArrayWrap<uint64_t> table_ids;
  ObArrayWrap<CoreTableBootstrapRow> rows;
  if (core_rows_.count() != table_ids_.count()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(table_ids.allocate_array(allocator_, table_ids_.count()))) {
  } else if (OB_FAIL(rows.allocate_array(allocator_, core_rows_.count()))) {
  } else {
    for (int64_t i = 0; i < rows.count(); ++i) {
      table_ids.at(i) = table_ids_.at(i);
      rows.at(i) = core_rows_.at(i);
    }
    info = ObLoadInnerTableSchemaInfo(table_ids.get_data(), rows.get_data(), rows.count());
  }
  return ret;
}

int ObCoreTableLoadInfoConstructor::add_lines(const uint64_t table_id, ObDMLSqlSplicer &splicer)
{
  int ret = OB_SUCCESS;
  ObArray<ObCoreTableProxy::UpdateCell> cells;
  if (OB_FAIL(splicer.splice_core_cells(store_cell_, cells))) {
  } else {
    row_id_++;
    for (int64_t i = 0; i < cells.count() && OB_SUCC(ret); i++) {
      const auto &cell = cells.at(i).cell_;
      if (OB_FAIL(core_rows_.push_back({core_table_name_, row_id_, cell.name_, cell.value_}))) {
      } else if (OB_FAIL(table_ids_.push_back(table_id))) {
      }
    }
  }
  return ret;
}

int ObCoreTableLoadInfoConstructor::DumpCoreTableStoreCell::store_cell(
    const ObCoreTableCell &src, ObCoreTableCell &dest)
{
  int ret = OB_SUCCESS;
  dest.is_hex_value_ = false;
  if (!src.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ob_write_string(allocator_, src.name_, dest.name_))) {
  } else if (src.is_hex_value_) {
    // The shared schema serializer formats binary values as X'...'.
    const int32_t length = src.value_.length();
    const char *literal = src.value_.ptr();
    char *decoded = nullptr;
    int64_t decoded_length = 0;
    if (OB_ISNULL(literal) || length < 3 || (length - 3) % 2 != 0
        || literal[0] != 'X' || literal[1] != 0x27 || literal[length - 1] != 0x27) {
      ret = OB_ERR_UNEXPECTED;
    } else if (length == 3) {
      dest.value_.assign_ptr("", 0);
    } else if (OB_FAIL(ObHexUtilsBase::unhex(ObString(length - 3, literal + 2), allocator_,
                       decoded, decoded_length))) {
    } else if (OB_ISNULL(decoded) || decoded_length != (length - 3) / 2) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      dest.value_.assign_ptr(decoded, static_cast<int32_t>(decoded_length));
    }
  } else if (nullptr != src.value_.ptr() && src.value_.empty()) {
    dest.value_.assign_ptr("", 0);
  } else {
    ret = ob_write_string(allocator_, src.value_, dest.value_);
  }
  return ret;
}

int ObMergeLoadInfoConstructor::add_constructor(const ObLoadInnerTableSchemaInfoConstructor &constructor)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(core_rows_.push_back(constructor.get_core_rows()))) {
  } else if (OB_FAIL(table_ids_.push_back(constructor.get_table_ids()))) {
  }
  return ret;
}

}
}
