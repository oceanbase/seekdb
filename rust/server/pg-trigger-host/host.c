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

#include "catalog/pg_type.h"
#include "fmgr.h"
#include "utils/array.h"
#include "libpq/pqformat.h"
#include "mb/pg_wchar.h"
#include "utils/memutils.h"
#include "utils/rel.h"

#include "catalog.h"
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

/* A scalar int4[] crosses the process boundary as dimensions, lower
 * bounds and nullable, network-order integers. Never copy ArrayType
 * headers from a caller into the backend. */
static Datum
read_int_array(StringInfo input, bool *isnull)
{
    int dims[MAXDIM];
    int bounds[MAXDIM];
    int ndims;
    int count;
    Datum *values;
    bool *nulls;

    *isnull = pq_getmsgbyte(input);
    if (*isnull)
        return (Datum) 0;
    ndims = pq_getmsgbyte(input);
    if (ndims > MAXDIM)
        elog(ERROR, "invalid array dimension count");
    for (int i = 0; i < ndims; ++i)
    {
        dims[i] = pq_getmsgint(input, 4);
        bounds[i] = pq_getmsgint(input, 4);
    }
    ArrayCheckBounds(ndims, dims, bounds);
    count = ArrayGetNItems(ndims, dims);
    if (count > input->len - input->cursor)
        elog(ERROR, "array exceeds request length");
    values = palloc_array(Datum, count);
    nulls = palloc_array(bool, count);
    for (int i = 0; i < count; ++i)
    {
        nulls[i] = pq_getmsgbyte(input);
        values[i] = nulls[i] ? (Datum) 0 : Int32GetDatum(pq_getmsgint(input, 4));
    }
    return PointerGetDatum(construct_md_array(values, nulls, ndims, dims, bounds,
                                              INT4OID, sizeof(int32), true, TYPALIGN_INT));
}

static void
send_int_array(StringInfo output, Datum result, bool isnull)
{
    ArrayType *array;
    int count;
    Datum *values;
    bool *nulls;

    pq_sendbyte(output, isnull);
    if (isnull)
        return;
    array = DatumGetArrayTypeP(result);
    if (ARR_ELEMTYPE(array) != INT4OID)
        elog(ERROR, "unexpected array element type");
    pq_sendbyte(output, ARR_NDIM(array));
    for (int i = 0; i < ARR_NDIM(array); ++i)
    {
        pq_sendint32(output, ARR_DIMS(array)[i]);
        pq_sendint32(output, ARR_LBOUND(array)[i]);
    }
    deconstruct_array(array, INT4OID, sizeof(int32), true, TYPALIGN_INT,
                      &values, &nulls, &count);
    for (int i = 0; i < count; ++i)
    {
        pq_sendbyte(output, nulls[i]);
        if (!nulls[i])
            pq_sendint32(output, DatumGetInt32(values[i]));
    }
}

/* Give V1 extensions access to concrete argument types through
 * get_fn_expr_argtype(), even for a polymorphic SQL declaration. */
static void
invoke_scalar(StringInfo input, StringInfo output, FmgrInfo *info)
{
    FuncExpr *expr = makeNode(FuncExpr);
    FunctionCallInfo fcinfo;
    Datum result;
    bool byval;

    info->fn_oid = pq_getmsgint(input, 4);
    expr->funcid = info->fn_oid;
    expr->funcresulttype = pq_getmsgint(input, 4);
    byval = expr->funcresulttype != INT4ARRAYOID && scalar_by_value(expr->funcresulttype);
    info->fn_strict = pq_getmsgbyte(input);
    info->fn_nargs = pq_getmsgint(input, 2);
    if (info->fn_nargs < 0 || info->fn_nargs > FUNC_MAX_ARGS)
        elog(ERROR, "invalid scalar argument count");
    info->fn_expr = (Node *) expr;
    fcinfo = palloc0(SizeForFunctionCallInfo(info->fn_nargs));
    InitFunctionCallInfoData(*fcinfo, info, info->fn_nargs, InvalidOid, NULL, NULL);
    for (int i = 0; i < info->fn_nargs; i++)
    {
        Param *param = makeNode(Param);

        param->paramkind = PARAM_EXTERN;
        param->paramid = i + 1;
        param->paramtype = pq_getmsgint(input, 4);
        param->paramtypmod = -1;
        expr->args = lappend(expr->args, param);
        if (param->paramtype == INT4ARRAYOID)
            fcinfo->args[i].value = read_int_array(input, &fcinfo->args[i].isnull);
        else
            fcinfo->args[i].value = read_datum(input, scalar_by_value(param->paramtype),
                                               &fcinfo->args[i].isnull);
        if (info->fn_strict && fcinfo->args[i].isnull)
            elog(ERROR, "null passed to strict scalar function");
    }
    read_catalog(input);
    pq_getmsgend(input);
    result = FunctionCallInvoke(fcinfo);
    pq_sendbyte(output, 'F');
    if (expr->funcresulttype == INT4ARRAYOID)
        send_int_array(output, result, fcinfo->isnull);
    else
        send_datum(output, expr->funcresulttype, byval, result, fcinfo->isnull);
}

/* Fixed-length pass-by-reference type I/O is distinct from varlena
 * scalar calls. The explicitly permitted signature includes the byte size. */
static void
invoke_type_io(StringInfo input, StringInfo output, FmgrInfo *info,
               const char *signature, int op)
{
    int size = pq_getmsgint(input, 2);
    Datum argument;
    Datum result;

    if (size < 1 || size > PG_INT16_MAX ||
        strcmp(signature, psprintf("type_%s(%d)", op == 'I' ? "input" : "output", size)) != 0)
        elog(ERROR, "invalid type I/O signature");
    if (op == 'I')
        argument = CStringGetDatum(pstrdup(pq_getmsgrawstring(input)));
    else
    {
        void *bytes = palloc(size);

        pq_copymsgbytes(input, bytes, size);
        argument = PointerGetDatum(bytes);
    }
    pq_getmsgend(input);
    info->fn_nargs = 1;
    info->fn_strict = true;
    result = FunctionCall1(info, argument);
    pq_sendbyte(output, op);
    if (op == 'I')
        pq_sendbytes(output, DatumGetPointer(result), size);
    else
        appendStringInfoString(output, DatumGetCString(result));
}

static void
dispatch(StringInfo input, StringInfo output, const char *library, const char *symbol)
{
    FmgrInfo info = {0};
    void *handle;
    int op;

    const char *tag = pq_getmsgbytes(input, 4);
    bool scalar = memcmp(tag, "PGF2", 4) == 0;
    const char *signature = NULL;

    if (scalar)
        signature = pq_getmsgrawstring(input); /* signature checked by server */
    else if (memcmp(tag, "PGT1", 4) != 0)
        elog(ERROR, "wrong host protocol version");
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
        case 'I':
        case 'O':
            if (!scalar)
                elog(ERROR, "expected a type I/O request");
            invoke_type_io(input, output, &info, signature, op);
            break;
        case 'F':
            if (!scalar)
                elog(ERROR, "expected a scalar request");
            invoke_scalar(input, output, &info);
            break;
        case 'T':
            if (scalar)
                elog(ERROR, "expected a trigger request");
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
