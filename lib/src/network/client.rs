use super::{
    constants::RESPONSE_BATCH_SIZE,
    debug_payload::{DebugRequest, DebugResponse},
    message::{Message, Response},
    request_tracker::{
        PendingRequest, RequestTracker, RequestTrackerClient, RequestTrackerReceiver,
    },
};
use crate::{
    block_tracker::BlockTrackerClient,
    crypto::{CacheHash, Hash, Hashable, sign::PublicKey},
    error::Result,
    event::Payload,
    network::{
        message::Request,
        request_tracker::{CandidateRequest, MessageKey, RequestVariant},
    },
    protocol::{
        Block, BlockId, InnerNodes, LeafNodes, MultiBlockPresence, ProofError, RootNodeFilter,
        UntrustedProof,
    },
    repository::{Vault, monitor::TrafficMonitor},
    store::{ClientReaderMut, ClientWriter},
};
use std::{
    collections::{HashMap, HashSet},
    iter,
    time::Instant,
};
use tokio::{select, sync::mpsc};
use tracing::{Instrument, Level, instrument};

mod future {
    pub(super) use futures_util::future::try_join;
    pub(super) use std::future::pending;
}

pub(super) struct Client {
    inner: Inner,
    request_rx: RequestTrackerReceiver,
    response_rx: mpsc::Receiver<Response>,
    block_rx: mpsc::UnboundedReceiver<BlockId>,
}

impl Client {
    pub fn new(
        vault: Vault,
        message_tx: mpsc::Sender<Message>,
        response_rx: mpsc::Receiver<Response>,
        request_tracker: &RequestTracker,
    ) -> Self {
        let (request_tracker, request_rx) = request_tracker.new_client();
        let (block_tracker, block_rx) = vault.block_tracker.new_client();

        // Peers start as choked
        request_tracker.choke();

        let inner = Inner {
            vault,
            request_tracker,
            block_tracker,
            message_tx,
        };

        Self {
            inner,
            request_rx,
            response_rx,
            block_rx,
        }
    }
}

impl Client {
    pub async fn run(&mut self) -> Result<()> {
        let Self {
            inner,
            request_rx,
            response_rx,
            block_rx,
        } = self;

        inner.run(request_rx, response_rx, block_rx).await
    }
}

struct Inner {
    vault: Vault,
    request_tracker: RequestTrackerClient,
    block_tracker: BlockTrackerClient,
    message_tx: mpsc::Sender<Message>,
}

impl Inner {
    async fn run(
        &mut self,
        request_rx: &mut RequestTrackerReceiver,
        received_response_rx: &mut mpsc::Receiver<Response>,
        block_rx: &mut mpsc::UnboundedReceiver<BlockId>,
    ) -> Result<()> {
        let (prepared_response_tx, prepared_response_rx) = mpsc::channel(RESPONSE_BATCH_SIZE);

        select! {
            _ = self.prepare_responses(received_response_rx, prepared_response_tx) => Ok(()),
            result = self.handle_responses(prepared_response_rx) => result,
            _ = self.send_requests(request_rx) => Ok(()),
            _ = self.request_blocks(block_rx) => Ok(()),
            _ = self.handle_reload_index() => unreachable!(),
        }
    }

    async fn prepare_responses(
        &self,
        rx: &mut mpsc::Receiver<Response>,
        tx: mpsc::Sender<PreparedResponse>,
    ) {
        let tx = PreparedResponseSender {
            tx,
            monitor: &self.vault.monitor.traffic,
        };

        while let Some(response) = rx.recv().await {
            let response = PreparedResponse::from(response);

            tracing::info_span!("prepare_response", ?response)
                .in_scope(|| self.request_tracker.receive(response.key()));

            self.vault.monitor.traffic.responses_received.increment(1);

            tx.send(response).await;
        }
    }

