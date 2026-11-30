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

#ifndef OCEANBASE_RPC_OBMYSQL_OB_MYSQL_GLOBAL_
#define OCEANBASE_RPC_OBMYSQL_OB_MYSQL_GLOBAL_

#include <float.h>
#include "lib/charset/ob_mysql_global.h"

#define SIZEOF_CHARP 8
#define NOT_FIXED_DEC 31

/*
  The longest string ob_fcvt can return is 311 + "precision" bytes.
  Here we assume that we never cal ob_fcvt() with precision >= NOT_FIXED_DEC
  (+ 1 byte for the terminating '\0').
*/
#define FLOATING_POINT_BUFFER (311 + NOT_FIXED_DEC)

#define DOUBLE_TO_STRING_CONVERSION_BUFFER_SIZE FLOATING_POINT_BUFFER
/* The fabs(float) < 10^39 */
#define FLOAT_TO_STRING_CONVERSION_BUFFER_SIZE (39 + NOT_FIXED_DEC)

#define MAX_TINYINT_WIDTH       3       /* Max width for a TINY w.o. sign */
#define MAX_SMALLINT_WIDTH      5       /* Max width for a SHORT w.o. sign */
#define MAX_MEDIUMINT_WIDTH     8       /* Max width for a INT24 w.o. sign */
#define MAX_INT_WIDTH           10      /* Max width for a LONG w.o. sign */
#define MAX_BIGINT_WIDTH        20      /* Max width for a LONGLONG */
#define MAX_CHAR_WIDTH    255 /* Max length for a CHAR colum */

#define OB_MAX_BLOB_WIDTH    16777216  /* Default width for ob blob */

#define MAX_DECPT_FOR_F_FORMAT DBL_DIG
#define MAX_DATETIME_WIDTH  19  /* YYYY-MM-DD HH:MM:SS */

/* -[digits].E+## */
#define MAX_FLOAT_STR_LENGTH (FLT_DIG + 6)
/* -[digits].E+### */
#define MAX_DOUBLE_STR_LENGTH (DBL_DIG + 7)

#define DEFAULT_FLOAT_PRECISION -1

#define DEFAULT_FLOAT_SCALE -1

#define DEFAULT_DOUBLE_PRECISION -1

#define DEFAULT_DOUBLE_SCALE -1

