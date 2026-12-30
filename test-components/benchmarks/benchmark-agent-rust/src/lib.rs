use golem_rust::{agent_definition, agent_implementation, endpoint};

#[agent_definition(serial = true, mount = "/rust/{name}")]
trait RustBenchmarkAgent {
    fn new(name: String) -> Self;

    #[endpoint(post = "/echo/{message}")]
    fn echo(&mut self, message: String) -> String;

    #[endpoint(post = "/large-input")]
    fn large_input(&mut self, input: Vec<u8>) -> u32;

    #[endpoint(post = "/cpu-intensive")]
    fn cpu_intensive(&mut self, length: f64) -> u32; // length is f64 to have the same interface as the TS agent

    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32;
    fn sleep(&mut self, millis: u64) -> bool;
}

struct RustBenchmarkAgentImpl {
    name: String,
}

#[agent_implementation]
impl RustBenchmarkAgent for RustBenchmarkAgentImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    fn echo(&mut self, message: String) -> String {
        common_lib::echo(message)
    }

    fn large_input(&mut self, input: Vec<u8>) -> u32 {
        common_lib::large_input(input)
    }

    fn cpu_intensive(&mut self, length: f64) -> u32 {
        common_lib::cpu_intensive(length as u32)
    }

    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32 {
        common_lib::oplog_heavy(length, commit).await
    }

    fn sleep(&mut self, millis: u64) -> bool {
        let duration = std::time::Duration::from_millis(millis);
        std::thread::sleep(duration);
        true
    }
}

#[agent_definition(serial = true, ephemeral)]
trait RustEphemeralBenchmarkAgent {
    fn new(name: String) -> Self;
    fn echo(&mut self, message: String) -> String;
    fn large_input(&mut self, input: Vec<u8>) -> u32;
    fn cpu_intensive(&mut self, length: f64) -> u32;
    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32;
}

struct RustEphemeralBenchmarkAgentImpl {
    name: String,
}

#[agent_implementation]
impl RustEphemeralBenchmarkAgent for RustEphemeralBenchmarkAgentImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    fn echo(&mut self, message: String) -> String {
        common_lib::echo(message)
    }

    fn large_input(&mut self, input: Vec<u8>) -> u32 {
        common_lib::large_input(input)
    }

    fn cpu_intensive(&mut self, length: f64) -> u32 {
        common_lib::cpu_intensive(length as u32)
    }

    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32 {
        common_lib::oplog_heavy(length, commit).await
    }
}

#[agent_definition(serial = true)]
trait RustRpcBenchmarkAgent {
    fn new(name: String) -> Self;
    async fn echo(&mut self, message: String) -> String;
    async fn large_input(&mut self, input: Vec<u8>) -> u32;
    async fn cpu_intensive(&mut self, length: f64) -> u32; // length is f64 to have the same interface as the TS agent
    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32;
}

struct RustRpcBenchmarkAgentImpl {
    name: String,
}

#[agent_implementation]
impl RustRpcBenchmarkAgent for RustRpcBenchmarkAgentImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    async fn echo(&mut self, message: String) -> String {
        let mut client = RustBenchmarkAgentClient::upsert(self.name.clone()).await;
        client.echo(message).await
    }

    async fn large_input(&mut self, input: Vec<u8>) -> u32 {
        let mut client = RustBenchmarkAgentClient::upsert(self.name.clone()).await;
        client.large_input(input).await
    }

    async fn cpu_intensive(&mut self, length: f64) -> u32 {
        let mut client = RustBenchmarkAgentClient::upsert(self.name.clone()).await;
        client.cpu_intensive(length).await
    }

    async fn oplog_heavy(&mut self, length: u32, commit: bool) -> u32 {
        let mut client = RustBenchmarkAgentClient::upsert(self.name.clone()).await;
        client.oplog_heavy(length, commit).await
    }
}

/// A serial agent whose `wait` waits on a timer without blocking the instance.
#[agent_definition(serial = true)]
trait RustSerialWaitAgent {
    fn new(name: String) -> Self;
    async fn wait(&mut self, millis: u64) -> bool;
}

struct RustSerialWaitAgentImpl {
    _name: String,
}

#[agent_implementation]
impl RustSerialWaitAgent for RustSerialWaitAgentImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn wait(&mut self, millis: u64) -> bool {
        wait_millis(millis).await;
        true
    }
}

/// The same `wait` on an agent that is not serial, so calls that wait overlap.
#[agent_definition(serial = false)]
trait RustOverlapWaitAgent {
    fn new(name: String) -> Self;
    async fn wait(&self, millis: u64) -> bool;
}

struct RustOverlapWaitAgentImpl {
    _name: String,
}

#[agent_implementation]
impl RustOverlapWaitAgent for RustOverlapWaitAgentImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn wait(&self, millis: u64) -> bool {
        wait_millis(millis).await;
        true
    }
}

async fn wait_millis(millis: u64) {
    golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis.saturating_mul(1_000_000)).await;
}