    async fn handle_responses(&self, rx: mpsc::Receiver<PreparedResponse>) -> Result<()> {
        let mut rx = PreparedResponseReceiver {
            rx,
            monitor: &self.vault.monitor.traffic,
        };

        let mut root_nodes = Vec::with_capacity(RESPONSE_BATCH_SIZE);
        let mut inner_nodes = Vec::with_capacity(RESPONSE_BATCH_SIZE);
        let mut leaf_nodes = Vec::with_capacity(RESPONSE_BATCH_SIZE);
        let mut blocks = Vec::with_capacity(RESPONSE_BATCH_SIZE);
        // `BlockOffer` responses that don't depend on any previous `LeadNode` response. Processing
        // these requires only read access to the store.
        let mut independent_block_offers = Vec::with_capacity(RESPONSE_BATCH_SIZE);
        // `BlockOffer` responses that depend on any previous `LeadNode` response. These must be
        // processed together with the depending leaf nodes and so require write access to the
        // store.
        let mut dependent_block_offers = Vec::with_capacity(RESPONSE_BATCH_SIZE);

        // Number of responses received in this batch.
        let mut count = 0u32;

        // Blocks referenced from received `LeafNode` responses in this batch. This is used to
        // determine if any subsequent `BlockOffer` response depends on any of them.
        let mut block_references = HashSet::new();

        loop {
            let start = Instant::now();

            for response in rx.recv_iter().await {
                count += 1;

                // Sort responses by type
                match response {
                    PreparedResponse::RootNode {
                        proof,
                        block_presence,
                        cookie,
                        debug,
                    } => {
                        root_nodes.push(RootNodeResponse {
                            proof,
                            block_presence,
                            cookie,
                            debug,
                        });
                    }
                    PreparedResponse::InnerNodes(nodes, debug) => {
                        inner_nodes.push(InnerNodesResponse { nodes, debug });
                    }
                    PreparedResponse::LeafNodes(nodes, debug) => {
                        for node in &*nodes {
                            block_references.insert(node.block_id);
                        }

                        leaf_nodes.push(LeafNodesResponse { nodes, debug });
                    }
                    PreparedResponse::Block(block, debug) => {
                        blocks.push(BlockResponse { block, debug });
                    }
                    PreparedResponse::BlockOffer(block_id, debug) => {
                        if block_references.contains(&block_id) {
                            dependent_block_offers.push(BlockOfferResponse { block_id, debug });
                        } else {
                            independent_block_offers.push(BlockOfferResponse { block_id, debug });
                        }
                    }
                    PreparedResponse::RootNodeError {
                        writer_id,
                        cookie,
                        debug: debug_payload,
                    } => {
                        tracing::trace!(?writer_id, ?debug_payload, "Received root node error");
                        self.request_tracker
                            .failure(MessageKey::RootNode(writer_id, cookie));
                    }
                    PreparedResponse::ChildNodesError(hash, debug_payload) => {
                        tracing::trace!(?hash, ?debug_payload, "Received child nodes error");
                        self.request_tracker.failure(MessageKey::ChildNodes(hash));
                    }
                    PreparedResponse::BlockError(block_id, debug_payload) => {
                        tracing::trace!(?block_id, ?debug_payload, "Received block error");
                        self.request_tracker.failure(MessageKey::Block(block_id));
                    }
                    PreparedResponse::Choke => {
                        tracing::trace!("Received choke");
                        self.request_tracker.choke();
                    }
                    PreparedResponse::Unchoke => {
                        tracing::trace!("Received unchoke");
                        self.request_tracker.unchoke();
                    }
                }

                if root_nodes.len()
                    + inner_nodes.len()
                    + leaf_nodes.len()
                    + blocks.len()
                    + independent_block_offers.len()
                    + dependent_block_offers.len()
                    >= RESPONSE_BATCH_SIZE
                {
                    break;
                }
            }

            if count == 0 {
                tracing::debug!("response recv channel closed");
                break;
            }

            let _recorder =
                ScopedProcessingRecorder::new(&self.vault.monitor.traffic, start, count);

            future::try_join(
                self.handle_writable_responses(
                    &mut root_nodes,
                    &mut inner_nodes,
                    &mut leaf_nodes,
                    &mut blocks,
                    &mut dependent_block_offers,
                ),
                self.handle_readable_responses(&mut independent_block_offers),
            )
            .await?;

            count = 0;
            block_references.clear();
        }

        Ok(())
    }

