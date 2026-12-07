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
#ifndef OCEANBASE_SHARE_INNER_TABLE_OB_LOAD_INNER_TABLE_SCHEMA_H_
#define OCEANBASE_SHARE_INNER_TABLE_OB_LOAD_INNER_TABLE_SCHEMA_H_

#include <type_traits>
#include "ob_inner_table_schema.h"
#include "common/object/ob_object.h"
#include "lib/container/ob_se_array.h"
#include "share/ob_core_table_cells.h"

namespace oceanbase::table_access { struct WriteField; }

namespace oceanbase
{
namespace transaction
{
class ObTxDesc;
}
namespace share
{
struct DdlOperationBootstrapRow
{
  int64_t schema_version;
  int64_t database_id;
  int64_t table_id;
  int64_t operation_type;
};

namespace schema
{
class ObTableSchema;
}
// Versions of the two physical tablets in one published bootstrap catalog.
struct DdlJournalVersions
{
  int64_t data = OB_INVALID_VERSION;
  int64_t index = OB_INVALID_VERSION;
  void observe(const schema::ObTableSchema &table);
  bool valid() const { return data > 0 && index > 0; }
};
class ObRealUInt64;

struct BootstrapCatalogField
{
  const char *name;
  common::ObObj value;
};

struct BootstrapCatalogRow
{
  const BootstrapCatalogField *fields;
  int64_t count;
};

class BootstrapCatalogFields
{
public:
  explicit BootstrapCatalogFields(common::ObIAllocator &allocator) : allocator_(allocator) {}
  template <typename T>
  int add_column(const char *name, T value)
  {
    static_assert(std::is_integral_v<T> || std::is_enum_v<T>);
    common::ObObj object;
    object.set_int(static_cast<int64_t>(value));
    return fields_.push_back({name, object});
  }
  int add_column(const char *name, const ObRealUInt64 &value);
  int add_column(const char *name, const common::ObHexEscapeSqlStr &value);
  int add_column(const char *name, const common::ObString &value)
  {
    return add_column(name, common::ObHexEscapeSqlStr(value));
  }
  int add_column(const char *name, const char *value)
  {
    return add_column(name, common::ObString::make_string(value));
  }
  template <typename T>
  int add_pk_column(const char *name, const T &value) { return add_column(name, value); }
  int add_gmt_create(int64_t now = -1)
  {
    return now > 0 ? add_raw_time_column("gmt_create", now) : add_clock("gmt_create");
  }
  int add_gmt_modified(int64_t now = -1)
  {
    return now > 0 ? add_raw_time_column("gmt_modified", now) : add_clock("gmt_modified");
  }
  int add_time_column(const char *name, int64_t value)
  {
    return value > 0 ? add_raw_time_column(name, value) : add_clock(name);
  }
  int add_raw_time_column(const char *name, int64_t value);
  int add_number_column(const char *name, int64_t value);
  void reset() { fields_.reuse(); }
  int copy_row(BootstrapCatalogRow &row);
private:
  int add_clock(const char *name);
  common::ObSEArray<BootstrapCatalogField, 72> fields_;
  common::ObIAllocator &allocator_;
};

int insert_bootstrap_ddl_operations(DdlJournalVersions versions,
    const common::ObArrayWrap<DdlOperationBootstrapRow> &rows,
    const common::ObIArray<int64_t> &indexes, int64_t rows_per_statement);
int insert_bootstrap_catalog_rows(const common::ObIArray<schema::ObTableSchema> &catalog,
    const schema::ObTableSchema &schema, const common::ObArrayWrap<BootstrapCatalogRow> &rows,
    const common::ObIArray<int64_t> &indexes, int64_t rows_per_statement);
int insert_generated_catalog_rows(const common::ObIArray<schema::ObTableSchema> &catalog,
    const schema::ObTableSchema &schema, const common::ObArrayWrap<BootstrapCatalogRow> &rows,
    const common::ObIArray<int64_t> &indexes, int64_t rows_per_statement,
    const table_access::WriteField *supplemental);

int insert_bootstrap_catalog_rows(transaction::ObTxDesc &tx, int64_t deadline,
    const common::ObIArray<schema::ObTableSchema> &catalog,
    const schema::ObTableSchema &schema, const common::ObArrayWrap<BootstrapCatalogRow> &rows,
    const common::ObIArray<int64_t> &indexes, int64_t rows_per_statement);

class ObLoadInnerTableSchemaInfo
{
public:
  ObLoadInnerTableSchemaInfo() = default;
  ObLoadInnerTableSchemaInfo(const uint64_t *table_ids, const CoreTableBootstrapRow *rows, int64_t count)
    : inner_table_id_(OB_ALL_CORE_TABLE_TID), table_ids_(table_ids), row_count_(count), core_rows_(rows) {}
  ObLoadInnerTableSchemaInfo(DdlJournalVersions versions, const uint64_t *table_ids,
      const DdlOperationBootstrapRow *rows, int64_t count)
    : inner_table_id_(OB_ALL_DDL_OPERATION_TID), table_ids_(table_ids), row_count_(count),
      journal_versions_(versions), ddl_rows_(rows) {}
  DdlJournalVersions journal_versions() const { return journal_versions_; }
  ObLoadInnerTableSchemaInfo(uint64_t table_id, const common::ObIArray<schema::ObTableSchema> &catalog,
      const schema::ObTableSchema &schema, const uint64_t *table_ids, const BootstrapCatalogRow *rows, int64_t count)
    : inner_table_id_(table_id), table_ids_(table_ids), row_count_(count), catalog_(&catalog), schema_(&schema), catalog_rows_(rows) {}
  uint64_t get_inner_table_id() const { return inner_table_id_; }
  uint64_t get_source_table_id(int64_t index) const { return table_ids_[index]; }
  const common::ObIArray<schema::ObTableSchema> *get_catalog() const { return catalog_; }
  const schema::ObTableSchema *get_schema() const { return schema_; }
  common::ObArrayWrap<CoreTableBootstrapRow> get_core_rows() const { return {core_rows_, row_count_}; }
  common::ObArrayWrap<DdlOperationBootstrapRow> get_ddl_rows() const { return {ddl_rows_, row_count_}; }
  common::ObArrayWrap<BootstrapCatalogRow> get_catalog_rows() const { return {catalog_rows_, row_count_}; }
  int64_t get_row_count() const { return row_count_; }
  TO_STRING_KV(K(inner_table_id_), K(row_count_));
private:
  uint64_t inner_table_id_ = OB_INVALID_ID;
  const uint64_t *table_ids_ = nullptr;
  int64_t row_count_ = 0;
  const CoreTableBootstrapRow *core_rows_ = nullptr;
  const common::ObIArray<schema::ObTableSchema> *catalog_ = nullptr;
  const schema::ObTableSchema *schema_ = nullptr;
  DdlJournalVersions journal_versions_;
  const DdlOperationBootstrapRow *ddl_rows_ = nullptr;
  const BootstrapCatalogRow *catalog_rows_ = nullptr;
};

} // end namespace share
} // end namespace oceanbase

#endif // OCEANBASE_SHARE_INNER_TABLE_OB_LOAD_INNER_TABLE_SCHEMA_H_
