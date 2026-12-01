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

#include "share/ob_define.h"
#include "lib/utility/ob_print_utils.h"

namespace oceanbase
{
namespace sql
{

// Writes from the head and the tail of the same buffer.
template <bool CheckRewindBounds>
class ObShrinkBuffer
{
public:
  ObShrinkBuffer() : data_(NULL), head_(0), tail_(0), cap_(0) {}

  int init(char *buf, const int64_t buf_size);
  inline int64_t remain() const { return tail_ - head_; }
  inline char *data() { return data_; }
  inline const char *data() const { return data_; }
  inline char *head() const { return data_ + head_; }
  inline int64_t head_size() const { return head_; }
  inline char *tail() const { return data_ + tail_; }
  inline int64_t tail_size() const { return cap_ - tail_; }
  inline int64_t capacity() const { return cap_; }
  inline bool is_inited() const { return NULL != data_; }
  inline void reset() { *this = ObShrinkBuffer(); }
  inline void reuse() { head_ = 0; tail_ = cap_; }
  inline void fast_advance(int64_t size) { head_ += size; }
  inline int advance(int64_t size) { return fill_head(size); }
  inline int fill_head(int64_t size);
  inline int fill_tail(int64_t size);
  inline int compact();
  inline int64_t head_pos() const { return head_; }
  inline int64_t tail_pos() const { return tail_; }
  inline void fast_update_head(const int64_t pos) { head_ = pos; }
  TO_STRING_KV(KP_(data), K_(head), K_(tail), K_(cap));
private:
  char *data_;
  int64_t head_;
  int64_t tail_;
  int64_t cap_;
};

template <bool CheckRewindBounds>
inline int ObShrinkBuffer<CheckRewindBounds>::init(char *buf, const int64_t buf_size)
{
  int ret = common::OB_SUCCESS;
  if (OB_UNLIKELY(NULL == buf) || OB_UNLIKELY(buf_size <= 0)) {
    ret = common::OB_INVALID_ARGUMENT;
  } else {
    data_ = buf;
    head_ = 0;
    tail_ = buf_size;
    cap_ = buf_size;
  }
  return ret;
}

template <bool CheckRewindBounds>
inline int ObShrinkBuffer<CheckRewindBounds>::fill_head(int64_t size)
{
  int ret = common::OB_SUCCESS;
  if (CheckRewindBounds && size < -head_) {
    ret = common::OB_INVALID_ARGUMENT;
    SQL_ENG_LOG(WARN, "invalid argument", K(size), K_(head));
  } else if (size > remain()) {
    ret = common::OB_BUF_NOT_ENOUGH;
    SQL_ENG_LOG(WARN, "buffer not enough", K(size), "remain", remain());
  } else {
    head_ += size;
  }
  return ret;
}

template <bool CheckRewindBounds>
inline int ObShrinkBuffer<CheckRewindBounds>::fill_tail(int64_t size)
{
  int ret = common::OB_SUCCESS;
  if (CheckRewindBounds && size < -tail_size()) {
    ret = common::OB_INVALID_ARGUMENT;
    SQL_ENG_LOG(WARN, "invalid argument", K(size), "tail_size", tail_size());
  } else if (size > remain()) {
    ret = common::OB_BUF_NOT_ENOUGH;
    SQL_ENG_LOG(WARN, "buffer not enough", K(size), "remain", remain());
  } else {
    tail_ -= size;
  }
  return ret;
}

template <bool CheckRewindBounds>
inline int ObShrinkBuffer<CheckRewindBounds>::compact()
{
  int ret = common::OB_SUCCESS;
  if (!is_inited()) {
    ret = common::OB_NOT_INIT;
    SQL_ENG_LOG(WARN, "not inited", K(ret));
  } else {
    MEMMOVE(head(), tail(), tail_size());
    head_ += tail_size();
    tail_ = cap_;
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
