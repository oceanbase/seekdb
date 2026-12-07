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

#ifndef OB_DAS_TEXT_RETRIEVAL_EVAL_NODE_H_
#define OB_DAS_TEXT_RETRIEVAL_EVAL_NODE_H_

#include "ob_das_iter.h"

namespace oceanbase
{
namespace sql
{
namespace fulltext
{
struct ScoreProgram;
}

struct ObFtsEvalNode
{
  static int compile_query(const ObString &utf8_query,
                           ObCollationType cs_type,
                           ObIAllocator &allocator,
                           ObArray<ObString> &tokens,
                           hash::ObHashMap<ObString, int32_t> &tokens_map,
                           bool &has_duplicate_tokens,
                           ObFtsEvalNode **root);
  static int fts_boolean_eval(const ObFtsEvalNode *node,
                              const common::ObIArray<double> &relevances,
                              double &result);
  void release();

private:
  explicit ObFtsEvalNode(fulltext::ScoreProgram *program) : program_(program) {}
  fulltext::ScoreProgram *program_;
};

} // namespace sql
} // namespace oceanbase

#endif // OB_DAS_TEXT_RETRIEVAL_EVAL_NODE_H_
