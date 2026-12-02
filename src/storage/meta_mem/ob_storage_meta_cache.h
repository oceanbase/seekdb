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

#ifndef OCEANBASE_STORAGE_OB_STORAGE_META_CACHE_H_
#define OCEANBASE_STORAGE_OB_STORAGE_META_CACHE_H_

#include "lib/literals/ob_literals.h"
#include "share/cache/ob_kv_storecache.h"
#include "storage/meta_mem/ob_meta_obj_struct.h"
#include "storage/blockstore/ob_object_reader_writer.h"

namespace oceanbase
{

namespace blocksstable
{
class ObSSTable;
}

namespace storage
{

class ObTablet;
class ObTabletTableStore;
class ObTabletBindingMdsUserData;
class ObStorageMetaCache;
class ObStorageMetaValueHandle;

class ObStorageMetaKey final : public common::ObIKVCacheKey
{
public:
  ObStorageMetaKey();
  ObStorageMetaKey(
      const ObMetaDiskAddr &phy_addr);
  virtual ~ObStorageMetaKey();
  virtual bool operator ==(const ObIKVCacheKey &other) const override;
  
  virtual uint64_t hash() const override;
  virtual int64_t size() const override;
  virtual int deep_copy(char *buf, const int64_t buf_len, ObIKVCacheKey *&key) const override;
  bool is_valid() const;
  const ObMetaDiskAddr &get_meta_addr() const;
  TO_STRING_KV(K_(phy_addr));
private:
  
