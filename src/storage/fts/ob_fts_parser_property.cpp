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

#include "data_plane/fts/ob_fts_parser_property.h"
#include "rust/fulltext_analysis.h"
#include <inttypes.h>

#include "common/json_type/ob_json_base.h"
#include "common/json_type/ob_json_parse.h"
#include "common/json_type/json_builder.h"
#include "lib/list/ob_dlist.h"
#include "lib/ob_errno.h"
#include "lib/oblog/ob_log_module.h"
#include "lib/string/ob_string.h"
#include "lib/utility/ob_macro_utils.h"
#include "lib/utility/ob_print_utils.h"
#include "storage/fts/ob_fts_literal.h"
#include "data_plane/fts/ob_fts_parser_helper.h"

#define USING_LOG_PREFIX STORAGE_FTS

namespace oceanbase
{
namespace storage
{


static int set_json_property(ObIAllocator &allocator, ObIJsonBase *&root,
    const ObString &key, ObIJsonBase *value)
{
  int ret = OB_SUCCESS;
  JsonContainerBuilder builder(true);
  ObString previous;
  ObString addition;
  ObString binary;
  ObIJsonBase *replacement = nullptr;
  if (OB_FAIL(root->get_raw_binary(previous, &allocator))) {
  } else if (OB_FAIL(value->get_raw_binary(addition, &allocator))) {
  } else if (OB_FAIL(builder.extend(previous))) {
  } else if (OB_FAIL(builder.append(key, addition))) {
  } else if (OB_FAIL(builder.finish(binary))) {
  } else if (OB_FAIL(copy_json_binary(allocator, binary, replacement))) {
  } else {
    OB_DELETEx(ObIJsonBase, &allocator, root);
    root = replacement;
  }
  return ret;
}


int ObFTParserJsonProps::init()
{
  int ret = OB_SUCCESS;
  if (is_inited_) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(ObJsonBaseFactory::get_json_base(&allocator_, ObString("{}"),
      ObJsonInType::JSON_TEXT, root_))) {
  } else {
    is_inited_ = true;
  }

  if (OB_FAIL(ret)) {
    OB_DELETEx(ObIJsonBase, &allocator_, root_);
    root_ = nullptr;
  }

  return ret;
}

namespace
{

const char *parser_property_error(fulltext_analysis::ConfigStatus status)
{
  using fulltext_analysis::ConfigStatus;
  switch (status) {
    case ConfigStatus::MinTokenSize: return ObFTSLiteral::MIN_TOKEN_SIZE_SCOPE_STR;
    case ConfigStatus::MaxTokenSize: return ObFTSLiteral::MAX_TOKEN_SIZE_SCOPE_STR;
    case ConfigStatus::TokenSizeRange: return ObFTSLiteral::MIN_MAX_TOKEN_SIZE_SCOPE_STR;
    case ConfigStatus::NgramTokenSize: return ObFTSLiteral::NGRAM_TOKEN_SIZE_SCOPE_STR;
    case ConfigStatus::MinNgramSize: return ObFTSLiteral::MIN_NGRAM_SIZE_SCOPE_STR;
    case ConfigStatus::MaxNgramSize: return ObFTSLiteral::MAX_NGRAM_SIZE_SCOPE_STR;
    case ConfigStatus::NgramSizeRange: return ObFTSLiteral::NGRAM_MIN_MAX_TOKEN_SIZE_SCOPE_STR;
    case ConfigStatus::IkMode: return ObFTSLiteral::IK_MODE_SCOPE_STR;
    default: return "parser properties invalid.";
  }
}

} // namespace

int ObFTParserJsonProps::set_integer_property(const char *name, const int64_t value)
{
  int ret = OB_SUCCESS;
  const auto status = fulltext_analysis::validate_integer_option(
      {reinterpret_cast<const uint8_t *>(name), STRLEN(name)}, value);
  ObIJsonBase *node = nullptr;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else if (status != fulltext_analysis::ConfigStatus::Ok) {
    ret = OB_INVALID_ARGUMENT;
    LOG_USER_ERROR(OB_INVALID_ARGUMENT, parser_property_error(status));
  } else if (OB_FAIL(make_json_integer(allocator_, value, node))) {
  } else if (OB_FAIL(set_json_property(allocator_, root_, ObString(name), node))) {
  }
  OB_DELETEx(ObIJsonBase, &allocator_, node);
  return ret;
}

int ObFTParserJsonProps::set_string_property(const char *name, const ObString &value)
{
  int ret = OB_SUCCESS;
  ObIJsonBase *node = nullptr;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(make_json_string(allocator_, value, node))) {
  } else if (OB_FAIL(set_json_property(allocator_, root_, ObString(name), node))) {
  }
  OB_DELETEx(ObIJsonBase, &allocator_, node);
  return ret;
}

