//! Test-only builders, so the tests read as the rule they are checking rather than
//! as five lines of struct literal.

use wagon_core::schema::{CounterDef, CounterType, FieldDef, FieldType};
use wagon_core::IndexSchema;

pub fn field(name: &str, ftype: FieldType) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype,
        stored: true,
        indexed: true,
        fast: false,
        multi: false,
    }
}

pub fn keyword(name: &str) -> FieldDef {
    field(name, FieldType::Keyword { lowercase: false })
}

pub fn text(name: &str) -> FieldDef {
    field(
        name,
        FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: true,
        },
    )
}

pub fn counter(name: &str, ctype: CounterType) -> CounterDef {
    CounterDef {
        name: name.into(),
        ctype,
        default: None,
    }
}

pub fn schema(name: impl Into<String>, fields: Vec<FieldDef>) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: name.into(),
        id_field: "id".into(),
        fields,
        counters: Vec::new(),
        commit_interval_ms: 1000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}
