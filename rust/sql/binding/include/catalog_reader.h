// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include <cstdint>
#include "rust/cxx.h"

namespace oceanbase::common {
template <typename T>
class ObIArray;
}

namespace oceanbase::share::schema {
class ObTableSchema;
}

namespace oceanbase::sql {
struct ObResolverParams;
namespace peg { struct Node; }

namespace binding {

struct TableFacts;
struct TableRequest;
struct ParameterFact;
struct ProjectionTemplateBinding;
struct LoadColumnLookup;

bool identifier_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right);
uint16_t charset_collation(rust::Slice<const uint8_t> name);
uint16_t explicit_collation(rust::Slice<const uint8_t> name, uint16_t source_collation);
size_t fold_identifier(rust::Slice<uint8_t> name);
bool load_qualifier_matches(rust::Slice<const uint8_t> qualifier, rust::Slice<const uint8_t> database);

class TableSchemaReader {
public:
  explicit TableSchemaReader(const share::schema::ObTableSchema &table) : table_(table) {}
  int32_t read_partition_ids(rust::Slice<const uint8_t> name, rust::Vec<uint64_t> &ids) const;
  LoadColumnLookup find_column(rust::Slice<const uint8_t> name) const;

private:
  const share::schema::ObTableSchema &table_;
};

enum class CatalogUse { Query, Delete, Write };

class CatalogReader {
public:
  CatalogReader(ObResolverParams &params,
                common::ObIArray<const share::schema::ObTableSchema *> &tables,
                CatalogUse use = CatalogUse::Query, bool allow_views = false,
                bool include_hidden_rowid = false)
      : params_(params), tables_(tables),
        use_(use), allow_views_(allow_views), include_hidden_rowid_(include_hidden_rowid) {}
  rust::Vec<TableFacts> read_tables(rust::Slice<const TableRequest> names, bool persistent_only,
                                  bool include_hidden_rowid);
  rust::Vec<uint8_t> generate_hybrid_query(const peg::Node &source) const;
  bool can_generate_hybrid_query() const;
  bool allow_views() const { return allow_views_; }
  bool includes_hidden_rowid() const { return include_hidden_rowid_; }
  TableFacts write_target_facts() const;
  ParameterFact read_parameter(size_t index) const;
  ProjectionTemplateBinding read_projection_template(const peg::Node &projection) const;
  const share::schema::ObTableSchema *table(size_t index) const;
  const share::schema::ObTableSchema *table_by_id(uint64_t id, size_t local_index) const;
  bool has_stored_function(rust::Slice<const uint8_t> database, rust::Slice<const uint8_t> name) const;
  int32_t read_table_partition_ids(uint64_t id, rust::Slice<const uint8_t> name,
                                   rust::Vec<uint64_t> &ids) const;

private:
  TableFacts read_table(const TableRequest &request, bool include_hidden_rowid);
  TableFacts read_table_facts(const share::schema::ObTableSchema &schema,
                             bool include_hidden_rowid = false) const;
  ObResolverParams &params_;
  common::ObIArray<const share::schema::ObTableSchema *> &tables_;
  CatalogUse use_;
  bool allow_views_;
  bool include_hidden_rowid_;
};

} // namespace binding
} // namespace oceanbase::sql
