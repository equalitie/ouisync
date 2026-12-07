use super::{simulation::Simulation, *};
use crate::{
    network::debug_payload::DebugRequest,
    protocol::{
        Block,
        test_utils::{BlockState, Snapshot},
    },
};
use metrics::NoopRecorder;
use rand::{
    Rng, RngExt, SeedableRng,
    distr::{Bernoulli, Distribution, StandardUniform},
    rngs::StdRng,
    seq::SliceRandom,
};
use std::time::Duration;
use tokio::time;

// Test syncing while peers keep joining and leaving the swarm.
//
// Note: We need `tokio::test` here because the `RequestTracker` uses `DelayQueue` internaly which
// needs a tokio runtime.
#[tokio::test]
async fn dynamic_swarm() {
    crate::test_utils::init_log();

    let seed = rand::random();
    case(seed, 64, 4);

    fn case(seed: u64, max_blocks: usize, expected_peer_changes: usize) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut sim = Simulation::new();

        let num_blocks = rng.random_range(1..=max_blocks);
        let snapshot = Snapshot::generate(&mut rng, num_blocks);

        println!(
            "seed = {seed}, blocks = {}/{max_blocks}, expected_peer_changes = {expected_peer_changes}",
            snapshot.blocks().len()
        );

        let (tracker, mut tracker_worker) = build(TrafficMonitor::new(&NoopRecorder));

        // Action to perform on the set of peers.
        #[derive(Debug)]
        enum Action {
            // Insert a new peer
            Insert,
            // Remove a random peer
            Remove,
            // Keep the peer set intact
            Keep,
        }

        // Total number of simulation steps is the number of index nodes plus the number of blocks
        // in the snapshot. This is used to calculate the probability of the next action.
        let steps = 1 + snapshot.inner_count() + snapshot.leaf_count() + snapshot.blocks().len();

        for tick in 0.. {
            let _enter = tracing::info_span!("tick", message = tick).entered();

            // Generate the next action. The probability of `Insert` or `Remove` is chosen such that
            // the expected number of such actions in the simulation is equal to
            // `expected_peer_changes`. Both `Insert` and `Remove` have currently the same
            // probability.
            let action = if rng.random_range(0..steps) < expected_peer_changes {
                if rng.random() {
                    Action::Insert
                } else {
                    Action::Remove
                }
            } else {
                Action::Keep
            };

            match action {
                Action::Insert => {
                    sim.insert_peer(&mut rng, &tracker, snapshot.clone());
                }
                Action::Remove => {
                    if sim.peer_count() < 2 {
                        continue;
                    }

                    sim.remove_peer(&mut rng);
                }
                Action::Keep => {
                    if sim.peer_count() == 0 {
                        continue;
                    }
                }
            }

            let polled = sim.poll(&mut rng);

            if polled || matches!(action, Action::Remove) {
                tracker_worker.step();
            } else {
                break;
            }
        }

        sim.verify(&snapshot);
        assert_eq!(tracker_worker.requests().len(), 0);
    }
}

// Test syncing with multiple peers where no peer has all the blocks but every block is present in
// at least one peer.
#[tokio::test(start_paused = true)]
async fn missing_blocks() {
    crate::test_utils::init_log();

    let seed = rand::random();
    case(seed, 32, 4);

    fn case(seed: u64, max_blocks: usize, max_peers: usize) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut sim = Simulation::new();

        let num_blocks = rng.random_range(2..=max_blocks);
        let num_peers = rng.random_range(2..=max_peers);
        let (master_snapshot, peer_snapshots) =
            generate_snapshots_with_missing_blocks(&mut rng, num_peers, num_blocks);

        println!(
            "seed = {seed}, blocks = {num_blocks}/{max_blocks}, peers = {num_peers}/{max_peers}"
        );

        let (tracker, mut tracker_worker) = build(TrafficMonitor::new(&NoopRecorder));
        for snapshot in peer_snapshots {
            sim.insert_peer(&mut rng, &tracker, snapshot);
        }

        for tick in 0.. {
            let _enter = tracing::info_span!("tick", message = tick).entered();

            if sim.poll(&mut rng) {
                tracker_worker.step();
                tracker_worker.dump();
            } else {
                break;
            }
        }

        sim.verify(&master_snapshot);
        assert_eq!(tracker_worker.requests().cloned().collect::<Vec<_>>(), []);
    }
}