    async fn handle_writable_responses(
        &self,
        root_nodes: &mut Vec<RootNodeResponse>,
        inner_nodes: &mut Vec<InnerNodesResponse>,
        leaf_nodes: &mut Vec<LeafNodesResponse>,
        blocks: &mut Vec<BlockResponse>,
        block_offers: &mut Vec<BlockOfferResponse>,
    ) -> Result<()> {
        if root_nodes.is_empty()
            && inner_nodes.is_empty()
            && leaf_nodes.is_empty()
            && blocks.is_empty()
            && block_offers.is_empty()
        {
            return Ok(());
        }

        let mut writer = self.vault.store().begin_client_write().await?;
        let tx_id = writer.id();

        async {
            self.handle_root_nodes(&mut writer, root_nodes).await?;
            self.handle_inner_nodes(&mut writer, inner_nodes).await?;
            self.handle_leaf_nodes(&mut writer, leaf_nodes).await?;
            self.handle_blocks(&mut writer, blocks).await?;
            self.handle_block_offers(writer.as_reader_mut(), block_offers)
                .await?;
            self.commit_responses(writer).await?;

            Ok(())
        }
        .instrument(tracing::info_span!(target: "perf", "handle_writable_responses", %tx_id))
        .await
    }

    async fn handle_readable_responses(
        &self,
        block_offers: &mut Vec<BlockOfferResponse>,
    ) -> Result<()> {
        if block_offers.is_empty() {
            return Ok(());
        }

        let mut reader = self.vault.store().begin_client_read().await?;
        self.handle_block_offers(reader.as_mut(), block_offers)
            .await?;

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %writer.id()))]
    async fn handle_root_nodes(
        &self,
        writer: &mut ClientWriter,
        responses: &mut Vec<RootNodeResponse>,
    ) -> Result<()> {
        for response in responses.drain(..) {
            let proof = match response.proof.verify(self.vault.repository_id()) {
                Ok(proof) => proof,
                Err(ProofError) => {
                    tracing::trace!("Invalid proof");
                    continue;
                }
            };

            // Ignore branches with empty version vectors because they have no content yet.
            if proof.version_vector.is_empty() {
                continue;
            }

            let hash = proof.hash;
            let writer_id = proof.writer_id;
            let status = writer
                .save_root_node(proof, &response.block_presence)
                .await?;

            tracing::debug!(?hash, ?writer_id, "Received root node - {status}");

            let mut requests = Vec::new();

            if let Some(local_block_presence) = status.request_children() {
                let request =
                    CandidateRequest::new(Request::ChildNodes(hash, response.debug.follow_up()))
                        .variant(RequestVariant::new(
                            local_block_presence,
                            response.block_presence,
                        ));

                // If the children of this node are not in the store (e.g., because they've been
                // removed together with an outdated snapshot), request them even if they've been
                // requested before.
                let request = if writer
                    .filter_nodes_without_children(&[hash])
                    .await?
                    .is_empty()
                {
                    request
                } else {
                    request.force()
                };

                requests.push(request);
            }

            self.request_tracker
                .success(MessageKey::RootNode(writer_id, response.cookie), requests);
        }

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %writer.id()))]
    async fn handle_inner_nodes(
        &self,
        writer: &mut ClientWriter,
        responses: &mut Vec<InnerNodesResponse>,
    ) -> Result<()> {
        let mut node_sets = Vec::with_capacity(responses.len());
        // TODO: do we still need this?
        let mut debug_payloads = HashMap::with_capacity(responses.len());

        for response in responses.drain(..) {
            debug_payloads.insert(response.nodes.hash(), response.debug);
            node_sets.push(response.nodes);
        }

        let status_sets = writer.save_inner_nodes(&node_sets).await?;

        // Nodes whose children are not in the store (e.g., because they've been removed together
        // with an outdated snapshot). These are requested even if they've been requested before.
        let hashes: Vec<_> = status_sets
            .values()
            .flatten()
            .map(|status| status.hash)
            .collect();
        let force = writer.filter_nodes_without_children(&hashes).await?;

        for (parent_hash, statuses) in status_sets {
            // `unwrap` is ok because there is an entry in `debug_payloads` for each parent_hash in
            // `node_sets` (by construction).
            let debug_payload = debug_payloads.get(&parent_hash).unwrap();

            self.request_tracker.success(
                MessageKey::ChildNodes(parent_hash),
                statuses
                    .into_iter()
                    .map(|status| {
                        let request = CandidateRequest::new(Request::ChildNodes(
                            status.hash,
                            debug_payload.follow_up(),
                        ))
                        .variant(RequestVariant::new(
                            status.local_block_presence,
                            status.remote_block_presence,
                        ));

                        if force.contains(&status.hash) {
                            request.force()
                        } else {
                            request
                        }
                    })
                    .collect(),
            );
        }

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %writer.id()))]
    async fn handle_leaf_nodes(
        &self,
        writer: &mut ClientWriter,
        responses: &mut Vec<LeafNodesResponse>,
    ) -> Result<()> {
        let mut node_sets = Vec::with_capacity(responses.len());
        let mut debug_payloads = HashMap::with_capacity(responses.len());

        for response in responses.drain(..) {
            debug_payloads.insert(response.nodes.hash(), response.debug);
            node_sets.push(response.nodes);
        }

        let statuses = writer.save_leaf_nodes(&node_sets).await?;

        for (parent_hash, status) in statuses {
            // `unwrap` is ok because there is an entry in `debug_payloads` for each parent_hash in
            // `node_sets` (by construction).
            let debug_payload = debug_payloads.get(&parent_hash).unwrap();

            // IMPORTANT: Make sure the request tracker is processed before the block tracker to ensure
            // the request is first inserted and only then resumed.
            self.request_tracker.success(
                MessageKey::ChildNodes(parent_hash),
                status
                    .new_block_offers
                    .iter()
                    .map(|(block_id, _)| {
                        CandidateRequest::new(Request::Block(*block_id, debug_payload.follow_up()))
                            .suspended()
                    })
                    .collect(),
            );

            for (block_id, offer_state) in status.new_block_offers {
                self.block_tracker.offer(block_id, offer_state);
            }
        }

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %reader.id()))]
    async fn handle_block_offers(
        &self,
        mut reader: ClientReaderMut<'_>,
        responses: &mut Vec<BlockOfferResponse>,
    ) -> Result<()> {
        for response in responses.drain(..) {
            let Some(offer_state) = reader.load_block_offer_state(&response.block_id).await? else {
                continue;
            };

            // IMPORTANT: Make sure the request tracker is processed before the block tracker to ensure
            // the request is first inserted and only then resumed.

            self.request_tracker.initial(
                CandidateRequest::new(Request::Block(
                    response.block_id,
                    response.debug.follow_up(),
                ))
                .suspended(),
            );

            self.block_tracker.offer(response.block_id, offer_state);
        }

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %writer.id()))]
    async fn handle_blocks(
        &self,
        writer: &mut ClientWriter,
        responses: &mut Vec<BlockResponse>,
    ) -> Result<()> {
        let blocks: Vec<_> = responses.drain(..).map(|response| response.block).collect();
        writer.save_blocks(&blocks).await?;

        for block in &blocks {
            self.request_tracker
                .success(MessageKey::Block(block.id), vec![]);
        }

        Ok(())
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %writer.id()))]
    async fn commit_responses(&self, writer: ClientWriter) -> Result<()> {
        let status = writer
            .commit_and_then({
                let committer = self.request_tracker.new_committer();
                let event_tx = self.vault.event_tx.clone();

                move |status| {
                    committer.commit();

                    // Notify about newly written blocks.
                    for block_id in &status.new_blocks {
                        event_tx.send(Payload::BlockReceived(*block_id));
                    }

                    // Notify about newly approved snapshots
                    for branch_id in &status.approved_branches {
                        event_tx.send(Payload::SnapshotApproved(*branch_id));
                    }

                    // Notify about newly rejected snapshots
                    for branch_id in &status.rejected_branches {
                        event_tx.send(Payload::SnapshotRejected(*branch_id));
                    }

                    status
                }
            })
            .await?;

        // Approve pending block offers referenced from the newly approved snapshots.
        for block_id in status.approved_missing_blocks {
            self.block_tracker.approve(block_id);
        }

        self.refresh_branches(status.approved_branches.iter().copied());
        self.log_approved(&status.approved_branches).await;

        Ok(())
    }

    async fn send_requests(&self, request_rx: &mut RequestTrackerReceiver) {
        while let Some(PendingRequest { payload, .. }) = request_rx.recv().await {
            tracing::trace!(?payload, "sending request");
            self.message_tx.send(Message::Request(payload)).await.ok();
        }

        tracing::debug!("request recv channel closed");
    }

    async fn request_blocks(&self, block_rx: &mut mpsc::UnboundedReceiver<BlockId>) {
        while let Some(block_id) = block_rx.recv().await {
            self.request_tracker
                .resume(MessageKey::Block(block_id), RequestVariant::default());
        }

        tracing::debug!("block tracker recv channel closed");
    }

    async fn handle_reload_index(&self) -> ! {
        let mut reload_index_rx = self.vault.store().client_reload_index_tx.subscribe();

        while let Ok(branch_ids) = reload_index_rx.changed().await {
            self.refresh_branches(branch_ids);
        }

        future::pending().await
    }

    // Request again the branches that became completed. This is to cover the following edge
    // case:
    //
    // A block is initially present, but is part of a an outdated file/directory. A new snapshot
    // is in the process of being downloaded from a remote replica. During this download, the
    // block is still present and so is not marked as offered (because at least one of its
    // local ancestor nodes is still seen as up-to-date). Then before the download completes,
    // the worker garbage-collects the block. Then the download completes and triggers another
    // worker run. During this run the block might be marked as required again (because e.g.
    // the file was modified by the remote replica). But the block hasn't been marked as
    // offered (because it was still present during the last snapshot download) and so is not
    // requested. We would now have to wait for the next snapshot update from the remote replica
    // before the block is marked as offered and only then we proceed with requesting it. This
    // can take arbitrarily long (even indefinitely).
    //
    // By requesting the root node again immediately, we ensure that the missing block is
    // requested as soon as possible.
    fn refresh_branches(&self, branches: impl IntoIterator<Item = PublicKey>) {
        for writer_id in branches {
            self.request_tracker
                .initial(CandidateRequest::new(Request::RootNode {
                    writer_id,
                    cookie: next_root_node_cookie(),
                    debug: DebugRequest::start(),
                }));
        }
    }

    /// Log new approved snapshots
    async fn log_approved(&self, branches: &[PublicKey]) {
        if !tracing::enabled!(Level::DEBUG) {
            return;
        }

        if branches.is_empty() {
            return;
        }

        let mut reader = match self.vault.store().acquire_read().await {
            Ok(reader) => reader,
            Err(error) => {
                tracing::error!(?error, "Failed to acquire reader");
                return;
            }
        };

        for branch_id in branches {
            let root_node = match reader
                .load_latest_approved_root_node_unpinned(branch_id, RootNodeFilter::Any)
                .await
            {
                Ok(root_node) => root_node,
                Err(error) => {
                    tracing::error!(?branch_id, ?error, "Failed to load root node");
                    continue;
                }
            };

            tracing::debug!(
                writer_id = ?root_node.proof.writer_id,
                hash = ?root_node.proof.hash,
                vv = ?root_node.proof.version_vector,
                block_presence = ?root_node.summary.block_presence,
                "Snapshot approved"
            );
        }
    }
}

