use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise,
};
use std::cell::RefCell;

/// `serial = false` in this revision and serial in the previous one (`agent-updates-v1`). Its
/// snapshot holds the amounts added.
#[agent_definition(snapshotting = "enabled", serial = false)]
pub trait OverlapFlipTest {
    fn new() -> Self;
    async fn create_release(&self) -> PromiseId;
    /// Waits for `release` when it is given, then adds `amount`.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;
    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;
}

/// Serial in this revision and `serial = false` in the previous one (`agent-updates-v1`). Its
/// snapshot holds the amounts added.
#[agent_definition(snapshotting = "enabled", serial = true)]
pub trait OverlapFlipBackTest {
    fn new() -> Self;
    async fn create_release(&self) -> PromiseId;
    /// Waits for `release` when it is given, then adds `amount`.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;
    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;
}

#[derive(Default)]
struct Additions(RefCell<Vec<u64>>);

impl Additions {
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        self.0.borrow_mut().push(amount);
        self.0.borrow().iter().sum()
    }

    fn save(&self) -> Vec<u8> {
        self.0
            .borrow()
            .iter()
            .flat_map(|amount| amount.to_be_bytes())
            .collect()
    }

    fn load(bytes: &[u8]) -> Result<Self, String> {
        bytes
            .chunks(8)
            .map(|chunk| {
                chunk
                    .try_into()
                    .map(u64::from_be_bytes)
                    .map_err(|_| "invalid snapshot".to_string())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|amounts| Self(RefCell::new(amounts)))
    }
}

struct OverlapFlipTestImpl(Additions);

#[agent_implementation]
impl OverlapFlipTest for OverlapFlipTestImpl {
    fn new() -> Self {
        Self(Additions::default())
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        self.0.add_when_released(release, amount).await
    }

    fn additions(&self) -> Vec<u64> {
        self.0.0.borrow().clone()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self.0.save())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Additions::load(&bytes).map(Self)
    }
}

struct OverlapFlipBackTestImpl(Additions);

#[agent_implementation]
impl OverlapFlipBackTest for OverlapFlipBackTestImpl {
    fn new() -> Self {
        Self(Additions::default())
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        self.0.add_when_released(release, amount).await
    }

    fn additions(&self) -> Vec<u64> {
        self.0.0.borrow().clone()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self.0.save())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Additions::load(&bytes).map(Self)
    }
}
