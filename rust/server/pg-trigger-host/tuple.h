// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include "commands/trigger.h"

extern void read_trigger_data(StringInfo input, TriggerData *data);
extern void send_tuple(StringInfo output, TupleDesc desc, HeapTuple tuple);
extern bool scalar_by_value(Oid type);
extern Datum read_datum(StringInfo input, bool byval, bool *isnull);
extern void send_datum(StringInfo output, Oid type, bool byval, Datum value, bool isnull);
