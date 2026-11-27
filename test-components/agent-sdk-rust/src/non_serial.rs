use golem_rust::agentic::{Principal, spawn_local};
use golem_rust::golem_agentic::golem::agent::invocation_context;
use golem_rust::schema::wit::wire::InvocationOwner;
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// An agent with `serial = false`. Its methods take `&self` and share one agent value, which
/// keeps its state in a `Cell` and a `RefCell`. Background work spawned with `spawn_local`
/// updates the same value.
#[agent_definition(serial = false)]
pub trait SharedTally {
    fn new(name: String) -> Self;

    /// Creates a promise that the other methods can wait for.
    fn create_release(&self) -> PromiseId;

    /// Waits for `release` when it is given, then adds `amount` and returns the new total.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then adds `amount`.
    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String;

    /// Waits for `release` when it is given, then adds `amount`. Returns what the host
    /// attributes to this call after the wait: `<invocation id> <original caller>`, where the
    /// invocation id is `<agent uuid>.<id>`.
    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String;

    fn total(&self) -> u64;

    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;
}

struct SharedTallyImpl {
    total: Rc<Cell<u64>>,
    additions: Rc<RefCell<Vec<u64>>>,
}

impl SharedTallyImpl {
    fn add(total: &Cell<u64>, additions: &RefCell<Vec<u64>>, amount: u64) -> u64 {
        total.set(total.get() + amount);
        additions.borrow_mut().push(amount);
        total.get()
    }
}

#[agent_implementation]
impl SharedTally for SharedTallyImpl {
    fn new(_name: String) -> Self {
        Self {
            total: Rc::default(),
            additions: Rc::default(),
        }
    }

    fn create_release(&self) -> PromiseId {
        create_promise()
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount)
    }

    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String {
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            Self::add(&total, &additions, amount);
        });
        "returned".to_string()
    }

    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount);
        let invocation_id = invocation_context::invocation_id().map(|id| {
            let owner = match id.owner {
                InvocationOwner::Agent(agent_id) => {
                    golem_rust::Uuid::from(agent_id.uuid).to_string()
                }
                InvocationOwner::Tool(name) => format!("tool:{name}"),
            };
            format!("{owner}.{}", golem_rust::Uuid::from(id.id))
        });
        let caller = Principal::from(invocation_context::caller().original);
        format!(
            "{} {caller}",
            invocation_id.unwrap_or_else(|| "none".to_string())
        )
    }

    fn total(&self) -> u64 {
        self.total.get()
    }

    fn additions(&self) -> Vec<u64> {
        self.additions.borrow().clone()
    }
}
