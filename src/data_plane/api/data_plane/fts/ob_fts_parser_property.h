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

#ifndef OB_FTS_PARSER_PROPERTY_H_
#define OB_FTS_PARSER_PROPERTY_H_

#include "lib/allocator/ob_allocator.h"
#include "lib/charset/ob_charset.h"
#include "lib/json/ob_json.h"
#include "common/json_type/ob_json_base.h"
#include "lib/oblog/ob_log_module.h"
#include "lib/string/ob_string.h"
#include "lib/utility/ob_macro_utils.h"
#include "data_plane/fts/ob_fts_literal.h"

#include <cstdint>

namespace oceanbase
{
namespace fulltext_analysis { enum class ConfigStatus : uint8_t; }
namespace storage
{
class ObFTParser;

class ObFTParserJsonProps final
{
public:
  ObFTParserJsonProps();
  ~ObFTParserJsonProps();
  int init();

  int parse_from_valid_str(const ObString &str);

  bool is_empty() const;

  int set_integer_property(const char *name, int64_t value);
  int set_string_property(const char *name, const ObString &value);

  int config_get_min_token_size(int64_t &size) const;
  int config_get_max_token_size(int64_t &size) const;
  int config_get_ngram_token_size(int64_t &size) const;
  int config_get_ik_mode(ObString &ik_mode) const;
  int config_get_min_ngram_token_size(int64_t &size) const;
  int config_get_max_ngram_token_size(int64_t &size) const;

  int rebuild_props_for_ddl(const ObFTParser &parser, common::ObCollationType type);
  static int report_config_error(const ObFTParser &parser, fulltext_analysis::ConfigStatus status);

  int to_format_json(ObIAllocator &alloc, ObString &str);

  static int tokenize_array_to_props_json(ObIAllocator &allocator,
                                          ObIJsonBase *array,
                                          ObString &json_str);

  static int show_parser_properties(const ObFTParserJsonProps &properties,
                                    char *buf,
                                    const int64_t buf_len,
                                    int64_t &pos);

  TO_STRING_KV(K_(is_inited));

private:
  common::ObArenaAllocator allocator_;
  ObIJsonBase *root_;
  bool is_inited_;

  DISALLOW_COPY_AND_ASSIGN(ObFTParserJsonProps);
};

} // end namespace storage
} // end namespace oceanbase
#endif // OB_FTS_PARSER_PROPERTY_H_