  ObMetaDiskAddr phy_addr_;
};

class ObStorageMetaValue final : public common::ObIKVCacheValue
{
public:
  enum MetaType : uint16_t
  {
    SSTABLE         = 0,
    TABLE_STORE     = 1,
    MAX             = 2,
  };
public:
  ObStorageMetaValue();
  ObStorageMetaValue(const MetaType type, ObIStorageMetaObj *buf);
  virtual ~ObStorageMetaValue();
  virtual int64_t size() const override;
  virtual int deep_copy(char *buf, const int64_t buf_len, ObIKVCacheValue *&value) const override;
  int get_sstable(const blocksstable::ObSSTable *&sstable) const;
  int get_sstable(blocksstable::ObSSTable *&sstable) const;
  int get_table_store(const ObTabletTableStore *&store) const;
  bool is_valid() const;
  void reset()
  {
    type_ = MetaType::MAX;
    if (OB_LIKELY(nullptr != obj_)) {
      obj_->~ObIStorageMetaObj();
    }
    obj_ = nullptr;
  }
  static int process_sstable(
      storage_io::BlockOwner &block_file,
      ObStorageMetaValueHandle &handle,
      const ObStorageMetaKey &key,
      const char *buf,
      const int64_t size,
      const ObTablet *tablet);
  static int process_table_store(
      storage_io::BlockOwner &block_file,
      ObStorageMetaValueHandle &handle,
      const ObStorageMetaKey &key,
      const char *buf,
      const int64_t size,
      const ObTablet *tablet);
  TO_STRING_KV(K_(type), KP_(obj));
public:
  typedef int (*StorageMetaProcessor)(
      storage_io::BlockOwner &,
      ObStorageMetaValueHandle &,
      const ObStorageMetaKey &,
      const char*,
      const int64_t,
      const ObTablet *);
  typedef int (*StorageMetaBypassProcessor)(
      storage_io::BlockOwner &,
      const MetaType,
      common::ObSafeArenaAllocator &,
      ObStorageMetaValueHandle &,
      const char *,
      const int64_t);
  static StorageMetaProcessor processor[MetaType::MAX];
  static StorageMetaBypassProcessor bypass_processor[MetaType::MAX];
private:
  template <typename T>
  static int bypass_process_storage_meta(
      storage_io::BlockOwner &block_file,
      const MetaType type,
      common::ObSafeArenaAllocator &allocator,
      ObStorageMetaValueHandle &handle,
      const char *buf,
      const int64_t size);
private:
  MetaType type_;
  ObIStorageMetaObj *obj_;
};

class ObStorageMetaCacheValue final
{
public:
  ObStorageMetaCacheValue() : ref_cnt_(0), value_(nullptr), cache_handle_() {}
  ~ObStorageMetaCacheValue() = default;
  void inc_ref() { ATOMIC_INC(&ref_cnt_); }
  int64_t dec_ref() { return ATOMIC_SAF(&ref_cnt_, 1); }
  TO_STRING_KV(K_(ref_cnt), KPC_(value), K_(cache_handle));
public:
  int64_t ref_cnt_;
  const ObStorageMetaValue *value_;
  common::ObKVCacheHandle cache_handle_;
};

class ObStorageMetaValueHandle final
{
public:
  ObStorageMetaValueHandle() : cache_value_(nullptr), allocator_(nullptr) {}
  ~ObStorageMetaValueHandle() { reset(); }
  ObStorageMetaValueHandle(const ObStorageMetaValueHandle &other);
  ObStorageMetaValueHandle &operator=(const ObStorageMetaValueHandle &other);
  bool is_valid() const
  {
    return nullptr != cache_value_ && nullptr != allocator_;
  }
  int new_value(common::ObIAllocator &allocator);
  void reset();
  OB_INLINE ObStorageMetaCacheValue *get_cache_value() { return cache_value_; }
  OB_INLINE ObStorageMetaCacheValue *get_cache_value() const { return cache_value_; }
  TO_STRING_KV(KPC_(cache_value), KP_(allocator));
private:
  int set_cache_value(ObStorageMetaCacheValue *value, common::ObIAllocator *allocator);
private:
  ObStorageMetaCacheValue *cache_value_;
  common::ObIAllocator *allocator_;
};

class ObStorageMetaHandle final
{
public:
  ObStorageMetaHandle();
  ~ObStorageMetaHandle();
  void reset();
  bool is_valid() const;
  const ObMetaDiskAddr &get_phy_addr() const
  {
    return phy_addr_;
  }
  int get_value(const ObStorageMetaValue *&value);
  int get_sstable(blocksstable::ObSSTable *&sstable);
  TO_STRING_KV(K_(phy_addr), K_(io_handle), K_(cache_handle));
private:
  int wait();
private:
  friend class ObStorageMetaCache;
  ObMetaDiskAddr phy_addr_;
  ObObjectReadHandle io_handle_;
  ObStorageMetaValueHandle cache_handle_;
};

class ObStorageMetaCache final
  : public common::ObKVCache<ObStorageMetaKey, ObStorageMetaValue>
{
public:
  typedef common::ObKVCache<ObStorageMetaKey, ObStorageMetaValue> BaseSecondaryMetaCache;
public:
  ObStorageMetaCache();
  virtual ~ObStorageMetaCache();
  int init(const char *cache_name);
  void destory();
  int get_meta(
      storage_io::BlockOwner &block_file,
      const ObStorageMetaValue::MetaType type,
      const ObStorageMetaKey &key,
      ObStorageMetaHandle &meta_handle,
      const ObTablet *tablet);
  int bypass_get_meta(
      storage_io::BlockOwner &block_file,
      const ObStorageMetaValue::MetaType type,
      const ObStorageMetaKey &key,
      common::ObSafeArenaAllocator &allocator,
      ObStorageMetaHandle &meta_handle);
  int batch_get_meta_and_bypass_cache(
      storage_io::BlockOwner &block_file,
      const common::ObIArray<ObStorageMetaValue::MetaType> &meta_types,
      const common::ObIArray<ObStorageMetaKey> &keys,
      common::ObSafeArenaAllocator &allocator,
      common::ObIArray<ObStorageMetaHandle> &meta_handles);
private:
  class ObStorageMetaIOCallback : public ObObjectIOCallback
  {
  public:
    ObStorageMetaIOCallback(
      storage_io::BlockOwner &block_file,
      common::ObIAllocator *io_allocator,
      const ObStorageMetaValue::MetaType type,
      const ObStorageMetaKey &key,
      ObStorageMetaValueHandle &handle,
      const ObTablet *tablet,
      common::ObSafeArenaAllocator *arena_allocator);
    virtual ~ObStorageMetaIOCallback();
    virtual int do_process(const char *data_buffer, const int64_t size) override;
    bool is_valid() const;

    INHERIT_TO_STRING_KV("ObObjectIOCallback", ObObjectIOCallback,
        K_(key), KP_(tablet), KP_(arena_allocator));

  private:
    DISALLOW_COPY_AND_ASSIGN(ObStorageMetaIOCallback);

  private:
    friend class ObStorageMetaCache;
    storage_io::BlockOwner &block_file_;
    ObStorageMetaValue::MetaType meta_type_;
    ObStorageMetaKey key_;
    ObStorageMetaValueHandle handle_;
    const ObTablet *tablet_;
    common::ObSafeArenaAllocator *arena_allocator_;
  };
private:
  int prefetch(
      storage_io::BlockOwner &block_file,
      const ObStorageMetaValue::MetaType type,
      const ObStorageMetaKey &key,
      ObStorageMetaHandle &meta_handle,
      const ObTablet *tablet);
  int get_meta_and_bypass_cache(
      storage_io::BlockOwner &block_file,
      const ObStorageMetaValue::MetaType type,
      const ObStorageMetaKey &key,
      common::ObSafeArenaAllocator &allocator,
      ObStorageMetaHandle &handle);
  int read_io(
      const ObMetaDiskAddr &meta_addr,
      ObStorageMetaIOCallback &callback,
      ObStorageMetaHandle &handle);
private:
  DISALLOW_COPY_AND_ASSIGN(ObStorageMetaCache);
};

template <typename T>
int ObStorageMetaValue::bypass_process_storage_meta(
    storage_io::BlockOwner &block_file,
    const MetaType type,
    common::ObSafeArenaAllocator &allocator,
    ObStorageMetaValueHandle &handle,
    const char *buf,
    const int64_t size)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator tmp_allocator(common::ObMemAttr("ProcMetaVaule"));
  int64_t pos = 0;
  T t;
  t.bind_block_file(block_file);
  char *buffer = nullptr;
  ObTimeGuard time_guard("bypass_process", 10_ms);
  if (OB_ISNULL(buf) || OB_UNLIKELY(size <= 0 || !handle.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), KP(buf), K(size), K(handle));
  } else if (OB_FAIL(t.deserialize(tmp_allocator, buf, size, pos))) {
  } else {
    time_guard.click("deserialize");
    ObIStorageMetaObj *tiny_meta = nullptr;
    // The metadata wrapper is only pointer-aligned; on wasm32 its size can be
    // 12 bytes while the following SSTable contains 8-byte atomic fields.
    const int64_t buffer_pos = common::upper_align(sizeof(ObStorageMetaValue), alignof(T));
    const int64_t buffer_size = buffer_pos + t.get_deep_copy_size();
    if (OB_ISNULL(buffer = static_cast<char *>(allocator.alloc(buffer_size)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      STORAGE_LOG(WARN, "fail to allocate memory", K(ret), K(buffer_size));
    } else if (OB_FAIL(t.deep_copy(buffer + buffer_pos, t.get_deep_copy_size(), tiny_meta))) {
    } else {
      time_guard.click("deep_copy");
      handle.get_cache_value()->value_ = new (buffer) ObStorageMetaValue(type, tiny_meta);
    }
  }
  return ret;
}

} // end storage
} // end oceanbase

#endif /* OCEANBASE_STORAGE_OB_STORAGE_META_CACHE_H_ */
