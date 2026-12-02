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

#include "object/ob_object.h"
#include "storage/fts/ob_fts_struct.h"
#include "common/json_type/json_builder.h"

#define USING_LOG_PREFIX STORAGE_FTS

#include "storage/fts/ob_fts_parser_helper.h"
#include "rust/fulltext_analysis.h"
#include <cinttypes>

#include "common/json_type/ob_json_base.h"
#include "data_plane/fts/ob_fts_parser_property.h"

namespace oceanbase
{
namespace storage
{
namespace
{
rust::Slice<const uint8_t> analysis_bytes(const char *ptr, const size_t size)
{
  return {reinterpret_cast<const uint8_t *>(ptr), size};
}

rust::Slice<const uint8_t> analysis_bytes(const common::ObString &text)
{
  return analysis_bytes(text.ptr(), text.length());
}
} // namespace


int ObFTParser::init(const common::ObString &parser_name)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(parser_name_.set_name(parser_name))) {
  } else if (fulltext_analysis::ParserKind::Unknown == (kind_ = fulltext_analysis::parse_parser(
                 analysis_bytes(parser_name_.str(), parser_name_.len())))) {
    ret = OB_FUNCTION_NOT_DEFINED;
    LOG_USER_ERROR(OB_FUNCTION_NOT_DEFINED, parser_name.length(), parser_name.ptr());
  } else {
    parser_version_ = 1;
  }
  return ret;
}

int ObFTParser::parse_from_str(const char *parser_name, const int64_t buf_len)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(parser_name)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(buf_len >= OB_FT_PARSER_NAME_LENGTH)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    char name[OB_FT_PARSER_NAME_LENGTH];
    char *saveptr = nullptr;
    char *token = nullptr;
    char *end_ptr = nullptr;
    MEMCPY(name, parser_name, buf_len);
    name[buf_len] = '\0';
    if (OB_ISNULL(token = STRTOK_R(name, ".", &saveptr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(parser_name_.set_name(token))) {
    } else if (OB_ISNULL(token = STRTOK_R(nullptr, ".", &saveptr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ob_strtoll(token, end_ptr, parser_version_))) {
    } else if (OB_NOT_NULL(token = STRTOK_R(nullptr, ".", &saveptr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (fulltext_analysis::ParserKind::Unknown == (kind_ = fulltext_analysis::parse_parser(
                 analysis_bytes(parser_name_.str(), parser_name_.len())))) {
      ret = OB_FUNCTION_NOT_DEFINED;
      LOG_USER_ERROR(OB_FUNCTION_NOT_DEFINED, static_cast<int>(buf_len), parser_name);
    } else if (OB_UNLIKELY(parser_version_ < 0)) {
      ret = OB_INVALID_ARGUMENT;
    }
  }
  return ret;
}

// The fulltext parser name consists of two parts: name and version, e.g. default_parser.1,
// separated by dot. This function is designed to serialize them into cstring.
int ObFTParser::serialize_to_str(char *buf, const int64_t buf_len)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len < OB_FT_PARSER_NAME_LENGTH)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(parser_version_ < 0 || kind_ == fulltext_analysis::ParserKind::Unknown)) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(common::databuff_printf(buf, buf_len, pos, "%.*s.%" PRId64,
          static_cast<int>(parser_name_.len()), parser_name_.str(),
          parser_version_))) {
  }
  return ret;
}

ObFTParseHelper::ObFTParseHelper() : allocator_(nullptr), analysis_(nullptr), parser_name_()
{
}

ObFTParseHelper::~ObFTParseHelper()
{
  reset();
}

int ObFTParseHelper::init(
    common::ObIAllocator *allocator,
    const common::ObString &parser_name,
    const common::ObString &parser_properties)
{
  int ret = OB_SUCCESS;
  if (nullptr != analysis_) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(allocator) || OB_UNLIKELY(parser_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObFTParser parser;
    if (OB_FAIL(parser.parse_from_str(parser_name.ptr(), parser_name.length()))) {
    } else {
      ret = open_analysis(allocator, parser, parser_properties, nullptr);
    }
  }
  return ret;
}

int ObFTParseHelper::init(
    common::ObIAllocator *allocator,
    const ObFTParser &parser,
    const common::ObString &parser_properties,
    common::ObCollationType collation)
{
  return open_analysis(allocator, parser, parser_properties, &collation);
}

int ObFTParseHelper::open_analysis(
    common::ObIAllocator *allocator,
    const ObFTParser &parser,
    const common::ObString &parser_properties,
    const common::ObCollationType *collation)
{
  int ret = OB_SUCCESS;
  using fulltext_analysis::ConfigStatus;
  if (nullptr != analysis_) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(allocator)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (nullptr != collation && parser.kind() == fulltext_analysis::ParserKind::Ik
             && ObCharset::charset_type_by_coll(*collation) != CHARSET_UTF8MB4) {
    ret = ObFTParserJsonProps::report_config_error(parser, ConfigStatus::IkCharset);
  } else {
    ConfigStatus status;
    auto *analysis = fulltext_analysis::open_analysis(
        parser.kind(), analysis_bytes(parser_properties), status);
    if (nullptr == analysis) {
      ret = nullptr == collation ? OB_INVALID_ARGUMENT
                                 : ObFTParserJsonProps::report_config_error(parser, status);
    } else {
      analysis_ = analysis;
      parser_name_ = parser;
      allocator_ = allocator;
    }
  }
  return ret;
}

