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

#define USING_LOG_PREFIX SQL_DAS

#include "sql/das/iter/sparse_retrieval/ob_das_tr_merge_iter.h"
#include "sql/das/iter/sparse_retrieval/ob_das_fts_query.h"
#include "data_plane/fts/ob_fts_parser_helper.h"

#include <mutex>

#include "sql/das/iter/sparse_retrieval/ob_das_text_retrieval_engine.h"

namespace oceanbase
{
using namespace share;
namespace sql
{
namespace
{

struct ObDASTextRetrievalProviderSlot
{
  ObDASTextRetrievalProviderSlot()
    : lock_(), factory_(nullptr)
  {}

  std::mutex lock_;
  ObDASTextRetrievalEngineFactory factory_;
};

ObDASTextRetrievalProviderSlot &provider_slot()
{
  static ObDASTextRetrievalProviderSlot slot;
  return slot;
}

} // namespace

int prepare_special_fts_query(
    const ObString &text,
    const ObCollationType collation,
    const fulltext::QuerySyntax syntax,
    const bool compact,
    ObIAllocator &allocator,
    ObIArray<ObString> &tokens,
    ObIArray<double> *boosts,
    std::optional<rust::Box<fulltext::BooleanProgram>> *boolean,
    bool *has_duplicate_terms)
{
  int ret = OB_SUCCESS;
  constexpr auto utf8 = ObCollationType::CS_TYPE_UTF8MB4_GENERAL_CI;
  ObString lowered;
  ObString input;
  if (text.empty()) {
  } else if (OB_FAIL(ObCharset::tolower(collation, text, lowered, allocator))) {
  } else if (OB_FAIL(ObCharset::charset_convert(allocator, lowered, collation, utf8, input))) {
  } else {
    auto parsed = fulltext::compile_query(rust::Slice<const uint8_t>(
        reinterpret_cast<const uint8_t *>(input.ptr()), input.length()), syntax, compact);
    switch (parsed.code) {
      case fulltext::QueryCode::Ok:
        break;
      case fulltext::QueryCode::InvalidBoost:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "invalid field boost");
        break;
      case fulltext::QueryCode::NoMemory:
        ret = OB_ALLOCATE_MEMORY_FAILED;
        break;
      case fulltext::QueryCode::Syntax:
        ret = OB_ERR_PARSER_SYNTAX;
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }

    for (const auto &term : parsed.terms) {
      ObString converted;
      const char *bytes = term.length == 0
          ? "" : reinterpret_cast<const char *>(parsed.bytes.data() + term.offset);
      const ObString utf8_term(term.length, bytes);
      if (OB_FAIL(ret)) {
        break;
      } else if (OB_FAIL(ObCharset::charset_convert(allocator, utf8_term, utf8, collation, converted,
                  ObCharset::CONVERT_FLAG::COPY_STRING_ON_SAME_CHARSET))) {
      } else if (OB_FAIL(tokens.push_back(converted))) {
      } else if (nullptr != boosts && OB_FAIL(boosts->push_back(term.boost))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (nullptr != boolean) {
        boolean->emplace(std::move(parsed.boolean));
      }
      if (nullptr != has_duplicate_terms) {
        *has_duplicate_terms = parsed.repeated_boolean_terms;
      }
    }
  }
  return ret;
}

int install_das_text_retrieval_engine_factory(
    ObDASTextRetrievalEngineFactory factory)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(factory)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDASTextRetrievalProviderSlot &slot = provider_slot();
    std::lock_guard<std::mutex> guard(slot.lock_);
    if (nullptr == slot.factory_) {
      slot.factory_ = factory;
    } else if (slot.factory_ != factory) {
      ret = OB_INIT_TWICE;
    }
  }
  return ret;
}

int create_das_text_retrieval_engine(
    common::ObIAllocator &allocator,
    ObIDASTextRetrievalEngine *&engine)
{
  int ret = OB_SUCCESS;
  ObDASTextRetrievalEngineFactory factory = nullptr;
  engine = nullptr;
  {
    ObDASTextRetrievalProviderSlot &slot = provider_slot();
    std::lock_guard<std::mutex> guard(slot.lock_);
    factory = slot.factory_;
  }
  if (OB_ISNULL(factory)) {
    ret = OB_NOT_INIT;
    LOG_ERROR("DAS text retrieval composition provider is not installed", K(ret));
  } else if (OB_FAIL(factory(allocator, engine))) {
  } else if (OB_ISNULL(engine)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

ObDASTRMergeIter::ObDASTRMergeIter()
  : ObDASIter(ObDASIterType::DAS_ITER_TEXT_RETRIEVAL_MERGE),
    engine_allocator_(lib::ObMemAttr("DASRetrieval"), OB_MALLOC_NORMAL_BLOCK_SIZE),
    engine_(nullptr),
    is_inited_(false)
{}

int ObDASTRMergeIter::inner_init(ObDASIterParam &param)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(
      ObDASIterType::DAS_ITER_TEXT_RETRIEVAL_MERGE != param.type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(create_das_text_retrieval_engine(
      engine_allocator_, engine_))) {
  } else if (OB_FAIL(engine_->init(
      static_cast<ObDASTRMergeIterParam &>(param)))) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

int ObDASTRMergeIter::set_related_tablet_ids(
    const ObDASFTSTabletID &related_tablet_ids)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(engine_->set_related_tablet_ids(related_tablet_ids))) {
  }
  return ret;
}