#[derive(Debug)]
enum PreparedResponse {
    RootNode {
        proof: UntrustedProof,
        block_presence: MultiBlockPresence,
        cookie: u64,
        debug: DebugResponse,
    },
    RootNodeError {
        writer_id: PublicKey,
        cookie: u64,
        debug: DebugResponse,
    },
    InnerNodes(CacheHash<InnerNodes>, DebugResponse),
    LeafNodes(CacheHash<LeafNodes>, DebugResponse),
    ChildNodesError(Hash, DebugResponse),
    Block(Block, DebugResponse),
    BlockOffer(BlockId, DebugResponse),
    BlockError(BlockId, DebugResponse),
    Choke,
    Unchoke,
}

impl PreparedResponse {
    fn key(&self) -> MessageKey {
        match self {
            Self::RootNode { proof, cookie, .. } => MessageKey::RootNode(proof.writer_id, *cookie),
            Self::RootNodeError {
                writer_id, cookie, ..
            } => MessageKey::RootNode(*writer_id, *cookie),
            Self::InnerNodes(nodes, ..) => MessageKey::ChildNodes(nodes.hash()),
            Self::LeafNodes(nodes, ..) => MessageKey::ChildNodes(nodes.hash()),
            Self::ChildNodesError(hash, ..) => MessageKey::ChildNodes(*hash),
            Self::Block(block, ..) => MessageKey::Block(block.id),
            Self::BlockError(block_id, ..) => MessageKey::Block(*block_id),
            Self::BlockOffer(..) | Self::Choke | Self::Unchoke => MessageKey::Other,
        }
    }
}

