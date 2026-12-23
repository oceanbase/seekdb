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

#include "access/sysattr.h"
#include "catalog/pg_trigger.h"
#include "catalog/pg_type.h"
#include "libpq/pqformat.h"
#include "utils/builtins.h"
#include "utils/rel.h"

#include "tuple.h"

/*
 * No catalog connection is available in the host. Use the backend's
 * catalog-free descriptor builder for the physical storage classes, then
 * restore the actual type identity before making a tuple or slot.
 */
static Oid
storage_type(Oid type)
{
    Oid storage;

    switch (type)
    {
        case INT2OID:
        case FLOAT4OID:
            storage = INT4OID;
            break;
        case FLOAT8OID:
            storage = INT8OID;
            break;
        case VARCHAROID:
        case BPCHAROID:
        case BYTEAOID:
            storage = TEXTOID;
            break;
        case INT4OID:
        case INT8OID:
        case BOOLOID:
        case OIDOID:
        case TEXTOID:
            storage = type;
            break;
        default:
            ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
                            errmsg("unsupported PostgreSQL datum type %u", type)));
    }
    return storage;
}

bool
scalar_by_value(Oid type)
{
    return storage_type(type) != TEXTOID;
}

static void
read_attribute(StringInfo input, TupleDesc desc, int index, Oid relid)
{
    const char *name = pq_getmsgrawstring(input);
    Oid type = pq_getmsgint(input, 4);
    int32 typmod = pq_getmsgint(input, 4);
    Oid storage;
    Form_pg_attribute attr;

    storage = storage_type(type);
    TupleDescInitBuiltinEntry(desc, index + 1, name, storage, typmod, 0);
    attr = TupleDescAttr(desc, index);
    attr->attrelid = relid;
    attr->atttypid = type;
    attr->attcollation = pq_getmsgint(input, 4);
    attr->attnotnull = pq_getmsgbyte(input);
    attr->attgenerated = pq_getmsgbyte(input);
    if (type == INT2OID)
    {
        attr->attlen = sizeof(int16);
        attr->attalign = TYPALIGN_SHORT;
    }
    populate_compact_attribute(desc, index);
}

/* Fixed-width values travel as big-endian 64-bit words, including float
 * bits. Varlena payloads do not carry a PostgreSQL or engine header. */
Datum
read_datum(StringInfo input, bool byval, bool *isnull)
{
    *isnull = pq_getmsgbyte(input);
    if (*isnull)
        return (Datum) 0;
    if (byval)
        return Int64GetDatum(pq_getmsgint64(input));
    else
    {
        int len = pq_getmsgint(input, 4);
        const char *bytes = pq_getmsgbytes(input, len);

        return PointerGetDatum(cstring_to_text_with_len(bytes, len));
    }
}

void
send_datum(StringInfo output, Oid type, bool byval, Datum value, bool isnull)
{
    pq_sendbyte(output, isnull);
    if (isnull)
        return;
    if (byval)
    {
        /* Heap access sign-extends some four-byte datums. */
        if (type == OIDOID || type == FLOAT4OID)
            pq_sendint64(output, DatumGetUInt32(value));
        else
            pq_sendint64(output, DatumGetInt64(value));
    }
    else
    {
        struct varlena *v = PG_DETOAST_DATUM_PACKED(value);
        int len = VARSIZE_ANY_EXHDR(v);

        pq_sendint32(output, len);
        pq_sendbytes(output, VARDATA_ANY(v), len);
    }
}

static HeapTuple
read_tuple(StringInfo input, Relation rel, TupleTableSlot **slot)
{
    TupleDesc desc = RelationGetDescr(rel);
    Datum *values = palloc0_array(Datum, desc->natts);
    bool *nulls = palloc_array(bool, desc->natts);
    HeapTuple tuple;

    for (int i = 0; i < desc->natts; i++)
    {
        Form_pg_attribute attr = TupleDescAttr(desc, i);

        values[i] = read_datum(input, attr->attbyval, &nulls[i]);
    }

    tuple = heap_form_tuple(desc, values, nulls);
    tuple->t_tableOid = RelationGetRelid(rel);
    *slot = MakeSingleTupleTableSlot(desc, &TTSOpsHeapTuple);
    ExecStoreHeapTuple(tuple, *slot, false);
    (*slot)->tts_tableOid = tuple->t_tableOid;
    return tuple;
}

