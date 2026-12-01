# IK dictionaries

The three UTF-8 lists come from `main_dic`, `quan_dict` and `stop_dic`
in `src/storage/fts/dict/ob_ik_dic.cpp` at commit `83c323334`. The lists
preserve the original entries and order, with one word per line.

| File | Entries |
| --- | ---: |
| ik-main.txt | 275908 |
| ik-quantifiers.txt | 316 |
| ik-stop.txt | 33 |

The IK parser uses the main and quantifier lists. It retains the stop list
as a source asset for the built-in dictionary. IK parsing has no stop-list
filter. The space and basic English parsers use their own common stop list.

Copyright (c) 2025 OceanBase.

Licensed under the Apache License, Version 2.0
(https://www.apache.org/licenses/LICENSE-2.0). See the repository LICENSE.
