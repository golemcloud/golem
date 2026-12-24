use golem_rust::agentic::{AgentStream, Config, Secret};
use golem_rust::bindings::golem::agent::durable_streams as wire;
use golem_rust::durable_streams::{
    Checkpoint, DurableStreamWriter, ErrorKind, ExternalDurableStream, ReadOptions, RetryOptions,
    Transport, WriteOptions,
};
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::{
    ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, PromiseId, WireSchema,
    agent_definition, agent_implementation, tool_definition, tool_implementation,
};
use serde_json::value::RawValue;
use std::sync::Arc;

#[agent_definition(serial = true)]
pub trait ExternalDurableStreams {
    fn new(id: String) -> Self;
    async fn consume_json(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
    ) -> Result<Vec<String>, String>;
    async fn consume_authenticated_json(
        &self,
        url: String,
        auth: GuestSecretHandle,
    ) -> Result<Vec<String>, String>;
    async fn open_authenticated_reader(&mut self, url: String, auth: GuestSecretHandle);
    async fn read_authenticated_reader(&mut self) -> Result<Vec<String>, String>;
    async fn consume_json_delayed(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
        delay_ms: u64,
    ) -> Result<Vec<String>, String>;
    async fn consume_json_once(
        &self,
        url: String,
        timeout_ms: u64,
    ) -> Result<Vec<String>, ReadFailure>;
    async fn consume_bytes(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
    ) -> Result<Vec<u8>, String>;
    async fn append_json(
        &self,
        url: String,
        producer_id: String,
        values: Vec<String>,
        close: bool,
    ) -> Result<Vec<Option<String>>, String>;
    async fn append_bytes(
        &self,
        url: String,
        producer_id: String,
        values: Vec<Vec<u8>>,
        close: bool,
    ) -> Result<Vec<Option<String>>, String>;
    async fn output_json(&self, url: String) -> AgentStream<String>;
    async fn output_bytes(&self, url: String) -> AgentStream<u8>;
    async fn consume_forwarded_json(
        &self,
        source_id: String,
        url: String,
    ) -> Result<Vec<String>, String>;
    async fn consume_forwarded_bytes(
        &self,
        source_id: String,
        url: String,
    ) -> Result<Vec<u8>, String>;
    async fn concurrent_reads(
        &self,
        url_a: String,
        url_b: String,
    ) -> Result<Vec<Vec<String>>, String>;
    async fn concurrent_appends(
        &self,
        url_a: String,
        url_b: String,
        producer_a: String,
        producer_b: String,
    ) -> Result<Vec<Option<String>>, String>;
    async fn cancelled_append(
        &self,
        url: String,
        producer_id: String,
        cancel_after_ms: u64,
    ) -> Result<Vec<Option<String>>, String>;
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum ReadFailure {
    Timeout,
    PermissionDenied,
    Other { details: String },
}

struct ExternalDurableStreamsImpl {
    reader: Option<wire::DurableStreamReader>,
}

#[tool_definition(version = "1.0.0")]
pub trait StreamAuthProbe {
    async fn probe(&self, url: String, auth: GuestSecretHandle) -> Vec<String>;
}

struct StreamAuthProbeImpl;

#[tool_implementation]
impl StreamAuthProbe for StreamAuthProbeImpl {
    async fn probe(&self, url: String, auth: GuestSecretHandle) -> Vec<String> {
        let handle = auth.take().expect("secret capability is available");
        let reader = wire::DurableStreamReader::open(
            wire::DurableStreamReaderOptions {
                url: url.clone(),
                mode: wire::DurableStreamMode::Json,
                timeout_ms: 30_000,
            },
            Some(&handle),
        )
        .await;
        let read = reader
            .read(wire::DurableStreamReadRequest {
                checkpoint: Checkpoint {
                    offset: "-1".into(),
                    cursor: None,
                },
                transport: Transport::CatchUp,
                content_type: None,
            })
            .await;
        let writer = wire::DurableStreamWriter::open(
            wire::DurableStreamWriterOptions {
                url,
                content_type: "application/json".into(),
                producer_id: "auth-probe".into(),
                producer_epoch: 0,
                timeout_ms: 30_000,
            },
            Some(&handle),
        )
        .await;
        let append = writer
            .append(wire::DurableStreamAppendRequest {
                payload: wire::DurableStreamAppendPayload::Json(vec!["1".into()]),
                sequence: 0,
                close: true,
            })
            .await;
        vec![
            read.err()
                .map(|error| format!("{:?}: {}", error.kind, error.message))
                .unwrap_or("read allowed".into()),
            append
                .err()
                .map(|error| format!("{:?}: {}", error.kind, error.message))
                .unwrap_or("append allowed".into()),
        ]
    }
}

#[derive(ConfigSchema)]
pub struct AuthConfig {
    #[config_schema(secret)]
    pub bearer: Secret<String>,
}

#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait AuthenticatedDurableStreams {
    fn new(id: String, #[agent_config] config: Config<AuthConfig>) -> Self;
    async fn read(&self, url: String) -> Result<Vec<String>, String>;
    async fn append(&self, url: String) -> Result<Option<String>, String>;
    async fn open_reader(&mut self, url: String);
    async fn read_open_reader(&mut self) -> Result<Vec<String>, String>;
    async fn open_writer(&mut self, url: String);
    async fn append_open_writer(&mut self) -> Result<Option<String>, String>;
    fn open_reader_url(&self) -> Option<String>;
    fn snapshot_load_observations(&self) -> Vec<String>;
    async fn create_gate(&self) -> PromiseId;
    async fn overlapping_reads(&self, url: String, gate: PromiseId)
    -> Result<Vec<Vec<u8>>, String>;
    /// Keeps a writer of `url` with the bearer secret, for repeated appends.
    async fn keep_writer(&mut self, url: String);
    /// Appends `item` with the kept writer, at the next sequence of the writer, and gives the
    /// next offset.
    async fn append_kept_writer(&mut self, item: String) -> Result<Option<String>, String>;
}

struct AuthenticatedDurableStreamsImpl {
    auth: Arc<golem_rust::schema::wit::wire::Secret>,
    reader_url: Option<String>,
    reader: Option<wire::DurableStreamReader>,
    writer: Option<wire::DurableStreamWriter>,
    /// The kept writer and the sequence of its next append.
    kept_writer: Option<(wire::DurableStreamWriter, u64)>,
    load_observations: Vec<String>,
}

#[agent_implementation]
impl AuthenticatedDurableStreams for AuthenticatedDurableStreamsImpl {
    fn new(_id: String, #[agent_config] config: Config<AuthConfig>) -> Self {
        let handle = config
            .get()
            .expect("config access failed")
            .bearer
            .handle()
            .expect("secret capability access failed");
        Self {
            auth: Arc::new(
                handle
                    .take()
                    .expect("secret capability already transferred"),
            ),
            reader_url: None,
            reader: None,
            writer: None,
            kept_writer: None,
            load_observations: Vec::new(),
        }
    }

