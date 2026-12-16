use super::*;

#[derive(Debug, Default)]
pub(super) struct PeerEffects {
    pub accepts: [usize; 2],
    pub sent: [usize; 2],
    pub closed: [usize; 2],
}

pub(super) async fn listeners() -> anyhow::Result<[TcpListener; 2]> {
    Ok([
        TcpListener::bind("127.0.0.1:0").await?,
        TcpListener::bind("127.0.0.1:0").await?,
    ])
}

pub(super) async fn accept_pair(
    listeners: &[TcpListener; 2],
    effects: &mut PeerEffects,
) -> anyhow::Result<[TcpStream; 2]> {
    let mut accepted = Vec::new();
    for (index, listener) in listeners.iter().enumerate() {
        let (peer, _) = within(GATE_TIMEOUT, "TCP peer accept", listener.accept()).await??;
        effects.accepts[index] += 1;
        accepted.push(peer);
    }
    Ok(accepted.try_into().unwrap())
}

pub(super) async fn release_second(
    peers: &mut [TcpStream; 2],
    effects: &mut PeerEffects,
) -> anyhow::Result<()> {
    peers[1].write_all(b"x").await?;
    effects.sent[1] += 1;
    Ok(())
}

pub(super) async fn closed_pair(
    peers: &mut [TcpStream; 2],
    effects: &mut PeerEffects,
) -> anyhow::Result<()> {
    for (index, peer) in peers.iter_mut().enumerate() {
        let mut byte = [0];
        let read = within(
            GATE_TIMEOUT,
            "physical TCP socket closure",
            peer.read(&mut byte),
        )
        .await?;
        // The guest polls without consuming the byte. A native close with unread input may reset.
        ensure!(
            matches!(read, Ok(0))
                || matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset),
            "peer {index} was not closed: {read:?}"
        );
        effects.closed[index] += 1;
    }
    Ok(())
}

pub(super) async fn no_connections(listeners: &[TcpListener; 2]) -> anyhow::Result<()> {
    for listener in listeners {
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, listener.accept())
                .await
                .is_err(),
            "unexpected native connection"
        );
    }
    Ok(())
}

pub(super) async fn wait_for_input_poll(
    executor: &TestWorkerExecutor,
    id: &AgentId,
    key: &golem_common::model::InvocationId,
    count: usize,
) -> anyhow::Result<OplogIndex> {
    let owned = OwnedAgentId::new(executor.context.default_environment_id, id);
    let owned = &owned;
    spin_until(
        GATE_TIMEOUT,
        "committed input poll Start",
        move || async move {
            let entries = executor.committed_oplog(owned).await?;
            Ok(input_poll(&entries, key, count, None).map_err(|error| error.to_string()))
        },
    )
    .await
}