#[tokio::test(start_paused = true)]
async fn timeout() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));

    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();

    let preceding_request_key = MessageKey::RootNode(PublicKey::generate(&mut rng), 0);
    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    // Register the request with both clients.
    client_a.success(
        preceding_request_key,
        vec![CandidateRequest::new(request.clone())],
    );

    client_b.success(
        preceding_request_key,
        vec![CandidateRequest::new(request.clone())],
    );

    worker.step();

    // Only the first client gets the request.
    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_a.try_recv().map(|r| r.payload),
        Ok(request.clone())
    );

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_b.try_recv().map(|r| r.payload),
        Err(TryRecvError::Empty)
    );

    // Wait until the request timeout passes
    time::advance(DEFAULT_TIMEOUT + Duration::from_millis(1)).await;

    worker.step();

    // The first client timeouted so the second client now gets the request.
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx_b.try_recv().map(|r| r.payload), Ok(request));
}

#[tokio::test]
async fn drop_uncommitted_client() {
    crate::test_utils::init_log();

    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));

    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();

    let preceding_request_key = MessageKey::RootNode(PublicKey::generate(&mut rng), 0);
    let request = Request::ChildNodes(rng.random(), DebugRequest::start());
    let request_key = MessageKey::from(&request);

    for client in [&client_a, &client_b] {
        client.receive(preceding_request_key);
        client.success(
            preceding_request_key,
            vec![CandidateRequest::new(request.clone())],
        );
    }

    worker.step();

    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest::new(request.clone()))
    );

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    // Complete the request by the first client.
    client_a.receive(request_key);
    client_a.success(request_key, vec![]);
    worker.step();

    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest::new(Request::Idle))
    );

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    // Drop the first client without commiting.
    drop(client_a);
    worker.step();

    // The request falls back to the other client because although the request was completed, it
    // wasn't committed.
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx_b.try_recv(), Ok(PendingRequest::new(request)));
}

#[tokio::test]
async fn multiple_responses_to_identical_requests() {
    crate::test_utils::init_log();

    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client, mut request_rx) = tracker.new_client();

    let initial_request = Request::RootNode {
        writer_id: PublicKey::generate(&mut rng),
        cookie: 0,
        debug: DebugRequest::start(),
    };
    let followup_request = Request::ChildNodes(rng.random(), DebugRequest::start());

    // Send initial root node request
    client.initial(CandidateRequest::new(initial_request.clone()));
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(initial_request.clone()))
    );

    // Receive response to it
    let key = MessageKey::from(&initial_request);
    client.receive(key);
    client.success(key, vec![]);
    worker.step();

    // All reqests have been completed so the client is now considered idle.
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(Request::Idle))
    );
    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    // do not commmit yet

    // Receive another response, this time unsolicited, which has the same key but different
    // followups than the one received previously.
    let key = MessageKey::from(&initial_request);
    client.receive(key);
    client.success(key, vec![CandidateRequest::new(followup_request.clone())]);
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(followup_request))
    );
    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    // TODO: test these cases as well:
    // - the initial request gets committed, but remains tracked because it has in-flight followups.
    // - the responses are received by different clients
}

#[tokio::test]
async fn suspend_resume() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));

    let (client, mut request_rx) = tracker.new_client();
    worker.step();

    let preceding_request_key = MessageKey::ChildNodes(rng.random());
    let request = Request::Block(rng.random(), DebugRequest::start());
    let request_key = MessageKey::from(&request);

    client.receive(preceding_request_key);
    client.success(
        preceding_request_key,
        vec![CandidateRequest::new(request.clone()).suspended()],
    );
    worker.step();

    assert_eq!(
        request_rx.try_recv().map(|r| r.payload),
        Err(TryRecvError::Empty)
    );

    client.resume(request_key, RequestVariant::default());
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx.try_recv().map(|r| r.payload), Ok(request));
}

