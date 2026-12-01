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

#pragma once

#include <cstddef>
#include <cstdint>
#include "rust/cxx.h"

namespace oceanbase {
namespace sql {
class ObDASLegacyTRMergeIter;
}
namespace fulltext {
struct Block;
struct Corpus;
struct Count;
struct DocKey;
struct Hit;
struct Posting;
struct ReadResult;
enum class ScanStart : uint8_t;

// Synchronously borrows the query's DAS source tree during one Rust call.
class PostingSource
{
public:
  explicit PostingSource(sql::ObDASLegacyTRMergeIter &iter) : iter_(iter) {}
  int32_t corpus_stats(Corpus &out);
  int32_t document_frequency(size_t term, Count &out);
  int32_t read_postings(size_t term, ScanStart start, DocKey after,
      rust::Slice<Posting> out, ReadResult &result);
  int32_t read_block(size_t term, DocKey id, Block &out);
  int32_t filter_hits(rust::Slice<const Hit> hits, rust::Slice<uint8_t> passed);

private:
  sql::ObDASLegacyTRMergeIter &iter_;
};
}
}
