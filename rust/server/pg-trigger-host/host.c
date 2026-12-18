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

#include "postgres.h"

#include "fmgr.h"
#include "libpq/pqformat.h"
#include "mb/pg_wchar.h"
#include "utils/memutils.h"
#include "utils/rel.h"

#include "tuple.h"

/* This adapter deliberately uses PostgreSQL's server-side ABI and loader.
 * It has no database connection, catalogs, transaction manager or SPI. */
#if PG_VERSION_NUM < 190000 || PG_VERSION_NUM >= 200000
#error "the trigger host requires PostgreSQL 19"
#endif

#define MAX_FRAME (64 * 1024 * 1024)

static void
invoke(StringInfo input, StringInfo output, FmgrInfo *info)
{
    TriggerData data = {0};
    LOCAL_FCINFO(fcinfo, 0);
    HeapTuple result;

    read_trigger_data(input, &data);
    pq_getmsgend(input);
    info->fn_oid = data.tg_trigger->tgfoid;
    InitFunctionCallInfoData(*fcinfo, info, 0, InvalidOid, (Node *) &data, NULL);
    result = (HeapTuple) DatumGetPointer(FunctionCallInvoke(fcinfo));
    if (fcinfo->isnull)
        ereport(ERROR, (errcode(ERRCODE_E_R_I_E_TRIGGER_PROTOCOL_VIOLATED),
                        errmsg("trigger function %u returned null value", info->fn_oid)));
    if (result == NULL)
        pq_sendbyte(output, 'N');
    else if (TRIGGER_FIRED_AFTER(data.tg_event))
        pq_sendbyte(output, 'P');
    else if (TRIGGER_FIRED_FOR_STATEMENT(data.tg_event))
        ereport(ERROR, (errcode(ERRCODE_E_R_I_E_TRIGGER_PROTOCOL_VIOLATED),
                        errmsg("BEFORE STATEMENT trigger cannot return a value")));
    else if (TRIGGER_FIRED_BY_DELETE(data.tg_event))
        pq_sendbyte(output, 'P');
    else
    {
        pq_sendbyte(output, 'R');
        send_tuple(output, RelationGetDescr(data.tg_relation), result);
    }
}

static void
dispatch(StringInfo input, StringInfo output, const char *library, const char *symbol)
{
    FmgrInfo info = {0};
    void *handle;
    int op;

    if (memcmp(pq_getmsgbytes(input, 4), "PGT1", 4) != 0)
        elog(ERROR, "wrong trigger protocol version");
    op = pq_getmsgbyte(input);
    info.fn_addr = (PGFunction) load_external_function(library, symbol, true, &handle);
    (void) fetch_finfo_record(handle, symbol);
    info.fn_mcxt = CurrentMemoryContext;
    switch (op)
    {
        case 'V':
            pq_getmsgend(input);
            pq_sendbyte(output, 'V');
            break;
        case 'T':
            invoke(input, output, &info);
            break;
        default:
            elog(ERROR, "unknown trigger host operation");
    }
}

int __wrap_main(int argc, char **argv);

int
__wrap_main(int argc, char **argv)
{
    StringInfo input;
    StringInfo output;
    char buf[8192];
    size_t n;

    if (argc != 3)
        return 2;
    MemoryContextInit();
    SetDatabaseEncoding(PG_UTF8);
    input = makeStringInfo();
    output = makeStringInfo();
    while ((n = fread(buf, 1, sizeof(buf), stdin)) != 0)
    {
        if (input->len + n > MAX_FRAME)
            return 2;
        appendBinaryStringInfo(input, buf, n);
    }
    if (ferror(stdin))
        return 2;

    PG_TRY();
    {
        dispatch(input, output, argv[1], argv[2]);
    }
    PG_CATCH();
    {
        ErrorData *err;

        MemoryContextSwitchTo(TopMemoryContext);
        err = CopyErrorData();
        FlushErrorState();
        resetStringInfo(output);
        pq_sendbyte(output, 'E');
        pq_sendbytes(output, unpack_sql_state(err->sqlerrcode), 5);
        appendStringInfoString(output, err->message);
    }
    PG_END_TRY();

    if (output->len > MAX_FRAME ||
        fwrite(output->data, 1, output->len, stdout) != output->len ||
        fflush(stdout) != 0)
        return 1;
    return 0;
}