impl From<Response> for PreparedResponse {
    fn from(response: Response) -> Self {
        match response {
            Response::RootNode {
                proof,
                block_presence,
                cookie,
                debug,
            } => Self::RootNode {
                proof,
                block_presence,
                cookie,
                debug,
            },
            Response::RootNodeError {
                writer_id,
                cookie,
                debug,
            } => Self::RootNodeError {
                writer_id,
                cookie,
                debug,
            },
            Response::InnerNodes(nodes, debug) => Self::InnerNodes(nodes.into(), debug),
            Response::LeafNodes(nodes, debug) => Self::LeafNodes(nodes.into(), debug),
            Response::ChildNodesError(hash, debug) => Self::ChildNodesError(hash, debug),
            Response::Block(content, nonce, debug) => {
                Self::Block(Block::new(content, nonce), debug)
            }
            Response::BlockOffer(block_id, debug) => Self::BlockOffer(block_id, debug),
            Response::BlockError(block_id, debug) => Self::BlockError(block_id, debug),
            Response::Choke => Self::Choke,
            Response::Unchoke => Self::Unchoke,
        }
    }
}

struct RootNodeResponse {
    proof: UntrustedProof,
    block_presence: MultiBlockPresence,
    cookie: u64,
    debug: DebugResponse,
}