int ObFTParserJsonProps::parse_from_valid_str(const ObString &str)
{
  int ret = OB_SUCCESS;
  ObIJsonBase *root = nullptr;

  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else if (str.empty()) {
    // do nothing and use default {}
  } else if (OB_FAIL(ObJsonBaseFactory::get_json_base(&allocator_, str, ObJsonInType::JSON_TEXT, root))) {
  } else {
    OB_DELETEx(ObIJsonBase, &allocator_, root_);
    root_ = root;
  }
  return ret;
}

bool ObFTParserJsonProps::is_empty() const
{
  return (root_ == nullptr) || (root_->element_count() == 0);
}

int ObFTParserJsonProps::to_format_json(ObIAllocator &alloc, ObString &str)
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    if (is_empty()) {
      str = ObString(); // just make it empty;
    } else {
      ObJsonBuffer j_buf(&alloc);
      if (OB_FAIL(root_->print(j_buf, false))) {
      } else {
        str = j_buf.string();
      }
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_min_token_size(int64_t &size) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(
            root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_MIN_TOKEN_SIZE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_INT) {
    } else {
      size = value->get_int();
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_max_token_size(int64_t &size) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(
            root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_MAX_TOKEN_SIZE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_INT) {
    } else {
      size = value->get_int();
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_ngram_token_size(int64_t &size) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(
            root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_NGRAM_TOKEN_SIZE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_INT) {
    } else {
      size = value->get_int();
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_ik_mode(ObString &ik_mode) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_IK_MODE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_STRING) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      ik_mode.assign_ptr(value->get_data(), value->get_data_length());
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_min_ngram_token_size(int64_t &size) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(
            root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_MIN_NGRAM_SIZE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_INT) {
    } else {
      size = value->get_int();
    }
  }
  return ret;
}

int ObFTParserJsonProps::config_get_max_ngram_token_size(int64_t &size) const
{
  int ret = OB_SUCCESS;
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ObIJsonBase *value = nullptr;
    if (OB_FAIL(
            root_->get_object_value(ObString(ObFTSLiteral::CONFIG_NAME_MAX_NGRAM_SIZE), value))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
      } else {
      }
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (value->json_type() != ObJsonNodeType::J_INT) {
    } else {
      size = value->get_int();
    }
  }
  return ret;
}

int ObFTParserJsonProps::rebuild_props_for_ddl(
    const ObString &parser_name,
    const common::ObCollationType &type,
    const bool log_to_user)
{
  using fulltext_analysis::ConfigStatus;
  int ret = OB_SUCCESS;
  ObFTParser parser;
  ObJsonBuffer json(&allocator_);
  if (!IS_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(parser.parse_from_str(parser_name.ptr(), parser_name.length()))) {
  } else if (OB_FAIL(root_->print(json, false))) {
  } else {
    const auto &name = parser.get_parser_name();
    const auto text = json.string();
    const auto result = fulltext_analysis::validate_properties(
        {reinterpret_cast<const uint8_t *>(name.str()), static_cast<size_t>(name.len())},
        {reinterpret_cast<const uint8_t *>(text.ptr()), static_cast<size_t>(text.length())},
        ObCharset::charset_type_by_coll(type) == CHARSET_UTF8MB4);
    switch (result.status) {
      case ConfigStatus::Ok:
        ret = parse_from_valid_str(ObString(result.json.size(), result.json.data()));
        break;
      case ConfigStatus::IkCharset:
        ret = OB_NOT_SUPPORTED;
        if (log_to_user) {
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "the charset is");
        }
        break;
      case ConfigStatus::UnsupportedOptions: {
        ret = OB_NOT_SUPPORTED;
        if (log_to_user) {
          char buffer[64];
          int64_t pos = 0;
          if (OB_SUCCESS == databuff_printf(buffer, sizeof(buffer), pos, "%.*s config",
                                            static_cast<int>(name.len()), name.str())) {
            LOG_USER_ERROR(OB_NOT_SUPPORTED, buffer);
          }
        }
        break;
      }
      default:
        ret = OB_INVALID_ARGUMENT;
        if (log_to_user) {
          LOG_USER_ERROR(OB_INVALID_ARGUMENT, parser_property_error(result.status));
        }
        break;
    }
  }

  return ret;
}

ObFTParserJsonProps::ObFTParserJsonProps()
    : allocator_("FTJsonProps"), root_(NULL), is_inited_(false)
{
}

