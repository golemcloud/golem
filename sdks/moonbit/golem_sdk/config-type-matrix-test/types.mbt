///|
#derive.golem_schema
enum Delivery {
  #derive.case("disabled")
  Disabled
  #derive.case("mail")
  Mail(Address)
  #derive.case("retry")
  Retry(UInt32)
} derive(Eq, Debug)

///|
#derive.golem_schema
struct Address {
  address : String
} derive(Eq, Debug)

///|
#derive.golem_schema
enum Mode {
  #derive.case("disabled")
  Disabled
  #derive.case("enabled")
  Enabled
} derive(Eq, Debug)

///|
#derive.golem_schema
struct Node {
  display_name : String
  next : Node?
} derive(Eq, Debug)
