use super::*;

mod body;
mod headers;

/// How long a test waits for an HTTP invocation that needs a full request and response round
/// trip with the peer.
const HTTP_CALL_TIMEOUT: Duration = Duration::from_secs(15);
