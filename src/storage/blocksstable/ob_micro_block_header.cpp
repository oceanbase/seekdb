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

#include <cstring>
#include "ob_micro_block_header.h"
#include "rust/micro_block.h"

namespace oceanbase
{
namespace blocksstable
{
int record_status(const micro_block::Code code)
{
  switch (code) {
    case micro_block::Code::Ok: return OB_SUCCESS;
    case micro_block::Code::InvalidArgument: return OB_INVALID_ARGUMENT;
    case micro_block::Code::InvalidData: return OB_INVALID_DATA;
    case micro_block::Code::ChecksumMismatch: return OB_PHYSIC_CHECKSUM_ERROR;
    case micro_block::Code::Unsupported: return OB_NOT_SUPPORTED;
    case micro_block::Code::OutputTooSmall: return OB_BUF_NOT_ENOUGH;
    case micro_block::Code::SizeOverflow: return OB_SIZE_OVERFLOW;
    default: return OB_ERR_UNEXPECTED;
  }
}

namespace
{
rust::Slice<const uint8_t> bytes(const char *buf, const int64_t size)
{
  return {reinterpret_cast<const uint8_t *>(buf), static_cast<size_t>(size)};
}

} // namespace

void ObMicroBlockHeader::set_record(const micro_block::RecordMetadata &meta, const char *prefix)
{
  header_size_ = meta.header_size;
  stored_size_ = meta.stored_size;
  expanded_size_ = meta.expanded_size;
  column_count_ = meta.column_count;
  rowkey_column_count_ = meta.rowkey_column_count;
  row_count_ = meta.row_count;
  row_store_type_ = meta.row_store_type;
  original_length_ = meta.original_length;
  max_merged_trans_version_ = meta.max_merged_trans_version;
  data_length_ = meta.data_length;
  data_zlength_ = meta.data_zlength;
  data_checksum_ = meta.data_checksum;
  has_column_checksum_ = meta.has_column_checksum;
  has_string_out_row_ = meta.has_string_out_row;
  all_lob_in_row_ = meta.all_lob_in_row;
  contains_hash_index_ = meta.contains_hash_index;
  has_min_merged_trans_version_ = meta.has_min_merged_trans_version;
  min_merged_trans_version_ = meta.min_merged_trans_version;
  single_version_rows_ = meta.single_version_rows;
  contain_uncommitted_rows_ = meta.contain_uncommitted_rows;
  is_last_row_last_flag_ = meta.is_last_row_last_flag;
  rebind_prefix(prefix);
}

int ObMicroBlockHeader::read(const char *buf, const int64_t buf_len,
    const micro_block::RecordReadMode mode)
{
  int ret = OB_SUCCESS;
  stored_record_checked_ = false;
  if (nullptr == buf || buf_len < 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto input = bytes(buf, buf_len);
    const auto result = micro_block::read_record(input, mode);
    if (OB_FAIL(record_status(result.code))) {
    } else {
      set_record(result.metadata, buf);
      stored_record_checked_ = mode == micro_block::RecordReadMode::StoredRecord
          || mode == micro_block::RecordReadMode::StoredPrefix;
    }
  }
  return ret;
}

int ObMicroBlockHeader::deserialize(const char *buf, const int64_t buf_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  if (nullptr == buf || pos < 0 || pos > buf_len) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(read(buf + pos, buf_len - pos, micro_block::RecordReadMode::Header))) {
  } else {
    pos += header_size_;
  }
  return ret;
}

int ObMicroBlockHeader::deserialize_and_check_header(const char *buf, const int64_t size)
{
  return read(buf, size, micro_block::RecordReadMode::CheckedHeader);
}

int ObMicroBlockHeader::deserialize_and_check_record(const char *buf, const int64_t size)
{
  return read(buf, size, micro_block::RecordReadMode::StoredRecord);
}

int ObMicroBlockHeader::deserialize_and_check_record_prefix(const char *buf, const int64_t size)
{
  return read(buf, size, micro_block::RecordReadMode::StoredPrefix);
}

int ObMicroBlockHeader::accumulate_column_checksums(int64_t *sums) const
{
  int ret = OB_SUCCESS;
  if (nullptr == sums || !has_column_checksum_ || nullptr == prefix_) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = record_status(micro_block::accumulate_record_column_checksums(
        bytes(prefix_, header_size_), rust::Slice<int64_t>(sums, column_count_)));
  }
  return ret;
}

int ObMicroBlockHeader::copy_prefix(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (nullptr == buf || nullptr == prefix_ || pos < 0 || pos > buf_len || !is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (header_size_ > buf_len - pos) {
    ret = OB_BUF_NOT_ENOUGH;
  } else {
    std::memmove(buf + pos, prefix_, header_size_);
  }
  if (OB_SUCC(ret)) {
    pos += header_size_;
  }
  return ret;
}

} // namespace blocksstable
} // namespace oceanbase