    async fn read(&self, url: String) -> Result<Vec<String>, String> {
        consume_json(
            url,
            ReadOptions {
                auth: Some(self.auth.clone()),
                ..ReadOptions::default()
            },
            u32::MAX,
            0,
        )
        .await
    }

    async fn append(&self, url: String) -> Result<Option<String>, String> {
        let mut writer = DurableStreamWriter::new(
            url,
            "application/json",
            WriteOptions {
                auth: Some(self.auth.clone()),
                ..WriteOptions::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        writer
            .append_json(&["authenticated"], true)
            .await
            .map(|r| r.next_offset)
            .map_err(|e| e.to_string())
    }

    async fn open_reader(&mut self, url: String) {
        self.reader = Some(
            wire::DurableStreamReader::open(
                wire::DurableStreamReaderOptions {
                    url: url.clone(),
                    mode: wire::DurableStreamMode::Json,
                    timeout_ms: 30_000,
                },
                Some(self.auth.as_ref()),
            )
            .await,
        );
        self.reader_url = Some(url);
    }

    async fn read_open_reader(&mut self) -> Result<Vec<String>, String> {
        let stream = self.reader.as_mut().ok_or("reader is not open")?;
        read_json_reader(stream).await
    }

    async fn open_writer(&mut self, url: String) {
        self.writer = Some(
            wire::DurableStreamWriter::open(
                wire::DurableStreamWriterOptions {
                    url,
                    content_type: "application/json".into(),
                    producer_id: "retained-writer".into(),
                    producer_epoch: 0,
                    timeout_ms: 30_000,
                },
                Some(self.auth.as_ref()),
            )
            .await,
        );
    }

    async fn append_open_writer(&mut self) -> Result<Option<String>, String> {
        self.writer
            .as_ref()
            .ok_or("writer is not open")?
            .append(wire::DurableStreamAppendRequest {
                payload: wire::DurableStreamAppendPayload::Json(vec!["17".into()]),
                sequence: 0,
                close: true,
            })
            .await
            .map(|receipt| receipt.next_offset)
            .map_err(|error| format!("{:?}: {}", error.kind, error.message))
    }

    fn open_reader_url(&self) -> Option<String> {
        self.reader_url.clone()
    }

    fn snapshot_load_observations(&self) -> Vec<String> {
        self.load_observations.clone()
    }

    async fn create_gate(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn overlapping_reads(
        &self,
        url: String,
        gate: PromiseId,
    ) -> Result<Vec<Vec<u8>>, String> {
        let reader = wire::DurableStreamReader::open(
            wire::DurableStreamReaderOptions {
                url,
                mode: wire::DurableStreamMode::Json,
                timeout_ms: 30_000,
            },
            Some(self.auth.as_ref()),
        )
        .await;
        let request = || wire::DurableStreamReadRequest {
            checkpoint: Checkpoint {
                offset: "-1".into(),
                cursor: None,
            },
            transport: Transport::CatchUp,
            content_type: None,
        };
        let (first, second) = futures::join!(reader.read(request()), async {
            golem_rust::await_promise(&gate).await;
            reader.read(request()).await
        });
        Ok(vec![
            first
                .map_err(|error| format!("{:?}: {}", error.kind, error.message))?
                .payload,
            second
                .map_err(|error| format!("{:?}: {}", error.kind, error.message))?
                .payload,
        ])
    }

    async fn keep_writer(&mut self, url: String) {
        self.kept_writer = Some((writer_of(url, "held", self.auth.as_ref()).await, 0));
    }

    async fn append_kept_writer(&mut self, item: String) -> Result<Option<String>, String> {
        let (writer, sequence) = self.kept_writer.as_mut().ok_or("writer is not open")?;
        let receipt = writer
            .append(wire::DurableStreamAppendRequest {
                payload: wire::DurableStreamAppendPayload::Json(vec![item]),
                sequence: *sequence,
                close: false,
            })
            .await
            .map_err(|error| format!("{:?}: {}", error.kind, error.message))?;
        *sequence += 1;
        Ok(receipt.next_offset)
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&self.reader_url).map_err(|error| error.to_string())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let url: Option<String> =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let mut restored = Self::new(String::new(), Config::new());
        if let Some(url) = url {
            restored.open_reader(url.clone()).await;
            if url.contains("load_writer=true") {
                let writer = writer_of(url.clone(), "snapshot-load", restored.auth.as_ref()).await;
                restored
                    .load_observations
                    .push("reader and writer constructed".into());
                if url.contains("load_operations=true") {
                    let read = restored.read_open_reader().await;
                    restored.load_observations.push(format!("read: {read:?}"));
                    if !url.contains("load_read_only=true") {
                        let append = writer
                            .append(wire::DurableStreamAppendRequest {
                                payload: wire::DurableStreamAppendPayload::Json(vec!["1".into()]),
                                sequence: 0,
                                close: true,
                            })
                            .await;
                        restored
                            .load_observations
                            .push(format!("append: {append:?}"));
                    }
                }
                if url.contains("keep_writer=true") {
                    restored.kept_writer = Some((writer, 0));
                }
            }
        }
        Ok(restored)
    }
}

async fn read_json_reader(stream: &wire::DurableStreamReader) -> Result<Vec<String>, String> {
    let batch = stream
        .read(wire::DurableStreamReadRequest {
            checkpoint: Checkpoint {
                offset: "-1".into(),
                cursor: None,
            },
            transport: Transport::CatchUp,
            content_type: None,
        })
        .await
        .map_err(|error| format!("{:?}: {}", error.kind, error.message))?;
    let items: Vec<Box<RawValue>> =
        serde_json::from_slice(&batch.payload).map_err(|error| error.to_string())?;
    Ok(items
        .into_iter()
        .map(|value| value.get().to_string())
        .collect())
}

/// The reader and the writer of `AuthenticatedDurableStreams` in an agent whose periodic
/// snapshots are runtime images, so a restart restores them from the image.
#[agent_definition(serial = true, snapshotting = "enabled", snapshot_kind = "runtime-image")]
pub trait ImageDurableStreams {
    fn new(id: String, #[agent_config] config: Config<AuthConfig>) -> Self;
    async fn open_reader(&mut self, url: String);
    async fn read_open_reader(&mut self) -> Result<Vec<String>, String>;
    /// Keeps a writer of `url` with the bearer secret, for repeated appends.
    async fn keep_writer(&mut self, url: String);
    /// Appends `item` with the kept writer, at the next sequence of the writer, and gives the
    /// next offset.
    async fn append_kept_writer(&mut self, item: String) -> Result<Option<String>, String>;
}

struct ImageDurableStreamsImpl(AuthenticatedDurableStreamsImpl);

#[agent_implementation]
impl ImageDurableStreams for ImageDurableStreamsImpl {
    fn new(id: String, #[agent_config] config: Config<AuthConfig>) -> Self {
        Self(<AuthenticatedDurableStreamsImpl as AuthenticatedDurableStreams>::new(id, config))
    }

    async fn open_reader(&mut self, url: String) {
        AuthenticatedDurableStreams::open_reader(&mut self.0, url).await
    }

    async fn read_open_reader(&mut self) -> Result<Vec<String>, String> {
        AuthenticatedDurableStreams::read_open_reader(&mut self.0).await
    }

    async fn keep_writer(&mut self, url: String) {
        AuthenticatedDurableStreams::keep_writer(&mut self.0, url).await
    }

    async fn append_kept_writer(&mut self, item: String) -> Result<Option<String>, String> {
        AuthenticatedDurableStreams::append_kept_writer(&mut self.0, item).await
    }
}

/// A JSON writer of `url` with `auth`, as `producer` at epoch 0.
async fn writer_of(
    url: String,
    producer: &str,
    auth: &golem_rust::schema::wit::wire::Secret,
) -> wire::DurableStreamWriter {
    wire::DurableStreamWriter::open(
        wire::DurableStreamWriterOptions {
            url,
            content_type: "application/json".into(),
            producer_id: producer.into(),
            producer_epoch: 0,
            timeout_ms: 30_000,
        },
        Some(auth),
    )
    .await
}

fn options(offset: String, transport: String) -> Result<ReadOptions, String> {
    Ok(ReadOptions {
        checkpoint: Checkpoint {
            offset,
            cursor: None,
        },
        transport: match transport.as_str() {
            "catch-up" => Transport::CatchUp,
            "long-poll" => Transport::LongPoll,
            "sse" => Transport::Sse,
            _ => return Err("unknown transport".into()),
        },
        ..ReadOptions::default()
    })
}

async fn writer(
    url: String,
    producer_id: String,
    content_type: &str,
) -> Result<DurableStreamWriter, String> {
    DurableStreamWriter::new(
        url,
        content_type,
        WriteOptions {
            producer_id: Some(producer_id),
            ..WriteOptions::default()
        },
    )
    .await
    .map_err(|e| e.to_string())
}

async fn consume_json(
    url: String,
    options: ReadOptions,
    limit: u32,
    delay_ms: u64,
) -> Result<Vec<String>, String> {
    let mut stream = ExternalDurableStream::<Box<RawValue>>::json(url, options).await;
    let mut values = Vec::new();
    for _ in 0..limit {
        let Some(value) = stream.next().await.map_err(|e| e.to_string())? else {
            break;
        };
        values.push(value.get().to_string());
        if delay_ms != 0 {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                delay_ms.saturating_mul(1_000_000),
            )
            .await;
        }
    }
    Ok(values)
}

#[agent_implementation]
impl ExternalDurableStreams for ExternalDurableStreamsImpl {
    fn new(_id: String) -> Self {
        Self { reader: None }
    }

    async fn open_authenticated_reader(&mut self, url: String, auth: GuestSecretHandle) {
        let auth = auth.take().expect("secret capability is available");
        self.reader = Some(
            wire::DurableStreamReader::open(
                wire::DurableStreamReaderOptions {
                    url,
                    mode: wire::DurableStreamMode::Json,
                    timeout_ms: 30_000,
                },
                Some(&auth),
            )
            .await,
        );
    }

    async fn read_authenticated_reader(&mut self) -> Result<Vec<String>, String> {
        read_json_reader(self.reader.as_ref().ok_or("reader is not open")?).await
    }

    async fn consume_json(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
    ) -> Result<Vec<String>, String> {
        consume_json(url, options(offset, transport)?, limit, 0).await
    }

    async fn consume_authenticated_json(
        &self,
        url: String,
        auth: GuestSecretHandle,
    ) -> Result<Vec<String>, String> {
        let handle = auth
            .take()
            .ok_or_else(|| "secret capability already transferred".to_string())?;
        consume_json(
            url,
            ReadOptions {
                auth: Some(Arc::new(handle)),
                ..ReadOptions::default()
            },
            u32::MAX,
            0,
        )
        .await
    }

    async fn consume_json_delayed(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
        delay_ms: u64,
    ) -> Result<Vec<String>, String> {
        consume_json(url, options(offset, transport)?, limit, delay_ms).await
    }

    async fn consume_json_once(
        &self,
        url: String,
        timeout_ms: u64,
    ) -> Result<Vec<String>, ReadFailure> {
        let options = ReadOptions {
            timeout_ms,
            retry: RetryOptions {
                max_retries: 0,
                ..RetryOptions::default()
            },
            ..options("-1".into(), "catch-up".into())
                .map_err(|details| ReadFailure::Other { details })?
        };
        let mut stream = ExternalDurableStream::<Box<RawValue>>::json(url, options).await;
        let mut values = Vec::new();
        loop {
            match stream.next().await {
                Ok(Some(value)) => values.push(value.get().to_string()),
                Ok(None) => return Ok(values),
                Err(error) if matches!(error.kind, ErrorKind::Timeout) => {
                    return Err(ReadFailure::Timeout);
                }
                Err(error) if matches!(error.kind, ErrorKind::PermissionDenied) => {
                    return Err(ReadFailure::PermissionDenied);
                }
                Err(error) => {
                    return Err(ReadFailure::Other {
                        details: error.to_string(),
                    });
                }
            }
        }
    }

    async fn consume_bytes(
        &self,
        url: String,
        offset: String,
        transport: String,
        limit: u32,
    ) -> Result<Vec<u8>, String> {
        let mut stream = ExternalDurableStream::bytes(url, options(offset, transport)?).await;
        let mut values = Vec::new();
        for _ in 0..limit {
            let Some(value) = stream.next().await.map_err(|e| e.to_string())? else {
                break;
            };
            values.push(value);
        }
        Ok(values)
    }

    async fn append_json(
        &self,
        url: String,
        producer_id: String,
        values: Vec<String>,
        close: bool,
    ) -> Result<Vec<Option<String>>, String> {
        let mut writer = writer(url, producer_id, "application/json").await?;
        let mut offsets = Vec::new();
        let count = values.len();
        for (index, value) in values.into_iter().enumerate() {
            let value: Box<RawValue> = serde_json::from_str(&value).map_err(|e| e.to_string())?;
            offsets.push(
                writer
                    .append_json(&[value], close && index + 1 == count)
                    .await
                    .map_err(|e| e.to_string())?
                    .next_offset,
            );
        }
        if count == 0 && close {
            offsets.push(writer.close().await.map_err(|e| e.to_string())?.next_offset);
        }
        Ok(offsets)
    }

    async fn append_bytes(
        &self,
        url: String,
        producer_id: String,
        values: Vec<Vec<u8>>,
        close: bool,
    ) -> Result<Vec<Option<String>>, String> {
        let mut writer = writer(url, producer_id, "application/octet-stream").await?;
        let mut offsets = Vec::new();
        let count = values.len();
        for (index, value) in values.into_iter().enumerate() {
            offsets.push(
                writer
                    .append_bytes(&value, close && index + 1 == count)
                    .await
                    .map_err(|e| e.to_string())?
                    .next_offset,
            );
        }
        if count == 0 && close {
            offsets.push(writer.close().await.map_err(|e| e.to_string())?.next_offset);
        }
        Ok(offsets)
    }

    async fn output_json(&self, url: String) -> AgentStream<String> {
        ExternalDurableStream::json(url, ReadOptions::default())
            .await
            .into_agent_stream()
    }

    async fn output_bytes(&self, url: String) -> AgentStream<u8> {
        ExternalDurableStream::bytes(url, ReadOptions::default())
            .await
            .into_agent_stream()
    }

    async fn consume_forwarded_json(
        &self,
        source_id: String,
        url: String,
    ) -> Result<Vec<String>, String> {
        let source = ExternalDurableStreamsClient::upsert(source_id).await;
        source
            .output_json(url)
            .await
            .collect()
            .await
            .map_err(|error| error.to_string())
    }

    async fn consume_forwarded_bytes(
        &self,
        source_id: String,
        url: String,
    ) -> Result<Vec<u8>, String> {
        let source = ExternalDurableStreamsClient::upsert(source_id).await;
        source
            .output_bytes(url)
            .await
            .collect()
            .await
            .map_err(|error| error.to_string())
    }

    async fn concurrent_reads(
        &self,
        url_a: String,
        url_b: String,
    ) -> Result<Vec<Vec<String>>, String> {
        let (a, b) = futures::join!(
            consume_json(url_a, ReadOptions::default(), 1, 0),
            consume_json(url_b, ReadOptions::default(), 1, 0),
        );
        Ok(vec![a?, b?])
    }

    async fn concurrent_appends(
        &self,
        url_a: String,
        url_b: String,
        producer_a: String,
        producer_b: String,
    ) -> Result<Vec<Option<String>>, String> {
        let mut a = writer(url_a, producer_a, "application/json").await?;
        let mut b = writer(url_b, producer_b, "application/json").await?;
        let (a, b) = futures::join!(
            a.append_json(&["left"], true),
            b.append_json(&["right"], true)
        );
        Ok(vec![
            a.map_err(|e| e.to_string())?.next_offset,
            b.map_err(|e| e.to_string())?.next_offset,
        ])
    }

    async fn cancelled_append(
        &self,
        url: String,
        producer_id: String,
        cancel_after_ms: u64,
    ) -> Result<Vec<Option<String>>, String> {
        let mut writer = writer(url, producer_id, "application/json").await?;
        let result = {
            let append = Box::pin(writer.append_json(&["original"], false));
            let timer = Box::pin(golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                cancel_after_ms.saturating_mul(1_000_000),
            ));
            match futures::future::select(append, timer).await {
                futures::future::Either::Left(_) => {
                    return Err("append completed before cancellation".into());
                }
                futures::future::Either::Right(((), pending)) => {
                    drop(pending);
                    "cancelled".to_string()
                }
            }
        };
        let rejected = writer
            .append_json(&["different"], false)
            .await
            .err()
            .ok_or("pending append was replaced")?;
        let original = writer.retry_pending().await.map_err(|e| e.to_string())?;
        let next = writer
            .append_json(&["different"], true)
            .await
            .map_err(|e| e.to_string())?;
        Ok(vec![
            Some(result),
            Some(format!("{:?}", rejected.kind)),
            original.next_offset,
            next.next_offset,
        ])
    }
}