namespace oceanbase
{
namespace obmysql
{

// from mysql_com.h, for the flags in Field.
#define NOT_NULL_FLAG 1   /* Field can't be NULL */
#define PRI_KEY_FLAG  2   /* Field is part of a primary key */
#define UNIQUE_KEY_FLAG 4   /* Field is part of a unique key */
#define MULTIPLE_KEY_FLAG 8   /* Field is part of a key */
#define BLOB_FLAG 16    /* Field is a blob */
#define UNSIGNED_FLAG 32    /* Field is unsigned */
#define ZEROFILL_FLAG 64    /* Field is zerofill */
#define BINARY_FLAG 128   /* Field is binary   */

/* The following are only sent to new clients */
#define ENUM_FLAG 256   /* field is an enum */
#define AUTO_INCREMENT_FLAG 512   /* field is a autoincrement field */
#define TIMESTAMP_FLAG  1024    /* Field is a timestamp */
#define SET_FLAG  2048    /* field is a set */
#define NO_DEFAULT_VALUE_FLAG 4096  /* Field doesn't have default value */
#define ON_UPDATE_NOW_FLAG 8192         /* Field is set to NOW on UPDATE */
#define NUM_FLAG  32768   /* Field is num (for clients) */
#define PART_KEY_FLAG 16384   /* Intern; Part of some key */
#define GROUP_FLAG  32768   /* Intern: Group field */
#define UNIQUE_FLAG 65536   /* Intern: Used by sql_yacc */
#define BINCMP_FLAG 131072    /* Intern: Used by sql_yacc */
#define GET_FIXED_FIELDS_FLAG (1 << 18) /* Used to get fields in item tree */
#define FIELD_IN_PART_FUNC_FLAG (1 << 19)/* Field part of partition func */
#define NOT_NULL_WRITE_FLAG (1 << 20)
#define HAS_NOT_NULL_VALIDATE_CONSTRAINT_FLAG (1 << 21)
#define HAS_LOB_HEADER_FLAG (1 << 22)
#define DECIMAL_INT_ADJUST_FLAG (1 << 23)

enum EMySQLFieldType
{
  MYSQL_TYPE_DECIMAL,
  MYSQL_TYPE_TINY,
  MYSQL_TYPE_SHORT,
  MYSQL_TYPE_LONG,
  MYSQL_TYPE_FLOAT,
  MYSQL_TYPE_DOUBLE,
  MYSQL_TYPE_NULL,
  MYSQL_TYPE_TIMESTAMP,
  MYSQL_TYPE_LONGLONG,
  MYSQL_TYPE_INT24,
  MYSQL_TYPE_DATE,
  MYSQL_TYPE_TIME,
  MYSQL_TYPE_DATETIME,
  MYSQL_TYPE_YEAR,
  MYSQL_TYPE_NEWDATE,
  MYSQL_TYPE_VARCHAR,
  MYSQL_TYPE_BIT,
  MYSQL_TYPE_COMPLEX = 160, //0xa0
  MYSQL_TYPE_ARRAY = 161, //0xa1
  MYSQL_TYPE_STRUCT = 162, //0xa2
  MYSQL_TYPE_UNUSED_163 = 163,
  MYSQL_TYPE_OB_TIMESTAMP_WITH_TIME_ZONE = 200,
  MYSQL_TYPE_OB_TIMESTAMP_WITH_LOCAL_TIME_ZONE = 201,
  MYSQL_TYPE_OB_TIMESTAMP_NANO = 202,
  MYSQL_TYPE_OB_RAW = 203,
  MYSQL_TYPE_OB_NUMBER_FLOAT = 206,
  MYSQL_TYPE_OB_NVARCHAR2 = 207,
  MYSQL_TYPE_OB_NCHAR = 208,
  MYSQL_TYPE_OB_UROWID = 209,
  MYSQL_TYPE_ORA_BLOB = 210,
  MYSQL_TYPE_ORA_CLOB = 211,
  MYSQL_TYPE_OB_VECTOR = 216, // server extension type
  MYSQL_TYPE_OB_ARRAY = 217, // server extension type
  MYSQL_TYPE_OB_MAP = 218, // server extension type
  MYSQL_TYPE_OB_SPARSE_VECTOR = 219, // server extension type
  MYSQL_TYPE_JSON = 245,
  MYSQL_TYPE_NEWDECIMAL = 246,
  MYSQL_TYPE_ENUM = 247,
  MYSQL_TYPE_SET = 248,
  MYSQL_TYPE_TINY_BLOB = 249,
  MYSQL_TYPE_MEDIUM_BLOB = 250,
  MYSQL_TYPE_LONG_BLOB = 251,
  MYSQL_TYPE_BLOB = 252,
  MYSQL_TYPE_VAR_STRING = 253,
  MYSQL_TYPE_STRING = 254,
  MYSQL_TYPE_GEOMETRY = 255,
  MYSQL_TYPE_ORA_BINARY_FLOAT = 256,
  MYSQL_TYPE_ORA_BINARY_DOUBLE = 257,
  MYSQL_TYPE_ORA_XML = 258,
  MYSQL_TYPE_NOT_DEFINED = 65535
};

} // end of namespace obmysql
} // end of namespace oceanbase

#include "lib/utility/ob_print_utils.h"

