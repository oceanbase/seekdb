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

#define USING_LOG_PREFIX SHARE
#include "observer/vector_index/base_snapshot_reader.h"
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <string_view>
#include "lib/thread/threads.h"
#include "lib/utility/ob_defer.h"
#include "query/vector/ob_vector_index_serialize.h"
#include "share/lob/ob_lob_text_iter_context.h"
#include "share/ob_i_lob_read_service.h"
#include "share/ob_lob_access_utils.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "observer/vector_index/ob_vector_index_util.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "query/vector/ob_vector_index_adaptor.h"

namespace oceanbase
{
namespace share
{
/*
 * ObOStreamBuf implement
 * */
std::streamsize ObOStreamBuf::xsputn(const char* s, std::streamsize count)
{
  std::streamsize written_size = 0;
  std::streamsize left_size = 0;
  if (count == 0) {
    // do nothing
  } else if (OB_ISNULL(s)) {
    last_error_code_ = OB_INVALID_ARGUMENT;
  }
  while (is_valid() && is_success() && written_size < count) {
    left_size = epptr() - pptr();
    std::streamsize sub_size = std::min(count - written_size, left_size);
    MEMCPY(pptr(), s + written_size, sub_size);
    pbump(static_cast<int>(sub_size));
    written_size += sub_size;
    if (written_size < count) {
      last_error_code_ = do_callback();
    }
  }
  return written_size;
}

ObOStreamBuf::int_type ObOStreamBuf::overflow(int_type ch)
{
  if (is_valid() && is_success()) {
    if (ch != traits_type::eof()) {
      *pptr() = traits_type::to_char_type(ch);
      pbump(1);
    }
    last_error_code_ = do_callback();
  }
  return ch;
}

int ObOStreamBuf::do_callback()
{
  int ret = OB_SUCCESS;
  int64_t data_size = pptr() - pbase();
  if (0 < data_size) {
    if (OB_FAIL(cb_(pbase(), data_size, cb_param_))) {
    } else {
      setp(data_, data_ + capacity_ - 1); // reset to clear write buffer
    }
  }
  return ret;
}

void ObOStreamBuf::check_finish()
{
  if (is_valid() && is_success()) {
    last_error_code_ = do_callback();
  }
}

/*
 * ObIStreamBuf implement
 * */
int ObIStreamBuf::init()
{
  int ret = OB_SUCCESS;
  if (is_valid()) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(do_callback())) {
    last_error_code_ = ret;
  }
  return ret;
}

ObIStreamBuf::pos_type ObIStreamBuf::seekoff(off_type off, std::ios_base::seekdir dir, std::ios_base::openmode mode)
{
  UNUSED(mode);
  pos_type ret = 0;
  if (is_success()) {
    if (!is_valid()) {
      last_error_code_ = do_callback();
    }
    if (is_valid() && is_success()) {
      if (std::ios_base::cur == dir) {
        gbump(static_cast<int>(off));
      } else if (std::ios_base::end == dir) {
        setg(eback(), egptr() + off, egptr());
      } else if (std::ios_base::beg == dir) {
        setg(eback(), eback() + off, egptr());
      }
      ret = gptr() - eback();
    }
  }
  return ret;
}

ObIStreamBuf::pos_type ObIStreamBuf::seekpos(pos_type pos, std::ios_base::openmode mode)
{
  return seekoff(pos, std::ios_base::beg, mode);
}

std::streamsize ObIStreamBuf::xsgetn(char* s, std::streamsize n)
{
  std::streamsize get_size = 0;
  std::streamsize data_size = 0;
  if (n == 0) {
    // do nothing
  } else if (OB_ISNULL(s)) {
    last_error_code_ = OB_INVALID_ARGUMENT;
  } else if (is_success() && !is_valid()) {
    last_error_code_ = do_callback();
  }
  while (is_valid() && is_success() && get_size < n) {
    data_size = egptr() - gptr();
    std::streamsize sub_size = std::min(n - get_size, data_size);
    MEMCPY(s + get_size, gptr(), sub_size);
    gbump(static_cast<int>(sub_size));
    get_size += sub_size;
    if (get_size < n) {
      last_error_code_ = do_callback();
    }
  }
  return get_size;
}

ObIStreamBuf::int_type ObIStreamBuf::underflow()
{
  int_type ch = traits_type::eof();
  if (is_success()) {
    if (!is_valid()) {
      last_error_code_ = do_callback();
    }
    if (is_success() && is_valid()) {
      if (gptr() < egptr()) { // at least one readable char
        ch = traits_type::to_int_type(*gptr());
      } else {
        last_error_code_ = do_callback();
        if (is_success() && gptr() < egptr()) {
          ch = traits_type::to_int_type(*gptr());
        }
      }
    }
  }
  return ch;
}

int ObIStreamBuf::do_callback()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(cb_(data_, capacity_, capacity_, cb_param_))) {
  } else {
    setg(data_, data_, data_ + capacity_); // fill the read buffer
  }
  return ret;
}
/*
 * ObVectorIndexSerializer implement
 * */
