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


#include "rust/fulltext_analysis.h"
#include "data_plane/fts/ob_fts_struct.h"
#include "lib/allocator/page_arena.h"
#include "lib/charset/ob_charset.h"
#include "lib/ob_errno.h"

#include <algorithm>
#include <cstdlib>
#include <limits>
#include <new>

namespace oceanbase::fulltext_analysis
{

using namespace common;

struct Charset::Keys
{
  ObArenaAllocator allocator_{"FtsCollationKeys"};
  storage::ObFTWordMap classes_;
};

Charset::Charset(int32_t type, int32_t collation)
    : type_(type), collation_(collation)
{
}

Charset::~Charset() = default;

size_t Charset::case_expansion() const
{
  const auto *cs = ObCharset::get_charset(static_cast<ObCollationType>(collation_));
  return nullptr == cs ? 0 : cs->casedn_multiply;
}

int32_t Charset::scan(
    rust::Slice<const uint8_t> text,
    size_t limit,
    rust::Vec<Unit> &units) const
{
  const auto *cs = ObCharset::get_charset(static_cast<ObCollationType>(collation_));
  if (nullptr == cs || units.capacity() < std::min(limit, text.size())) {
    return OB_INVALID_ARGUMENT;
  }

  const char *const begin = reinterpret_cast<const char *>(text.data());
  const char *const end = begin + text.size();
  const size_t no_alnum = std::numeric_limits<size_t>::max();
  for (const char *cur = begin; cur < end && units.size() < limit;) {
    int ctype = 0;
    const int ctype_width = cs->cset->ctype(cs, &ctype,
        reinterpret_cast<const unsigned char *>(cur), reinterpret_cast<const unsigned char *>(end));
    const int64_t width = ob_mbcharlen_ptr(cs, cur, end);
    const bool valid = width > 0 && width <= end - cur;
    const int64_t consumed = valid ? width
        : std::min<int64_t>(ctype_width != 0 ? std::abs(ctype_width) : 1, end - cur);
    const auto offset = static_cast<size_t>(cur - begin);
    Unit unit{offset, offset + consumed, false, false, no_alnum, no_alnum, valid};
    unit.word = 0 != (ctype & (_MY_U | _MY_L | _MY_NMR)) || *cur == '_';
    unit.english_delimiter = ob_isspace(cs, *cur) || ob_iscntrl(cs, *cur) || ob_ispunct(cs, *cur);
    for (int64_t i = 0; valid && i < consumed; ++i) {
      if (ob_isalnum(cs, cur[i])) {
        if (unit.first_alnum == no_alnum) {
          unit.first_alnum = offset + i;
        }
        unit.last_alnum = offset + i;
      }
    }
    units.push_back(unit);
    cur += consumed;
  }
  return OB_SUCCESS;
}

namespace
{

ObString slice_string(rust::Slice<const uint8_t> text, const Span &span)
{
  return ObString(static_cast<int32_t>(span.end - span.start),
                  reinterpret_cast<const char *>(text.data() + span.start));
}

} // namespace

int32_t Charset::normalize(
    rust::Slice<const uint8_t> text,
    rust::Slice<const Span> spans,
    rust::Slice<const uint8_t> stop_text,
    rust::Slice<const Span> stop_spans,
    rust::Vec<uint8_t> &bytes,
    rust::Vec<EncodedTerm> &terms) const
{
  int ret = OB_SUCCESS;
  const auto collation = static_cast<ObCollationType>(collation_);
  const auto *cs = ObCharset::get_charset(collation);
  if (nullptr == cs) {
    return OB_INVALID_ARGUMENT;
  }
  ObObjMeta meta;
  meta.set_type(static_cast<ObObjType>(type_));
  meta.set_collation_type(collation);
  ObObjMeta stop_meta;
  stop_meta.set_varchar();
  stop_meta.set_collation_type(CS_TYPE_UTF8MB4_GENERAL_CI);

  ObArenaAllocator allocator("FtsCharset");
  storage::ObFTWordMap stop_keys;
  if (!keys_) {
    std::unique_ptr<Keys> new_keys(new (std::nothrow) Keys());
    if (!new_keys) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(new_keys->classes_.create(std::max<size_t>(spans.size(), 2),
                                                  ObMemAttr("FtsCollation")))) {
    } else {
      keys_ = std::move(new_keys);
    }
  }

  for (size_t i = 0; OB_SUCC(ret) && i < spans.size(); ++i) {
    const ObString source = slice_string(text, spans[i]);
    ObString encoded;
    if (OB_FAIL(ObCharset::tolower(cs, source, encoded, allocator))) {
    } else if (encoded.empty()) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      const storage::ObFTWord word(encoded.length(), encoded.ptr(), meta);
      int64_t equality_key = 0;
      ret = keys_->classes_.get_refactored(word, equality_key);
      if (OB_HASH_NOT_EXIST == ret) {
        equality_key = keys_->classes_.size();
        ObString representative;
        if (OB_FAIL(ob_write_string(keys_->allocator_, encoded, representative))) {
        } else {
          const storage::ObFTWord stable(representative.length(), representative.ptr(), meta);
          ret = keys_->classes_.set_refactored(stable, equality_key);
        }
      }

      int64_t stop_key = static_cast<int64_t>(stop_spans.size());
      if (OB_SUCC(ret) && !stop_spans.empty()) {
        ObString converted;
        if (OB_FAIL(ObCharset::charset_convert(allocator, encoded, collation,
                                               CS_TYPE_UTF8MB4_GENERAL_CI, converted))) {
        } else if (converted == encoded && std::all_of(converted.ptr(),
                   converted.ptr() + converted.length(), [](unsigned char byte) { return byte < 0x80; })) {
          stop_key = -1;
        } else {
          if (!stop_keys.created()) {
            ret = stop_keys.create(stop_spans.size(), ObMemAttr("FtsCollation"));
            for (size_t j = 0; OB_SUCC(ret) && j < stop_spans.size(); ++j) {
              const ObString original = slice_string(stop_text, stop_spans[j]);
              const storage::ObFTWord entry(original.length(), original.ptr(), stop_meta);
              ret = stop_keys.set_refactored(entry, j);
            }
          }
          if (OB_SUCC(ret)) {
            const storage::ObFTWord stop_word(converted.length(), converted.ptr(), stop_meta);
            ret = stop_keys.get_refactored(stop_word, stop_key);
            if (OB_HASH_NOT_EXIST == ret) {
              ret = OB_SUCCESS;
            }
          }
        }
      }
      if (OB_SUCC(ret)) {
        const auto start = bytes.size();
        const auto *first = reinterpret_cast<const uint8_t *>(encoded.ptr());
        const auto length = static_cast<size_t>(encoded.length());
        if (length > bytes.capacity() - start || terms.size() == terms.capacity()) {
          return OB_ERR_UNEXPECTED;
        }
        for (size_t j = 0; j < length; ++j) {
          bytes.push_back(first[j]);
        }
        terms.push_back(EncodedTerm{Span{start, bytes.size()},
            static_cast<size_t>(equality_key), static_cast<size_t>(stop_key)});
      }
    }
  }
  return ret;
}

} // namespace oceanbase::fulltext_analysis
