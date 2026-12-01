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

#include "data_plane/fts/ob_fts_literal.h"
#include "data_plane/fts/ob_fts_parser_property.h"
#define USING_LOG_PREFIX STORAGE_FTS

#include "sql/resolver/ddl/ob_fts_parser_resolver.h"

namespace oceanbase
{
namespace sql
{

int ObFTParserResolverHelper::resolve_parser_properties(
    const peg::Node &options,
    common::ObIAllocator &allocator,
    common::ObString &parser_property)
{
  int ret = OB_SUCCESS;
  storage::ObFTParserJsonProps property;
  const auto properties = peg::table_option_properties(options);
  OZ(property.init());
  for (size_t i = 0; OB_SUCC(ret) && i < properties.size(); ++i) {
    OZ(resolve_fts_index_parser_properties(properties[i], property));
  }
  OZ(property.to_format_json(allocator, parser_property));
  return ret;
}

int ObFTParserResolverHelper::resolve_fts_index_parser_properties(
    const peg::Node &node,
    storage::ObFTParserJsonProps &property)
{
  int ret = OB_SUCCESS;
  switch (node.kind()) {
    case peg::NodeKind::ParserMinTokenSize:
      ret = property.set_integer_property(storage::ObFTSLiteral::CONFIG_NAME_MIN_TOKEN_SIZE,
                                          peg::table_option_number(node));
      break;
    case peg::NodeKind::ParserMaxTokenSize:
      ret = property.set_integer_property(storage::ObFTSLiteral::CONFIG_NAME_MAX_TOKEN_SIZE,
                                          peg::table_option_number(node));
      break;
    case peg::NodeKind::ParserNgramTokenSize:
      ret = property.set_integer_property(storage::ObFTSLiteral::CONFIG_NAME_NGRAM_TOKEN_SIZE,
                                          peg::table_option_number(node));
      break;
    case peg::NodeKind::ParserMinNgramSize:
      ret = property.set_integer_property(storage::ObFTSLiteral::CONFIG_NAME_MIN_NGRAM_SIZE,
                                          peg::table_option_number(node));
      break;
    case peg::NodeKind::ParserMaxNgramSize:
      ret = property.set_integer_property(storage::ObFTSLiteral::CONFIG_NAME_MAX_NGRAM_SIZE,
                                          peg::table_option_number(node));
      break;
    case peg::NodeKind::ParserStopwordTable:
      ret = property.set_string_property(storage::ObFTSLiteral::CONFIG_NAME_STOPWORD_TABLE,
                                         syntax_text(peg::table_option_text(node)));
      break;
    case peg::NodeKind::ParserDictTable:
      ret = property.set_string_property(storage::ObFTSLiteral::CONFIG_NAME_DICT_TABLE,
                                         syntax_text(peg::table_option_text(node)));
      break;
    case peg::NodeKind::ParserQuantifierTable:
      ret = property.set_string_property(storage::ObFTSLiteral::CONFIG_NAME_QUANTIFIER_TABLE,
                                         syntax_text(peg::table_option_text(node)));
      break;
    case peg::NodeKind::ParserIkMode:
      ret = property.set_string_property(storage::ObFTSLiteral::CONFIG_NAME_IK_MODE,
                                         syntax_text(peg::table_option_text(node)));
      break;
    default: {
      ret = OB_INVALID_ARGUMENT;
      break;
    }
  }
  return ret;
}

} // end namespace sql
} // end namespace oceanbase
