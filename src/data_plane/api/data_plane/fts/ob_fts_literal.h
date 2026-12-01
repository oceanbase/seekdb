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

#ifndef _OCEANBASE_STORAGE_FTS_OB_FTS_LITERAL_H_
#define _OCEANBASE_STORAGE_FTS_OB_FTS_LITERAL_H_

#include <cstdint>
namespace oceanbase
{
namespace storage
{
class ObFTSLiteral final
{
public:
  static constexpr const char *PARSER_NAME_NGRAM = "ngram";

  static constexpr const char *CONFIG_NAME_MIN_TOKEN_SIZE = "min_token_size";
  static constexpr const char *CONFIG_NAME_MAX_TOKEN_SIZE = "max_token_size";
  static constexpr const char *CONFIG_NAME_NGRAM_TOKEN_SIZE = "ngram_token_size";
  static constexpr const char *CONFIG_NAME_STOPWORD_TABLE = "stopword_table";
  static constexpr const char *CONFIG_NAME_DICT_TABLE = "dict_table";
  static constexpr const char *CONFIG_NAME_QUANTIFIER_TABLE = "quanitfier_table";
  static constexpr const char *CONFIG_NAME_IK_MODE = "ik_mode";
  static constexpr const char *CONFIG_NAME_MIN_NGRAM_SIZE = "min_ngram_size";
  static constexpr const char *CONFIG_NAME_MAX_NGRAM_SIZE = "max_ngram_size";

  static constexpr const char *ADDITIONAL_ARGS_STR = "additional_args";
  static constexpr const char *ADDITION_NGRAM_TOKEN_SIZE_STR = "token_size";

  // err msg
  static constexpr const char *MIN_TOKEN_SIZE_SCOPE_STR = "the min_token_size must be in [1, 16]";
  static constexpr const char *MAX_TOKEN_SIZE_SCOPE_STR = "the max_token_size must be in [10, 84]";

  static constexpr const char *MIN_NGRAM_SIZE_SCOPE_STR = "the min_ngram_size must be in [1, 16]";
  static constexpr const char *MAX_NGRAM_SIZE_SCOPE_STR = "the max_ngram_size must be in [1, 16]";

  static constexpr const char *NGRAM_TOKEN_SIZE_SCOPE_STR
      = "the ngram_token_size must be in [1, 10]";
  static constexpr const char *MIN_MAX_TOKEN_SIZE_SCOPE_STR
      = "the max_token_size must be equal to or greater than min_token_size";
  static constexpr const char *NGRAM_MIN_MAX_TOKEN_SIZE_SCOPE_STR
      = "the max_ngram_size must be equal to or greater than min_ngram_size";

  static constexpr const char *IK_MODE_SCOPE_STR = "the ik_mode should be max_word or smart";
};

} //  namespace storage
} //  namespace oceanbase

#endif // _OCEANBASE_STORAGE_FTS_OB_FTS_LITERAL_H_
