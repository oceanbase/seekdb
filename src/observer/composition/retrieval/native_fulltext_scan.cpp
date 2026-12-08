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

#include "observer/composition/retrieval/native_retrieval_scan.h"
#include "rust/catalog/table-access/include/engine.h"
#include "data_plane/fts/ob_fts_parser_helper.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include <new>

namespace oceanbase::sql::binding
{
namespace
{
using namespace common;
using namespace data_plane;
using namespace share::schema;
using namespace transaction;
using retrieval::PhysicalScan;

struct FulltextIndexSchema
{
  const ObTableSchema *index = nullptr;
  const ObColumnSchemaV2 *token = nullptr;
  uint64_t column = OB_INVALID_ID;
  uint64_t doc = OB_INVALID_ID;
};

int fulltext_index_schema(ObSchemaGetterGuard &guard, const ObTableSchema &base, uint64_t id,
    FulltextIndexSchema &facts)
{
  int ret = OB_SUCCESS;
  ObDocIDType doc_type = ObDocIDType::INVALID;
  uint64_t token_id = OB_INVALID_ID;
  uint64_t first_key = OB_INVALID_ID;
  uint64_t second_key = OB_INVALID_ID;
  ObSEArray<uint64_t, 1> dependencies;
  const ObColumnSchemaV2 *generated = nullptr;
  if (OB_FAIL(guard.get_table_schema(id, facts.index))) {
  } else if (facts.index == nullptr || facts.index->get_index_type() != INDEX_TYPE_FTS_INDEX_LOCAL
      || facts.index->get_data_table_id() != base.get_table_id() || !facts.index->can_read_index()
      || !facts.index->is_index_visible() || base.is_partitioned_table()
      || !base.is_table_with_hidden_pk_column()
      || !base.get_tablet_id().is_valid() || !facts.index->get_tablet_id().is_valid()
      || facts.index->get_rowkey_column_num() != 2) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(facts.index->get_fulltext_typed_col_ids(facts.doc, doc_type, token_id))) {
  } else if (doc_type != ObDocIDType::HIDDEN_INC_PK) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(facts.index->get_rowkey_info().get_column_id(0, first_key))) {
  } else if (OB_FAIL(facts.index->get_rowkey_info().get_column_id(1, second_key))) {
  } else if (first_key != token_id || second_key != facts.doc) {
    ret = OB_NOT_SUPPORTED;
  } else if (nullptr == (generated = base.get_column_schema(token_id))
      || nullptr == (facts.token = facts.index->get_column_schema(token_id))) {
    ret = OB_SCHEMA_ERROR;
  } else if (OB_FAIL(generated->get_cascaded_column_ids(dependencies))) {
  } else if (dependencies.count() != 1) {
    ret = OB_NOT_SUPPORTED;
  } else {
    facts.column = dependencies.at(0);
  }
  return ret;
}

struct PostingScan
{
  explicit PostingScan(ObIAllocator &arena) : scan(arena) {}
  ObObj lower[2];
  ObObj upper[2];
  PhysicalScan scan;
};

int read_terms(const FulltextIndexSchema &facts, rust::Slice<const uint8_t> text,
    ObArenaAllocator &arena, ObIArray<ObString> &out)
{
  int ret = OB_SUCCESS;
  storage::ObFTParseHelper analyzer;
  storage::ObFTWordMap terms;
  int64_t length = 0;
  if (text.empty()) {
  } else if (text.size() > INT32_MAX) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(analyzer.init(&arena, facts.index->get_parser_name_str(),
      facts.index->get_parser_property_str()))) {
  } else if (OB_FAIL(terms.create(MAX(text.size() / 10, 2), ObMemAttr("FTWordMap")))) {
  } else if (OB_FAIL(analyzer.segment(facts.token->get_meta_type(),
      reinterpret_cast<const char *>(text.data()), text.size(), length, terms))) {
  } else {
    for (auto it = terms.begin(); OB_SUCC(ret) && it != terms.end(); ++it) {
      ObString term;
      if (OB_FAIL(ob_write_string(arena, it->first.get_word().get_string(), term))) {
      } else if (OB_FAIL(out.push_back(term))) {
      }
    }
  }
  return ret;
}
} // namespace

struct NativeFulltextScan::State
{
  ObArenaAllocator arena{"NativeFulltext"};
  ObSchemaGetterGuard guard;
  FulltextIndexSchema facts;
  storage::ObTableScanParam statement_scan;
  retrieval::HeapLookup lookup{arena};
  ObSEArray<ObString, 8> terms;
  ObSEArray<PostingScan *, 8> streams;

  ~State()
  {
    for (auto *stream : streams) {
      delete stream;
    }
  }

  int start_postings(size_t term, bool seek, uint64_t after)
  {
    int ret = OB_SUCCESS;
    auto &state = streams.at(term);
    if (state == nullptr) {
      state = new (std::nothrow) PostingScan(arena);
      if (state == nullptr) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(state->scan.scan.column_ids_.push_back(facts.doc))) {
      } else if (OB_FAIL(state->scan.table.convert(*facts.index, state->scan.scan.column_ids_))) {
      } else if (OB_FAIL(retrieval::set_scan_context(state->scan, *facts.index, statement_scan, arena))) {
      } else {
        state->lower[0].set_string(ObVarcharType, terms.at(term));
        state->lower[0].set_meta_type(facts.token->get_meta_type());
        state->upper[0] = state->lower[0];
        state->upper[1].set_max_value();
      }
    }
    if (OB_SUCC(ret)) {
      auto &scan = state->scan.scan;
      ObNewRange range;
      range.table_id_ = facts.index->get_table_id();
      range.start_key_.assign(state->lower, 2);
      range.end_key_.assign(state->upper, 2);
      if (seek) {
        state->lower[1].set_uint64(after);
        range.border_flag_.unset_inclusive_start();
      } else {
        state->lower[1].set_min_value();
        range.border_flag_.set_inclusive_start();
      }
      range.border_flag_.set_inclusive_end();
      scan.key_ranges_.reuse();
      if (OB_FAIL(scan.key_ranges_.push_back(range))) {
      } else {
        ret = retrieval::open_or_rescan(state->scan);
      }
    }
    return ret;
  }
};

