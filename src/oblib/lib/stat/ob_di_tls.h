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

#ifndef OB_DI_TLS_H_
#define OB_DI_TLS_H_

#include "lib/ob_define.h"
#include "lib/ob_lib_config.h"
#include "lib/allocator/ob_malloc.h"

namespace oceanbase
{
namespace common
{
template<class T, int N>
struct ObDITlsPlaceHolder
{
  char buf_[sizeof(T[N])];
};

extern thread_local bool is_thread_in_exit;

template <class T, size_t tag>
class ObDITls
{
  // avoid reconstruct during construction.
  static constexpr uint64_t PLACE_HOLDER = 0x1;
public:
  static T* get_instance();
  OB_INLINE bool is_valid() { return OB_NOT_NULL(instance_) && PLACE_HOLDER != (uint64_t)instance_; }
private:
  ObDITls() : instance_(nullptr) {}
  ~ObDITls();
private:
  T* instance_;
};

template <class T, size_t tag>
ObDITls<T, tag>::~ObDITls()
{
  is_thread_in_exit = true;
  if (is_valid()) {
    lib::ObDisableDiagnoseGuard disable_diagnose_guard;
    ob_delete(instance_);
    instance_ = nullptr;
  }
}

template <class T, size_t tag>
T* ObDITls<T, tag>::get_instance()
{
  // for static check
  static ObDITlsPlaceHolder<T, 1> placeholder __attribute__((used));
  static thread_local ObDITls<T, tag> di_tls;
  if (OB_LIKELY(!di_tls.is_valid() && !is_thread_in_exit)) {
    di_tls.instance_ = (T*)PLACE_HOLDER;
    di_tls.instance_ = OB_NEW(T);
  }
  return di_tls.instance_;
}
template <class T, int N, size_t tag>
class ObDITls<T[N], tag>
{
  // avoid reconstruct during construction.
  static constexpr uint64_t PLACE_HOLDER = 0x1;
public:
  static T* get_instance();
  OB_INLINE bool is_valid() { return OB_NOT_NULL(instance_) && PLACE_HOLDER != (uint64_t)instance_; }
private:
  ObDITls() : instance_(nullptr) {}
  ~ObDITls();
private:
  T* instance_;
};

template <class T, int N, size_t tag>
ObDITls<T[N], tag>::~ObDITls()
{
  is_thread_in_exit = true;
  if (is_valid()) {
    for (auto i = 0; i < N; ++i) {
      instance_[i].~T();
    }
    ob_free(instance_);
  }
}

template <class T, int N, size_t tag>
T* ObDITls<T[N], tag>::get_instance()
{
  // for static check
  static ObDITlsPlaceHolder<T, N> placeholder __attribute__((used));
  static thread_local ObDITls<T[N], tag> di_tls;
  if (OB_LIKELY(!di_tls.is_valid() && !is_thread_in_exit)) {
    di_tls.instance_ = (T*)PLACE_HOLDER;
    if (OB_NOT_NULL(di_tls.instance_ = (T*)ob_malloc(sizeof(T) * N))) {
      for (auto i = 0; i < N; ++i) {
        new (di_tls.instance_ + i) T;
      }
    }
  }
  return di_tls.instance_;
}

}
}
#endif
