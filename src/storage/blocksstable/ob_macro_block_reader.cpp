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

namespace oceanbase
{
using namespace common;
using namespace storage;
using namespace share;
using namespace compaction;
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
  int ret = OB_SUCCESS;
  ObMicroBlockHeader header;
  int64_t header_size = 0;
  int64_t pos = 0;
  if (OB_ISNULL(buf)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid arguments to decompress data", K(ret), KP(buf), K(size));
  } else if (OB_FAIL(header.deserialize(buf, size, pos))) {
  } else if (OB_UNLIKELY(size < header.header_size_)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), K(size), "header_size", header.header_size_);
  } else {
    is_compressed = header.is_compressed_data();

    if (!is_compressed) {
      uncomp_buf = buf;
      uncomp_size = size;
    } else if (OB_FAIL(decompress_data_buf(compressor_type, buf, header_size,
        buf + header_size, size - header_size, uncomp_buf, uncomp_size))) {
    }
  }
  return ret;
}

int ObMacroBlockReader::decompress_data_buf(
    const common::ObCompressorType compressor_type,
    const char *header_buf,
    const int64_t header_size,
    const char *data_buf,
    const int64_t data_buf_size,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    ObIAllocator *ext_allocator)
{
  // uncomp_buf: header + uncomp_data
  int ret = OB_SUCCESS;
  ObMicroBlockHeader header;
  ObMicroBlockHeader *copied_header = nullptr;
  int64_t pos = 0;
  if (OB_ISNULL(data_buf) || OB_ISNULL(header_buf)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(header.deserialize(header_buf, header_size, pos))) {
  } else {
    const int64_t data_length = header.data_length_;
    uncomp_size = header_size + data_length;
    int64_t pos = 0;
    if (OB_FAIL(ret)) {
    } else if (OB_NOT_NULL(ext_allocator)) {
      // decompress data to buffer from external allocator
      char *ext_uncomp_buf = nullptr;
      if (OB_FAIL(alloc_buf(*ext_allocator, uncomp_size, ext_uncomp_buf))) {
      } else {
        const auto result = compression::decompress(
            static_cast<uint8_t>(compressor_type),
            reinterpret_cast<const uint8_t *>(data_buf), data_buf_size,
            reinterpret_cast<uint8_t *>(ext_uncomp_buf + header_size), data_length);
        if (OB_FAIL(compression_error_code(result.code))) {
        } else if (OB_FAIL(header.deep_copy(ext_uncomp_buf, header_size, pos, copied_header))) {
        } else {
          uncomp_size = static_cast<int64_t>(result.size);
          uncomp_buf = ext_uncomp_buf;
          uncomp_size += header_size;
        }
      }

      if (OB_FAIL(ret) && OB_NOT_NULL(ext_uncomp_buf)) {
        ext_allocator->free(ext_uncomp_buf);
      }
    } else if (OB_FAIL(alloc_buf(uncomp_size, uncomp_buf_, uncomp_buf_size_))) {
    } else if (const auto result = compression::decompress(
                   static_cast<uint8_t>(compressor_type),
                   reinterpret_cast<const uint8_t *>(data_buf), data_buf_size,
                   reinterpret_cast<uint8_t *>(uncomp_buf_ + header_size), data_length);
               OB_FAIL(compression_error_code(result.code))) {
    } else if (OB_FAIL(header.deep_copy(uncomp_buf_, header_size, pos, copied_header))) {
    } else {
      uncomp_size = static_cast<int64_t>(result.size);
      uncomp_buf = uncomp_buf_;
      uncomp_size += header_size;
    }
  }
  return ret;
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

int ObMacroBlockReader::decompress_data_with_prealloc_buf(
    const common::ObCompressorType compressor_type,
    const char *buf,
    const int64_t size,
    char *uncomp_buf,
    const int64_t uncomp_buf_size)
{
  int ret = OB_SUCCESS;
  int64_t uncomp_size = 0;
  if (OB_ISNULL(buf) || OB_UNLIKELY(size <= 0) || OB_ISNULL(uncomp_buf)
      || OB_UNLIKELY(uncomp_buf_size <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (size == uncomp_buf_size) {
    MEMCPY(uncomp_buf, buf, size);
  } else {
    const auto result = compression::decompress(
        static_cast<uint8_t>(compressor_type),
        reinterpret_cast<const uint8_t *>(buf), size,
        reinterpret_cast<uint8_t *>(uncomp_buf), uncomp_buf_size);
    if (OB_FAIL(compression_error_code(result.code))) {
    } else {
      uncomp_size = static_cast<int64_t>(result.size);
      if (OB_UNLIKELY(uncomp_size != uncomp_buf_size)) {
        ret = OB_ERR_UNEXPECTED;
      }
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
  if (OB_ISNULL(input)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(header.deserialize_and_check_header(input, size))) {
  } else if (OB_UNLIKELY(size < header.header_size_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(do_decompress_data(header, deserialize_meta, input, size,
      uncomp_buf, uncomp_size, is_compressed, need_deep_copy, ext_allocator))) {
  }

  return ret;
}

int ObMacroBlockReader::do_decompress_data(
    const ObMicroBlockHeader &header,
    const ObMicroBlockDesMeta &deserialize_meta,
    const char *src_buf,
    const int64_t src_buf_size,
    const char *&uncomp_buf,
    int64_t &uncomp_size,
    bool &is_compressed,
    const bool need_deep_copy,
    ObIAllocator *ext_allocator)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  ObMicroBlockHeader *copied_micro_header = nullptr;
  if (OB_ISNULL(src_buf)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const char *payload_buf = src_buf + header.header_size_;
    int64_t payload_size = src_buf_size - header.header_size_;
    is_compressed = header.is_compressed_data();
    if (OB_SUCC(ret) && !is_compressed) {
      uncomp_size = header.header_size_ + payload_size;
      int64_t pos = 0;
      if (!need_deep_copy) {
        // no need to concatenate
        uncomp_buf = src_buf;
      } else if (need_deep_copy && OB_NOT_NULL(ext_allocator)) {
        // deep copy data to buffer from external allocator
        char *ext_uncomp_buf = nullptr;
        if (OB_FAIL(alloc_buf(*ext_allocator, uncomp_size, ext_uncomp_buf))) {
        } else if (OB_FAIL(header.deep_copy(ext_uncomp_buf, uncomp_size, pos, copied_micro_header))) {
        } else {
          MEMCPY(ext_uncomp_buf + pos, payload_buf, payload_size);
          uncomp_buf = ext_uncomp_buf;
        }

        if (OB_FAIL(ret) && OB_NOT_NULL(ext_uncomp_buf)) {
          ext_allocator->free(ext_uncomp_buf);
        }
      } else if (OB_FAIL(alloc_buf(uncomp_size, uncomp_buf_, uncomp_buf_size_))) {
      } else if (OB_FAIL(header.deep_copy(uncomp_buf_, uncomp_size, pos, copied_micro_header))) {
      } else {
        MEMCPY(uncomp_buf_ + pos, payload_buf, payload_size);
        uncomp_buf = uncomp_buf_;
      }
    }

    if (OB_SUCC(ret) && is_compressed) {
      if (OB_FAIL(decompress_data_buf(deserialize_meta.compressor_type_, src_buf, header.header_size_,
          payload_buf, payload_size, uncomp_buf, uncomp_size, ext_allocator))) {
      }
    }
  }

  return ret;
}
} /* namespace blocksstable */
} /* namespace oceanbase */
