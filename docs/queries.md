# Query cookbook: Wagon and OpenSearch side by side

Every pair on this page is a case the parity suite runs against both engines on every change, so what is written here is what is actually executed. It is generated — edit `crates/wagon-parity/src/suite.rs`, not this file.

The Wagon body goes to `POST /v1/indices/{index}/_search`. The OpenSearch body goes to `POST /{index}/_search`. Wagon also speaks the OpenSearch body on its compatibility routes; see [opensearch.md](opensearch.md).

60 cases across 23 shapes.

## Contents

- [agg_cardinality](#agg_cardinality)
- [agg_filter](#agg_filter)
- [agg_range](#agg_range)
- [agg_stats](#agg_stats)
- [agg_terms](#agg_terms)
- [agg_value_count](#agg_value_count)
- [bool](#bool)
- [collapse](#collapse)
- [const_score](#const_score)
- [exists](#exists)
- [fuzzy](#fuzzy)
- [match](#match)
- [multi_match](#multi_match)
- [pagination](#pagination)
- [phrase](#phrase)
- [phrase_prefix](#phrase_prefix)
- [prefix](#prefix)
- [range](#range)
- [regexp](#regexp)
- [`multi_match.fields`: three spellings, one meaning](#multi_matchfields-three-spellings-one-meaning)
- [Fast fields, and the error you will hit first](#fast-fields-and-the-error-you-will-hit-first)
- [`stored` and `indexed`, and what each one costs you](#stored-and-indexed-and-what-each-one-costs-you)
- [sort](#sort)
- [term](#term)
- [terms](#terms)
- [wildcard](#wildcard)

## agg_cardinality

How many distinct values, approximately.

### `agg_cardinality`

> Wagon's cardinality is exact by construction. OpenSearch's is a HyperLogLog++ estimate that happens to be exact below its precision threshold (40 000 by default). Agreement here is not evidence that it agrees at high cardinality.

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "distinct_authors": {
      "field": "author_id",
      "type": "cardinality"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "distinct_authors": {
      "cardinality": {
        "field": "author_id"
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

## agg_filter

Aggregations restricted to a subset, in one pass.

### `agg_filter_nested`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "english": {
      "aggs": {
        "by_tag": {
          "field": "tags",
          "size": 5,
          "type": "terms"
        }
      },
      "query": {
        "field": "language",
        "type": "term",
        "value": "en"
      },
      "type": "filter"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "english": {
      "aggs": {
        "by_tag": {
          "terms": {
            "field": "tags",
            "size": 5
          }
        }
      },
      "filter": {
        "term": {
          "language": "en"
        }
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

## agg_range

Counts per bucket you define.

### `agg_range`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "buckets": {
      "field": "word_count",
      "ranges": [
        {
          "to": 20.0
        },
        {
          "from": 20.0,
          "to": 35.0
        },
        {
          "from": 35.0
        }
      ],
      "type": "range"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "buckets": {
      "range": {
        "field": "word_count",
        "ranges": [
          {
            "to": 20.0
          },
          {
            "from": 20.0,
            "to": 35.0
          },
          {
            "from": 35.0
          }
        ]
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

## agg_stats

min, max, sum, count, average over a numeric field.

### `agg_stats`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "rating_stats": {
      "field": "rating",
      "type": "stats"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "rating_stats": {
      "stats": {
        "field": "rating"
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

### `agg_stats_date`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "created_stats": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "created_stats": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

## agg_terms

Counts per distinct value. The faceting shape.

### `agg_terms_keyword`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "by_language": {
      "field": "language",
      "size": 10,
      "type": "terms"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "by_language": {
      "terms": {
        "field": "language",
        "size": 10
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

### `agg_terms_multivalued`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "by_tag": {
      "field": "tags",
      "size": 20,
      "type": "terms"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "by_tag": {
      "terms": {
        "field": "tags",
        "size": 20
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

### `agg_with_query`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "by_category": {
      "field": "category",
      "size": 10,
      "type": "terms"
    }
  },
  "query": {
    "field": "language",
    "type": "term",
    "value": "en"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "by_category": {
      "terms": {
        "field": "category",
        "size": 10
      }
    }
  },
  "query": {
    "term": {
      "language": "en"
    }
  },
  "size": 0
}
```

## agg_value_count

How many values, exactly.

### `agg_value_count_sparse`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "region_values": {
      "field": "region",
      "type": "value_count"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "region_values": {
      "value_count": {
        "field": "region"
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

### `agg_value_count_multivalued`

The aggregation result must match exactly.

**Wagon**

```json
{
  "aggs": {
    "tag_values": {
      "field": "tags",
      "type": "value_count"
    }
  },
  "query": {
    "type": "match_all"
  },
  "size": 0
}
```

**OpenSearch**

```json
{
  "aggs": {
    "tag_values": {
      "value_count": {
        "field": "tags"
      }
    }
  },
  "query": {
    "match_all": {}
  },
  "size": 0
}
```

## bool

Several conditions combined. The workhorse.

### `bool_filter_must_not`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "filter": [
          {
            "field": "created_at",
            "gte": 1719690483810,
            "type": "range"
          }
        ],
        "must": [
          {
            "field": "published",
            "type": "term",
            "value": true
          }
        ],
        "must_not": [
          {
            "field": "language",
            "type": "term",
            "value": "en"
          }
        ],
        "type": "bool"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "bool": {
            "filter": [
              {
                "range": {
                  "created_at": {
                    "gte": 1719690483810
                  }
                }
              }
            ],
            "must": [
              {
                "term": {
                  "published": true
                }
              }
            ],
            "must_not": [
              {
                "term": {
                  "language": "en"
                }
              }
            ]
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `bool_should_msm_1`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "minimum_should_match": 1,
    "should": [
      {
        "field": "body",
        "text": "search",
        "type": "match"
      },
      {
        "field": "body",
        "text": "order",
        "type": "match"
      },
      {
        "field": "body",
        "text": "ఫలితం",
        "type": "match"
      }
    ],
    "type": "bool"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "bool": {
      "minimum_should_match": 1,
      "should": [
        {
          "match": {
            "body": "search"
          }
        },
        {
          "match": {
            "body": "order"
          }
        },
        {
          "match": {
            "body": "ఫలితం"
          }
        }
      ]
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `bool_should_msm_2`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "minimum_should_match": 2,
    "should": [
      {
        "field": "body",
        "text": "search",
        "type": "match"
      },
      {
        "field": "body",
        "text": "order",
        "type": "match"
      },
      {
        "field": "body",
        "text": "ఫలితం",
        "type": "match"
      }
    ],
    "type": "bool"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "bool": {
      "minimum_should_match": 2,
      "should": [
        {
          "match": {
            "body": "search"
          }
        },
        {
          "match": {
            "body": "order"
          }
        },
        {
          "match": {
            "body": "ఫలితం"
          }
        }
      ]
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `bool_must_with_filter`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "filter": [
      {
        "field": "created_at",
        "gte": 1719690483810,
        "type": "range"
      }
    ],
    "must": [
      {
        "field": "body",
        "text": "search",
        "type": "match"
      }
    ],
    "must_not": [
      {
        "field": "language",
        "type": "term",
        "value": "hi"
      }
    ],
    "type": "bool"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "bool": {
      "filter": [
        {
          "range": {
            "created_at": {
              "gte": 1719690483810
            }
          }
        }
      ],
      "must": [
        {
          "match": {
            "body": "search"
          }
        }
      ],
      "must_not": [
        {
          "term": {
            "language": "hi"
          }
        }
      ]
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## collapse

One row per group, with the best of each.

### `collapse_author`

> `total` means different things: OpenSearch reports matching documents, before collapsing. The comparison is on the sequence of group keys, because which document represents a group is settled by the sort's tie-break and the two engines break ties differently.

Compared on the sequence of group keys, not on which document each engine picked to represent a group.

**Wagon**

```json
{
  "collapse": {
    "field": "author_id"
  },
  "query": {
    "field": "body",
    "text": "search",
    "type": "match"
  },
  "size": 20,
  "source": [
    "id",
    "author_id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id",
    "author_id"
  ],
  "collapse": {
    "field": "author_id"
  },
  "query": {
    "match": {
      "body": "search"
    }
  },
  "size": 20,
  "track_total_hits": true
}
```

### `collapse_inner_hits`

> Inner hits themselves are not compared: Wagon returns them inline on the hit, OpenSearch returns them under a named `inner_hits` block with its own total. Only the group sequence is compared.

Compared on the sequence of group keys, not on which document each engine picked to represent a group.

**Wagon**

```json
{
  "collapse": {
    "field": "author_id",
    "inner_hits": 3
  },
  "query": {
    "field": "body",
    "text": "search",
    "type": "match"
  },
  "size": 20,
  "source": [
    "id",
    "author_id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id",
    "author_id"
  ],
  "collapse": {
    "field": "author_id",
    "inner_hits": {
      "name": "group",
      "size": 3
    }
  },
  "query": {
    "match": {
      "body": "search"
    }
  },
  "size": 20,
  "track_total_hits": true
}
```

## const_score

### `const_score`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "boost": 1.0,
    "query": {
      "field": "body",
      "text": "search",
      "type": "match"
    },
    "type": "const_score"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "constant_score": {
      "boost": 1.0,
      "filter": {
        "match": {
          "body": "search"
        }
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## exists

The field has a value at all.

### `exists_sparse_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "region",
        "type": "exists"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "exists": {
            "field": "region"
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `exists_sparse_date`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "updated_at",
        "type": "exists"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "exists": {
            "field": "updated_at"
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `exists_dense_field`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "title",
        "type": "exists"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "exists": {
            "field": "title"
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## fuzzy

Tolerates a typo. Expensive; reach for it last.

### `fuzzy_term_en`

> Edit distance is pinned to 1 on both sides. The `AUTO` tiers differ between the engines (Wagon: 0 below 5 characters, 1 below 10, 2 at or above; OpenSearch: 0 below 3, 1 below 6, 2 at or above), so comparing AUTO against AUTO would compare two different queries — see the `fuzzy_auto_tiers` case.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": 1,
    "transpositions": true,
    "type": "fuzzy",
    "value": "seach"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "fuzzy": {
      "body": {
        "fuzziness": 1,
        "transpositions": true,
        "value": "seach"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `fuzzy_auto_tiers_en`

> DELIBERATE MISMATCH, kept so the divergence is measured rather than assumed: each engine's own AUTO tiering, which is not the same tiering. A migration that relies on AUTO fuzziness will change behaviour.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": {
      "high": 10,
      "low": 5
    },
    "type": "fuzzy",
    "value": "seach"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "fuzzy": {
      "body": {
        "fuzziness": "AUTO",
        "value": "seach"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `fuzzy_term_te`

> Edit distance is pinned to 1 on both sides. The `AUTO` tiers differ between the engines (Wagon: 0 below 5 characters, 1 below 10, 2 at or above; OpenSearch: 0 below 3, 1 below 6, 2 at or above), so comparing AUTO against AUTO would compare two different queries — see the `fuzzy_auto_tiers` case.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": 1,
    "transpositions": true,
    "type": "fuzzy",
    "value": "యంతరం"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "fuzzy": {
      "body": {
        "fuzziness": 1,
        "transpositions": true,
        "value": "యంతరం"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `fuzzy_auto_tiers_te`

> DELIBERATE MISMATCH, kept so the divergence is measured rather than assumed: each engine's own AUTO tiering, which is not the same tiering. A migration that relies on AUTO fuzziness will change behaviour.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": {
      "high": 10,
      "low": 5
    },
    "type": "fuzzy",
    "value": "యంతరం"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "fuzzy": {
      "body": {
        "fuzziness": "AUTO",
        "value": "యంతరం"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## match

Analysed text search over one field.

### `match_en`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "search",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "search"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_hi`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "खोज",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "खोज"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_kn`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "ಹುಡುಕಾಟ",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "ಹುಡುಕಾಟ"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_ml`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "തിരയൽ",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "തിരയൽ"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_ta`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "தேடல்",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "தேடல்"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_te`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "శోధన",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "query": "శోధన"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_operator_or`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "operator": "or",
    "text": "search order",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "operator": "or",
        "query": "search order"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_operator_and`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "operator": "and",
    "text": "search order",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "operator": "and",
        "query": "search order"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_fuzzy_en`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": 1,
    "text": "seach",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "fuzziness": 1,
        "query": "seach"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `match_fuzzy_te`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "fuzziness": 1,
    "text": "యంతరం",
    "type": "match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match": {
      "body": {
        "fuzziness": 1,
        "query": "యంతరం"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## multi_match

The same text across several fields, with per-field weights.

### `multi_match_boosted`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "fields": [
      {
        "boost": 2.0,
        "field": "title"
      },
      {
        "boost": 1.0,
        "field": "body"
      }
    ],
    "text": "search order",
    "type": "multi_match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "multi_match": {
      "fields": [
        "title^2",
        "body"
      ],
      "query": "search order"
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `multi_match_tie_breaker`

> Wagon always uses dis-max when `tie_breaker` is set; OpenSearch's default multi_match type is `best_fields`, which is dis-max, so these line up — but OpenSearch's other multi_match types have no Wagon counterpart.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "fields": [
      {
        "boost": 2.0,
        "field": "title"
      },
      {
        "boost": 1.0,
        "field": "body"
      }
    ],
    "text": "search order",
    "tie_breaker": 0.3,
    "type": "multi_match"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "multi_match": {
      "fields": [
        "title^2",
        "body"
      ],
      "query": "search order",
      "tie_breaker": 0.3,
      "type": "best_fields"
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## pagination

Pages. Deep pages cost more on both engines; a cursor does not.

### `pagination_page_3`

Both engines must return the same documents in the same order.

**Wagon**

```json
{
  "from": 20,
  "query": {
    "type": "match_all"
  },
  "size": 10,
  "sort": [
    {
      "desc": true,
      "field": "created_at"
    },
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "from": 20,
  "query": {
    "match_all": {}
  },
  "size": 10,
  "sort": [
    {
      "created_at": "desc"
    },
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `pagination_deep_1000`

Both engines must return the same documents in the same order.

**Wagon**

```json
{
  "from": 1000,
  "query": {
    "type": "match_all"
  },
  "size": 10,
  "sort": [
    {
      "desc": true,
      "field": "created_at"
    },
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "from": 1000,
  "query": {
    "match_all": {}
  },
  "size": 10,
  "sort": [
    {
      "created_at": "desc"
    },
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## phrase

Words adjacent and in order.

### `phrase_en`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "search index",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "search index"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `phrase_slop_en`

> KNOWN DIVERGENCE in ranking, not in matching. For a phrase of two DIFFERENT tokens the two engines match exactly the same documents at every slop — the totals in the table above agree — but they order them differently, because Wagon prices a sloppy match more cheaply than Lucene does. Reduced to a six-document index holding `alpha beta`, `alpha x beta`, `alpha x y beta`, `alpha x y z beta` and `beta alpha`, and querying `"alpha beta"` at slop 3, the scores are: exact 0.1797 on both; gap of one 0.1574 (Wagon) against 0.1038 (OpenSearch); gap of two 0.1400 against 0.0654; gap of three 0.1261 against 0.0444. Two things follow. Wagon's penalty for distance is far gentler than Lucene's `1/(1 + distance)`, so a loose match stays near an exact one. And Wagon scores the TRANSPOSED `beta alpha` at 0.1797 — identical to the exact phrase, and above every gapped match — where OpenSearch charges the transposition and scores it 0.0947, below the gap of one. A user who sorts by relevance will see a different page 1 for any sloppy phrase. Measured, not gated.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "slop": 2,
    "text": "search index",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "search index",
        "slop": 2
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `phrase_te`

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "text": "సూచిక శోధన",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "సూచిక శోధన"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `phrase_slop_te`

> KNOWN DIVERGENCE in ranking, not in matching. For a phrase of two DIFFERENT tokens the two engines match exactly the same documents at every slop — the totals in the table above agree — but they order them differently, because Wagon prices a sloppy match more cheaply than Lucene does. Reduced to a six-document index holding `alpha beta`, `alpha x beta`, `alpha x y beta`, `alpha x y z beta` and `beta alpha`, and querying `"alpha beta"` at slop 3, the scores are: exact 0.1797 on both; gap of one 0.1574 (Wagon) against 0.1038 (OpenSearch); gap of two 0.1400 against 0.0654; gap of three 0.1261 against 0.0444. Two things follow. Wagon's penalty for distance is far gentler than Lucene's `1/(1 + distance)`, so a loose match stays near an exact one. And Wagon scores the TRANSPOSED `beta alpha` at 0.1797 — identical to the exact phrase, and above every gapped match — where OpenSearch charges the transposition and scores it 0.0947, below the gap of one. A user who sorts by relevance will see a different page 1 for any sloppy phrase. Measured, not gated.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "slop": 2,
    "text": "సూచిక శోధన",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "సూచిక శోధన",
        "slop": 2
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `phrase_slop_repeated_term_en`

> KNOWN DIVERGENCE, and a Wagon bug rather than a design choice. For a phrase whose terms are the same token repeated, Wagon matches any document holding two occurrences at any distance once `slop` is non-zero, ignoring the slop value; OpenSearch honours it. Reduced to a five-document index: querying `"aa aa"` at slop 1, OpenSearch matches `aa aa` and `aa x aa` and not `aa x y aa`, while Wagon matches all three and `aa x y z aa` besides. A phrase of two different tokens behaves identically on both engines at every slop tested.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "slop": 2,
    "text": "search search",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "search search",
        "slop": 2
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

### `phrase_slop_repeated_term_te`

> KNOWN DIVERGENCE, and a Wagon bug rather than a design choice. For a phrase whose terms are the same token repeated, Wagon matches any document holding two occurrences at any distance once `slop` is non-zero, ignoring the slop value; OpenSearch honours it. Reduced to a five-document index: querying `"aa aa"` at slop 1, OpenSearch matches `aa aa` and `aa x aa` and not `aa x y aa`, while Wagon matches all three and `aa x y z aa` besides. A phrase of two different tokens behaves identically on both engines at every slop tested.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "body",
    "slop": 2,
    "text": "శోధన శోధన",
    "type": "phrase"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase": {
      "body": {
        "query": "శోధన శోధన",
        "slop": 2
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## phrase_prefix

### `phrase_prefix_title`

> Wagon's `search_as_you_type` field indexes shingles and an edge-ngram subfield and the query uses them; OpenSearch runs `match_phrase_prefix` over the plain analysed field. Both are search-as-you-type; the term expansion differs, and OpenSearch caps it at `max_expansions` (50 by default) while Wagon does not.

Scored. Rank agreement is reported; absolute scores differ by design and are not compared -- Wagon computes IDF over its one copy of the corpus, OpenSearch per shard.

**Wagon**

```json
{
  "query": {
    "field": "title",
    "text": "searc",
    "type": "phrase_prefix"
  },
  "size": 50,
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_phrase_prefix": {
      "title": {
        "query": "searc"
      }
    }
  },
  "size": 50,
  "track_total_hits": true
}
```

## prefix

Type-ahead, and anything else that completes a partial token.

### `prefix_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "author_id",
        "type": "prefix",
        "value": "a0"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "prefix": {
            "author_id": {
              "value": "a0"
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `prefix_keyword_case_insensitive`

> Wagon indexes a folded subfield for a `lowercase` keyword and matches the pattern against it; OpenSearch folds the pattern at query time against the verbatim keyword. Same intent, different mechanism.

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "case_insensitive": true,
        "field": "tags",
        "type": "prefix",
        "value": "RANK"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "prefix": {
            "tags": {
              "case_insensitive": true,
              "value": "RANK"
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## range

Numeric or date windows.

### `range_date`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "created_at",
        "gte": 1719690483810,
        "lt": 1750672502641,
        "type": "range"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "range": {
            "created_at": {
              "gte": 1719690483810,
              "lt": 1750672502641
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `range_numeric`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "word_count",
        "gte": 20,
        "lte": 30,
        "type": "range"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "range": {
            "word_count": {
              "gte": 20,
              "lte": 30
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `range_float_open`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "rating",
        "gt": 4.0,
        "type": "range"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "range": {
            "rating": {
              "gt": 4.0
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## regexp

### `regexp_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "author_id",
        "pattern": "a0[0-4][0-9]",
        "type": "regexp"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "regexp": {
            "author_id": {
              "value": "a0[0-4][0-9]"
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

<!-- handwritten -->
## `multi_match.fields`: three spellings, one meaning

The cookbook above writes every field as an object, because that is what the
suite generates. Two shorter spellings parse to exactly the same thing, and
they mix freely in one array:

```json
{"type": "multi_match", "text": "search order",
 "fields": ["title^2", "body", {"field": "tags", "boost": 0.5}]}
```

A bare string is the field at boost 1.0, and `name^n` is the field at boost
`n` — Elasticsearch's spelling, which is what a migrated request is already
written in. Until 1.7.0 only the object form parsed, so the first body anyone
pasted came back `invalid type: string "title", expected struct FieldBoost`,
which reads like a broken server rather than like two engines spelling one
thing differently.

Two edges, both deliberate:

- **The split is at the last `^`, and what follows it must be a number.**
  `"title^tow"` is an error naming the field, not a silent boost of 1.0. The
  typo is invisible in the response — the search works, the weight is gone —
  and that is the bug shape this project refuses everywhere else. The
  compatibility routes refuse it too, where until 1.7.0 they took boost 1.0
  and said nothing.
- **A field name containing a `^` can only be written as an object.**
  `{"field": "a^2"}` is that field; the string `"a^2"` is field `a` at boost
  2. For the same reason a response, a persisted named query or any other
  serialised form always writes the object form: it is the only one of the
  three that round-trips every possible field name.

## Fast fields, and the error you will hit first

A field is only readable *by value* if it was declared `"fast": true`. Text
matching does not need this; **sorting, aggregating and expression ranking
all do**, because each has to read the field's value for a candidate rather
than ask whether a term matched.

It defaults to `false`. The first time it bites looks like this:

```console
$ curl -XPUT localhost:8080/v1/indices/feed -d '{"fields":[
    {"name":"id","type":"keyword"},
    {"name":"title","type":"text"},
    {"name":"likes","type":"i64"}]}'

$ curl localhost:8080/feed/_search -d '{"sort":[{"likes":{"order":"desc"}}]}'
{"error":{"reason":"schema error: field \"likes\" must be declared with
  \"fast\": true to be used for sorting, aggregation or expression ranking",
  ...},"status":400}
```

The fix is in the schema, and an index cannot be altered into it — the
schema describes documents already written, so adding `fast` means creating
the index again. Declare it up front on anything you will sort, bucket or
score by:

```json
{"fields": [
  {"name": "id",    "type": "keyword"},
  {"name": "title", "type": "text"},
  {"name": "topic", "type": "keyword", "fast": true},
  {"name": "likes", "type": "i64",     "fast": true}
]}
```

Why it is not the default: a fast field is a second, columnar copy of the
value. Elasticsearch turns `doc_values` on for every numeric and keyword and
most indices never read them, which is disk and merge time spent on nothing.
Wagon makes you say so. The cost of that choice is this error, which is why
it names the field, the flag and the three things it unlocks.

## `stored` and `indexed`, and what each one costs you

Two more schema flags, both defaulting to `true`, and each worth turning off
for a different reason.

`"stored": false` keeps a field searchable and keeps it out of every
response. That is the shape for a column that exists to be matched on and
never to be shown: a normalised address you query by and return the display
version of, a blob of imported text, anything you would strip from the
response in your application layer anyway.

`"indexed": false` is the reverse — no inverted index, so no matching — and
is worth having beside `"fast": true` for a value you only ever sort,
aggregate or rank by. A timestamp you bucket but never filter on by term
does not need posting lists.

```json
{"fields": [
  {"name": "id",      "type": "keyword"},
  {"name": "display", "type": "text"},
  {"name": "norm",    "type": "text", "stored": false},
  {"name": "rank",    "type": "i64",  "indexed": false, "fast": true}
]}
```

**`stored: false` survives `_update` as of 1.7.0.** Before it, a partial
update rebuilt the document from the fields the *index* stores, so an
unstored field was not there to be rebuilt and was dropped: the update
returned 200 and the field silently stopped matching. It was intermittent on
top of that -- a write and an update inside one commit window both saw the
writer's uncommitted-write cache, which holds whole documents, so the same
pair of requests kept the field or lost it depending on the clock.

The update reads the document store's whole body now, which is what the
store keeps one for; `stored: false` is applied where bodies become
responses, not where they are written. So an unstored field is a field that
is matched on and never shown, in an index you update in place as much as in
one you rewrite.

> Before 1.7.0 `stored: false` was accepted, recorded in the mapping, echoed
> back by `GET /v1/indices/{index}` — and ignored on every read path, so the
> field came back anyway. If you set it on an older build and relied on it,
> check what your responses actually contained.
<!-- /handwritten -->

## sort

Explicit ordering, including on a missing field.

A sort key is `{"field": "...", "desc": true}`. **It is `desc`, not
`order`.** Elasticsearch spells it `order`, and until 1.7.0 sending the
Elasticsearch spelling was accepted and ignored: the key was dropped, the
sort fell back to ascending, and nothing in the response said so. From
1.7.0 the server names the key it does not recognise and lists the ones
it does, here and everywhere else in a request body. The same went for
`const_score`'s `score` (it reads `boost`) and for every other key the
server does not read.

The checking stops at the door. The stored mapping and the write log are
read back from disk, so they still accept a key they do not know: an
index written by a newer version has to stay openable. The create-index
body is checked at the HTTP boundary instead, which catches `"analyser"`
for `"analyzer"` without making an old index unreadable.

### `sort_date_desc`

Both engines must return the same documents in the same order.

**Wagon**

```json
{
  "query": {
    "filter": [
      {
        "field": "published",
        "type": "term",
        "value": true
      }
    ],
    "type": "bool"
  },
  "size": 50,
  "sort": [
    {
      "desc": true,
      "field": "created_at"
    },
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "bool": {
      "filter": [
        {
          "term": {
            "published": true
          }
        }
      ]
    }
  },
  "size": 50,
  "sort": [
    {
      "created_at": "desc"
    },
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `sort_missing_last`

> Both are told explicitly where missing values go. The DEFAULTS differ: Wagon sorts a missing value as the smallest possible (first ascending, last descending), OpenSearch defaults to `_last` whichever way the sort runs. A migration that never set `missing` will see a different page 1.

Both engines must return the same documents in the same order.

**Wagon**

```json
{
  "query": {
    "type": "match_all"
  },
  "size": 50,
  "sort": [
    {
      "desc": false,
      "field": "updated_at",
      "missing_last": true
    },
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "query": {
    "match_all": {}
  },
  "size": 50,
  "sort": [
    {
      "updated_at": {
        "missing": "_last",
        "order": "asc"
      }
    },
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## term

Exact value on a keyword field. Filters, not questions: no analysis, no scoring to speak of.

`"case_insensitive": true` matches the field's folded form, the same one
`prefix`, `regexp` and `wildcard` use. It needs the keyword declared
`"lowercase": true`, which is what writes that folded copy; without one the
query is refused by name rather than answered case-sensitively. On a `text`
field the analyzer has already folded the terms, so the main field is the
case-insensitive view and nothing extra is needed. A non-string value has no
case, so the flag is ignored there rather than refused.

```json
{"type": "term", "field": "tag", "value": "alpha", "case_insensitive": true}
```

One exception: inside a `filter` aggregation this is refused. That path
compiles to a lookup in the fast column, which holds the value as written and
has no folded twin, and answering case-sensitively there would be exactly the
silent wrong answer the flag exists to avoid.

### `term_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "language",
        "type": "term",
        "value": "te"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "term": {
            "language": "te"
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `term_bool`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "published",
        "type": "term",
        "value": true
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "term": {
            "published": true
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `term_multivalued_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "tags",
        "type": "term",
        "value": "rust"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "term": {
            "tags": "rust"
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## terms

Any of several exact values. One request instead of a loop.

### `terms_list`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "tags",
        "type": "terms",
        "values": [
          "rust",
          "howto",
          "release"
        ]
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "terms": {
            "tags": [
              "rust",
              "howto",
              "release"
            ]
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `terms_empty`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "tags",
        "type": "terms",
        "values": []
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "terms": {
            "tags": []
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

## wildcard

### `wildcard_keyword`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "author_id",
        "pattern": "a*7",
        "type": "wildcard"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "wildcard": {
            "author_id": {
              "value": "a*7"
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

### `wildcard_single_char`

Both engines must return the same documents and the same total; order is not compared.

**Wagon**

```json
{
  "aggs": {
    "_fingerprint": {
      "field": "created_at",
      "type": "stats"
    }
  },
  "query": {
    "filter": [
      {
        "field": "author_id",
        "pattern": "a0?3",
        "type": "wildcard"
      }
    ],
    "type": "bool"
  },
  "size": 200,
  "sort": [
    {
      "desc": false,
      "field": "id"
    }
  ],
  "source": [
    "id"
  ],
  "track_total_hits": true
}
```

**OpenSearch**

```json
{
  "_source": [
    "id"
  ],
  "aggs": {
    "_fingerprint": {
      "stats": {
        "field": "created_at"
      }
    }
  },
  "query": {
    "bool": {
      "filter": [
        {
          "wildcard": {
            "author_id": {
              "value": "a0?3"
            }
          }
        }
      ]
    }
  },
  "size": 200,
  "sort": [
    {
      "id": "asc"
    }
  ],
  "track_total_hits": true
}
```

