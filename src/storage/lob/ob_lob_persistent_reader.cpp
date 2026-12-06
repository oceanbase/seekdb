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
#include <atomic>

#include "data_plane/lob/ob_lob_access_context.h"
#include "ob_lob_persistent_reader.h"
#include "storage/lob/ob_lob_persistent_iterator.h"

namespace oceanbase
{
namespace storage
{

ObPersistLobReaderCache::~ObPersistLobReaderCache()
{
  int ret = OB_SUCCESS;
  DLIST_FOREACH(curr, list_) {
    curr->reader_->reset();
    curr->reader_->~ObLobMetaIterator();
    curr->reader_ = nullptr;
  }
  list_.clear();
}

int ObPersistLobReaderCache::get(ObPersistLobReaderCacheKey key, ObLobMetaIterator *&reader)
{
  int ret = OB_SUCCESS;
  DLIST_FOREACH_X(curr, list_, OB_SUCC(ret) && nullptr == reader) {
    if (OB_ISNULL(curr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (! (curr->key_ == key)) { // next
    } else if (false  == list_.move_to_last(curr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(reader = curr->reader_)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObPersistLobReaderCache::put(ObPersistLobReaderCacheKey key, ObLobMetaIterator *reader)
{
  int ret = OB_SUCCESS;
  ObPersistLobReaderCacheNode *node = nullptr;
  if (OB_ISNULL(reader)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(node = OB_NEWx(ObPersistLobReaderCacheNode, &allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    node->key_ = key;
    node->reader_ = reader;
    if (list_.get_size() >= cap_ && OB_FAIL(remove_first())) {
    } else if (false == list_.add_last(node)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }

  if (OB_FAIL(ret)) {
    if (OB_NOT_NULL(node)) {
      allocator_.free(node);
    }
  }
  return ret;
}

int ObPersistLobReaderCache::remove_first()
{
  int ret = OB_SUCCESS;
  ObPersistLobReaderCacheNode *node = list_.remove_first();
  if (OB_ISNULL(node)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    node->reader_->~ObLobMetaIterator();
    allocator_.free(node->reader_);
    node->reader_ = nullptr;
    allocator_.free(node);
  }
  return ret;
}

ObLobMetaIterator* ObPersistLobReaderCache::alloc_reader(const ObLobAccessCtx *access_ctx)
{
  return OB_NEWx(ObLobMetaIterator, &allocator_, access_ctx);
}

} // storage

namespace data_plane
{

int create_lob_access_context(
    common::ObIAllocator &allocator,
    common::ObILobAccessContext *&context)
{
  int ret = OB_SUCCESS;
  storage::ObLobAccessCtx *storage_context = nullptr;
  if (OB_ISNULL(storage_context = OB_NEWx(storage::ObLobAccessCtx, &allocator))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    context = storage_context;
  }
  return ret;
}

uint64_t lob_read_scope(const common::ObILobAccessContext *context,
                        const transaction::ObTxReadSnapshot &snapshot)
{
  const auto *lob = static_cast<const storage::ObLobAccessCtx *>(context);
  return lob != nullptr && lob->snapshot_.local_read_view() == snapshot.local_read_view()
      ? lob->read_scope_ : 0;
}

void bind_lob_read_snapshot(common::ObILobAccessContext &context,
                                const transaction::ObTxReadSnapshot &snapshot)
{
  auto &lob = static_cast<storage::ObLobAccessCtx &>(context);
  if (lob.read_scope_ == 0) {
    static std::atomic<uint64_t> next_scope{1};
    lob.snapshot_.assign(snapshot);
    lob.read_scope_ = next_scope.fetch_add(1, std::memory_order_relaxed);
  }
}

void destroy_lob_access_context(common::ObILobAccessContext *&context)
{
  if (OB_NOT_NULL(context)) {
    storage::ObLobAccessCtx *storage_context =
        static_cast<storage::ObLobAccessCtx *>(context);
    storage_context->~ObLobAccessCtx();
    context = nullptr;
  }
}

} // namespace data_plane
} // oceanbase
