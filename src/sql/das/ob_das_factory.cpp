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

#define USING_LOG_PREFIX SQL_DAS
#include <array>
#include <utility>
#include "ob_das_factory.h"
#include "sql/das/ob_das_insert_op.h"
#include "sql/das/ob_das_delete_op.h"
#include "sql/das/ob_das_update_op.h"
#include "sql/das/ob_das_lock_op.h"
#include "sql/das/ob_das_simple_op.h"
#include "sql/das/ob_das_ir_define.h"
#include "sql/das/ob_das_vec_define.h"
#include "share/datum/ob_datum_util.h"

#define STORE_DAS_OBJ(obj_store, das_obj, class_name)       \
  if (OB_SUCC(ret)) {                                       \
    if (OB_FAIL(obj_store.store_obj(das_obj))) {            \
      LOG_WARN("store das object failed", K(ret));          \
      das_obj->~class_name();                               \
      das_obj = nullptr;                                    \
    }                                                       \
  }

namespace oceanbase
{
using namespace common;
namespace sql
{
template <int TYPE>
  struct AllocDASOpHelper;
template <int TYPE>
  struct AllocDASCtDefHelper;
template <int TYPE>
  struct AllocDASRtDefHelper;

int report_not_registered(int type)
{
  int ret = OB_ERR_UNEXPECTED;
  return ret;
}

template <>
struct AllocDASOpHelper<0>
{
  static int alloc(ObIAllocator &, ObIDASTaskOp *&)
  { return report_not_registered(0); }
};

template <>
struct AllocDASCtDefHelper<0>
{
  static int alloc(ObIAllocator &, ObDASBaseCtDef *&)
  { return report_not_registered(0); }
};

template <>
struct AllocDASRtDefHelper<0>
{
  static int alloc(ObIAllocator &, ObDASBaseRtDef *&)
  { return report_not_registered(0); }
};

template <int TYPE>
struct AllocDASOpHelper
{
  static int alloc(ObIAllocator &alloc, ObIDASTaskOp *&das_op)
  {
    int ret = OB_SUCCESS;
    typedef typename das_reg::ObDASOpTypeTraits<TYPE>::DASOp OpType;
    void *buffer = nullptr;
    if (OB_ISNULL(buffer = alloc.alloc(sizeof(OpType)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      das_op = new(buffer) OpType(alloc);
    }
    return ret;
  }
};

template <int TYPE>
struct AllocDASCtDefHelper
{
  static int alloc(ObIAllocator &alloc, ObDASBaseCtDef *&ctdef)
  {
    int ret = OB_SUCCESS;
    typedef typename das_reg::ObDASOpTypeTraits<TYPE>::DASCtDef CtDefType;
    void *buffer = nullptr;
    if (OB_ISNULL(buffer = alloc.alloc(sizeof(CtDefType)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      ctdef = new(buffer) CtDefType(alloc);
    }
    return ret;
  }
};

template <int TYPE>
struct AllocDASRtDefHelper
{
  static int alloc(ObIAllocator &alloc, ObDASBaseRtDef *&rtdef)
  {
    int ret = OB_SUCCESS;
    typedef typename das_reg::ObDASOpTypeTraits<TYPE>::DASRtDef RtDefType;
    void *buffer = nullptr;
    if (OB_ISNULL(buffer = alloc.alloc(sizeof(RtDefType)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      rtdef = new(buffer) RtDefType();
    }
    return ret;
  }
};

template <int N>
constexpr ObDASTaskFactory::AllocFun das_alloc_functions()
{
  constexpr int registered = das_reg::ObDASOpTypeTraits<N>::registered_;
  constexpr int attached = das_reg::ObDASOpTypeTraits<N>::attached_;
  return {
    registered && !attached ? &AllocDASOpHelper<N * registered>::alloc : nullptr,
    registered ? &AllocDASCtDefHelper<N * registered>::alloc : nullptr,
    registered ? &AllocDASRtDefHelper<N * registered>::alloc : nullptr,
  };
}

template <int... N>
constexpr auto make_das_alloc_functions(std::integer_sequence<int, N...>)
{
  return std::array<ObDASTaskFactory::AllocFun, sizeof...(N)>{das_alloc_functions<N>()...};
}

struct DASTaskFlags
{
  bool registered;
  bool attached;
};

template <int... N>
constexpr auto make_das_task_flags(std::integer_sequence<int, N...>)
{
  return std::array<DASTaskFlags, sizeof...(N)>{
    DASTaskFlags{bool(das_reg::ObDASOpTypeTraits<N>::registered_),
                 !das_reg::ObDASOpTypeTraits<N>::registered_ || das_reg::ObDASOpTypeTraits<N>::attached_}...};
}

static constexpr auto das_types = std::make_integer_sequence<int, DAS_OP_MAX>{};
static constexpr auto G_DAS_ALLOC_FUNCTION_ARRAY = make_das_alloc_functions(das_types);
static constexpr auto G_DAS_TASK_FLAGS = make_das_task_flags(das_types);

bool ObDASTaskFactory::is_registered(ObDASOpType op_type)
{
  return op_type >= 0 && op_type < DAS_OP_MAX && G_DAS_TASK_FLAGS[op_type].registered;
}

bool ObDASTaskFactory::is_attached(ObDASOpType op_type)
{
  return op_type >= 0 && op_type < DAS_OP_MAX && G_DAS_TASK_FLAGS[op_type].attached;
}

ObDASTaskFactory::ObDASTaskFactory(ObIAllocator &allocator)
  : das_op_store_(allocator),
    ctdef_store_(allocator),
    rtdef_store_(allocator),
    allocator_(allocator)

{
}

ObDASTaskFactory::~ObDASTaskFactory()
{
  cleanup();
}

int ObDASTaskFactory::create_das_ctdef(ObDASOpType op_type, ObDASBaseCtDef *&ctdef)
{
  int ret = OB_SUCCESS;
  ret = create_das_ctdef(op_type, allocator_, ctdef);
  STORE_DAS_OBJ(ctdef_store_, ctdef, ObDASBaseCtDef);
  return ret;
}

int ObDASTaskFactory::create_das_ctdef(ObDASOpType op_type, ObIAllocator &alloc, ObDASBaseCtDef *&ctdef)
{
  int ret = OB_SUCCESS;
  if (!is_registered(op_type)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(G_DAS_ALLOC_FUNCTION_ARRAY[op_type].ctdef_func_(alloc, ctdef))) {
  }
  return ret;
}

int ObDASTaskFactory::create_das_rtdef(ObDASOpType op_type, ObDASBaseRtDef *&rtdef)
{
  int ret = OB_SUCCESS;
  ret = create_das_rtdef(op_type, allocator_, rtdef);
  STORE_DAS_OBJ(rtdef_store_, rtdef, ObDASBaseRtDef);
  return ret;
}

int ObDASTaskFactory::create_das_rtdef(ObDASOpType op_type, ObIAllocator &alloc, ObDASBaseRtDef *&rtdef)
{
  int ret = OB_SUCCESS;
  if (!is_registered(op_type)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(G_DAS_ALLOC_FUNCTION_ARRAY[op_type].rtdef_func_(alloc, rtdef))) {
  }
  return ret;
}

int ObDASTaskFactory::create_das_task_op(ObDASOpType op_type, ObIDASTaskOp *&das_op)
{
  int ret = OB_SUCCESS;
  if (!is_registered(op_type)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(G_DAS_ALLOC_FUNCTION_ARRAY[op_type].op_func_(allocator_, das_op))) {
  } else {
    das_op->set_type(op_type);
  }
  STORE_DAS_OBJ(das_op_store_, das_op, ObIDASTaskOp);
  return ret;
}

void ObDASTaskFactory::cleanup()
{
  if (OB_LIKELY(!das_op_store_.empty())) {
    for (DasOpIter op_iter = das_op_store_.begin();
        !op_iter.is_end();
        ++op_iter) {
      ObIDASTaskOp *das_op = op_iter.get_item();
      if (das_op != nullptr) {
        das_op->~ObIDASTaskOp();
        das_op = nullptr;
      }
    }
    das_op_store_.clear();
  }
  if (OB_UNLIKELY(!ctdef_store_.empty())) {
    for (DasCtDefIter ctdef_iter = ctdef_store_.begin();
        !ctdef_iter.is_end();
        ++ctdef_iter) {
      ObDASBaseCtDef *ctdef = ctdef_iter.get_item();
      if (ctdef != nullptr) {
        ctdef->~ObDASBaseCtDef();
        ctdef = nullptr;
      }
    }
    ctdef_store_.clear();
  }
  if (OB_UNLIKELY(!rtdef_store_.empty())) {
    for (DasRtDefIter rtdef_iter = rtdef_store_.begin();
        !rtdef_iter.is_end();
        ++rtdef_iter) {
      ObDASBaseRtDef *rtdef = rtdef_iter.get_item();
      if (rtdef != nullptr) {
        rtdef->~ObDASBaseRtDef();
        rtdef = nullptr;
      }
    }
    rtdef_store_.clear();
  }
}
}  // namespace sql
}  // namespace oceanbase
