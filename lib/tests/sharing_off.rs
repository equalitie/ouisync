//! Tests of what network activity remains after a repository stops being shared.
//!
//! "Stop sharing" here means dropping the repository's `Registration`, which is what
//! `repository_set_sync_enabled(false)` in the service does. The tests use a local DHT bootstrap
//! node so they don't touch the public DHT.

#[macro_use]
mod common;

use self::common::{
    DEFAULT_REPO, Env, Proto, actor, dht::TestDhtContacts, test_timeout, with_test_timeout,
};
use btdht::{InfoHash, MainlineDht};
use futures_util::StreamExt;
use ouisync::{MIN_DHT_ANNOUNCE_DELAY, Network, PeerAddr, repository_info_hash};
use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, time};

// After the repository stops being shared, its DHT lookup is cancelled. Peers found by that lookup
// should then no longer be dialled.
#[test]
fn dht_peer_dialling_stops_after_sync_disabled() {
    let mut env = Env::new();

    env.actor("alice", async move {
        let (_bootstrap, bootstrap_addr) = start_bootstrap_node().await;
        let network = create_dht_network(bootstrap_addr).await;
        let (repo, reg) = actor::create_linked_repo(DEFAULT_REPO, &network).await;
        let info_hash = repository_info_hash(repo.secrets().id());

        // A peer which is announced on the DHT but never responds.
        let dead_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dead_addr = dead_socket.local_addr().unwrap();
        announce_fake_peer(bootstrap_addr, info_hash, dead_addr.port()).await;

        reg.set_dht_enabled(true);
        wait_for_peer(&network, PeerAddr::Quic(dead_addr), true).await;

        drop(reg);

        // Simulated time so the test doesn't take as long as the retry intervals.
        time::pause();
        with_test_timeout(
            Duration::from_hours(1),
            wait_for_peer(&network, PeerAddr::Quic(dead_addr), false),
        )
        .await;
    });
}

// When two repositories find the same peer via DHT, only the first one's connection task dials it
// (the second one sees the peer already reserved by the same source). After the first repository
// stops being shared, the peer should still be dialled for the second one, without waiting for the
// second repository's next DHT round.
#[test]
fn dht_peer_dialling_continues_for_other_repo_after_sync_disabled() {
    let mut env = Env::new();

    env.actor("alice", async move {
        let (_bootstrap, bootstrap_addr) = start_bootstrap_node().await;
        let network = create_dht_network(bootstrap_addr).await;
        let (repo_a, reg_a) = actor::create_linked_repo("a", &network).await;
        let (repo_b, reg_b) = actor::create_linked_repo("b", &network).await;
        let info_hash_a = repository_info_hash(repo_a.secrets().id());
        let info_hash_b = repository_info_hash(repo_b.secrets().id());

        // A peer which is announced on the DHT for both repos but never responds.
        let dead_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dead_addr = dead_socket.local_addr().unwrap();
        announce_fake_peer(bootstrap_addr, info_hash_a, dead_addr.port()).await;
        announce_fake_peer(bootstrap_addr, info_hash_b, dead_addr.port()).await;

        // Make sure repo `a` is the one whose connection task dials the peer.
        reg_a.set_dht_enabled(true);
        wait_for_peer(&network, PeerAddr::Quic(dead_addr), true).await;

        // This lookup shares the DHT search with repo `b`, so when it yields the peer, the
        // connection task for repo `b` has been spawned too.
        let mut lookup_b = network.dht_lookup(info_hash_b, false);
        reg_b.set_dht_enabled(true);

        time::timeout(test_timeout(), async {
            while lookup_b.next().await != Some(PeerAddr::Quic(dead_addr)) {}
        })
        .await
        .unwrap();

        // Repo `b`'s current DHT round ends after this, and its next one (which would find the peer
        // again) starts at least `MIN_DHT_ANNOUNCE_DELAY` after that.
        let found_at = time::Instant::now();

        drop(reg_a);

        // Simulated time so the test doesn't take as long as the retry intervals. Check as late as
        // possible before repo `b`'s next DHT round, which gives repo `a`'s connection task the
        // most time to notice the peer is no longer seen and stop.
        time::pause();
        time::sleep_until(found_at + MIN_DHT_ANNOUNCE_DELAY - Duration::from_secs(1)).await;

        assert!(
            network.peer_info(PeerAddr::Quic(dead_addr)).is_some(),
            "peer no longer dialled for repo b"
        );
    });
}

// Removing a user-provided peer and adding it again while the connection task for the old one is
// still running. The new task sees the peer already reserved by the same source. After the old
// task stops, the peer should still be dialled.
#[test]
fn user_provided_peer_dialled_after_remove_and_add() {
    let mut env = Env::new();

    env.actor("alice", async move {
        let network = actor::create_network(Proto::Quic).await;

        // A peer which never responds.
        let dead_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dead_addr = PeerAddr::Quic(dead_socket.local_addr().unwrap());

        network.add_user_provided_peer(&dead_addr);
        wait_for_peer(&network, dead_addr, true).await;

        network.remove_user_provided_peer(&dead_addr);
        network.add_user_provided_peer(&dead_addr);

        // Simulated time so the test doesn't take as long as the retry intervals. Nothing adds the
        // peer again, so there is no upper bound on how long to wait. Use one well above the time
        // the old connection task needs to notice the peer has been removed and stop.
        time::pause();
        time::sleep(Duration::from_secs(10 * 60)).await;

        assert!(
            network.peer_info(dead_addr).is_some(),
            "re-added peer not dialled"
        );
    });
}

async fn start_bootstrap_node() -> (MainlineDht, SocketAddr) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let dht = MainlineDht::builder()
        .set_read_only(false)
        .start(socket)
        .unwrap();

    (dht, addr)
}

async fn create_dht_network(dht_contact: SocketAddr) -> Network {
    let network = Network::builder()
        .runtime_id(actor::runtime_id())
        .dht_contacts(Arc::new(TestDhtContacts::new([dht_contact])))
        .build();
    network.set_local_dht_enabled(true);
    network.set_dht_routers(HashSet::new());
    actor::bind(&network, Proto::Quic).await;

    network
}

// Announces `port` on the localhost for the given info hash, using a separate DHT node.
async fn announce_fake_peer(bootstrap_addr: SocketAddr, info_hash: InfoHash, port: u16) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let dht = MainlineDht::builder()
        .add_node(bootstrap_addr)
        .set_read_only(false)
        .set_announce_port(port)
        .start(socket)
        .unwrap();

    assert!(dht.bootstrapped().await);

    // The announce happens at the end of the search.
    dht.search(info_hash, true).for_each(|_| async {}).await;
}

async fn wait_for_peer(network: &Network, addr: PeerAddr, known: bool) {
    time::timeout(test_timeout(), async {
        let mut rx = network.subscribe();

        while network.peer_info(addr).is_some() != known {
            rx.recv().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timeout waiting for peer {addr} to be {}",
            if known { "known" } else { "forgotten" }
        )
    })
}
