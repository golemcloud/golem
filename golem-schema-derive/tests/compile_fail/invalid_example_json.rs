use golem_schema_derive::IntoSchema;

#[derive(IntoSchema)]
#[schema(example = "Ada")]
struct InvalidType {
    name: String,
}

#[derive(IntoSchema)]
struct InvalidField {
    #[schema(example = "{\"name\":")]
    name: String,
}

#[derive(IntoSchema)]
enum InvalidCase {
    #[schema(example = "null true")]
    Disabled,
}

fn main() {}
