
connect (ob_sys_check_schema,$OBMYSQL_MS0,admin,$OBMYSQL_PWD,test,$OBMYSQL_PORT);
connection ob_sys_check_schema;

let $i = 11;
while($i > 0)
{
  let $cnt = query_get_value(select count(*) as cnt from oceanbase.__all_virtual_server_schema_info as a join oceanbase.__all_virtual_server_schema_info as b where a.refreshed_schema_version != b.refreshed_schema_version or a.refreshed_schema_version % 8 != 0, cnt, 1);
  dec $i;
  if ($cnt == 0)
  {
    let $i = -4;
  }
  if ($i > 0)
  {
    sleep 1;
  }
}

if ($i != -4)
{
  --die Schema synchronization did not finish
  eval select * from oceanbase.__all_virtual_server_schema_info;
}
disconnect ob_sys_check_schema;
