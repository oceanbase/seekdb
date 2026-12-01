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

#ifndef OCEANBASE_STORAGE_BLOCKSSTABLE_OB_SSTABLE_META_INFO_H_
#define OCEANBASE_STORAGE_BLOCKSSTABLE_OB_SSTABLE_META_INFO_H_

#include "lib/utility/ob_unify_serialize.h"
#include "lib/container/ob_iarray.h"
#include "storage/meta_mem/ob_meta_obj_struct.h"
#include "storage/tablet/ob_tablet_create_sstable_param.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
#include "storage/blocksstable/ob_imicro_block_reader.h"

namespace oceanbase::storage_io { struct BlockOwner; }

namespace oceanbase
{
namespace storage
{
class ObLinkedMacroBlockItemReader;
class ObLinkedMacroBlockItemWriter;
}
namespace blocksstable
{

template <typename Meta>
int serialize_sstable_meta_payload(
    char *buf, const int64_t buf_len, int64_t &pos, const int64_t len,
    const Meta &meta, int (Meta::*serialize_payload)(char *, int64_t, int64_t &) const)
{
  int64_t tmp_pos = 0;
  int ret = (meta.*serialize_payload)(buf + pos, buf_len, tmp_pos);
  if (OB_SUCC(ret)) {
    if (OB_UNLIKELY(len != tmp_pos)) {
      ret = common::OB_ERR_UNEXPECTED;
    } else {
      pos += tmp_pos;
    }
  }
  return ret;
}

class ObRootBlockInfo final
{
public:
  ObRootBlockInfo();
  ~ObRootBlockInfo();
  bool is_valid() const;
  void reset();
  int serialize(char *buf, const int64_t buf_len, int64_t &pos) const;
  int deserialize(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta,
      const char *buf,
      const int64_t data_len,
      int64_t &pos);
  int64_t get_serialize_size() const;
  int init_root_block_info(
      common::ObArenaAllocator &allocator,
      const storage::ObMetaDiskAddr &addr,
      const ObMicroBlockData &block_data,
      const common::ObRowStoreType row_store_type);
  int load_root_block_data(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta);
  int transform_root_block_extra_buf(common::ObArenaAllocator &allocator);
  int deep_copy(
      char *buf,
      const int64_t buf_len,
      int64_t &pos,
      ObRootBlockInfo &other) const;
  OB_INLINE int64_t get_variable_size() const
  {
    int64_t size = block_data_.total_size();
    if (orig_block_buf_ != nullptr && orig_block_buf_ != block_data_.buf_) {
      size += addr_.size();
    }
    return size;
  }
  OB_INLINE const storage::ObMetaDiskAddr &get_addr() const { return addr_; }
  OB_INLINE const ObMicroBlockData &get_block_data() const { return block_data_; }
  OB_INLINE const char *get_orig_block_buf() const { return orig_block_buf_; }

