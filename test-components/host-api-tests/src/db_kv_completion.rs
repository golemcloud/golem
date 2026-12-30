use golem_rust::bindings::golem::rdbms::postgres::DbConnection;
use golem_rust::bindings::wasi::keyvalue::eventual::{Bucket, OutgoingValue, set};
use golem_rust::{agent_definition, agent_implementation};

async fn set_twice(bucket: String) {
    let bucket = Bucket::open_bucket(&bucket).unwrap();
    let value = OutgoingValue::new_outgoing_value();
    value.outgoing_value_write_body_sync(&[19]).unwrap();
    set(&bucket, "first".to_string(), &value).await.unwrap();
    set(&bucket, "second".to_string(), &value).await.unwrap();
}

async fn execute_twice(address: String) {
    let connection = DbConnection::open(address.clone()).await.unwrap();
    assert_eq!(
        connection
            .execute(
                "INSERT INTO completion_effects (label) VALUES ('first')".to_string(),
                vec![]
            )
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .execute(
                "INSERT INTO completion_effects (label) VALUES ('second')".to_string(),
                vec![]
            )
            .await
            .unwrap(),
        1
    );
}

async fn commit(address: String) {
    let connection = DbConnection::open(address.clone()).await.unwrap();
    let transaction = connection.begin_transaction().await.unwrap();
    assert_eq!(
        transaction
            .execute(
                "INSERT INTO completion_effects (label) VALUES ('tx-statement')".to_string(),
                vec![],
            )
            .await
            .unwrap(),
        1
    );
    transaction.commit().await.unwrap();
}

#[agent_definition(serial = true)]
pub trait DbKvCompletion {
    fn new(name: String) -> Self;
    async fn set_twice(&self, bucket: String);
    async fn execute_twice(&self, address: String);
    async fn commit(&self, address: String);
}

pub struct DbKvCompletionImpl;

#[agent_implementation]
impl DbKvCompletion for DbKvCompletionImpl {
    fn new(_name: String) -> Self {
        Self
    }
    async fn set_twice(&self, bucket: String) {
        set_twice(bucket).await;
    }
    async fn execute_twice(&self, address: String) {
        execute_twice(address).await;
    }
    async fn commit(&self, address: String) {
        commit(address).await;
    }
}

#[agent_definition(mode = "ephemeral", serial = true)]
pub trait EphemeralDbKvCompletion {
    fn new(name: String) -> Self;
    async fn set_twice(&self, bucket: String);
    async fn execute_twice(&self, address: String);
}

pub struct EphemeralDbKvCompletionImpl;

#[agent_implementation]
impl EphemeralDbKvCompletion for EphemeralDbKvCompletionImpl {
    fn new(_name: String) -> Self {
        Self
    }
    async fn set_twice(&self, bucket: String) {
        set_twice(bucket).await;
    }
    async fn execute_twice(&self, address: String) {
        execute_twice(address).await;
    }
}

/// Takes snapshots with the executor's default policy, so a transaction committed after `touch`
/// lies after a snapshot.
#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait SnapshotDbCommit {
    fn new(name: String) -> Self;
    fn touch(&mut self) -> u32;
    async fn commit(&self, address: String);
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SnapshotDbCommitImpl {
    touched: u32,
}

#[agent_implementation]
impl SnapshotDbCommit for SnapshotDbCommitImpl {
    fn new(_name: String) -> Self {
        Self { touched: 0 }
    }
    fn touch(&mut self) -> u32 {
        self.touched += 1;
        self.touched
    }
    async fn commit(&self, address: String) {
        commit(address).await;
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|error| error.to_string())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }
}