NativeFulltextScan::NativeFulltextScan(std::unique_ptr<State> state) noexcept : state_(std::move(state)) {}
NativeFulltextScan::~NativeFulltextScan() = default;

size_t NativeFulltextScan::terms() const noexcept { return state_->terms.count(); }

int32_t NativeFulltextScan::postings(size_t term, NativePostingStart start, uint64_t after,
    rust::Slice<uint64_t> out, size_t &count, bool &end) noexcept
{
  int ret = OB_SUCCESS;
  count = 0;
  end = false;
  if (term >= static_cast<size_t>(state_->streams.count()) || out.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if ((start != NativePostingStart::Continue || state_->streams.at(term) == nullptr)
      && OB_FAIL(state_->start_postings(term, start == NativePostingStart::After, after))) {
  } else if (!state_->streams.at(term) || !state_->streams.at(term)->scan.rows) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto *rows = state_->streams.at(term)->scan.rows;
    while (OB_SUCC(ret) && count < out.size()) {
      blocksstable::ObDatumRow *row = nullptr;
      if (OB_FAIL(table_scan_next_datum_row(rows, row))) {
      } else if (row == nullptr || row->get_column_count() != 1 || row->storage_datums_[0].is_null()) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        out[count++] = row->storage_datums_[0].get_uint64();
      }
    }
    if (ret == OB_ITER_END) {
      end = true;
      ret = OB_SUCCESS;
    }
  }
  return ret;
}

int32_t NativeFulltextScan::lookup(uint64_t doc, NativeIntegerRow &row, bool &found) noexcept
{
  int ret = OB_SUCCESS;
  int64_t current = 0;
  if (OB_FAIL(physical_schema_version(current))) {
  } else if (current != state_->statement_scan.runtime_schema_version_) {
    ret = OB_SCHEMA_EAGAIN;
  } else {
    ret = state_->lookup.get(doc, row, found);
  }
  return ret;
}

int32_t native_fulltext_indexes(uint64_t table, int64_t version, int64_t catalog_version,
    rust::Vec<NativeFulltextIndex> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  const ObTableSchema *base = nullptr;
  ObSEArray<uint64_t, 8> ids;
  if (OB_FAIL(retrieval::read_base_schema(table, version, catalog_version, guard, base))) {
  } else if (OB_FAIL(guard.get_can_read_index_array(table, ids, false, true, false, false))) {
  } else {
    for (const auto id : ids) {
      FulltextIndexSchema facts;
      ObString name;
      if (OB_FAIL(fulltext_index_schema(guard, *base, id, facts))) {
        if (ret == OB_NOT_SUPPORTED) {
          ret = OB_SUCCESS;
          continue;
        }
        break;
      } else if (OB_FAIL(facts.index->get_index_name(name))) {
        break;
      }
      NativeFulltextIndex index{};
      index.id = id;
      index.version = facts.index->get_schema_version();
      index.column = facts.column;
      for (int64_t i = 0; i < name.length(); ++i) {
        index.name.push_back(name.ptr()[i]);
      }
      out.push_back(std::move(index));
    }
  }
  return ret;
}

std::unique_ptr<NativeFulltextScan> open_native_fulltext(table_access::EngineStatement &statement,
    const NativeFulltextRequest &request, int32_t &code) noexcept
{
  int ret = OB_SUCCESS;
  auto state = std::unique_ptr<NativeFulltextScan::State>(new (std::nothrow) NativeFulltextScan::State);
  const ObTableSchema *base = nullptr;
  std::unique_ptr<NativeFulltextScan> result;
  if (!state) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(retrieval::read_base_schema(request.table, request.table_version,
      request.catalog_version, state->guard, base))) {
  } else if (OB_FAIL(fulltext_index_schema(state->guard, *base, request.index, state->facts))) {
  } else if (state->facts.index->get_schema_version() != request.index_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(state->statement_scan.snapshot_.assign(statement.snapshot()))) {
  } else {
    state->statement_scan.tx_id_ = tx_desc_id(&statement.descriptor());
    state->statement_scan.tx_seq_base_ = tx_desc_seq_base(&statement.descriptor());
    state->statement_scan.timeout_ = statement.deadline_micros();
    state->statement_scan.runtime_schema_version_ = request.catalog_version;
    if (OB_FAIL(state->lookup.init(*base, request.projection, state->statement_scan))) {
    } else if (OB_FAIL(read_terms(state->facts, request.search, state->arena, state->terms))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < state->terms.count(); ++i) {
        ret = state->streams.push_back(nullptr);
      }
      if (OB_SUCC(ret)) {
        result.reset(new (std::nothrow) NativeFulltextScan(std::move(state)));
        if (!result) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        }
      }
    }
  }
  code = ret;
  return result;
}
} // namespace oceanbase::sql::binding
