use golem_rust::agentic::spawn_local;
use golem_rust::golem_agentic::golem::tool::host::ToolRpc;
use golem_rust::wasip3::sockets::types::{
    IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
};
use golem_rust::{IntoSchema, IntoTypedSchemaValue, agent_definition, agent_implementation};

#[derive(IntoSchema)]
struct MiddlewareInput {
    value: String,
}

#[agent_definition(serial = true)]
pub trait TrappedLeafObserver {
    fn new(name: String) -> Self;

    async fn nested_trap_while_primary_receives(&self);
}

struct TrappedLeafObserverImpl;

#[agent_implementation]
impl TrappedLeafObserver for TrappedLeafObserverImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn nested_trap_while_primary_receives(&self) {
        let port = std::env::var("PRIMARY_SILENT_TCP_PORT")
            .expect("primary silent TCP port is configured")
            .parse()
            .expect("primary silent TCP port is valid");
        let socket = TcpSocket::create(IpAddressFamily::Ipv4).expect("create primary socket");
        socket
            .connect(IpSocketAddress::Ipv4(Ipv4SocketAddress {
                address: (127, 0, 0, 1),
                port,
            }))
            .await
            .expect("connect primary silent socket");

        let input = MiddlewareInput {
            value: "fail-after-parent".to_string(),
        }
        .into_typed_schema_value()
        .expect("encode middleware input");
        spawn_local(async move {
            let _ = ToolRpc::create("middleware-probe")
                .expect("create middleware tool")
                .invoke_and_await(
                    vec!["apply".to_string()],
                    golem_rust::encode_typed_schema_value(&input)
                        .expect("encode middleware wire input"),
                    None,
                    None,
                    None,
                )
                .await;
        });

        let (mut bytes, received) = socket.receive();
        let result = bytes.read(Vec::with_capacity(1)).await;
        assert!(matches!(
            result.0,
            golem_rust::wasip3::wit_bindgen::StreamResult::Complete(1)
        ));
        assert_eq!(result.1, vec![1]);
        drop(bytes);
        received.await.expect("primary socket receive completes");
    }
}
