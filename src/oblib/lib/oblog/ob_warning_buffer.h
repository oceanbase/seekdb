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

#ifndef OCEANBASE_LIB_OBLOG_OB_WARNING_BUFFER_
#define OCEANBASE_LIB_OBLOG_OB_WARNING_BUFFER_

#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <pthread.h>
#include <new>

#include "lib/oblog/ob_log.h"
#include "lib/utility/ob_unify_serialize.h"
#include "lib/utility/ob_print_utils.h"
#include "lib/container/ob_array.h"

namespace oceanbase
{
namespace common
{
// one global error message buffer and multi global warning buffers
class ObWarningBuffer
{
public:
  struct WarningItem final
  {
    OB_UNIS_VERSION(1);
  public:
    WarningItem() : timestamp_(0),
                    log_level_(USER_WARN),
                    line_no_(0),
                    code_(OB_MAX_ERROR_CODE),
                    column_no_(0)
    { msg_[0] = '\0'; sql_state_[0] = '\0'; }

    static const uint32_t STR_LEN = 512;
    char msg_[STR_LEN];
    int64_t timestamp_;
    int log_level_;
    int line_no_;
    int code_;
    int column_no_;
    char sql_state_[6];

    inline void reset()
    { 
      msg_[0] = '\0'; 
      sql_state_[0] = '\0';
      code_ = OB_MAX_ERROR_CODE; 
      timestamp_ = 0;
      line_no_ = 0; 
      column_no_ = 0; 
      log_level_ = USER_WARN;
    }
    inline void set(const char *str) {snprintf(msg_, STR_LEN, "%s", str);}
    inline void set_code(int code) { code_ = code; }
    inline void set_log_level(UserMsgLevel level) { log_level_ = level; }
    inline const char *get() const {return static_cast<const char *>(msg_);}
    inline int get_code() const { return code_; }
    inline void set_line_no(int line_no) { line_no_ = line_no; }
    inline int get_line_no() const { return line_no_; }
    inline void set_column_no(int col_no) { column_no_ = col_no; }
    inline int get_column_no() const { return column_no_; }
    inline void set_sql_state(const char *str) {snprintf(sql_state_, 6, "%s", str);}
    inline const char *get_sql_state() const {return static_cast<const char *>(sql_state_);}
    WarningItem &operator= (const WarningItem &other);

    TO_STRING_KV(KCSTRING_(msg), K_(code));
  };
private:
  static constexpr int64_t ARRAY_BLOCK_SIZE = sizeof(WarningItem) * 1;
public:
  ObWarningBuffer() : item_(ARRAY_BLOCK_SIZE),
                      append_idx_(0),
                      total_warning_count_(0),
                      warning_reset_generation_(0),
                      error_ret_(OB_SUCCESS)
  {
    item_.set_label(ObModIds::OB_SQL_SESSION_WARNING_BUFFER);
  }
  ~ObWarningBuffer() {reset();}

  inline void reset(void);
  inline void reset_warning(void);

  static inline void set_warn_log_on(const bool is_log_on) {is_log_on_ = is_log_on;}
  static inline bool is_warn_log_on() {return is_log_on_;}

  inline uint32_t get_total_warning_count(void) const {return total_warning_count_;}
  // An observer's count is valid only until this buffer resets. Assignment also
  // calls reset(), so the generation belongs to this buffer, not its contents.
  inline uint64_t get_warning_reset_generation() const {return warning_reset_generation_;}
  inline uint32_t get_buffer_size(void) const {return MAX_BUFFER_SIZE;}
  inline uint32_t get_readable_warning_count(void) const;
  inline uint32_t get_max_warn_len(void) const {return WarningItem::STR_LEN;}

  /*
   * write WARNING into BUFFER
   * if buffer is full, cover the oldest warning
   * if len(str) > STR_LEN, cut it.
   */
  inline void append_warning(const char *str, int errcode, const char *sql_state = nullptr);
  inline void append_note(const char *str, int errcode);

  inline void reset_err() {err_.reset();}
  inline void set_error(const char *str, int error_code = OB_MAX_ERROR_CODE) {err_.set(str); err_.set_code(error_code);}
  inline void set_error_code(int error_code) {err_.set_code(error_code);}
  inline const char *get_err_msg() const {return err_.get();}
  inline int get_err_code() const {return err_.get_code();}
  inline void set_error_line_column(const int line, const int column) 
  { err_.set_line_no(line); err_.set_column_no(column); }
  inline int get_error_line() const { return err_.get_line_no(); }
  inline int get_error_column() const { return err_.get_column_no(); }
  inline void set_sql_state(const char *str) { err_.set_sql_state(str);}
  inline const char *get_sql_state() const {return err_.get_sql_state();}

  ObWarningBuffer &operator= (const ObWarningBuffer &other);

  // Append retained warnings/notes in order, preserving their metadata and the
  // total count (including warnings already evicted from other's ring). Does
  // not change the error item. Self-append is rejected; allocation failure may
  // leave a valid prefix appended and is returned to the caller.
  int append_warnings(const ObWarningBuffer &other);