int ObDASTRMergeIter::do_table_scan()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT || OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(engine_->bind_source_tree(children_, children_cnt_))) {
  } else if (OB_FAIL(engine_->do_table_scan())) {
  }
  return ret;
}

int ObDASTRMergeIter::inner_reuse()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT || OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(engine_->bind_source_tree(children_, children_cnt_))) {
  } else if (OB_FAIL(engine_->reuse())) {
  }
  return ret;
}

int ObDASTRMergeIter::rescan()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT || OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(engine_->bind_source_tree(children_, children_cnt_))) {
  } else if (OB_FAIL(engine_->rescan())) {
  }
  return ret;
}

int ObDASTRMergeIter::inner_release()
{
  if (OB_NOT_NULL(engine_)) {
    engine_->destroy();
    engine_ = nullptr;
  }
  engine_allocator_.reset();
  is_inited_ = false;
  return OB_SUCCESS;
}

int ObDASTRMergeIter::inner_get_next_row()
{
  return IS_NOT_INIT || OB_ISNULL(engine_)
      ? OB_NOT_INIT : engine_->get_next_row();
}

int ObDASTRMergeIter::inner_get_next_rows(int64_t &count, int64_t capacity)
{
  int ret = OB_SUCCESS;
  count = 0;
  if (IS_NOT_INIT || OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else {
    ret = engine_->get_next_rows(count, capacity);
  }
  return ret;
}

int ObDASTRMergeIter::set_children_iter_rangekey(
    const common::ObIArray<std::pair<ObDocIdExt, int>> &virtual_rangekeys,
    const int64_t batch_size)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT || OB_ISNULL(engine_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(engine_->bind_source_tree(children_, children_cnt_))) {
  } else if (OB_FAIL(engine_->set_lookup_keys(
      virtual_rangekeys, batch_size))) {
  }
  return ret;
}

bool ObDASTRMergeIter::is_taat_mode()
{
  return OB_NOT_NULL(engine_) && engine_->is_taat_mode();
}

int ObDASTRMergeIter::get_query_max_score(double &score)
{
  score = 0.0;
  return IS_NOT_INIT || OB_ISNULL(engine_)
      ? OB_NOT_INIT : engine_->get_query_max_score(score);
}

int ObDASTRMergeIter::build_query_tokens(
    const ObDASIRScanCtDef *ir_ctdef,
    ObDASIRScanRtDef *ir_rtdef,
    common::ObIAllocator &allocator,
    ObArray<ObString> &query_tokens,
    ObArray<double> &boost_values,
    std::optional<rust::Box<fulltext::BooleanProgram>> &nodes,
    bool &has_duplicate_boolean_tokens)
{
  int ret = OB_SUCCESS;
  has_duplicate_boolean_tokens = false;
  const ObExpr *search = ir_ctdef->search_text_;
  ObEvalCtx *eval_ctx = ir_rtdef->eval_ctx_;
  ObDatum *datum = nullptr;
  if (OB_ISNULL(search) || OB_ISNULL(eval_ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(search->eval(*eval_ctx, datum))) {
  } else if (0 == datum->len_) {
  } else if (nullptr != ir_ctdef->field_boost_expr_) {
    const bool compact = ir_rtdef->minimum_should_match_ <= 1;
    ret = prepare_special_fts_query(datum->get_string(), search->datum_meta_.cs_type_,
                                    fulltext::QuerySyntax::Boosted, compact, allocator,
                                    query_tokens, &boost_values, nullptr, nullptr);
  } else if (BOOLEAN_MODE == ir_ctdef->mode_flag_) {
    ret = prepare_special_fts_query(datum->get_string(), search->datum_meta_.cs_type_,
                                    fulltext::QuerySyntax::Boolean, false, allocator,
                                    query_tokens, nullptr, &nodes, &has_duplicate_boolean_tokens);
  } else {
    const ObString text = datum->get_string();
    const auto &table = ir_ctdef->get_inv_idx_scan_ctdef()->table_param_;
    int64_t length = 0;
    storage::ObFTParseHelper analyzer;
    storage::ObFTWordMap terms;
    if (OB_FAIL(analyzer.init(&allocator, table.get_parser_name(), table.get_parser_property()))) {
    } else if (OB_FAIL(terms.create(MAX(text.length() / 10, 2), ObMemAttr("FTWordMap")))) {
    } else if (OB_FAIL(analyzer.segment(search->obj_meta_, text.ptr(), text.length(), length, terms))) {
    } else {
      for (auto it = terms.begin(); OB_SUCC(ret) && it != terms.end(); ++it) {
        ObString term;
        if (OB_FAIL(ob_write_string(allocator, it->first.get_word().get_string(), term))) {
        } else if (OB_FAIL(query_tokens.push_back(term))) {
        }
      }
    }
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