void
send_tuple(StringInfo output, TupleDesc desc, HeapTuple tuple)
{
    Datum *values = palloc_array(Datum, desc->natts);
    bool *nulls = palloc_array(bool, desc->natts);

    if (HeapTupleHeaderGetNatts(tuple->t_data) != desc->natts)
        ereport(ERROR, (errcode(ERRCODE_E_R_I_E_TRIGGER_PROTOCOL_VIOLATED),
                        errmsg("trigger returned a tuple of the wrong width")));
    heap_deform_tuple(tuple, desc, values, nulls);
    for (int i = 0; i < desc->natts; i++)
    {
        Form_pg_attribute attr = TupleDescAttr(desc, i);

        send_datum(output, attr->atttypid, attr->attbyval, values[i], nulls[i]);
    }
}

static TriggerEvent
read_event(StringInfo input, Trigger *trigger)
{
    TriggerEvent event = 0;
    int action = pq_getmsgbyte(input);

    if (TRIGGER_FOR_ROW(trigger->tgtype))
        event |= TRIGGER_EVENT_ROW;
    if (TRIGGER_FOR_BEFORE(trigger->tgtype))
        event |= TRIGGER_EVENT_BEFORE;
    if (TRIGGER_FOR_INSTEAD(trigger->tgtype))
        event |= TRIGGER_EVENT_INSTEAD;
    switch (action)
    {
        case TRIGGER_TYPE_INSERT:   return event | TRIGGER_EVENT_INSERT;
        case TRIGGER_TYPE_DELETE:   return event | TRIGGER_EVENT_DELETE;
        case TRIGGER_TYPE_UPDATE:   return event | TRIGGER_EVENT_UPDATE;
        case TRIGGER_TYPE_TRUNCATE: return event | TRIGGER_EVENT_TRUNCATE;
        default:
            elog(ERROR, "invalid trigger event");
    }
    pg_unreachable();
}

void
read_trigger_data(StringInfo input, TriggerData *data)
{
    Trigger *trigger = palloc0_object(Trigger);
    Relation rel = palloc0_object(RelationData);
    Form_pg_class meta = palloc0_object(FormData_pg_class);
    Bitmapset *updated = NULL;
    int natts;

    data->type = T_TriggerData;
    data->tg_trigger = trigger;
    data->tg_relation = rel;
    trigger->tgoid = pq_getmsgint(input, 4);
    trigger->tgfoid = pq_getmsgint(input, 4);
    trigger->tgname = pstrdup(pq_getmsgrawstring(input));
    trigger->tgtype = pq_getmsgbyte(input);
    trigger->tgenabled = pq_getmsgbyte(input);
    trigger->tgisclone = pq_getmsgbyte(input);
    trigger->tgconstraint = pq_getmsgint(input, 4);
    trigger->tgdeferrable = pq_getmsgbyte(input);
    trigger->tginitdeferred = pq_getmsgbyte(input);
    data->tg_event = read_event(input, trigger);
    trigger->tgnargs = pq_getmsgint(input, 2);
    if (trigger->tgnargs < 0)
        elog(ERROR, "invalid trigger argument count");
    trigger->tgargs = palloc_array(char *, trigger->tgnargs);
    for (int i = 0; i < trigger->tgnargs; i++)
        trigger->tgargs[i] = pstrdup(pq_getmsgrawstring(input));

    rel->rd_id = meta->oid = pq_getmsgint(input, 4);
    rel->rd_rel = meta;
    namestrcpy(&meta->relname, pq_getmsgrawstring(input));
    meta->relkind = pq_getmsgbyte(input);
    natts = pq_getmsgint(input, 2);
    if (natts > MaxTupleAttributeNumber)
        elog(ERROR, "invalid column count");
    meta->relnatts = natts;
    meta->relhastriggers = true;
    rel->rd_att = CreateTemplateTupleDesc(natts);
    for (int i = 0; i < natts; i++)
    {
        read_attribute(input, rel->rd_att, i, rel->rd_id);
        if (pq_getmsgbyte(input))
            updated = bms_add_member(updated, i + 1 - FirstLowInvalidHeapAttributeNumber);
    }
    TupleDescFinalize(rel->rd_att);
    data->tg_updatedcols = updated;
    trigger->tgnattr = pq_getmsgint(input, 2);
    if (trigger->tgnattr < 0 || trigger->tgnattr > natts)
        elog(ERROR, "invalid trigger column count");
    trigger->tgattr = palloc_array(int16, trigger->tgnattr);
    for (int i = 0; i < trigger->tgnattr; i++)
        trigger->tgattr[i] = pq_getmsgint(input, 2);

    /* INSERT supplies NEW through tg_trigtuple. Only UPDATE has both. */
    if (TRIGGER_FIRED_FOR_ROW(data->tg_event))
    {
        data->tg_trigtuple = read_tuple(input, rel, &data->tg_trigslot);
        if (TRIGGER_FIRED_BY_UPDATE(data->tg_event))
            data->tg_newtuple = read_tuple(input, rel, &data->tg_newslot);
    }
}