mod duplicate_request_with_different_variant_on_the_same_client {
    use super::*;

    #[tokio::test]
    async fn in_flight() {
        case(|_client, _request_key| (), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn received() {
        case(
            |client, request_key| client.receive(request_key),
            Err(TryRecvError::Empty),
        );
    }

    #[tokio::test]
    async fn complete() {
        case(
            |client, request_key| {
                client.receive(request_key);
                client.success(request_key, vec![]);
            },
            Ok(PendingRequest::new(Request::Idle)),
        );
    }

    #[tokio::test]
    async fn committed() {
        case(
            |client, request_key| {
                client.receive(request_key);
                client.success(request_key, vec![]);
                client.new_committer().commit();
            },
            Ok(PendingRequest::new(Request::Idle)),
        );
    }

    #[tokio::test]
    async fn cancelled() {
        case(
            |client, request_key| {
                client.receive(request_key);
                client.failure(request_key);
            },
            Ok(PendingRequest::new(Request::Idle)),
        );
    }

    fn case<F>(step: F, expect: Result<PendingRequest, TryRecvError>)
    where
        F: FnOnce(&RequestTrackerClient, MessageKey),
    {
        crate::test_utils::init_log();

        let mut rng = StdRng::seed_from_u64(0);
        let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
        let (client, mut request_rx) = tracker.new_client();
        worker.step();

        let preceding_request_key = MessageKey::RootNode(PublicKey::generate(&mut rng), 0);

        let request = Request::ChildNodes(rng.random(), DebugRequest::start());
        let variant_0 = RequestVariant::new(MultiBlockPresence::None, MultiBlockPresence::None);
        let variant_1 = RequestVariant::new(MultiBlockPresence::None, MultiBlockPresence::Full);

        client.receive(preceding_request_key);
        client.success(
            preceding_request_key,
            vec![CandidateRequest::new(request.clone()).variant(variant_0)],
        );
        worker.step();

        assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
        worker.step();
        assert_eq!(
            request_rx.try_recv(),
            Ok(PendingRequest::new(request.clone()).variant(variant_0)),
        );

        step(&client, MessageKey::from(&request));
        worker.step();

        assert_eq!(request_rx.try_recv(), expect);

        client.receive(preceding_request_key);
        client.success(
            preceding_request_key,
            vec![CandidateRequest::new(request.clone()).variant(variant_1)],
        );
        worker.step();

        assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
        worker.step();
        assert_eq!(
            request_rx.try_recv(),
            Ok(PendingRequest::new(request.clone()).variant(variant_1)),
        );
    }
}

#[tokio::test]
async fn choke_before_request() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.choke();
    client_a.initial(CandidateRequest::new(request.clone()));
    client_b.initial(CandidateRequest::new(request.clone()));
    worker.step();

    // The first client is choked so the request is sent to the second one.
    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_b.try_recv(),
        Ok(PendingRequest {
            payload: request,
            variant: RequestVariant::default()
        })
    );
}

#[tokio::test]
async fn choke_after_request() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.initial(CandidateRequest::new(request.clone()));
    client_b.initial(CandidateRequest::new(request.clone()));
    worker.step();

    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest {
            payload: request.clone(),
            variant: RequestVariant::default()
        })
    );

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    client_a.choke();
    worker.step();

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_b.try_recv(),
        Ok(PendingRequest {
            payload: request,
            variant: RequestVariant::default()
        })
    );
}

#[tokio::test]
async fn unchoke() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client, mut request_rx) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client.choke();
    client.initial(CandidateRequest::new(request.clone()));
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    client.unchoke();
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest {
            payload: request,
            variant: RequestVariant::default()
        })
    );
}