  TO_STRING_KV(K_(addr), KP_(orig_block_buf), K_(block_data));
private:
  static const int64_t ROOT_BLOCK_INFO_VERSION = 1;
  static int read_block_data(
      storage_io::BlockOwner &blocks,
      const storage::ObMetaDiskAddr &addr,
      char *buf,
      const int64_t buf_len);
  int serialize_(char *buf, const int64_t buf_len, int64_t &pos) const;
  int deserialize_(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta,
      const char *buf,
      const int64_t data_len,
      int64_t &pos);
  int64_t get_serialize_size_() const;
  int deep_copy_micro_buf(
      const char *src_buf,
      const int64_t src_buf_len,
      char *dst_buf,
      const int64_t dst_buf_len,
      bool need_deserialize_header = true) const;

private:
  storage::ObMetaDiskAddr addr_;
  const char *orig_block_buf_; // record the block buf before transform when addr_ is mem addr
  ObMicroBlockData block_data_;
  DISALLOW_COPY_AND_ASSIGN(ObRootBlockInfo);
};

class ObMacroIdIterator final
{
public:
  enum Type : uint8_t
  {
    DATA_BLOCK   = 0,
    OTHER_BLOCK  = 1,
    MAX = 4,
  };
  ObMacroIdIterator();
  ~ObMacroIdIterator() { reset(); }
  bool is_valid() const { return is_inited_ && count_ >= 0; }
  int init(storage_io::BlockOwner &blocks, const Type type, const MacroBlockId &entry_id, const int64_t pos = 0);
  int init(MacroBlockId *ptr, const int64_t count, const int64_t pos = 0);
  void reset();
  int get_next_macro_id(MacroBlockId &macro_id);
  TO_STRING_KV(K_(value_ptr), K_(pos), K_(count), K_(is_inited));
private:
  MacroBlockId *value_ptr_;
  int64_t pos_;
  int64_t count_;
  bool is_inited_;
  common::ObArenaAllocator allocator_;
};

class ObSSTableMacroInfo final
{
public:
  ObSSTableMacroInfo();
  ~ObSSTableMacroInfo();
  int init_macro_info(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const storage::ObTabletCreateSSTableParam &param);
  int load_root_block_data(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta);
  bool is_valid() const;
  void reset();
  int serialize(char *buf, const int64_t buf_len, int64_t &pos) const;
  int deserialize(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta,
      const char *buf,
      const int64_t data_len,
      int64_t &pos);
  int64_t get_serialize_size() const;
  OB_INLINE const storage::ObMetaDiskAddr &get_macro_meta_addr() const
  {
    return macro_meta_info_.get_addr();
  }
  OB_INLINE const ObMicroBlockData &get_macro_meta_data() const
  {
    return macro_meta_info_.get_block_data();
  }
  OB_INLINE int64_t get_data_block_count() const { return data_block_count_; }
  OB_INLINE int64_t get_other_block_count() const { return other_block_count_; }
  OB_INLINE int64_t get_linked_block_count() const { return linked_block_count_; }
  int get_data_block_iter(ObMacroIdIterator &iterator) const;
  int get_other_block_iter(ObMacroIdIterator &iterator) const;
  OB_INLINE int get_linked_block_iter(ObMacroIdIterator &iterator) const
  {
    return iterator.init(linked_block_ids_, linked_block_count_);
  }
  OB_INLINE bool is_meta_root() const
  {
    return is_meta_root_;
  }
  OB_INLINE int64_t get_total_block_cnt() const
  {
    return data_block_count_ + other_block_count_ + linked_block_count_;
  }
  OB_INLINE int64_t get_variable_size() const
  {
    int64_t blk_ids_cnt = 0;
    if (OB_NOT_NULL(data_block_ids_)) {
      blk_ids_cnt += data_block_count_;
    }
    if (OB_NOT_NULL(other_block_ids_)) {
      blk_ids_cnt += other_block_count_;
    }
    if (OB_NOT_NULL(linked_block_ids_)) {
      blk_ids_cnt += linked_block_count_;
    }
    return macro_meta_info_.get_variable_size() + sizeof(MacroBlockId) * blk_ids_cnt;
  }
  int deep_copy(
      char *buf,
      const int64_t buf_len,
      int64_t &pos,
      ObSSTableMacroInfo &dest) const;
  OB_INLINE int64_t get_nested_offset() const
  {
    return nested_offset_;
  }
  OB_INLINE int64_t get_nested_size() const
  {
    return nested_size_;
  }
  static int read_block_ids(
      storage_io::BlockOwner &blocks,
      const MacroBlockId &entry_id,
      common::ObArenaAllocator &allocator,
      MacroBlockId *&data_block_ids,
      int64_t &data_block_count,
      MacroBlockId *&other_block_ids,
      int64_t &other_block_count);
  OB_INLINE const ObRootBlockInfo &get_macro_meta_info() const
  {
    return macro_meta_info_;
  }
  DECLARE_TO_STRING;
private:
  int serialize_(char *buf, const int64_t buf_len, int64_t &pos) const;
  int deserialize_(
      storage_io::BlockOwner &blocks,
      common::ObArenaAllocator &allocator,
      const ObMicroBlockDesMeta &des_meta,
      const char *buf,
      const int64_t data_len,
      int64_t &pos);
  int64_t get_serialize_size_() const;
  static int read_block_ids(
      common::ObArenaAllocator &allocator,
      storage::ObLinkedMacroBlockItemReader &reader,
      MacroBlockId *&data_block_ids,
      int64_t &data_block_count,
      MacroBlockId *&other_block_ids,
      int64_t &other_block_count);
  int persist_block_ids(
      common::ObArenaAllocator &allocator,
      ObObjectsWriteCtx &linked_block_write_ctx);
  int write_block_ids(
      storage::ObLinkedMacroBlockItemWriter &writer,
      MacroBlockId &entry_id) const;
  static int flush_ids(
      const MacroBlockId *blk_ids,
      const int64_t blk_cnt,
      storage::ObLinkedMacroBlockItemWriter &writer);
  int save_linked_block_list(
      const common::ObIArray<MacroBlockId> &list,
      common::ObArenaAllocator &allocator);
  static int deserialize_block_ids(
      common::ObArenaAllocator &allocator,
      const char *buf,
      const int64_t data_len,
      int64_t &pos,
      MacroBlockId *&blk_ids,
      int64_t &blk_cnt);
  static int64_t serialize_size_of_block_ids(
      const MacroBlockId *blk_ids,
      const int64_t blk_cnt)
  {
    int64_t len = 0;
    OB_UNIS_ADD_LEN_ARRAY(blk_ids, blk_cnt);
    return len;
  }

private:
  friend class ObSSTable;
  friend class ObSSTableMeta;
  static const int64_t MACRO_INFO_VERSION = 1;
  static const int64_t BLOCK_CNT_THRESHOLD = 15000; // 15000 ids, represents 30G data + metadata
private:
  storage_io::BlockOwner *blocks_ = nullptr;
  ObRootBlockInfo macro_meta_info_;
  MacroBlockId *data_block_ids_;
  MacroBlockId *other_block_ids_;
  MacroBlockId *linked_block_ids_;
  int64_t data_block_count_;
  int64_t other_block_count_;
  int64_t linked_block_count_;
  MacroBlockId entry_id_;
  bool is_meta_root_;
  int64_t nested_offset_;
  int64_t nested_size_;
  DISALLOW_COPY_AND_ASSIGN(ObSSTableMacroInfo);
};

} // end namespace blocksstable
} // end namespace oceanbase

#endif /* OCEANBASE_STORAGE_BLOCKSSTABLE_OB_SSTABLE_META_INFO_H_ */