  /*
   * get WarningItem
   * idx range [0, get_readable_warning_count)
   * return NULL if idx is out of range
   */
  inline const ObWarningBuffer::WarningItem *get_warning_item(const uint32_t idx) const;
  TO_STRING_KV(K_(err), K_(item), K_(total_warning_count), K_(is_log_on));
private:
  inline void append_msg(UserMsgLevel msg_level, const char *str, int code, const char *sql_state = nullptr);
private:
  // const define
  static const uint32_t MAX_BUFFER_SIZE = 64;
  common::ObArray<WarningItem, common::ModulePageAllocator, false> item_;
  WarningItem err_;
  uint32_t append_idx_;
  uint32_t total_warning_count_;
  uint64_t warning_reset_generation_;
  // it willl alloc memory when appending, so use error_ret_ to keep status
  int error_ret_;
  static bool is_log_on_;
};

inline void ObWarningBuffer::reset_warning()
{
  ++warning_reset_generation_;
  append_idx_ = 0;
  total_warning_count_ = 0;
}

inline void ObWarningBuffer::reset()
{
  ++warning_reset_generation_;
  append_idx_ = 0;
  total_warning_count_ = 0;
  err_.reset();
  error_ret_ = OB_SUCCESS;
}

inline uint32_t ObWarningBuffer::get_readable_warning_count() const
{
  return (total_warning_count_ < get_buffer_size()) ? total_warning_count_ : get_buffer_size();
}

inline const ObWarningBuffer::WarningItem *ObWarningBuffer::get_warning_item(const uint32_t idx) const
{
  const ObWarningBuffer::WarningItem *item = NULL;
  if (idx < get_readable_warning_count()) {
    uint32_t loc = idx;
    if (total_warning_count_ > MAX_BUFFER_SIZE) {
      loc = (append_idx_ + idx) % MAX_BUFFER_SIZE;
    }
    item = &item_[loc];
  }
  return item;
}

inline void ObWarningBuffer::append_msg(UserMsgLevel msg_level, const char *str,
                                        int code, const char *sql_state)
{
  // warning_buffer will be reset before requests handled
  if (OB_SUCCESS == error_ret_) {
    int ret = OB_SUCCESS;
    ObWarningBuffer::WarningItem *item = nullptr;
    if (append_idx_ >= item_.count()) {
      item = item_.alloc_place_holder();
      if (OB_ISNULL(item)) {
        ret = OB_INIT_FAIL;
      }
    } else {
      item = &item_[append_idx_];
    }
    if (OB_FAIL(ret)) {
      error_ret_ = ret;
    } else {
      item->set(str);
      item->set_code(code);
      item->set_log_level(msg_level);
      if (sql_state != nullptr) {
        item->set_sql_state(sql_state);
      } else {
        // The slot may be a reused ring entry. A warning appended without an explicit
        // sqlstate must not inherit the previous occupant's state, or a later class
        // match would treat it as that class. Clear only the state; the message buffer
        // may alias `str`, so the item is not reset wholesale.
        item->set_sql_state("");
      }
      append_idx_ = (append_idx_ + 1) % MAX_BUFFER_SIZE;
      total_warning_count_++;
    }
  }
}

inline void ObWarningBuffer::append_warning(const char *str, int code, const char *sql_state)
{
  append_msg(USER_WARN, str, code, sql_state);
}

inline void ObWarningBuffer::append_note(const char *str, int code)
{
  append_msg(USER_NOTE, str, code);
}

////////////////////////////////////////////////////////////////
/// global functions below return thread_local warning buffer
////////////////////////////////////////////////////////////////
ObWarningBuffer *&ob_get_tsi_warning_buffer();
const ObString ob_get_tsi_err_msg(int code);
/*
 * processing function of rpc set thread_local warning buffer of session through
 * set_tsi_warning_buffer function generally, but warning buffer in session could not be used in
 * remote task handler, because result_code was used after process function, so use the default
 * in this situation.
 */ 
void ob_setup_tsi_warning_buffer(ObWarningBuffer *buffer);
void ob_setup_default_tsi_warning_buffer();
// clear warnging buffer of current thread
void ob_reset_tsi_warning_buffer();

////////////////////////////////////////////////////////////////
// private function
RLOCAL_EXTERN(ObWarningBuffer *, g_warning_buffer);
inline ObWarningBuffer *&ob_get_tsi_warning_buffer()
{
  return g_warning_buffer;
}
inline const ObString ob_get_tsi_err_msg(int code)
{
  ObString ret;
  ObWarningBuffer *wb = ob_get_tsi_warning_buffer();
  if (OB_LIKELY(NULL != wb) && code == wb->get_err_code()) {
    ret = ObString::make_string(wb->get_err_msg());
  }
  return ret;
}

inline void ob_setup_tsi_warning_buffer(ObWarningBuffer *buffer)
{
  ob_get_tsi_warning_buffer() = buffer;
}

inline void ob_setup_default_tsi_warning_buffer()
{
  auto *default_wb = GET_TSI(ObWarningBuffer);
  ob_setup_tsi_warning_buffer(default_wb);
}

inline void ob_reset_tsi_warning_buffer()
{
  ObWarningBuffer *wb = ob_get_tsi_warning_buffer();
  if (OB_LIKELY(NULL != wb)) {
    wb->reset();
  }
}

// ignore errors in this scope
class ObWarningBufferIgnoreScope
{
public:
  ObWarningBufferIgnoreScope()
      : ignore_scope_warn_buf_(), ori_warn_buf_(ob_get_tsi_warning_buffer()) {
    ignore_scope_warn_buf_.reset();
    ob_setup_tsi_warning_buffer(&ignore_scope_warn_buf_);
  }
  ~ObWarningBufferIgnoreScope() {
    ob_setup_tsi_warning_buffer(ori_warn_buf_);
    ignore_scope_warn_buf_.reset();
  }

  ObWarningBufferIgnoreScope(const ObWarningBufferIgnoreScope &) = delete;
  ObWarningBufferIgnoreScope &
  operator=(const ObWarningBufferIgnoreScope &) = delete;

private:
  ObWarningBuffer ignore_scope_warn_buf_;
  ObWarningBuffer *ori_warn_buf_;
};

}  // end of namespace common
}
#endif //OB_WARNING_BUFFER_H_
