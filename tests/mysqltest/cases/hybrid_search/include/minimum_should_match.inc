SELECT dbms_hybrid_search.get_sql('products', @multiply_minimum_should_match) = dbms_hybrid_search.get_sql('products', @multiply_minimum_should_match_with_percentage);

# minimum_should_match is 0, and has must
set @multiply_minimum_should_match = '{
    "query": {
      "bool": {
        "must_not": [
          {"match": {"product_name": "SmartX"}},
          {"match": {"description": "Crystal"}},
          {"match": {"product_name": "Aura"}},
          {
            "bool": {
              "must" : {"match": {"product_name": "SmartX"}},
              "should": [
                {"match": {"description": "customizable"}},
                {"match": {"description": "Electronics"}},
                {"term" : {"brand" : "InnovateTech"}}
              ],
              "minimum_should_match" : 0
            }
          }
        ]
    }
  }
}';

set @multiply_minimum_should_match_with_pos_per = '{
    "query": {
      "bool": {
        "must_not": [
          {"match": {"product_name": "SmartX"}},
          {"match": {"description": "Crystal"}},
          {"match": {"product_name": "Aura"}},
          {
            "bool": {
              "must" : {"match": {"product_name": "SmartX"}},
              "should": [
                {"match": {"description": "customizable"}},
                {"match": {"description": "Electronics"}},
                {"term" : {"brand" : "InnovateTech"}}
              ],
              "minimum_should_match" : "  0%  "
            }
          }
        ]
    }
  }
}';

set @multiply_minimum_should_match_with_neg_per = '{
    "query": {
      "bool": {
        "must_not": [
          {"match": {"product_name": "SmartX"}},
          {"match": {"description": "Crystal"}},
          {"match": {"product_name": "Aura"}},
          {
            "bool": {
              "must" : {"match": {"product_name": "SmartX"}},
              "should": [
                {"match": {"description": "customizable"}},
                {"match": {"description": "Electronics"}},
                {"term" : {"brand" : "InnovateTech"}}
              ],
              "minimum_should_match" : " -10% "
            }
          }
        ]
    }
  }
}';

