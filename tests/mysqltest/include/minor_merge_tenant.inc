alter system minor freeze;
--disable_query_log
--disable_result_log

let $__i__=180;
while($__i__ > 0)
{
  sleep 1;
  dec $__i__;

  let $__memstore_cnt__ = query_get_value(select count(*) as cnt from oceanbase.__all_virtual_tablet_memstore_info where tablet_id >= 200000 and is_active='NO', cnt, 1);

  if ($__memstore_cnt__ == 0)
  {
    let $__i__ = -5;
  }
}

if ($__i__ != -5)
{
  --echo minor freeze failed
}

--enable_query_log
--enable_result_log
