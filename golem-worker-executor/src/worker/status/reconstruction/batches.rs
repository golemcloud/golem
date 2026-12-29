use super::*;

pub struct StatusFoldRead(());

/// A single forward pass over the fixed horizon. A rebuild discovers regions
/// before hydration, so it needs a separate pass from the status fold.
pub struct StatusBatches<'a> {
    reader: &'a StatusOplogReader<'a>,
    first: Option<OplogIndex>,
    chunk_size: u64,
}

impl<'a> StatusBatches<'a> {
    pub fn new(reader: &'a StatusOplogReader<'a>, first: OplogIndex, chunk_size: u64) -> Self {
        Self {
            reader,
            first: (first <= reader.horizon).then_some(first),
            chunk_size,
        }
    }

    pub async fn next(
        &mut self,
    ) -> Result<Option<BTreeMap<OplogIndex, OplogEntry>>, UnreadableOplog> {
        let reader = self.reader;
        let Some(first) = self.first else {
            return Ok(None);
        };
        let count = self
            .chunk_size
            .min(reader.horizon.as_u64() - first.as_u64() + 1);
        let permit = StatusFoldRead(()).into();
        let entries = match reader.opened {
            Some(oplog) => oplog.read_exact(&permit, first, count).await?,
            None => {
                reader
                    .service
                    .read_exact(
                        &permit,
                        reader.owned_agent_id,
                        reader.agent_mode,
                        first,
                        count,
                    )
                    .await?
            }
        };
        // An empty batch before the horizon signals missing history to the fold.
        self.first = entries
            .keys()
            .next_back()
            .filter(|last| **last < reader.horizon)
            .map(OplogIndex::next);
        Ok(Some(entries))
    }
}
