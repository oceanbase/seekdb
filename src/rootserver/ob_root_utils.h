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

#ifndef _OB_ROOT_UTILS_H
#define _OB_ROOT_UTILS_H 1
#include "share/ob_check_stop_provider.h"
#include "lib/container/ob_iarray.h"
#include "lib/container/ob_array.h"
#include "lib/container/ob_array_iterator.h"
#include "lib/hash/ob_hashmap.h"
#include "share/ob_define.h"
#include "share/ob_rpc_struct.h"
namespace oceanbase
{
namespace share
{
class ObILSPropertyGetter;
namespace schema
{
class ObMultiVersionSchemaService;
class ObTableSchema;
class ObSchemaGetterGuard;
}
}


namespace rootserver
{
class ObDDLService;
ObTraceEventRecorder *get_rs_trace_recorder();
inline ObTraceEventRecorder *get_rs_trace_recorder()
{
  auto *ptr = GET_TSI_MULT(ObTraceEventRecorder, 2);
  return ptr;
}

} // end namespace rootserver
} // end namespace oceanbase

// record trace events into THE one recorder
#define THE_RS_TRACE ::oceanbase::rootserver::get_rs_trace_recorder()

#define RS_TRACE(...)                           \
  do {                                          \
    if (OB_LIKELY(THE_RS_TRACE != nullptr)) {     \
      REC_TRACE(*THE_RS_TRACE, __VA_ARGS__);        \
    }                                           \
  } while (0)                                   \

#define RS_TRACE_EXT(...)                       \
  do {                                          \
    if (OB_LIKELY(THE_RS_TRACE != nullptr)) {     \
      REC_TRACE_EXT(*THE_RS_TRACE, __VA_ARGS__);    \
    }                                           \
  } while (0)


#endif /* _OB_ROOT_UTILS_H */
