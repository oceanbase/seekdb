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

#define USING_LOG_PREFIX STORAGE
#include "ob_macro_block_reader.h"
#include "data_plane/scheduler/ob_dag_scheduler.h"

namespace oceanbase
{
using namespace common;
using namespace storage;
using namespace share;
namespace blocksstable
{

ObMacroBlockReader::ObMacroBlockReader()
    :uncomp_buf_(NULL),
     uncomp_buf_size_(0),
     allocator_(ObModIds::OB_CS_SSTABLE_READER, OB_MALLOC_NORMAL_BLOCK_SIZE)
{
  if (share::is_reserve_mode()) {
    allocator_.set_ctx_id(ObCtxIds::MERGE_RESERVE_CTX_ID);
  }
}

ObMacroBlockReader::~ObMacroBlockReader()
{
}

int ObMacroBlockReader::decompress_data(
    const common::ObCompressorType compressor_type,
    const char *buf,
    const int64_t size,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed)
{
  const ObMicroBlockDesMeta meta(compressor_type, common::MAX_ROW_STORE);
  return decompress_data(meta, buf, size, uncomp_buf, uncomp_size, is_compressed);
}

int ObMacroBlockReader::decompress_data(
    const ObSSTableMacroBlockHeader &block_header,
    const char *buf,
    const int64_t size,
    const bool need_deep_copy,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf) || OB_UNLIKELY(!block_header.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid arguments to decompress data",
        K(ret), KP(buf), K(size), K(block_header));
  } else {
    ObMicroBlockDesMeta deserialize_meta(
        block_header.get_compressor_type(),
        static_cast<common::ObRowStoreType>(block_header.fixed_header_.row_store_type_));
    if (OB_FAIL(decompress_data(deserialize_meta, buf, size, uncomp_buf, uncomp_size,
        is_compressed, need_deep_copy, nullptr/*ext_allocator*/))) {
    }
  }
  return ret;
}

int ObMacroBlockReader::decompress_data(
    const ObSimplifiedSSTableMacroBlockHeader &block_header,
    const char *buf,
    const int64_t size,
    const bool need_deep_copy,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf) || OB_UNLIKELY(!block_header.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid arguments to decompress data",
        K(ret), KP(buf), K(size), K(block_header));
  } else {
    ObMicroBlockDesMeta deserialize_meta(
        block_header.compressor_type_,
        static_cast<common::ObRowStoreType>(block_header.row_store_type_));
    if (OB_FAIL(decompress_data(deserialize_meta, buf, size, uncomp_buf, uncomp_size,
        is_compressed, need_deep_copy, nullptr/*ext_allocator*/))) {
    }
  }
  return ret;
}

int ObMacroBlockReader::expand_record_into(
    const ObMicroBlockHeader &header,
    const common::ObCompressorType compressor_type,
    char *out,
    const int64_t out_size)
{
  int ret = OB_SUCCESS;
  const char *record = header.get_prefix();
  if (OB_ISNULL(out) || OB_UNLIKELY(!header.has_checked_stored_record()
      || out_size != header.get_expanded_size() || header.data_zlength_ == 0 || header.data_length_ == 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!header.is_compressed_data()) {
    MEMCPY(out, record, out_size);
  } else {
    const auto result = compression::decompress(
        static_cast<uint8_t>(compressor_type),
        reinterpret_cast<const uint8_t *>(record + header.header_size_), header.data_zlength_,
        reinterpret_cast<uint8_t *>(out + header.header_size_), header.data_length_);
    if (OB_FAIL(compression_error_code(result.code))) {
    } else if (OB_UNLIKELY(result.size != header.data_length_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      MEMCPY(out, record, header.header_size_);
    }
  }
  return ret;
}


int ObMacroBlockReader::alloc_buf(const int64_t req_size, char *&buf, int64_t &buf_size)
{
  int ret = OB_SUCCESS;
  if (NULL == buf || buf_size < req_size) {
    if (nullptr != buf) {
      allocator_.reuse();
      buf = nullptr;
    }
    if (NULL == (buf = static_cast<char*>(allocator_.alloc(req_size)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      STORAGE_LOG(WARN, "Fail to allocate memory for buf, ", K(req_size), K(ret));
    } else {
      buf_size = req_size;
    }
  }
  return ret;
}

int ObMacroBlockReader::alloc_buf(ObIAllocator &allocator, const int64_t buf_size, char *&buf)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_size)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  return ret;
}

int ObMacroBlockReader::decompress_data(
    const ObMicroBlockDesMeta &deserialize_meta,
    const char *input,
    const int64_t size,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed,
    const bool need_deep_copy,
    ObIAllocator *ext_allocator)
{
  int ret = OB_SUCCESS;
  ObMicroBlockHeader header;
  if (OB_FAIL(header.deserialize_and_check_record(input, size))) {
  } else if (OB_FAIL(expand_record(header, deserialize_meta.compressor_type_,
      uncomp_buf, uncomp_size, is_compressed, need_deep_copy, ext_allocator))) {
  }

  return ret;
}

int ObMacroBlockReader::expand_record(
    const ObMicroBlockHeader &header,
    const common::ObCompressorType compressor_type,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed,
    const bool need_deep_copy,
    ObIAllocator *ext_allocator)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!header.has_checked_stored_record())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    is_compressed = header.is_compressed_data();
    if (!is_compressed && !need_deep_copy) {
      uncomp_buf = header.get_prefix();
      uncomp_size = header.get_stored_size();
    } else {
      const int64_t output_size = header.get_expanded_size();
      char *out = nullptr;
      if (nullptr != ext_allocator) {
        ret = alloc_buf(*ext_allocator, output_size, out);
      } else if (OB_SUCC(alloc_buf(output_size, uncomp_buf_, uncomp_buf_size_))) {
        out = uncomp_buf_;
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(expand_record_into(header, compressor_type, out, output_size))) {
      } else {
        uncomp_buf = out;
        uncomp_size = output_size;
      }
      if (OB_FAIL(ret) && nullptr != ext_allocator && nullptr != out) {
        ext_allocator->free(out);
      }
    }
  }
  return ret;
}


} /* namespace blocksstable */
} /* namespace oceanbase */
