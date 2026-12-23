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

// Integration fixture built with the server headers of PostgreSQL 19.
#include "postgres.h"

#include "access/sysattr.h"
#include "commands/trigger.h"
#include "fmgr.h"
#include "miscadmin.h"
#include "parser/parse_coerce.h"
#include "utils/builtins.h"
#include "utils/rel.h"

PG_MODULE_MAGIC;

PG_FUNCTION_INFO_V1(edit_row);
PG_FUNCTION_INFO_V1(check_columns);
PG_FUNCTION_INFO_V1(interrupt_row);

// Return a genuinely new tuple. A NULL input label suppresses the event.
Datum
edit_row(PG_FUNCTION_ARGS)
{
    TriggerData *data = (TriggerData *) fcinfo->context;
    Trigger *trigger = data->tg_trigger;
    bool update = TRIGGER_FIRED_BY_UPDATE(data->tg_event);
    HeapTuple tuple = update ? data->tg_newtuple : data->tg_trigtuple;
    TupleTableSlot *slot = update ? data->tg_newslot : data->tg_trigslot;
    TupleDesc desc = RelationGetDescr(data->tg_relation);
    int column = 2;
    bool isnull;
    Datum value;

    if (!TRIGGER_FIRED_BEFORE(data->tg_event) || !TRIGGER_FIRED_FOR_ROW(data->tg_event)
        || !tuple || !slot || trigger->tgfoid != fcinfo->flinfo->fn_oid
        || trigger->tgnargs != 1 || desc->natts != 3
        || strcmp(NameStr(TupleDescAttr(desc, 1)->attname), "label") != 0)
        elog(ERROR, "invalid row trigger metadata");
    value = slot_getattr(slot, column, &isnull);
    if (isnull)
        PG_RETURN_POINTER(NULL);
    value = CStringGetTextDatum(psprintf("%s%s", trigger->tgargs[0], TextDatumGetCString(value)));
    PG_RETURN_POINTER(heap_modify_tuple_by_cols(tuple, desc, 1, &column, &value, &isnull));
}

// Firing on a statement which changed no rows still exposes the SET list.
Datum
check_columns(PG_FUNCTION_ARGS)
{
    TriggerData *data = (TriggerData *) fcinfo->context;
    Trigger *trigger = data->tg_trigger;

    if (!TRIGGER_FIRED_BY_UPDATE(data->tg_event)
        || trigger->tgnattr != 1 || trigger->tgattr[0] != 2
        || !bms_is_member(2 - FirstLowInvalidHeapAttributeNumber, data->tg_updatedcols)
        || bms_is_member(1 - FirstLowInvalidHeapAttributeNumber, data->tg_updatedcols)
        || strcmp(RelationGetRelationName(data->tg_relation), "native_rows") != 0
        || ((TRIGGER_FIRED_FOR_ROW(data->tg_event) != 0) != (data->tg_newtuple != NULL)))
        elog(ERROR, "invalid updated columns or relation metadata");
    PG_RETURN_POINTER(NULL);
}

Datum
interrupt_row(PG_FUNCTION_ARGS)
{
    TriggerData *data = (TriggerData *) fcinfo->context;
    const char *mode = data->tg_trigger->tgargs[0];

    if (strcmp(mode, "sql_null") == 0)
        PG_RETURN_NULL();
    if (strcmp(mode, "wait") == 0)
    {
        pg_usleep(5000000);
        CHECK_FOR_INTERRUPTS();
        PG_RETURN_POINTER(data->tg_trigtuple);
    }
    if (!IsUnderPostmaster && strcmp(mode, "stop_host") == 0)
        _exit(5);
    ereport(ERROR, (errcode(ERRCODE_CHECK_VIOLATION), errmsg("invalid label")));
    PG_RETURN_POINTER(NULL);
}

PG_FUNCTION_INFO_V1(checked_identity);
PG_FUNCTION_INFO_V1(optional_add);

Datum
checked_identity(PG_FUNCTION_ARGS)
{
    if (get_fn_expr_argtype(fcinfo->flinfo, 0) != get_fn_expr_rettype(fcinfo->flinfo))
        elog(ERROR, "unexpected polymorphic result type");
    PG_RETURN_DATUM(PG_GETARG_DATUM(0));
}

Datum
optional_add(PG_FUNCTION_ARGS)
{
    int64 a = PG_ARGISNULL(0) ? 0 : PG_GETARG_INT32(0);
    int64 b = PG_ARGISNULL(1) ? 0 : PG_GETARG_INT32(1);

    if (PG_ARGISNULL(0) && PG_ARGISNULL(1))
        PG_RETURN_NULL();
    if (a + b > PG_INT32_MAX || a + b < PG_INT32_MIN)
        ereport(ERROR, (errcode(ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE),
                        errmsg("sum outside int32")));
    PG_RETURN_INT32((int32) (a + b));
}

PG_FUNCTION_INFO_V1(implicit_relabel);

Datum
implicit_relabel(PG_FUNCTION_ARGS)
{
    PG_RETURN_BOOL(IsBinaryCoercible(PG_GETARG_OID(0), PG_GETARG_OID(1)));
}
