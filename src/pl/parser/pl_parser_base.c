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

#include "pl/parser/pl_parser_base.h"

#define yyconst const
typedef void* yyscan_t;
#define YY_EXTRA_TYPE void *
typedef struct yy_buffer_state *YY_BUFFER_STATE;


extern YY_BUFFER_STATE obpl_mysql_yy_scan_bytes (yyconst char *bytes,int len ,yyscan_t yyscanner );
extern void obpl_mysql_yy_switch_to_buffer (YY_BUFFER_STATE new_buffer ,yyscan_t yyscanner );
extern void obpl_mysql_yy_delete_buffer (YY_BUFFER_STATE b ,yyscan_t yyscanner );
extern int obpl_mysql_yylex_init_extra (YY_EXTRA_TYPE user_defined,yyscan_t* scanner);
extern int obpl_mysql_yyparse(ObParseCtx *parse_ctx);

int obpl_parser_init(ObParseCtx *parse_ctx)
{
  int ret = 0;
  if (NULL_PTR(parse_ctx) || NULL_PTR(parse_ctx->mem_pool_)) {
    ret = -1;
  } else {
    ret = obpl_mysql_yylex_init_extra(parse_ctx, &(parse_ctx->scanner_ctx_.yyscan_info_));
  }
  return ret;
}

int obpl_parser_parse(ObParseCtx *parse_ctx)
{
  int ret;
  if (NULL_PTR(parse_ctx) || NULL_PTR(parse_ctx->stmt_str_) || OB_UNLIKELY(parse_ctx->stmt_len_ <= 0)) {
    ret = OB_PARSER_ERR_EMPTY_QUERY;
  } else {
    int val = setjmp(parse_ctx->jmp_buf_);
    if (val) {
      ret = parse_ctx->global_errno_;
    } else {
      ret = OB_PARSER_SUCCESS;
      YY_BUFFER_STATE bp =
          obpl_mysql_yy_scan_bytes(parse_ctx->stmt_str_, parse_ctx->stmt_len_, parse_ctx->scanner_ctx_.yyscan_info_);
      obpl_mysql_yy_switch_to_buffer(bp, parse_ctx->scanner_ctx_.yyscan_info_);
      if (0 != obpl_mysql_yyparse(parse_ctx)) {
        ret = OB_PARSER_ERR_PARSE_SQL;
      }
      obpl_mysql_yy_delete_buffer(bp, parse_ctx->scanner_ctx_.yyscan_info_);
    }
  }
  return ret;
}