struct InnerNodesResponse {
    nodes: CacheHash<InnerNodes>,
    debug: DebugResponse,
}

struct LeafNodesResponse {
    nodes: CacheHash<LeafNodes>,
    debug: DebugResponse,
}

struct BlockResponse {
    block: Block,
    #[expect(unused)]
    debug: DebugResponse,
}

struct BlockOfferResponse {
    block_id: BlockId,
    debug: DebugResponse,
}

struct PreparedResponseSender<'a> {
    tx: mpsc::Sender<PreparedResponse>,
    monitor: &'a TrafficMonitor,
}

impl PreparedResponseSender<'_> {
    async fn send(&self, response: PreparedResponse) {
        self.monitor.responses_queued.increment(1);
        self.tx.send(response).await.ok();
    }
}

struct PreparedResponseReceiver<'a> {
    rx: mpsc::Receiver<PreparedResponse>,
    monitor: &'a TrafficMonitor,
}

impl PreparedResponseReceiver<'_> {
    /// Waits for at least one item to become available (or the chanel getting closed) and then
    /// yields all the buffered items from the channel.
    async fn recv_iter(&mut self) -> impl Iterator<Item = PreparedResponse> + '_ {
        self.rx
            .recv()
            .await
            .into_iter()
            .chain(iter::from_fn(|| self.rx.try_recv().ok()))
            .inspect(|_| self.monitor.responses_queued.decrement(1))
    }
}