#[tokio::test]
async fn repeated_unchoke_does_not_queue_duplicates() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client, mut request_rx) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client.initial(CandidateRequest::new(request.clone()));
    worker.step();

    // The request is queued but not yet received (e.g. the receiver waits for a permit) while the
    // peer's choker keeps cycling.
    for _ in 0..100 {
        client.choke();
        client.unchoke();
        worker.step();
    }

    assert_eq!(request_rx.event_rx.len(), 1);
    assert_eq!(drain(&mut worker, &mut request_rx), [request]);
}

// Same as `repeated_unchoke_does_not_queue_duplicates` but the request keeps returning to `Ready`
// because another peer picks it up and then gets choked. The queued flag must survive the request
// leaving the `Ready` state, otherwise every such cycle queues another duplicate.
#[tokio::test]
async fn choke_cycles_of_other_sender_do_not_queue_duplicates() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.initial(CandidateRequest::new(request.clone()));
    client_b.initial(CandidateRequest::new(request.clone()));
    worker.step();

    // `a` doesn't receive its events (e.g. it waits for a permit) while `b` keeps picking the
    // request up and getting choked, which puts the request back to `Ready`.
    for _ in 0..100 {
        loop {
            match request_rx_b.try_recv() {
                Ok(_) => break,
                Err(TryRecvError::InProgress) => worker.step(),
                Err(error) => panic!("unexpected error: {error:?}"),
            }
        }

        client_b.choke();
        worker.step();
        client_b.unchoke();
        worker.step();
    }

    assert_eq!(request_rx_a.event_rx.len(), 1);
    assert_eq!(drain(&mut worker, &mut request_rx_a), [request]);
}

#[tokio::test]
async fn fallback_after_unchoke() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));

    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.initial(CandidateRequest::new(request.clone()));

    client_b.choke();
    client_b.initial(CandidateRequest::new(request.clone()));

    worker.step();

    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest {
            payload: request.clone(),
            variant: RequestVariant::default()
        })
    );

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    client_a.failure(MessageKey::from(&request));
    worker.step();

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    client_b.unchoke();
    worker.step();

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_b.try_recv(),
        Ok(PendingRequest {
            payload: request.clone(),
            variant: RequestVariant::default()
        })
    );
}

#[tokio::test]
async fn idle_after_success_by_same_client() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client, mut request_rx) = tracker.new_client();
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client.initial(CandidateRequest::new(request.clone()));
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest {
            payload: request.clone(),
            variant: RequestVariant::default()
        })
    );
    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    let key = MessageKey::from(&request);
    client.receive(key);
    client.success(key, vec![]);
    worker.step();

    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(Request::Idle)),
    );
}

#[tokio::test]
async fn idle_after_success_by_other_client() {
    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();
    worker.step();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.initial(CandidateRequest::new(request.clone()));
    client_b.initial(CandidateRequest::new(request.clone()));
    worker.step();

    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest {
            payload: request.clone(),
            variant: RequestVariant::default()
        })
    );
    assert_eq!(request_rx_a.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    let key = MessageKey::from(&request);
    client_a.receive(key);
    client_a.success(key, vec![]);
    worker.step();

    // A is the sender so they become idle immediatelly after the request's been completed.
    assert_eq!(
        request_rx_a.try_recv(),
        Ok(PendingRequest::new(Request::Idle))
    );

    // B is only a waiter so they become idle only after the request's been commited.
    assert_eq!(request_rx_b.try_recv(), Err(TryRecvError::Empty));

    client_a.new_committer().commit();
    worker.step();

    assert_eq!(
        request_rx_b.try_recv(),
        Ok(PendingRequest::new(Request::Idle))
    );
}

