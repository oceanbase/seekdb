
--disable_query_log
--disable_result_log
let $__target_frozen_scn__ = query_get_value(select max(frozen_scn) as frozen_scn from oceanbase.__all_freeze_info, frozen_scn, 1);
let $__i__= 1200;
while($__i__ > 0)
{
    sleep 1;
    dec $__i__;
    let $__major_merge_finished__ = query_get_value(select count(*) as cnt from oceanbase.DBA_OB_MAJOR_COMPACTION where frozen_scn >= $__target_frozen_scn__ and last_scn >= $__target_frozen_scn__ and status = 'IDLE', cnt, 1);
    if($__major_merge_finished__ > 0)
    {
        let $__i__ = -5;
    }
}

if($__i__ != -5)
{
    --echo major freeze failed
    eval select $__target_frozen_scn__ as target_frozen_scn;
    select * from oceanbase.DBA_OB_MAJOR_COMPACTION;
    --die timeout waiting for target tenant major freeze
}
sleep 2;

--enable_query_log
--enable_result_log