ObFTParserJsonProps::~ObFTParserJsonProps()
{
  if (!OB_ISNULL(root_)) {
    root_->reset();
    root_->~ObIJsonBase();
    root_ = nullptr;
  }
  allocator_.reset();
}

#define __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma)                                                \
  do {                                                                                             \
    if (need_comma) {                                                                              \
      if (OB_FAIL(databuff_printf(buf, buf_len, pos, ","))) {                                      \
        LOG_WARN("fail to printf comma", K(ret), K(buf_len), K(pos));                              \
      }                                                                                            \
    }                                                                                              \
    need_comma = true;                                                                             \
  } while (0)

int ObFTParserJsonProps::show_parser_properties(const ObFTParserJsonProps &properties,
                                                char *buf,
                                                const int64_t buf_len,
                                                int64_t &pos)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!properties.is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (properties.is_empty()) {
    // not output properties
  } else {
    if (OB_FAIL(databuff_printf(buf, buf_len, pos, "PARSER_PROPERTIES=("))) {
    }

    bool need_comma = false;

    int64_t min_token_size = 0;
    if (FAILEDx(properties.config_get_min_token_size(min_token_size))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=%" PRId64 "",
                                  ObFTSLiteral::CONFIG_NAME_MIN_TOKEN_SIZE,
                                  min_token_size))) {
      }
    }

    int64_t max_token_size = 0;
    if (FAILEDx(properties.config_get_max_token_size(max_token_size))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=%" PRId64 "",
                                  ObFTSLiteral::CONFIG_NAME_MAX_TOKEN_SIZE,
                                  max_token_size))) {
      }
    }

    ObString ik_mode;
    if (FAILEDx(properties.config_get_ik_mode(ik_mode))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=\"%.*s\"",
                                  ObFTSLiteral::CONFIG_NAME_IK_MODE,
                                  static_cast<int>(ik_mode.length()),
                                  ik_mode.ptr()))) {
      }
    }

    int64_t ngram_token_size = 0;
    if (FAILEDx(properties.config_get_ngram_token_size(ngram_token_size))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=%" PRId64 "",
                                  ObFTSLiteral::CONFIG_NAME_NGRAM_TOKEN_SIZE,
                                  ngram_token_size))) {
      }
    }

    int64_t min_ngram_token_size = 0;
    if (FAILEDx(properties.config_get_min_ngram_token_size(min_ngram_token_size))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=%" PRId64 "",
                                  ObFTSLiteral::CONFIG_NAME_MIN_NGRAM_SIZE,
                                  min_ngram_token_size))) {
      }
    }

    int64_t max_ngram_token_size = 0;
    if (FAILEDx(properties.config_get_max_ngram_token_size(max_ngram_token_size))) {
      if (OB_SEARCH_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      __FT_PARSER_PROPERTY_SHOW_COMMA(need_comma);
      if (FAILEDx(databuff_printf(buf,
                                  buf_len,
                                  pos,
                                  "%s=%" PRId64 "",
                                  ObFTSLiteral::CONFIG_NAME_MAX_NGRAM_SIZE,
                                  max_ngram_token_size))) {
      }
    }

    if (FAILEDx(databuff_printf(buf, buf_len, pos, ") "))) {
    }
  }

  return ret;
}

#undef __FT_PARSER_PROPERTY_SHOW_COMMA

int ObFTParserJsonProps::tokenize_array_to_props_json(ObIAllocator &allocator,
                                                      ObIJsonBase *array,
                                                      ObString &json_str)
{
  int ret = OB_SUCCESS;

  ObArenaAllocator alloc;
  JsonContainerBuilder properties_root(true);

  if (OB_ISNULL(array)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < array->element_count(); i++) {
      ObIJsonBase *array_value_item = nullptr;
      ObString config_name;
      ObIJsonBase *config_value = nullptr;
      if (OB_FAIL(array->get_array_element(i, array_value_item))) {
      } else if (array_value_item->json_type() != ObJsonNodeType::J_OBJECT) {
        ret = OB_INVALID_ARGUMENT;
      } else if (1 != array_value_item->element_count()) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(array_value_item->get_object_value(0, config_name, config_value))) {
      } else {
        ObString binary;
        if (OB_FAIL(config_value->get_raw_binary(binary, &alloc))) {
        } else if (OB_FAIL(properties_root.append(config_name, binary))) {
        }
      }
    }
    ObString binary;
    ObString text;
    if (FAILEDx(properties_root.finish(binary))) {
    } else if (FAILEDx(properties_root.format(text))) {
    } else if (FAILEDx(ob_write_string(allocator, text, json_str))) {
    }
  }

  return ret;
}
} // end namespace storage
} // end namespace oceanbase