#[tokio::test]
async fn idle_after_failure() {
    crate::test_utils::init_log();

    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client, mut request_rx) = tracker.new_client();

    let request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client.initial(CandidateRequest::new(request.clone()));
    worker.step();

    assert_eq!(request_rx.try_recv(), Err(TryRecvError::InProgress));
    worker.step();
    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(request.clone()))
    );
    assert_eq!(request_rx.try_recv(), Err(TryRecvError::Empty));

    let key = MessageKey::from(&request);
    client.receive(key);
    client.failure(key);
    worker.step();

    assert_eq!(
        request_rx.try_recv(),
        Ok(PendingRequest::new(Request::Idle))
    );
}

#[tokio::test(start_paused = true)]
async fn in_flight_with_children() {
    crate::test_utils::init_log();

    // Create a node in in-flight state which has children. It's a rare corner case but still
    // possible.

    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
    let (client_a, _request_rx_a) = tracker.new_client();
    let (client_b, _request_rx_b) = tracker.new_client();

    let writer_id = PublicKey::generate(&mut rng);

    let root_request_0 = Request::RootNode {
        writer_id,
        cookie: 0,
        debug: DebugRequest::start(),
    };
    let root_key_0 = MessageKey::from(&root_request_0);

    let root_request_1 = Request::RootNode {
        writer_id,
        cookie: 1,
        debug: DebugRequest::start(),
    };
    let root_key_1 = MessageKey::from(&root_request_1);

    let child_request = Request::ChildNodes(rng.random(), DebugRequest::start());

    client_a.initial(CandidateRequest::new(root_request_0));
    client_b.initial(CandidateRequest::new(root_request_1.clone()));
    client_a.success(
        root_key_0,
        vec![CandidateRequest::new(child_request.clone())],
    );
    client_b.success(
        root_key_1,
        vec![CandidateRequest::new(child_request.clone())],
    );
    worker.step();

    // Drop
    drop(client_b);
    worker.step();

    let (client_b, _request_rx_b) = tracker.new_client();
    client_b.initial(CandidateRequest::new(root_request_1));
    worker.step();

    // Complete and commit the child node.
    client_a.success(MessageKey::from(&child_request), vec![]);
    client_a.new_committer().commit();
    worker.step();

    // Drop the second client. This should cancel the timeout on the second root node (by cancelling
    // the node itself).
    drop(client_b);

    // Ensure the timeout has been cancelled. If it hasn't then this would cause panic because the
    // client associated with the timeout has been dropped.
    time::advance(DEFAULT_TIMEOUT + Duration::from_millis(1)).await;
    worker.step();
}