namespace oceanbase
{
namespace common
{
const char *get_emysql_field_type_str(const obmysql::EMySQLFieldType &type);

inline const char *get_emysql_field_type_str(const obmysql::EMySQLFieldType &type)
{
  const char *str = "UNKNOWN_TYPE";
  switch (type) {
    case obmysql::MYSQL_TYPE_DECIMAL:
      str = "MYSQL_TYPE_DECIMAL";
      break;
    case obmysql::MYSQL_TYPE_TINY:
      str = "MYSQL_TYPE_TINY";
      break;
    case obmysql::MYSQL_TYPE_SHORT:
      str = "MYSQL_TYPE_SHORT";
      break;
    case obmysql::MYSQL_TYPE_LONG:
      str = "MYSQL_TYPE_LONG";
      break;
    case obmysql::MYSQL_TYPE_FLOAT:
      str = "MYSQL_TYPE_FLOAT";
      break;
    case obmysql::MYSQL_TYPE_DOUBLE:
      str = "MYSQL_TYPE_DOUBLE";
      break;
    case obmysql::MYSQL_TYPE_NULL:
      str = "MYSQL_TYPE_NULL";
      break;
    case obmysql::MYSQL_TYPE_TIMESTAMP:
      str = "MYSQL_TYPE_TIMESTAMP";
      break;
    case obmysql::MYSQL_TYPE_LONGLONG:
      str = "MYSQL_TYPE_LONGLONG";
      break;
    case obmysql::MYSQL_TYPE_INT24:
      str = "MYSQL_TYPE_INT24";
      break;
    case obmysql::MYSQL_TYPE_DATE:
      str = "MYSQL_TYPE_DATE";
      break;
    case obmysql::MYSQL_TYPE_TIME:
      str = "MYSQL_TYPE_TIME";
      break;
    case obmysql::MYSQL_TYPE_DATETIME:
      str = "MYSQL_TYPE_DATETIME";
      break;
    case obmysql::MYSQL_TYPE_YEAR:
      str = "MYSQL_TYPE_YEAR";
      break;
    case obmysql::MYSQL_TYPE_NEWDATE:
      str = "MYSQL_TYPE_NEWDATE";
      break;
    case obmysql::MYSQL_TYPE_VARCHAR:
      str = "MYSQL_TYPE_VARCHAR";
      break;
    case obmysql::MYSQL_TYPE_BIT:
      str = "MYSQL_TYPE_BIT";
      break;
    case obmysql::MYSQL_TYPE_OB_TIMESTAMP_WITH_TIME_ZONE:
      str = "MYSQL_TYPE_OB_TIMESTAMP_WITH_TIME_ZONE";
      break;
    case obmysql::MYSQL_TYPE_OB_TIMESTAMP_WITH_LOCAL_TIME_ZONE:
      str = "MYSQL_TYPE_OB_TIMESTAMP_WITH_LOCAL_TIME_ZONE";
      break;
    case obmysql::MYSQL_TYPE_OB_TIMESTAMP_NANO:
      str = "MYSQL_TYPE_OB_TIMESTAMP_NANO";
      break;
    case obmysql::MYSQL_TYPE_OB_RAW:
      str = "MYSQL_TYPE_OB_RAW";
      break;
    case obmysql::MYSQL_TYPE_OB_VECTOR:
      str = "MYSQL_TYPE_OB_VECTOR";
      break;
    case obmysql::MYSQL_TYPE_OB_ARRAY:
      str = "MYSQL_TYPE_OB_ARRAY";
      break;
    case obmysql::MYSQL_TYPE_OB_MAP:
      str = "MYSQL_TYPE_OB_MAP";
      break;
    case obmysql::MYSQL_TYPE_OB_SPARSE_VECTOR:
      str = "MYSQL_TYPE_OB_SPARSE_VECTOR";
      break;
    case obmysql::MYSQL_TYPE_NEWDECIMAL:
      str = "MYSQL_TYPE_NEWDECIMAL";
      break;
    case obmysql::MYSQL_TYPE_ENUM:
      str = "MYSQL_TYPE_ENUM";
      break;
    case obmysql::MYSQL_TYPE_SET:
      str = "MYSQL_TYPE_SET";
      break;
    case obmysql::MYSQL_TYPE_TINY_BLOB:
      str = "MYSQL_TYPE_TINYBLOB";
      break;
    case obmysql::MYSQL_TYPE_MEDIUM_BLOB:
      str = "MYSQL_TYPE_MEDIUMBLOB";
      break;
    case obmysql::MYSQL_TYPE_LONG_BLOB:
      str = "MYSQL_TYPE_LONGBLOB";
      break;
    case obmysql::MYSQL_TYPE_BLOB:
      str = "MYSQL_TYPE_BLOB";
      break;
    case obmysql::MYSQL_TYPE_VAR_STRING:
      str = "MYSQL_TYPE_VAR_STRING";
      break;
    case obmysql::MYSQL_TYPE_STRING:
      str = "MYSQL_TYPE_STRING";
      break;
    case obmysql::MYSQL_TYPE_GEOMETRY:
      str = "MYSQL_TYPE_GEOMETRY";
      break;
    case obmysql::MYSQL_TYPE_NOT_DEFINED:
      str = "MYSQL_TYPE_NOTDEFINED";
      break;
    case obmysql::MYSQL_TYPE_ORA_CLOB:
      str = "MYSQL_TYPE_ORA_CLOB";
      break;
    case obmysql::MYSQL_TYPE_JSON:
      str = "MYSQL_TYPE_JSON";
      break;
    default:
      break;
  }
  return str;
}

inline int databuff_print_obj(char *buf, const int64_t buf_len, int64_t &pos,
                               const obmysql::EMySQLFieldType &type)
{
  return common::databuff_printf(buf, buf_len, pos, "%s", get_emysql_field_type_str(type));
}

inline int databuff_print_key_obj(char *buf, const int64_t buf_len, int64_t &pos, const char *key,
                                  const bool with_comma, const obmysql::EMySQLFieldType &type)
{
  return databuff_printf(buf, buf_len, pos, WITH_COMMA("%s:\"%s\""), key, get_emysql_field_type_str(type));
}

} // end namespace common
} // end namespace oceanbase

#endif // OCEANBASE_RPC_OBMYSQL_OB_MYSQL_GLOBAL_
