///|
#derive(Eq, Debug)
#derive.golem_schema
enum Delivery {
  #derive.case("disabled")
  Disabled
  #derive.case("mail")
  Mail(Address)
  #derive.case("retry")
  Retry(UInt32)
}

///|
#derive(Eq, Debug)
#derive.golem_schema
struct Address {
  address : String
}

///|
#derive(Eq, Debug)
#derive.golem_schema
enum Mode {
  #derive.case("disabled")
  Disabled
  #derive.case("enabled")
  Enabled
}

///|
#derive(Eq, Debug)
#derive.golem_schema
struct Node {
  displayName : String
  next : Node?
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="variant")
enum UnitVariant {
  #derive.case("disabled")
  Disabled
  #derive.case("enabled")
  Enabled
}

///|
#derive(Eq, Debug)
#derive.golem_schema
struct EmptyRecord {}

///|
#derive(Eq, Debug)
#derive.golem_schema
enum PayloadVariant {
  #derive.case("none")
  None_
  #derive.case("scalar")
  Scalar(Int32)
  #derive.case("record")
  Record(value~ : Int32)
  #derive.case("emptyRecord")
  EmptyRecord_(EmptyRecord)
  #derive.case("emptyTuple")
  EmptyTuple(Unit)
  #derive.case("tuple")
  Tuple(@schema.Tuple1[Int32])
  #derive.case("pair")
  Pair(Int32, String)
  #derive.case("other")
  Other(Int32)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum DeliveryUnion {
  #derive.case("mail")
  #derive.union_case(field_equals="kind", literal="mail")
  Mail(kind~ : String, address~ : String)
  #derive.case("queue")
  #derive.union_case(field_equals="kind", literal="queue")
  Queue(kind~ : String, queueName~ : String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum PrefixUnion {
  #derive.case("mail")
  #derive.union_case(prefix="mail:")
  Mail(String)
  #derive.case("queue")
  #derive.union_case(prefix="queue:")
  Queue(String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum SuffixUnion {
  #derive.case("queue")
  #derive.union_case(suffix=".queue")
  Queue(String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum ContainsUnion {
  #derive.case("cache")
  #derive.union_case(contains=":cache:")
  Cache(String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum RegexUnion {
  #derive.case("job")
  #derive.union_case(regex="^job-[0-9]+$")
  Job(String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum OverlapUnion {
  #derive.case("mail")
  #derive.union_case(regex="^mail:.*$")
  Mail(String)
  #derive.case("queue")
  #derive.union_case(suffix=".queue")
  Queue(String)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum PresenceUnion {
  #derive.case("configured")
  #derive.union_case(field_equals="timeout")
  Configured(timeout~ : UInt32?)
  #derive.case("inherited")
  #derive.union_case(field_absent="timeout")
  Inherited(EmptyRecord)
}

///|
#derive(Eq, Debug)
#derive.golem_schema(kind="union")
enum NestedUnion {
  #derive.case("mail")
  #derive.union_case(field_equals="kind", literal="mail")
  Mail(kind~ : String, delivery~ : Delivery)
}

///|
#derive(Eq, Debug)
#derive.golem_schema
struct Settings {
  displayName : String
  delivery : Delivery
  fallback : DeliveryUnion?
}