int ObVectorIndexSerializer::serialize(void *index, ObOStreamBuf::CbParam &cb_param, ObOStreamBuf::Callback &cb, const int64_t capacity)
{
  int ret = OB_SUCCESS;
  char *data = nullptr;
  int64_t buffer_size = capacity;
  if (OB_ISNULL(index) || capacity <= 1) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    data = static_cast<char *>(allocator_.alloc(buffer_size));
    if (OB_ISNULL(data) && buffer_size > DEFAULT_OUTBUF_CAPACITY) {
      // Only retry before the first callback. A retry after a partial
      // write would append duplicate parts to the snapshot.
      LOG_WARN("fall back to default vector snapshot buffer", K(buffer_size));
      buffer_size = DEFAULT_OUTBUF_CAPACITY;
      data = static_cast<char *>(allocator_.alloc(buffer_size));
    }
    if (OB_ISNULL(data)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  if (OB_SUCC(ret)) {
    ObOStreamBuf streambuf(data, buffer_size, cb_param, cb);
    std::ostream out(&streambuf);
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
    if (OB_FAIL(obvectorutil::fserialize(index, out))) {
      if (streambuf.get_error_code() != OB_SUCCESS && streambuf.get_error_code() != OB_ITER_END) {
        ret = streambuf.get_error_code();
      }
    } else {
      streambuf.check_finish(); // do last callback to ensure all the data is written
      if (OB_FAIL(streambuf.get_error_code())) {
      } else if (!out.good()) {
        ret = OB_SERIALIZE_ERROR;
      }
    }
  }
  return ret;
}

int ObVectorIndexSerializer::deserialize(void *&index, ObIStreamBuf::CbParam &cb_param, ObIStreamBuf::Callback &cb)
{
  int ret = OB_SUCCESS;
  ObIStreamBuf streambuf(nullptr, 0, cb_param, cb);
  std::istream in(&streambuf);
  if (OB_FAIL(streambuf.init())) {
    if (ret == OB_ITER_END) {
      LOG_INFO("[vec index deserialize] read table is empty, just return");
      ret = OB_SUCCESS;
    } else {
    }
  } else {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
    if (OB_FAIL(obvectorutil::fdeserialize(index, in))) {
      if (streambuf.get_error_code() != OB_SUCCESS && streambuf.get_error_code() != OB_ITER_END) {
        ret = streambuf.get_error_code();
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(streambuf.get_error_code())) {
    if (ret == OB_ITER_END) {
      LOG_INFO("[vec index deserialize] read table finish, just return");
      ret = OB_SUCCESS;
    } else {
    }
  }
  return ret;
}

namespace
{
// The scan and decoder stay on the caller. Each worker owns one LOB cursor.
// Its published block remains pinned until the decoder requests another one.
class BaseLobReader final : public lib::Threads
{
public:
  static constexpr int64_t BLOCK_SIZE = ObLobTextIterCtx::OB_LOB_ITER_DEFAULT_BUFFER_LEN;

  ~BaseLobReader() override
  {
    {
      std::lock_guard<std::mutex> guard(mutex_);
      stopping_ = true;
      changed_.notify_one();
    }
    wait();
  }

  int open(ObILobReadService &service, int64_t deadline, ObIAllocator &allocator, int buffer_count)
  {
    int ret = OB_SUCCESS;
    service_ = &service;
    deadline_ = deadline;
    buffer_count_ = buffer_count;
    set_run_wrapper(server_run_wrapper());
    if (OB_ISNULL(buffers_ = static_cast<char *>(allocator.alloc(buffer_count_ * BLOCK_SIZE)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(start())) {
    } else {
      // On some platforms start() returns before the thread context is set up.
      std::unique_lock<std::mutex> lock(mutex_);
      if (!changed_.wait_for(lock, std::chrono::milliseconds(100), [this] { return started_; })) {
        ret = OB_NOT_RUNNING;
      }
    }
    return ret;
  }

  int submit_part(const ObString &locator)
  {
    int ret = OB_SUCCESS;
    std::lock_guard<std::mutex> guard(mutex_);
    if (reading_ || !block_.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (locator.empty() || locator.length() > BLOCK_SIZE) {
      ret = OB_INVALID_DATA;
    } else {
      // Advancing the table scan invalidates its row. The complete locator
      // includes the serialized read snapshot used by the LOB service.
      locator_allocator_.reuse();
      if (OB_FAIL(ob_write_string(locator_allocator_, locator, locator_))) {
      } else {
        reading_ = true;
        changed_.notify_one();
      }
    }
    return ret;
  }

  int next_block(char *&data, int64_t &size, int64_t &wait_us)
  {
    int ret = OB_SUCCESS;
    std::unique_lock<std::mutex> lock(mutex_);
    if (borrowed_) {
      borrowed_ = false;
      block_.reset();
      changed_.notify_one();
    }
    while (reading_ && block_.empty() && OB_SUCC(ret)) {
      const auto start = std::chrono::steady_clock::now();
      changed_.wait_for(lock, std::chrono::milliseconds(10));
      wait_us += std::chrono::duration_cast<std::chrono::microseconds>(
          std::chrono::steady_clock::now() - start).count();
      ret = THIS_WORKER.check_status();
    }
    if (OB_FAIL(ret)) {
    } else if (block_.empty()) {
      ret = result_ == OB_SUCCESS ? OB_ITER_END : result_;
    } else {
      data = block_.ptr();
      size = block_.length();
      borrowed_ = true;
    }
    return ret;
  }

private:
  void run1() override
  {
    THIS_WORKER.set_timeout_ts(deadline_);
    std::unique_lock<std::mutex> lock(mutex_);
    started_ = true;
    changed_.notify_one();
    while (!stopping_) {
      changed_.wait(lock, [this] { return stopping_ || reading_; });
      if (!stopping_) {
        lock.unlock();
        const int result = read_part();
        lock.lock();
        result_ = result;
        reading_ = false;
        changed_.notify_one();
      }
    }
  }

  int publish(const ObString &block, bool wait_for_release = false)
  {
    std::unique_lock<std::mutex> lock(mutex_);
    const auto available = [this] { return stopping_ || block_.empty(); };
    changed_.wait(lock, available);
    if (stopping_) {
      return OB_CANCELED;
    }
    block_ = block;
    changed_.notify_one();
    // A later part can span more blocks than the first. A single-buffer
    // reader must then wait for the decoder before reusing this buffer.
    if (wait_for_release) {
      changed_.wait(lock, available);
    }
    return stopping_ ? OB_CANCELED : OB_SUCCESS;
  }

  int read_part()
  {
    int ret = OB_SUCCESS;
    ObLobLocatorV2 locator(locator_, true);
    ObString block;
    int64_t remaining = 0;
    if (!locator.is_valid(false) || OB_FAIL(locator.get_lob_data_byte_len(remaining)) || remaining <= 0) {
      ret = OB_INVALID_DATA;
    } else if (locator.has_inrow_data()) {
      if (OB_FAIL(locator.get_inrow_data(block))) {
      } else if (block.length() != remaining) {
        ret = OB_INVALID_DATA;
      } else {
        ret = publish(block);
      }
    } else {
      ObArenaAllocator scratch("VecBaseRead");
      // Binary blocks have no reserved character suffix. Fill the output
      // buffers directly, without copying through the SQL access context.
      ObLobTextIterCtx context(locator, *service_, deadline_, &scratch);
      context.init();
      context.prefetch_adjacent_blocks_ = true;
      ObTextStringIterState state = TEXTSTRING_ITER_INIT;
      int next = 0;
      while (OB_SUCC(ret) && remaining > 0) {
        context.buff_ = buffers_ + next * BLOCK_SIZE;
        if (THIS_WORKER.is_timeout()) {
          ret = OB_TIMEOUT;
        } else if (state == TEXTSTRING_ITER_INIT) {
          ret = service_->get_first_block(context, CS_TYPE_BINARY, true, true, nullptr, block, state);
        } else {
          ret = service_->get_next_block_inner(context, CS_TYPE_BINARY, true, true, block, state);
        }
        if (ret == OB_ITER_END || (OB_SUCC(ret) && (state != TEXTSTRING_ITER_NEXT || block.empty()
            || block.length() > remaining || block.ptr() != context.buff_))) {
          ret = OB_INVALID_DATA;
        } else if (OB_SUCC(ret)) {
          remaining -= block.length();
          ret = publish(block, buffer_count_ == 1 && remaining > 0);
          next = (next + 1) % buffer_count_;
        }
      }
      context.reuse();
    }
    return ret;
  }

  ObILobReadService *service_ = nullptr;
  int64_t deadline_ = 0;
  int buffer_count_ = 0;
  char *buffers_ = nullptr;
  ObArenaAllocator locator_allocator_{"VecBaseLoc"};
  ObString locator_;
  std::mutex mutex_;
  std::condition_variable changed_;
  bool started_ = false;
  bool stopping_ = false;
  bool reading_ = false;
  bool borrowed_ = false;
  ObString block_;
  int result_ = OB_SUCCESS;
};

class BaseSnapshotPrefetch final : public ObIStreamBuf::CbParam
{
public:
  explicit BaseSnapshotPrefetch(ObTableScanIterator &rows) : rows_(rows) {}

  int open(const ObLobReadOptions &options, const ObString &first)
  {
    int ret = OB_SUCCESS;
    int64_t first_bytes = 0;
    if (OB_FAIL(ObLobLocatorV2(first, true).get_lob_data_byte_len(first_bytes))) {
      return ret;
    }
    // Spend the same four blocks on more concurrent LOBs when one block
    // holds a whole part, or on double buffering within longer LOBs.
    const int buffers_per_reader = first_bytes <= BaseLobReader::BLOCK_SIZE ? 1 : 2;
    window_ = BLOCK_COUNT / buffers_per_reader;
    const int64_t deadline = options.timeout_ts_ > 0
        ? std::min(options.timeout_ts_, THIS_WORKER.get_timeout_ts()) : THIS_WORKER.get_timeout_ts();
    for (int i = 0; i < window_; ++i) {
      if (OB_FAIL(readers_[i].open(*options.read_service_, deadline, buffers_, buffers_per_reader))) {
        break;
      }
    }
    if (OB_SUCC(ret)) {
      ret = readers_[0].submit_part(first);
    }
    if (OB_SUCC(ret)) {
      outstanding_ = 1;
    }
    return ret;
  }

  int next_block(char *&data, int64_t &size)
  {
    int ret = OB_SUCCESS;
    data = nullptr;
    size = 0;
    while (OB_SUCC(ret) && data == nullptr) {
      if (OB_FAIL(THIS_WORKER.check_status())) {
      } else if (OB_FAIL(fill_window())) {
      } else if (outstanding_ == 0) {
        ret = OB_ITER_END;
      } else if (OB_FAIL(readers_[head_].next_block(data, size, wait_us_))) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
          head_ = (head_ + 1) % window_;
          --outstanding_;
          ++parts_;
        }
      } else {
        ++blocks_;
        bytes_ += size;
      }
    }
    return ret;
  }

  TO_STRING_KV(K_(parts), K_(blocks), K_(bytes), K_(window), K_(wait_us));

private:
  int fill_window()
  {
    int ret = OB_SUCCESS;
    while (OB_SUCC(ret) && !finished_ && outstanding_ < window_) {
      blocksstable::ObDatumRow *row = nullptr;
      if (OB_FAIL(ObPluginVectorIndexUtils::next_base_row(rows_, row))) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
          finished_ = true;
        }
      } else if (OB_FAIL(readers_[(head_ + outstanding_) % window_].submit_part(
                             row->storage_datums_[1].get_string()))) {
      } else {
        ++outstanding_;
      }
    }
    return ret;
  }

  static constexpr int BLOCK_COUNT = 4;
  ObTableScanIterator &rows_;
  ObArenaAllocator buffers_{"VecBaseBuf"};
  BaseLobReader readers_[BLOCK_COUNT];
  int window_ = 0;
  int head_ = 0;
  int outstanding_ = 0;
  bool finished_ = false;
  int64_t parts_ = 0;
  int64_t blocks_ = 0;
  int64_t bytes_ = 0;
  int64_t wait_us_ = 0;
};

bool can_prefetch_base(ObPluginVectorIndexAdaptor &adapter, const blocksstable::ObDatumRow &row)
{
  const ObString key = row.storage_datums_[0].get_string();
  const ObString raw = row.storage_datums_[1].get_string();
  ObLobLocatorV2 locator(raw, true);
  int64_t bytes = 0;
  // Both the old 2 MiB and larger parts reserve a byte for stream overflow.
  return adapter.get_index_type() == VIAT_HNSW && !adapter.is_sparse_vector_index_type()
      && !key.empty() && std::string_view(key.ptr(), key.length()).find("_hnsw_data_part") != std::string_view::npos
      && !raw.empty() && locator.is_valid(false) && !locator.has_inrow_data()
      && OB_SUCCESS == locator.get_lob_data_byte_len(bytes) && bytes >= BaseLobReader::BLOCK_SIZE - 1;
}
} // namespace

int deserialize_base_snapshot(ObPluginVectorIndexAdaptor &adapter, void *&index,
                              ObVectorQueryConditions &query, const blocksstable::ObDatumRow &first_row,
                              const bool *cancelled)
{
  int ret = OB_SUCCESS;
  auto *rows = static_cast<ObTableScanIterator *>(query.row_iter_);
  ObArenaAllocator scratch("VectorAdaptor");
  ObVectorIndexSerializer serializer(scratch);
  // Bound aggregate prefetch to four blocks and 8 MiB of block buffers even
  // when independent indexes are being restored concurrently.
  static std::atomic_flag busy = ATOMIC_FLAG_INIT;
  if (can_prefetch_base(adapter, first_row) && !busy.test_and_set()) {
    DEFER(busy.clear());
    BaseSnapshotPrefetch prefetch(*rows);
    const int start_ret = prefetch.open(*query.lob_read_options_, first_row.storage_datums_[1].get_string());
    if (OB_SUCCESS == start_ret) {
      ObIStreamBuf::Callback callback = [&prefetch, cancelled](char *&data, int64_t, int64_t &size, ObIStreamBuf::CbParam &) {
        return cancelled != nullptr && ATOMIC_LOAD(cancelled) ? OB_CANCELED : prefetch.next_block(data, size);
      };
      if (OB_FAIL(adapter.try_init_snap_data(VIAT_HNSW))) {
      } else if (OB_FAIL(serializer.deserialize(index, prefetch, callback))) {
      } else {
        // The decoder may finish on the last byte without probing EOF.
        char *extra = nullptr;
        int64_t size = 0;
        const int end_ret = prefetch.next_block(extra, size);
        if (end_ret != OB_ITER_END) {
          ret = end_ret == OB_SUCCESS ? OB_INVALID_DATA : end_ret;
        } else {
          LOG_INFO("HNSW Base snapshot prefetch complete", K(prefetch));
        }
      }
      return ret;
    }
    LOG_WARN("fall back to serial vector snapshot read", K(start_ret));
  }

  // The scan has not advanced and the graph has not been touched on setup
  // failure. Never replay a partially decoded graph.
  if (OB_FAIL(ObPluginVectorIndexUtils::iter_table_rescan(*query.scan_param_, rows))) {
  } else {
    ObHNSWDeserializeCallback::CbParam param(query.row_iter_, &scratch, *query.lob_read_options_);
    ObHNSWDeserializeCallback reader(&adapter);
    ObIStreamBuf::Callback callback = [&reader, cancelled](char *&data, int64_t limit, int64_t &size,
                                                          ObIStreamBuf::CbParam &param) {
      return cancelled != nullptr && ATOMIC_LOAD(cancelled) ? OB_CANCELED : reader(data, limit, size, param);
    };
    ret = serializer.deserialize(index, param, callback);
  }
  return ret;
}

int ObHNSWDeserializeCallback::operator()(char*& data, const int64_t data_size, int64_t &read_size, share::ObIStreamBuf::CbParam &cb_param)
{
  UNUSED(data_size);
  int ret = OB_SUCCESS;
  blocksstable::ObDatumRow *row = nullptr;
  ObDatum key_datum;
  ObDatum data_datum;
  ObHNSWDeserializeCallback::CbParam &param = static_cast<ObHNSWDeserializeCallback::CbParam&>(cb_param);
  ObTableScanIterator *row_iter = static_cast<ObTableScanIterator *>(param.iter_);
  ObIAllocator *allocator = param.allocator_;
  ObTextStringIter *&str_iter = param.str_iter_;
  ObTextStringIterState state;
  ObString src_block_data;
  if (!param.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    data = nullptr;
    read_size = 0;
    do {
      if (OB_NOT_NULL(str_iter)) {
        // try to get current next block
        state = str_iter->get_next_block(src_block_data);
        if (state == TEXTSTRING_ITER_NEXT) {
          // get next block success
          data = src_block_data.ptr();
          read_size = src_block_data.length();
        } else if (state == TEXTSTRING_ITER_END) {
          // current lob is end, need to switch to next lob
          // release current str iter
          str_iter->~ObTextStringIter();
          allocator->free(str_iter);
          str_iter = nullptr;
          allocator->reuse();
        } else {
          ret = (str_iter->get_inner_ret() != OB_SUCCESS) ? 
                str_iter->get_inner_ret() : OB_INVALID_DATA;
          // return error, release current str iter
          str_iter->~ObTextStringIter();
          allocator->free(str_iter);
          str_iter = nullptr;
          allocator->reuse();      
        }
      }
      if (OB_SUCC(ret) && OB_ISNULL(str_iter)) {
        // we should get next str_iter
        if (OB_FAIL(ObPluginVectorIndexUtils::next_base_row(*row_iter, row))) {
        } else {
          key_datum = row->storage_datums_[0];
          data_datum = row->storage_datums_[1];
          LOG_DEBUG("read vector snapshot part", K(key_datum));
          if (OB_ISNULL(str_iter = OB_NEWx(ObTextStringIter, allocator, ObLongTextType, CS_TYPE_BINARY, data_datum.get_string(), true))) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else if (OB_FAIL(str_iter->init(0, param.lob_read_options_, allocator))) {
          } else if (index_type_ == VIAT_MAX) {
            ObPluginVectorIndexAdaptor *adp = static_cast<ObPluginVectorIndexAdaptor*>(adp_);
            ObCollationType calc_cs_type = CS_TYPE_UTF8MB4_GENERAL_CI;
            uint32_t idx_ipivf = ObCharset::locate(calc_cs_type, key_datum.get_string().ptr(), key_datum.get_string().length(),
                                       "ipivf", 5, 1);
            uint32_t idx_sq = ObCharset::locate(calc_cs_type, key_datum.get_string().ptr(), key_datum.get_string().length(),
                                       "hnsw_sq", 7, 1);
            uint32_t idx_bq = ObCharset::locate(calc_cs_type, key_datum.get_string().ptr(), key_datum.get_string().length(),
                                       "hnsw_bq", 7, 1);
            uint32_t hgraph_idx = ObCharset::locate(calc_cs_type, key_datum.get_string().ptr(), key_datum.get_string().length(),
                                       "hgraph", 6, 1);
            if (OB_ISNULL(adp)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (idx_ipivf > 0) {
              index_type_ = VIAT_IPIVF;
              if (OB_FAIL(adp->try_init_snap_data(VIAT_IPIVF))) {
              }
            } else if (idx_sq > 0) {
              index_type_ = VIAT_HNSW_SQ;
              if (OB_FAIL(adp->try_init_snap_data(VIAT_HNSW_SQ))) {
              }
            } else if (idx_bq > 0) {
              index_type_ = VIAT_HNSW_BQ;
              if (OB_FAIL(adp->try_init_snap_data(VIAT_HNSW_BQ))) {
              }
            } else if (hgraph_idx > 0) {
              index_type_ = VIAT_HGRAPH;
              if (OB_FAIL(adp->try_init_snap_data(VIAT_HGRAPH))) {
              }
            } else {
              index_type_ = VIAT_HNSW;
              if (OB_FAIL(adp->try_init_snap_data(VIAT_HNSW))) {
              }
            }
            LOG_INFO("HgraphIndex vector index get key data from snap_index_table", K(ret), K(index_type_), K(key_datum.get_string()));
          }
        }
      }
    } while (OB_SUCC(ret) && OB_ISNULL(data));

    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
      ObPluginVectorIndexAdaptor *adp_ptr = static_cast<ObPluginVectorIndexAdaptor*>(adp_);
      if (OB_ISNULL(adp_ptr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!adp_ptr->is_mem_data_init_atomic(VIRT_SNAP)) {
        if (OB_FAIL(adp_ptr->init_snap_data_without_lock(VIAT_HNSW))) {
        } else {
          ret = OB_ITER_END;
        }
      } else {
        ret = OB_ITER_END;
      }
    }
  }
  return ret;
}

int ObHNSWSerializeCallback::operator()(const char *data, const int64_t data_size, share::ObOStreamBuf::CbParam &cb_param)
{
  int ret = OB_SUCCESS;
  ObLobLocatorV2 src_lob(const_cast<char*>(data), data_size, false); // data from vsag must has no header
  ObHNSWSerializeCallback::CbParam &param = static_cast<ObHNSWSerializeCallback::CbParam&>(cb_param);
  ObVecIdxSnapshotDataWriteCtx *vctx = reinterpret_cast<ObVecIdxSnapshotDataWriteCtx*>(param.vctx_);
  ObLobManager *lob_mngr = ::oceanbase::share::server_service<::oceanbase::storage::ObLobManager>();
  ObLobAccessParam lob_param;
  lob_param.set_tmp_allocator(param.tmp_allocator_);
  lob_param.allocator_ = param.allocator_;
  lob_param.tablet_id_ = vctx->get_data_tablet_id();
  lob_param.lob_meta_tablet_id_ = vctx->get_lob_meta_tablet_id();
  lob_param.lob_piece_tablet_id_ = vctx->get_lob_piece_tablet_id();
  lob_param.inrow_threshold_ = param.lob_inrow_threshold_;
  // Data supplementation stays within the current runtime.
  lob_param.coll_type_ = CS_TYPE_BINARY;
  lob_param.offset_ = 0;
  lob_param.scan_backward_ = false;
  lob_param.is_total_quantity_log_ = true;
  lob_param.sql_mode_ = SMO_DEFAULT;
  lob_param.timeout_ = param.timeout_;
  lob_param.lob_common_ = nullptr;
  ret = lob_param.snapshot_.assign(*reinterpret_cast<transaction::ObTxReadSnapshot*>(param.snapshot_));
  if (OB_FAIL(ret)) {
  } else {
    lob_param.tx_desc_ = reinterpret_cast<transaction::ObTxDesc*>(param.tx_desc_);
  }
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(lob_mngr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(lob_mngr->append(lob_param, src_lob))) {
  } else {
    LOG_DEBUG("wrote vector snapshot part", K(data_size), K(lob_param.lob_meta_tablet_id_));
    ObString dest_str(lob_param.handle_size_, (char*)lob_param.lob_common_);
    if (OB_FAIL(vctx->get_vals().push_back(dest_str))) {
    }
  }
  return ret;
}

};
};
