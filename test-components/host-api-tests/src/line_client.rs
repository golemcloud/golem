//! A `std::net` client of a line-protocol peer. It sends each request as one line and reads one
//! reply line for it. When the connection fails, the client keeps the error, connects again and
//! sends the request again, as a driver does after any network error. The executor tests crash
//! the agent between a request and its reply.

use golem_rust::{FromSchema, IntoSchema, agent_definition, agent_implementation};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;

/// The connection attempts for one request: the first connection and two reconnects.
const ATTEMPTS_PER_REQUEST: usize = 3;

#[derive(
    Debug,
    Default,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
)]
pub struct LineSession {
    /// One reply line per request, in request order.
    pub replies: Vec<String>,
    /// The errors of the failed attempts, as `std::io` reports them.
    pub errors: Vec<String>,
    /// The connections that the client opened.
    pub connections: u32,
}

#[agent_definition]
pub trait LineClient {
    fn new(name: String) -> Self;

    /// Sends each of `requests` to `host:port` and returns the replies. It fails only when one
    /// request fails on every attempt.
    fn exchange(
        &self,
        host: String,
        port: u16,
        requests: Vec<String>,
    ) -> Result<LineSession, String>;
}

struct LineClientImpl;

struct Connection {
    stream: BufReader<TcpStream>,
}

impl Connection {
    fn open(host: &str, port: u16) -> std::io::Result<Self> {
        Ok(Self {
            stream: BufReader::new(TcpStream::connect((host, port))?),
        })
    }

    fn request(&mut self, request: &str) -> std::io::Result<String> {
        self.stream
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())?;
        let mut reply = String::new();
        self.stream.read_line(&mut reply)?;
        // `read_line` also returns the bytes before an end of stream without a newline, which
        // are not a complete reply.
        reply.strip_suffix('\n').map(str::to_string).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the peer closed the connection before the reply",
            )
        })
    }
}

fn describe(error: &std::io::Error) -> String {
    format!("{:?}: {error}", error.kind())
}

#[agent_implementation]
impl LineClient for LineClientImpl {
    fn new(_name: String) -> Self {
        Self
    }

    fn exchange(
        &self,
        host: String,
        port: u16,
        requests: Vec<String>,
    ) -> Result<LineSession, String> {
        let mut session = LineSession::default();
        let mut connection: Option<Connection> = None;
        for request in requests {
            let mut attempt = 0;
            let reply = loop {
                attempt += 1;
                let result = match connection.as_mut() {
                    Some(connection) => connection.request(&request),
                    None => Connection::open(&host, port).and_then(|opened| {
                        session.connections += 1;
                        connection.insert(opened).request(&request)
                    }),
                };
                match result {
                    Ok(reply) => break reply,
                    Err(error) => {
                        session.errors.push(describe(&error));
                        connection = None;
                        if attempt == ATTEMPTS_PER_REQUEST {
                            return Err(format!(
                                "request {request} failed {attempt} times: {:?}",
                                session.errors
                            ));
                        }
                    }
                }
            };
            session.replies.push(reply);
        }
        Ok(session)
    }
}
