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

/* Backend type routines read fixed attributes of pg_type and pg_cast
 * through syscache. Provide just the OID argument types, their base and
 * element types, and the cast edges between them from one SQL snapshot.
 * No catalog connection or shared cache exists in this process. */
#include "postgres.h"

#include "access/htup_details.h"
#include "catalog/pg_cast.h"
#include "catalog/pg_type.h"
#include "libpq/pqformat.h"
#include "utils/builtins.h"
#include "utils/fmgroids.h"
#include "utils/syscache.h"

#include "catalog.h"

static List *types;
static List *casts;

extern HeapTuple __wrap_SearchSysCache1(SysCacheIdentifier id, Datum key);
extern HeapTuple __wrap_SearchSysCache2(SysCacheIdentifier id, Datum key1, Datum key2);
extern void __wrap_ReleaseSysCache(HeapTuple tuple);

/* Only the fixed prefix is available to GETSTRUCT. Varlena attributes
 * following it are outside the tuple's attribute count. */
static HeapTuple
fixed_tuple(Oid relid, int natts, Size len)
{
    Size offset = MAXALIGN(SizeofHeapTupleHeader);
    HeapTuple tuple = palloc0(HEAPTUPLESIZE + offset + len);

    tuple->t_tableOid = relid;
    tuple->t_len = offset + len;
    tuple->t_data = (HeapTupleHeader) ((char *) tuple + HEAPTUPLESIZE);
    tuple->t_data->t_hoff = offset;
    HeapTupleHeaderSetNatts(tuple->t_data, natts);
    ItemPointerSetInvalid(&tuple->t_self);
    return tuple;
}

void
read_catalog(StringInfo input)
{
    int count = pq_getmsgint(input, 2);

    for (int i = 0; i < count; i++)
    {
        HeapTuple tuple = fixed_tuple(TypeRelationId, Anum_pg_type_typcollation, sizeof(FormData_pg_type));
        Form_pg_type row = (Form_pg_type) GETSTRUCT(tuple);

        row->oid = pq_getmsgint(input, 4);
        namestrcpy(&row->typname, pq_getmsgrawstring(input));
        row->typnamespace = pq_getmsgint(input, 4);
        row->typowner = pq_getmsgint(input, 4);
        row->typlen = pq_getmsgint(input, 2);
        row->typtype = pq_getmsgbyte(input);
        row->typcategory = pq_getmsgbyte(input);
        row->typispreferred = pq_getmsgbyte(input);
        row->typisdefined = pq_getmsgbyte(input);
        row->typrelid = pq_getmsgint(input, 4);
        row->typelem = pq_getmsgint(input, 4);
        row->typarray = pq_getmsgint(input, 4);
        row->typinput = pq_getmsgint(input, 4);
        row->typoutput = pq_getmsgint(input, 4);
        row->typnotnull = pq_getmsgbyte(input);
        row->typbasetype = pq_getmsgint(input, 4);
        row->typtypmod = pq_getmsgint(input, 4);
        row->typcollation = pq_getmsgint(input, 4);
        if (row->typcategory == TYPCATEGORY_ARRAY && OidIsValid(row->typelem))
            row->typsubscript = F_ARRAY_SUBSCRIPT_HANDLER;
        types = lappend(types, tuple);
    }

    count = pq_getmsgint(input, 4);
    for (int i = 0; i < count; i++)
    {
        HeapTuple tuple = fixed_tuple(CastRelationId, Natts_pg_cast, sizeof(FormData_pg_cast));
        Form_pg_cast row = (Form_pg_cast) GETSTRUCT(tuple);

        row->oid = pq_getmsgint(input, 4);
        row->castsource = pq_getmsgint(input, 4);
        row->casttarget = pq_getmsgint(input, 4);
        row->castfunc = pq_getmsgint(input, 4);
        row->castcontext = pq_getmsgbyte(input);
        row->castmethod = pq_getmsgbyte(input);
        casts = lappend(casts, tuple);
    }
}

HeapTuple
__wrap_SearchSysCache1(SysCacheIdentifier id, Datum key)
{
    if (id != TYPEOID)
        ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
                        errmsg("system cache %d is unavailable in the function host", id)));
    foreach_ptr(HeapTupleData, tuple, types)
    {
        Form_pg_type row = (Form_pg_type) GETSTRUCT(tuple);

        if (row->oid == DatumGetObjectId(key))
            return heap_copytuple(tuple);
    }
    return NULL;
}

HeapTuple
__wrap_SearchSysCache2(SysCacheIdentifier id, Datum key1, Datum key2)
{
    if (id != CASTSOURCETARGET)
        ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
                        errmsg("system cache %d is unavailable in the function host", id)));
    foreach_ptr(HeapTupleData, tuple, casts)
    {
        Form_pg_cast row = (Form_pg_cast) GETSTRUCT(tuple);

        if (row->castsource == DatumGetObjectId(key1) && row->casttarget == DatumGetObjectId(key2))
            return heap_copytuple(tuple);
    }
    return NULL;
}

void
__wrap_ReleaseSysCache(HeapTuple tuple)
{
    heap_freetuple(tuple);
}
