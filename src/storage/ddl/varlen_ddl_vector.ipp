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

#include "storage/ddl/ob_ddl_vector.h"

namespace oceanbase
{
namespace storage
{

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_batch(
    int64_t batch_idx, const ObDDLVector &src, int64_t offset, int64_t size)
{
  auto *vector = static_cast<Storage *>(static_cast<const Derived &>(src).get_vector());
  return static_cast<Derived &>(*this)._append_batch(batch_idx, vector, offset, size);
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_batch(
    int64_t batch_idx, ObIVector *src, int64_t offset, int64_t size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_varlen_vector(src,
      [&](auto *vector) { return dst._append_batch(batch_idx, vector, offset, size); },
      [&](const ObDatum *datums, auto is_constant) {
        return dst.template _append_batch<decltype(is_constant)::value>(batch_idx, datums, offset, size);
      });
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_batch(
    int64_t batch_idx, const ObDatumVector &src, int64_t offset, int64_t size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_datum_vector(src, [&](const ObDatum *datums, auto is_constant) {
    return dst.template _append_batch<decltype(is_constant)::value>(batch_idx, datums, offset, size);
  });
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_selective(
    int64_t batch_idx, const ObDDLVector &src, const uint16_t *selector, int64_t size)
{
  auto *vector = static_cast<Storage *>(static_cast<const Derived &>(src).get_vector());
  return static_cast<Derived &>(*this)._append_selective(batch_idx, vector, selector, size);
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_selective(
    int64_t batch_idx, ObIVector *src, const uint16_t *selector, int64_t size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_varlen_vector(src,
      [&](auto *vector) { return dst._append_selective(batch_idx, vector, selector, size); },
      [&](const ObDatum *datums, auto is_constant) {
        return dst.template _append_selective<decltype(is_constant)::value>(batch_idx, datums, selector, size);
      });
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::append_selective(
    int64_t batch_idx, const ObDatumVector &src, const uint16_t *selector, int64_t size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_datum_vector(src, [&](const ObDatum *datums, auto is_constant) {
    return dst.template _append_selective<decltype(is_constant)::value>(batch_idx, datums, selector, size);
  });
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::shallow_copy(ObIVector *src, int64_t batch_size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_varlen_vector(src,
      [&](auto *vector) { return dst._shallow_copy(vector, batch_size); },
      [&](const ObDatum *datums, auto is_constant) {
        return dst.template _shallow_copy<decltype(is_constant)::value>(datums, batch_size);
      });
}

template <typename Derived, typename Storage>
int VarlenDDLVector<Derived, Storage>::shallow_copy(const ObDatumVector &src, int64_t batch_size)
{
  auto &dst = static_cast<Derived &>(*this);
  return copy_datum_vector(src, [&](const ObDatum *datums, auto is_constant) {
    return dst.template _shallow_copy<decltype(is_constant)::value>(datums, batch_size);
  });
}

} // namespace storage
} // namespace oceanbase