// A request can have multiple children that request the same node but with different variants
// (e.g., when the node's block presence changed between two responses to the request). When a
// client which tracks one such child gets the parent request again, updating the other child
// replaces the tracked one, which removes it if the client was the only one tracking it. The
// removed child must then be skipped instead of updated.
//
//         p
//       /   \
//     x0     x1       (same node, different variants)
//     |      |
//     b      a        (`x0` tracked by `b`, `x1` tracked by `a`)
//
// The child would be removed only when the other variant is updated first and the order in which
// the children are visited is not deterministic, so use multiple such pairs.
#[tokio::test]
async fn update_request_with_children_of_different_variants() {
    crate::test_utils::init_log();

    let mut rng = StdRng::seed_from_u64(0);
    let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));

    let variant_0 = RequestVariant::new(MultiBlockPresence::None, MultiBlockPresence::None);
    let variant_1 = RequestVariant::new(MultiBlockPresence::None, MultiBlockPresence::Full);

    let preceding_request_key = MessageKey::ChildNodes(rng.random());
    let parent_request = Request::ChildNodes(rng.random(), DebugRequest::start());
    let parent_request_key = MessageKey::from(&parent_request);

    let (children_0, children_1): (Vec<_>, Vec<_>) = (0..16)
        .map(|_| {
            let request = Request::ChildNodes(rng.random(), DebugRequest::start());

            (
                CandidateRequest::new(request.clone()).variant(variant_0),
                CandidateRequest::new(request).variant(variant_1),
            )
        })
        .unzip();

    let (client_a, mut request_rx_a) = tracker.new_client();
    let (client_b, mut request_rx_b) = tracker.new_client();
    client_a.unchoke();
    client_b.unchoke();

    // `a` requests the parent and receives a response with the first variant of the children.
    client_a.initial(CandidateRequest::new(parent_request.clone()));
    drain(&mut worker, &mut request_rx_a);
    client_a.receive(parent_request_key);
    client_a.success(parent_request_key, children_0.clone());
    worker.step();

    // `b` starts tracking the first variant of the children too.
    for child in &children_0 {
        client_b.initial(child.clone());
    }
    drain(&mut worker, &mut request_rx_b);

    // `a` receives another response to the parent, this time with the second variant of the
    // children. This makes `b` the only one tracking the first variant.
    client_a.receive(parent_request_key);
    client_a.success(parent_request_key, children_1);
    drain(&mut worker, &mut request_rx_a);

    // `b` gets the parent as a followup of some other request.
    client_b.receive(preceding_request_key);
    client_b.success(
        preceding_request_key,
        vec![CandidateRequest::new(parent_request)],
    );
    worker.step();

    fn drain(worker: &mut Worker, request_rx: &mut RequestTrackerReceiver) {
        loop {
            worker.step();

            match request_rx.try_recv() {
                Ok(_) | Err(TryRecvError::InProgress) => continue,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }
}

// TODO: test idle after failures

// A block request is in flight to a peer which then leaves. Another peer has the same snapshot
// and so could provide the block. That peer must end up requesting either the parent node (the
// one whose response produced the block request) or the block itself, otherwise the block is never
// received.
//
//     root_a   root_b     (root node responses from peer `a` and peer `b`)
//         \     /
//           p             (child nodes request, completed and committed by `a`)
//           |
//           x             (block request, in flight to `a`)
//
mod sender_of_in_flight_block_leaves {
    use std::slice;

    use super::*;

    #[tokio::test]
    async fn other_peer_responds_before_with_same_variant() {
        case(Order::OtherPeerFirst, false).await
    }

    #[tokio::test]
    async fn other_peer_responds_before_with_different_variant() {
        case(Order::OtherPeerFirst, true).await
    }

    #[tokio::test]
    async fn other_peer_responds_after_with_same_variant() {
        case(Order::SenderLeavesFirst, false).await
    }

    #[tokio::test]
    async fn other_peer_responds_after_with_different_variant() {
        case(Order::SenderLeavesFirst, true).await
    }

    enum Order {
        // The other peer's root node response arrives before the sender leaves.
        OtherPeerFirst,
        // The sender leaves before the other peer's root node response arrives.
        SenderLeavesFirst,
    }

    async fn case(order: Order, different_variants: bool) {
        crate::test_utils::init_log();

        let mut rng = StdRng::seed_from_u64(0);
        let (tracker, mut worker) = build(TrafficMonitor::new(&NoopRecorder));
        let (client_a, mut request_rx_a) = tracker.new_client();
        let (client_b, mut request_rx_b) = tracker.new_client();

        let writer_id = PublicKey::generate(&mut rng);
        let root_key_a = MessageKey::RootNode(writer_id, 0);
        let root_key_b = MessageKey::RootNode(writer_id, 1);
        let parent_request = Request::ChildNodes(rng.random(), DebugRequest::start());
        let parent_key = MessageKey::from(&parent_request);
        let block_request = Request::Block(rng.random(), DebugRequest::start());
        let block_key = MessageKey::from(&block_request);

        // The variant of the parent request depends on the block presence of the peer it's sent
        // to.
        let variant_a = RequestVariant(1);
        let variant_b = if different_variants {
            RequestVariant(2)
        } else {
            variant_a
        };

        // Peer `a` sends its root node which leads to the parent request.
        client_a.receive(root_key_a);
        client_a.success(
            root_key_a,
            vec![CandidateRequest::new(parent_request.clone()).variant(variant_a)],
        );
        worker.step();
        assert_eq!(
            drain(&mut worker, &mut request_rx_a),
            slice::from_ref(&parent_request)
        );

        // The response to the parent request offers the block. Commit it.
        client_a.receive(parent_key);
        client_a.success(
            parent_key,
            vec![CandidateRequest::new(block_request.clone()).suspended()],
        );
        client_a.new_committer().commit();
        worker.step();

        // The block becomes required, so request it from `a`.
        client_a.resume(block_key, RequestVariant::default());
        worker.step();
        assert_eq!(
            drain(&mut worker, &mut request_rx_a),
            slice::from_ref(&block_request)
        );

        let mut requests_b = Vec::new();

        let mut other_peer_responds = |worker: &mut Worker, requests_b: &mut Vec<Request>| {
            // Peer `b` sends its root node which leads to the same parent request.
            client_b.receive(root_key_b);
            client_b.success(
                root_key_b,
                vec![CandidateRequest::new(parent_request.clone()).variant(variant_b)],
            );
            client_b.new_committer().commit();
            worker.step();
            requests_b.extend(drain(worker, &mut request_rx_b));
        };

        match order {
            Order::OtherPeerFirst => {
                other_peer_responds(&mut worker, &mut requests_b);
                drop(client_a);
                worker.step();
            }
            Order::SenderLeavesFirst => {
                drop(client_a);
                worker.step();
                other_peer_responds(&mut worker, &mut requests_b);
            }
        }

        requests_b.extend(drain(&mut worker, &mut request_rx_b));

        // Peer `b` must have requested either the parent node or the block.
        assert!(
            requests_b.contains(&parent_request) || requests_b.contains(&block_request),
            "peer `b` requested neither the parent node nor the block (requests: {requests_b:?})"
        );
    }
}

// Receive all currently pending requests of a client, ignoring `Idle`.
fn drain(worker: &mut Worker, request_rx: &mut RequestTrackerReceiver) -> Vec<Request> {
    let mut requests = Vec::new();

    loop {
        match request_rx.try_recv() {
            Ok(request) => match request.payload {
                Request::Idle => (),
                payload => requests.push(payload),
            },
            Err(TryRecvError::InProgress) => worker.step(),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }

    requests
}

/// Generate `count + 1` copies of the same snapshot. The first one will have all the blocks present
/// (the "master copy"). The remaining ones will have some blocks missing but in such a way that
/// every block is present in at least one of the snapshots.
fn generate_snapshots_with_missing_blocks(
    mut rng: &mut impl Rng,
    count: usize,
    num_blocks: usize,
) -> (Snapshot, Vec<Snapshot>) {
    let all_blocks: Vec<(Hash, Block)> =
        rng.sample_iter(StandardUniform).take(num_blocks).collect();

    let mut partial_block_sets = Vec::with_capacity(count);
    partial_block_sets.resize_with(count, || Vec::with_capacity(num_blocks));

    // Every block is present in one snapshot and has a 50% (1:2) chance of being present in any of
    // the other shapshots respectively.
    let bernoulli = Bernoulli::from_ratio(1, 2).unwrap();

    let mut batch = Vec::with_capacity(count);

    for (locator, block) in &all_blocks {
        // Poor man's Binomial distribution
        let num_present = 1 + (1..count).filter(|_| bernoulli.sample(&mut rng)).count();
        let num_missing = count - num_present;

        batch.extend(
            iter::repeat(block.clone())
                .map(BlockState::Present)
                .take(num_present)
                .chain(
                    iter::repeat(block.id)
                        .map(BlockState::Missing)
                        .take(num_missing),
                ),
        );
        batch.shuffle(&mut rng);

        for (index, block) in batch.drain(..).enumerate() {
            partial_block_sets[index].push((*locator, block));
        }
    }

    (
        Snapshot::from_present_blocks(all_blocks),
        partial_block_sets
            .into_iter()
            .map(Snapshot::from_blocks)
            .collect(),
    )
}