impl Drop for PreparedResponseReceiver<'_> {
    fn drop(&mut self) {
        while self.rx.try_recv().is_ok() {
            self.monitor.responses_queued.decrement(1);
        }
    }
}

// Records response processing metrics on drop.
struct ScopedProcessingRecorder<'a> {
    monitor: &'a TrafficMonitor,
    start: Instant,
    count: u32,
}

impl<'a> ScopedProcessingRecorder<'a> {
    fn new(monitor: &'a TrafficMonitor, start: Instant, count: u32) -> Self {
        monitor.responses_processing.increment(count);

        Self {
            monitor,
            start,
            count,
        }
    }
}

impl Drop for ScopedProcessingRecorder<'_> {
    fn drop(&mut self) {
        self.monitor.responses_processing.decrement(self.count);
        self.monitor
            .responses_process_time
            .record_many(self.start.elapsed() / self.count, self.count as usize);
    }
}

// Generate cookie for the next `RootNode` request. This value is guaranteed to be non-zero (zero is
// used for unsolicited responses).
fn next_root_node_cookie() -> u64 {
    use portable_atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);

        if next != 0 {
            break next;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        access_control::WriteSecrets,
        block_tracker::BlockRequestMode,
        crypto::{Hash, sign::Keypair},
        db,
        event::EventSender,
        protocol::{
            EMPTY_INNER_HASH, Proof, RepositoryId,
            test_utils::{BlockState, Snapshot},
        },
        repository::monitor::RepositoryMonitor,
        version_vector::VersionVector,
    };
    use futures_util::TryStreamExt;
    use metrics::NoopRecorder;
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    use state_monitor::StateMonitor;
    use tempfile::TempDir;
    use tokio::time;

    #[tokio::test]
    async fn receive_root_node_with_invalid_proof() {
        let (_base_dir, mut rng, inner, _, _) = setup(None).await;
        let remote_id = PublicKey::generate(&mut rng);

        // Receive invalid root node from the remote replica.
        let invalid_write_keys = Keypair::generate(&mut rng);
        let (_, response_rx) = make_response_channel(vec![
            Response::RootNode {
                proof: Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *EMPTY_INNER_HASH,
                    &invalid_write_keys,
                )
                .into(),
                block_presence: MultiBlockPresence::None,
                cookie: 0,
                debug: DebugResponse::unsolicited(),
            }
            .into(),
        ]);
        inner.handle_responses(response_rx).await.unwrap();

        // The invalid root was not written to the db.
        assert!(
            inner
                .vault
                .store()
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&remote_id)
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn receive_root_node_with_empty_version_vector() {
        let (_base_dir, mut rng, inner, _, secrets) = setup(None).await;
        let remote_id = PublicKey::generate(&mut rng);

        let (_, response_rx) = make_response_channel(vec![
            Response::RootNode {
                proof: Proof::new(
                    remote_id,
                    VersionVector::new(),
                    *EMPTY_INNER_HASH,
                    &secrets.write_keys,
                )
                .into(),
                block_presence: MultiBlockPresence::None,
                cookie: 0,
                debug: DebugResponse::unsolicited(),
            }
            .into(),
        ]);
        inner.handle_responses(response_rx).await.unwrap();

        assert!(
            inner
                .vault
                .store()
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&remote_id)
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
    }

    // `BlockOffer` messages can be processed independently from other types of messages because
    // they don't require write access to the db. It's possible that a `LeafNode` response with a
    // missing block presence is received in the same response batch as a `BlockOffer` for the same
    // block. The `BlockOffer` should always be received after the `LeafNode` but because of this
    // independent processing, it could happen that the `BlockOffer` would be processed first. This
    // would cause the `BlockOffer` to be rejected, because the block it offers would not be
    // referenced from the index yet (as the `LeafNode` hasn't yet been processed at that point).
    // This test verifies that this edge case is handed correctly, that is, the `BlockOffer` is
    // delayed until the `LeafNode` has been processed.
    #[tokio::test]
    async fn concurrently_receive_leaf_node_and_block_offer() {
        let (_base_dir, mut rng, inner, mut request_rx, secrets) = setup(None).await;
        let remote_id = PublicKey::generate(&mut rng);

        let block: Block = rng.random();
        let locator: Hash = rng.random();

        let snapshot = Snapshot::from_blocks([(locator, BlockState::Missing(block.id))]);
        let proof = Proof::new(
            remote_id,
            VersionVector::first(remote_id),
            *snapshot.root_hash(),
            &secrets.write_keys,
        );

        let (_, response_rx) =
            make_response_channel(
                iter::once(Response::RootNode {
                    proof: proof.into(),
                    cookie: 0,
                    block_presence: MultiBlockPresence::None,
                    debug: DebugResponse::unsolicited(),
                })
                .chain(snapshot.inner_sets().map(|(_, nodes)| {
                    Response::InnerNodes(nodes.clone(), DebugResponse::unsolicited())
                }))
                .chain(snapshot.leaf_sets().map(|(_, nodes)| {
                    Response::LeafNodes(nodes.clone(), DebugResponse::unsolicited())
                }))
                .chain(iter::once(Response::BlockOffer(
                    snapshot.leaf_nodes().next().unwrap().block_id,
                    DebugResponse::unsolicited(),
                )))
                .map(Into::into)
                .collect(),
            );
        inner.handle_responses(response_rx).await.unwrap();

        // Simulate block tracker producing the block.
        inner
            .request_tracker
            .resume(MessageKey::Block(block.id), RequestVariant::default());

        let mut found = false;

        while let Some(request) = time::timeout(Duration::from_secs(10), request_rx.recv())
            .await
            .unwrap()
        {
            match request.payload {
                Request::Block(block_id, _) if block_id == block.id => {
                    found = true;
                    break;
                }
                _ => (),
            }
        }

        assert!(found, "expected block request not sent");
    }

    async fn setup(
        seed: Option<u64>,
    ) -> (TempDir, StdRng, Inner, RequestTrackerReceiver, WriteSecrets) {
        crate::test_utils::init_log();

        let (base_dir, pool) = db::create_temp().await.unwrap();

        let mut rng = if let Some(seed) = seed {
            StdRng::seed_from_u64(seed)
        } else {
            StdRng::from_rng(&mut rand::rng())
        };

        let secrets = WriteSecrets::generate(&mut rng);
        let repository_id = RepositoryId::from(secrets.write_keys.public_key());
        let monitor = RepositoryMonitor::new(StateMonitor::make_root(), &NoopRecorder);
        let traffic_monitor = monitor.traffic.clone();

        let vault = Vault::new(repository_id, EventSender::new(1), pool, monitor);

        vault.block_tracker.set_request_mode(BlockRequestMode::Lazy);

        let request_tracker = RequestTracker::new(traffic_monitor);
        let (request_tracker, request_rx) = request_tracker.new_client();
        let (block_tracker, _block_rx) = vault.block_tracker.new_client();

        let (message_tx, _message_rx) = mpsc::channel(1);

        let inner = Inner {
            vault,
            request_tracker,
            block_tracker,
            message_tx,
        };

        (base_dir, rng, inner, request_rx, secrets)
    }

    fn make_response_channel(
        responses: Vec<PreparedResponse>,
    ) -> (
        mpsc::Sender<PreparedResponse>,
        mpsc::Receiver<PreparedResponse>,
    ) {
        let (response_tx, response_rx) = mpsc::channel(responses.len());

        for response in responses {
            response_tx.try_send(response).unwrap();
        }

        (response_tx, response_rx)
    }
}
