///|
#derive(Debug, Eq)
pub(all) suberror ToolStreamError {
  Cancelled
  Abandoned
  ResourceExhausted
  Failed(String)
}

///|
pub extend ToolStreamError with Debug::{to_repr}

///|
pub extend ToolStreamError with Eq::{equal, not_equal}