void ObFTParseHelper::reset()
{
  if (nullptr != analysis_) {
    auto analysis = rust::Box<fulltext_analysis::Analysis>::from_raw(analysis_);
    analysis_ = nullptr;
  }
  allocator_ = nullptr;
}

int ObFTParseHelper::segment(
    const ObObjMeta &meta,
    const char *fulltext,
    const int64_t fulltext_len,
    int64_t &doc_length,
    ObFTWordMap &words) const
{
  int ret = OB_SUCCESS;
  const auto collation = meta.get_collation_type();
  if (nullptr == analysis_) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(fulltext) || fulltext_len <= 0 ||
             collation == CS_TYPE_INVALID || collation >= CS_TYPE_PINYIN_BEGIN_MARK) {
    ret = OB_INVALID_ARGUMENT;
  } else if (analysis_->requires_utf8mb4() &&
             common::ObCharset::charset_type_by_coll(collation) != common::CHARSET_UTF8MB4) {
    ret = OB_NOT_SUPPORTED;
  } else {
    words.reuse();
    const fulltext_analysis::Charset charset(meta.get_type(), collation);
    const auto batch = analysis_->analyze(analysis_bytes(fulltext, fulltext_len), charset);
    if (batch.allocation_failed) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (batch.invalid_encoding) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      ret = batch.error;
    }
    char *encoded = nullptr;
    if (OB_SUCC(ret) && !batch.bytes.empty()) {
      encoded = static_cast<char *>(allocator_->alloc(batch.bytes.size()));
      if (nullptr == encoded) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(encoded, batch.bytes.data(), batch.bytes.size());
      }
    }
    for (size_t i = 0; OB_SUCC(ret) && i < batch.terms.size(); ++i) {
      const auto &term = batch.terms[i];
      const ObFTWord word(term.span.end - term.span.start,
                          encoded + term.span.start, meta);
      ret = words.set_refactored(word, term.frequency);
    }
    if (OB_SUCC(ret)) {
      doc_length = batch.document_length;
    }
  }
  return ret;
}

int ObFTParseHelper::check_is_the_same(
    const common::ObString &parser_name_str,
    const common::ObString &parser_properties,
    bool &is_same) const
{
  int ret = OB_SUCCESS;
  is_same = false;
  ObFTParser parser_name;
  if (nullptr != analysis_) {
    if (OB_FAIL(parser_name.parse_from_str(parser_name_str.ptr(), parser_name_str.length()))) {
    } else if (parser_name == parser_name_) {
      fulltext_analysis::ConfigStatus status;
      auto *analysis = fulltext_analysis::open_analysis(
          parser_name.kind(), analysis_bytes(parser_properties), status);
      if (nullptr == analysis) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        auto config = rust::Box<fulltext_analysis::Analysis>::from_raw(analysis);
        is_same = analysis_->same_config(*config);
      }
    }
  }
  return ret;
}

int ObFTParseHelper::make_detail_json(
    const ObFTWordMap &words,
    const int64_t doc_length,
    common::ObIJsonBase *&json_root)
{
  int ret = OB_SUCCESS;
  JsonContainerBuilder root(true);
  JsonContainerBuilder tokens(false);
  for (ObFTWordMap::const_iterator it = words.begin(); OB_SUCC(ret) && it != words.end(); ++it) {
    JsonContainerBuilder entry(true);
    ObString binary;
    if (OB_FAIL(entry.append_integer(it->first.get_word().get_string(), it->second))) {
    } else if (OB_FAIL(entry.finish(binary))) {
    } else if (OB_FAIL(tokens.append(ObString(), binary))) {
    }
  }
  ObString binary;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(tokens.finish(binary))) {
  } else if (OB_FAIL(root.append(ENTRY_NAME_TOKENS, binary))) {
  } else if (OB_FAIL(root.append_integer(ENTRY_NAME_DOC_LEN, doc_length))) {
  } else if (OB_FAIL(root.finish(binary))) {
  } else if (OB_FAIL(copy_json_binary(*allocator_, binary, json_root))) {
  }
  return ret;
}

int ObFTParseHelper::make_token_array_json(
    const ObFTWordMap &words,
    common::ObIJsonBase *&json_root)
{
  int ret = OB_SUCCESS;
  JsonContainerBuilder tokens(false);
  for (ObFTWordMap::const_iterator it = words.begin(); OB_SUCC(ret) && it != words.end(); ++it) {
    ret = tokens.append_string(ObString(), it->first.get_word().get_string());
  }
  ObString binary;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(tokens.finish(binary))) {
  } else if (OB_FAIL(copy_json_binary(*allocator_, binary, json_root))) {
  }
  return ret;
}

} // end namespace storage
} // end namespace oceanbase
