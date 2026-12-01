// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.


#pragma once

#include "rust/cxx.h"
#include <cstdint>
#include <memory>

namespace oceanbase::fulltext_analysis {

struct Unit;
struct Span;
struct EncodedTerm;

// Call-scoped adapter for the existing database charset and datum collation.
class Charset final
{
public:
  explicit Charset(int32_t type, int32_t collation);
  ~Charset();

  size_t case_expansion() const;

  int32_t scan(
      rust::Slice<const uint8_t> text,
      size_t limit,
      rust::Vec<Unit> &units) const;

  int32_t normalize(
      rust::Slice<const uint8_t> text,
      rust::Slice<const Span> spans,
      rust::Slice<const uint8_t> stop_text,
      rust::Slice<const Span> stop_spans,
      rust::Vec<uint8_t> &bytes,
      rust::Vec<EncodedTerm> &terms) const;

private:
  struct Keys;
  mutable std::unique_ptr<Keys> keys_;
  int32_t type_;
  int32_t collation_;
};

} // namespace oceanbase::fulltext_analysis
