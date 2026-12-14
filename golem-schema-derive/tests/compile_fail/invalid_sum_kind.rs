use golem_schema_derive::{FromSchema, IntoSchema, WireSchema};

#[derive(IntoSchema)]
#[schema(kind = "enum")]
enum PayloadEnum {
    Value(i32),
}

#[derive(FromSchema)]
#[schema(kind = "enum")]
enum DecodePayloadEnum {
    Value(i32),
}

#[derive(WireSchema)]
#[schema(kind = "enum")]
enum WirePayloadEnum {
    Value(i32),
}

#[derive(IntoSchema)]
#[schema(kind = "variant")]
struct NotAnEnum;

#[derive(IntoSchema)]
#[schema(union, kind = "variant")]
enum ConflictingKind {
    #[schema(prefix = "x")]
    Value(String),
}

fn main() {}
