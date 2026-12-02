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

#ifndef OB_FTS_PARSER_HELPER_H_
#define OB_FTS_PARSER_HELPER_H_

#include "lib/charset/ob_charset.h"
#include "lib/string/ob_string.h"
#include "object/ob_object.h"
#include "data_plane/fts/ob_fts_parser_name.h"
#include "data_plane/fts/ob_fts_parser_property.h"
#include "data_plane/fts/ob_fts_struct.h"

namespace oceanbase
{
namespace fulltext_analysis {
struct Analysis;
enum class ParserKind : uint8_t;
}

namespace common
{
class ObIJsonBase;
}

namespace storage
{

class ObFTParser final
{
public:
  ObFTParser() : parser_name_(), parser_version_(-1) {}

  int init(const common::ObString &parser_name);
  int parse_from_str(const char *parser_name, int64_t buf_len);
  int serialize_to_str(char *buf, int64_t buf_len);

  fulltext_analysis::ParserKind kind() const { return kind_; }
  const ObFTParserName &get_parser_name() const { return parser_name_; }
  bool operator==(const ObFTParser &other) const
  {
    return parser_name_ == other.parser_name_ && parser_version_ == other.parser_version_;
  }
  TO_STRING_KV(K_(parser_name), K_(parser_version));

private:
  ObFTParserName parser_name_;
  int64_t parser_version_;
  fulltext_analysis::ParserKind kind_{};
};

class ObFTParseHelper final
{
public:
  ObFTParseHelper();
  ~ObFTParseHelper();

  // Binds the Catalog's versioned parser name and serialized properties.
  int init(
      common::ObIAllocator *allocator,
      const common::ObString &parser_name,
      const common::ObString &parser_properties);
  int init(common::ObIAllocator *allocator,
           const ObFTParser &parser,
           const common::ObString &parser_properties,
           common::ObCollationType collation);
  /**
   * Split document into multiple words
   *
   * @param[in] type, collation type for fulltext
   * @param[in] fulltext
   * @param[in] fulltext_len, length of the fulltext
   * @param[out] doc_length, length of document by word count
   * @param[out] words, word lists after segment
   */
  int segment(
      const common::ObObjMeta &meta,
      const char *fulltext,
      const int64_t fulltext_len,
      int64_t &doc_length,
      ObFTWordMap &words) const;
  int check_is_the_same(
      const common::ObString &parser_name,
      const common::ObString &parser_properties,
      bool &is_same) const;
  /**
   * Make json document for fulltext search
   *
   * @param[in] words, word lists after segment
   * @param[in] doc_length, length of document by word count
   * @param[out] json_root, json document
   */
  int make_detail_json(
      const ObFTWordMap &words,
      const int64_t doc_length,
      common::ObIJsonBase *&json_root);

  /**
   * Make json document for fulltext search
   *
   * @param[in] words, word lists after segment
   * @param[out] json_root, json document
   */
  int make_token_array_json(
      const ObFTWordMap &words,
      common::ObIJsonBase *&json_root);

  void reset();

  TO_STRING_KV(KP_(allocator), K_(parser_name));

private:
  common::ObIAllocator *allocator_;
  fulltext_analysis::Analysis *analysis_;
  int open_analysis(common::ObIAllocator *allocator,
                    const ObFTParser &parser,
                    const common::ObString &parser_properties,
                    const common::ObCollationType *collation);
  ObFTParser parser_name_;

  static constexpr const char *ENTRY_NAME_DOC_LEN = "doc_len";
  static constexpr const char *ENTRY_NAME_TOKENS = "tokens";
  DISALLOW_COPY_AND_ASSIGN(ObFTParseHelper);
};

} // end namespace storage
} // end namespace oceanbase

#endif // OB_FTS_PARSER_HELPER_H_
