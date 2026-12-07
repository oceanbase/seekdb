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
#include "query/das/ob_fts_eval_node_access.h"
#include "sql/engine/ob_exec_context.h"
#include "ob_das_text_retrieval_eval_node.h"
#include "rust/fulltext_query.h"

namespace oceanbase
{
namespace sql
{
int ObFtsEvalNode::compile_query(const ObString &utf8_query,
                                 ObCollationType cs_type,
                                 ObIAllocator &allocator,
                                 ObArray<ObString> &tokens,
                                 hash::ObHashMap<ObString, int32_t> &tokens_map,
                                 bool &has_duplicate_tokens,
                                 ObFtsEvalNode **root)
{
  int ret = OB_SUCCESS;
  auto query = fulltext::compile_query(rust::Slice<const uint8_t>(
      reinterpret_cast<const uint8_t *>(utf8_query.ptr()), utf8_query.length()));
  if (!query.valid) {
    ret = OB_ERR_PARSER_SYNTAX;
  } else if (!query.terms.empty()) {
    const int64_t bucket_count = MAX(utf8_query.length() / 10, 2);
    rust::Vec<size_t> slots;
    if (OB_FAIL(tokens_map.create(bucket_count, common::ObMemAttr("FTWordMap")))) {
    }
    has_duplicate_tokens |= query.duplicates;
    for (size_t i = 0; OB_SUCC(ret) && i < query.terms.size(); ++i) {
      const auto &text = query.terms[i];
      ObString term(text.size(), text.data());
      ObString token;
      int32_t slot = 0;
      if (OB_FAIL(ObCharset::charset_convert(
          allocator, term, ObCollationType::CS_TYPE_UTF8MB4_GENERAL_CI, cs_type, token,
          ObCharset::CONVERT_FLAG::COPY_STRING_ON_SAME_CHARSET))) {
      } else if (OB_HASH_NOT_EXIST == (ret = tokens_map.get_refactored(token, slot))) {
        slot = tokens.count();
        if (OB_FAIL(tokens_map.set_refactored(token, slot))) {
        } else if (OB_FAIL(tokens.push_back(token))) {
        }
      } else if (OB_SUCC(ret)) {
        has_duplicate_tokens = true;
      }
      if (OB_SUCC(ret) && nullptr != root) {
        slots.push_back(static_cast<size_t>(slot));
      }
    }
    if (OB_SUCC(ret) && nullptr != root) {
      void *buf = allocator.alloc(sizeof(ObFtsEvalNode));
      if (OB_ISNULL(buf)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (!query.program->bind_slots(rust::Slice<const size_t>(slots.data(), slots.size()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        *root = new(buf) ObFtsEvalNode(query.program.into_raw());
      }
    }
  }
  return ret;
}

void ObFtsEvalNode::release()
{
  if (nullptr != program_) {
    (void)rust::Box<fulltext::ScoreProgram>::from_raw(program_);
    program_ = nullptr;
  }
}

int ObFtsEvalNode::fts_boolean_eval(const ObFtsEvalNode *node,
                                    const common::ObIArray<double> &relevances,
                                    double &result)
{
  const auto values = rust::Slice<const double>(
      relevances.get_data(), relevances.count());
  return node->program_->evaluate(values, result) ? OB_SUCCESS : OB_ERR_UNEXPECTED;
}

} // namespace sql

namespace query
{

void release_fts_eval_node(sql::ObFtsEvalNode *node)
{
  if (OB_NOT_NULL(node)) {
    node->release();
  }
}

int evaluate_fts_boolean(
    sql::ObFtsEvalNode *node,
    const common::ObIArray<double> &relevances,
    double &result)
{
  return OB_ISNULL(node)
      ? common::OB_INVALID_ARGUMENT
      : sql::ObFtsEvalNode::fts_boolean_eval(node, relevances, result);
}

} // namespace query
} // namespace oceanbase
