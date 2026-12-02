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
use ouisync::{Network, PeerAddr, repository_info_hash};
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
