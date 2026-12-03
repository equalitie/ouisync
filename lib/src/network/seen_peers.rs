//! When a peer is found using some discovery mechanisms (local discovery, DHT, PEX, ...), the
//! networking code will try to connect to it. However, if connecting to the peer fails we would
//! like to keep trying to connect to it again. On one hand we don't want to keep trying to connect
//! to the peer indefinitely, but on the other hand we also don't want to wait until the next time
//! the discovery mechanism finds the peer (which may be more than 10 minutes).
//!
//! This code solves the problem by giving the networking code a `SeenPeer` structure that
//! dereferences to `Some(PeerAddr)` for as long as the discovery mechanism "thinks" the peer
//! is still available, and to `None` once the mechanism hasn't seen the peer for a while or once
//! the mechanism stops (all its `SeenPeers` handles are dropped).

use super::PeerAddr;
use deadlock::BlockingRwLock;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{Arc, Weak},
};
use tokio::sync::watch;

// When a peer has not been seen after this many rounds, it'll be removed.
const REMOVE_AFTER_ROUND_COUNT: u64 = 2;

#[derive(Clone)]
pub(crate) struct SeenPeers {
    inner: Arc<BlockingRwLock<SeenPeersInner>>,
}

impl SeenPeers {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(BlockingRwLock::new(SeenPeersInner::new())),
        }
    }

    pub(crate) fn start_new_round(&self) {
        self.inner.write().unwrap().start_new_round()
    }

    pub(crate) fn insert(&self, peer: PeerAddr) -> Option<SeenPeer> {
        self.inner.write().unwrap().insert(peer, &self.inner)
    }

    pub(crate) fn remove(&self, peer: &PeerAddr) {
        self.inner.write().unwrap().remove(peer)
    }
}

type RoundId = u64;
type RefCount = usize;
type Generation = u64;

struct SeenPeersInner {
    current_round_id: RoundId,
    next_generation: Generation,
    peers: HashMap<PeerAddr, PeerEntry>,
    rounds: HashMap<RoundId, HashSet<PeerAddr>>,
}

impl SeenPeersInner {
    fn new() -> Self {
        Self {
            current_round_id: 0,
            next_generation: 0,
            peers: HashMap::default(),
            rounds: HashMap::default(),
        }
    }

    fn start_new_round(&mut self) {
        use std::collections::hash_map::Entry;

        self.current_round_id += 1;
        self.rounds.retain(|round, peers| {
            let is_old = round + REMOVE_AFTER_ROUND_COUNT < self.current_round_id;

            if is_old {
                for peer in peers.iter() {
                    let mut entry = match self.peers.entry(*peer) {
                        Entry::Occupied(entry) => entry,
                        Entry::Vacant(_) => unreachable!(),
                    };

                    let PeerEntry {
                        ref_count: rc,
                        rounds,
                        ..
                    } = entry.get_mut();
                    rounds.remove(round);

                    if *rc == 0 && rounds.is_empty() {
                        entry.remove();
                    }
                }
            }

            !is_old
        });
    }

    /// Returns `Some(SeenPeer)` if the peer has not been seen in the last
    /// REMOVE_AFTER_ROUND_COUNT rounds.
    fn insert(
        &mut self,
        addr: PeerAddr,
        ext: &Arc<BlockingRwLock<SeenPeersInner>>,
    ) -> Option<SeenPeer> {
        let round = self.rounds.entry(self.current_round_id).or_default();

        if !round.insert(addr) {
            // Already in current round
            return None;
        };

        let next_generation = &mut self.next_generation;

        let PeerEntry {
            ref_count: rc,
            rounds,
            is_seen_tx,
            generation,
        } = self.peers.entry(addr).or_insert_with(|| {
            let generation = *next_generation;
            *next_generation += 1;

            PeerEntry {
                ref_count: 0,
                rounds: HashSet::default(),
                is_seen_tx: watch::channel(()).0,
                generation,
            }
        });

        let is_new = rounds.is_empty();

        // Assert because we checked above that it's not in `self.rounds`, so it must not have been
        // in `self.peers[addr].1` either.
        assert!(rounds.insert(self.current_round_id));

        if !is_new {
            // Already in one of the other rounds.
            return None;
        }

        *rc += 1;

        Some(SeenPeer {
            addr,
            seen_peers: Arc::downgrade(ext),
            is_seen_rx: is_seen_tx.subscribe(),
            generation: *generation,
        })
    }

    // Returns the entry for the given `SeenPeer`, or `None` if it has been removed by
    // `SeenPeers::remove` (possibly replaced by a new entry for the same address since).
    fn entry_for(&self, peer: &SeenPeer) -> Option<&PeerEntry> {
        self.peers
            .get(&peer.addr)
            .filter(|entry| entry.generation == peer.generation)
    }

    fn entry_for_mut(&mut self, peer: &SeenPeer) -> Option<&mut PeerEntry> {
        self.peers
            .get_mut(&peer.addr)
            .filter(|entry| entry.generation == peer.generation)
    }

    fn remove(&mut self, addr: &PeerAddr) {
        self.rounds.retain(|_round_id, peers| {
            peers.remove(addr);
            !peers.is_empty()
        });

        self.peers.remove(addr);
    }
}

struct PeerEntry {
    ref_count: RefCount,
    rounds: HashSet<RoundId>,
    // Droping `self` will cause `on_unseen` to complete.
    is_seen_tx: watch::Sender<()>,
    generation: Generation,
}

pub(crate) struct SeenPeer {
    addr: PeerAddr,
    // Weak so that dropping the last `SeenPeers` handle drops all the entries, which marks all
    // peers as unseen.
    seen_peers: Weak<BlockingRwLock<SeenPeersInner>>,
    is_seen_rx: watch::Receiver<()>,
    // Identifies the entry this `SeenPeer` belongs to. When the peer is removed using
    // `SeenPeers::remove` (which, unlike expiry, drops the entry even while `SeenPeer`s for it
    // exist) and later inserted again, the new entry gets a new generation and the `SeenPeer`s of
    // the old one stay unseen forever, even though their address is seen again.
    //
    // It would be nice if the old `SeenPeer`s became seen again in that case, but their
    // `on_unseen` has already completed (the removal dropped the `is_seen_tx` they are subscribed
    // to) and can't be undone, so `addr_if_seen` returning `Some` would contradict it. The old
    // `SeenPeer`s are also not counted in the new entry's `ref_count`, so they must not touch it
    // when cloned or dropped.
    //
    // Note this applies only to removal. When a peer expires because it hasn't been seen for some
    // rounds, its entry is kept while any `SeenPeer`s for it exist (only its rounds are cleared), so
    // `on_unseen` doesn't complete and those `SeenPeer`s become seen again when the peer is.
    generation: Generation,
}

impl SeenPeer {
    pub(crate) fn initial_addr(&self) -> &PeerAddr {
        &self.addr
    }

    pub(crate) fn addr_if_seen(&self) -> Option<&PeerAddr> {
        let seen_peers = self.seen_peers.upgrade()?;
        let lock = seen_peers.read().unwrap();
        lock.entry_for(self).and_then(|PeerEntry { rounds, .. }| {
            if rounds.is_empty() {
                None
            } else {
                Some(&self.addr)
            }
        })
    }

    pub(crate) async fn on_unseen(&self) {
        while self.is_seen_rx.clone().changed().await.is_ok() {}
    }
}

impl Clone for SeenPeer {
    fn clone(&self) -> Self {
        if let Some(seen_peers) = self.seen_peers.upgrade() {
            let mut seen_peers = seen_peers.write().unwrap();

            // The entry is missing if it's been removed by the `SeenPeers::remove` function.
            if let Some(entry) = seen_peers.entry_for_mut(self) {
                entry.ref_count += 1;
            }
        }

        Self {
            addr: self.addr,
            seen_peers: self.seen_peers.clone(),
            is_seen_rx: self.is_seen_rx.clone(),
            generation: self.generation,
        }
    }
}

impl PartialEq for SeenPeer {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && Weak::ptr_eq(&self.seen_peers, &other.seen_peers)
    }
}

impl Eq for SeenPeer {}

impl fmt::Debug for SeenPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeenPeer")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl Drop for SeenPeer {
    fn drop(&mut self) {
        use std::collections::hash_map::Entry;

        let Some(seen_peers) = self.seen_peers.upgrade() else {
            // All `SeenPeers` handles have been dropped.
            return;
        };
        let mut seen_peers = seen_peers.write().unwrap();

        let mut peers_entry = match seen_peers.peers.entry(self.addr) {
            Entry::Occupied(entry) if entry.get().generation == self.generation => entry,
            // Removed by the `SeenPeers::remove` function (and possibly inserted again since, with
            // a new generation).
            Entry::Occupied(_) | Entry::Vacant(_) => return,
        };

        let PeerEntry { ref_count: rc, .. } = peers_entry.get_mut();
        *rc -= 1;

        if *rc == 0 {
            let PeerEntry { rounds, .. } = peers_entry.remove();

            for round in rounds.iter() {
                let mut rounds_entry = match seen_peers.rounds.entry(*round) {
                    Entry::Occupied(entry) => entry,
                    Entry::Vacant(_) => unreachable!(),
                };
                let peers = rounds_entry.get_mut();
                assert!(peers.remove(&self.addr));
                if peers.is_empty() {
                    rounds_entry.remove();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::{
        mem,
        net::Ipv4Addr,
        panic::{self, AssertUnwindSafe},
    };

    #[test]
    fn sanity_checks() {
        let seen_peers = SeenPeers::new();
        let peer_addr = PeerAddr::Quic((Ipv4Addr::LOCALHOST, 1234).into());
        let peer = seen_peers.insert(peer_addr).unwrap();

        assert!(seen_peers.insert(peer_addr).is_none());

        drop(peer);

        let peer = seen_peers.insert(peer_addr).unwrap();

        for _ in 0..(REMOVE_AFTER_ROUND_COUNT + 1) {
            assert!(peer.addr_if_seen().is_some());
            seen_peers.start_new_round();
        }

        assert!(peer.addr_if_seen().is_none());

        let peer = seen_peers.insert(peer_addr).unwrap();

        seen_peers.start_new_round();
        // Inserted, but it's not new, so None is returned.
        assert!(seen_peers.insert(peer_addr).is_none());

        seen_peers.start_new_round();
        assert!(peer.addr_if_seen().is_some());

        seen_peers.start_new_round();
        assert!(peer.addr_if_seen().is_some());

        seen_peers.start_new_round();
        assert!(peer.addr_if_seen().is_none());

        let _peer = seen_peers.insert(peer_addr).unwrap();
    }

    // When a discovery mechanism stops (e.g. a repository's DHT lookup ends because the repository
    // is no longer shared), it no longer starts new rounds, so its peers would never expire. The
    // networking code keeps trying to connect to a peer for as long as it's seen, so without this
    // the peers would be dialled indefinitely.
    #[test]
    fn unseen_when_all_handles_dropped() {
        let seen_peers = SeenPeers::new();
        let peer_addr = PeerAddr::Quic((Ipv4Addr::LOCALHOST, 1234).into());
        let peer = seen_peers.insert(peer_addr).unwrap();
        let peer_clone = peer.clone();

        // Dropping one handle while another one still exists keeps the peer seen.
        let seen_peers_clone = seen_peers.clone();
        drop(seen_peers);

        assert!(peer.addr_if_seen().is_some());
        assert!(peer.on_unseen().now_or_never().is_none());

        // Dropping the last handle makes the peer unseen.
        drop(seen_peers_clone);

        assert!(peer.addr_if_seen().is_none());
        assert!(peer.on_unseen().now_or_never().is_some());
        assert!(peer_clone.addr_if_seen().is_none());

        // Cloning and dropping a peer after that doesn't panic.
        drop(peer.clone());
        drop(peer);
    }

    // `SeenPeers::remove` deletes the peer's entry while `SeenPeer`s for it may still exist (e.g.
    // a user-provided peer being removed while it's being connected to). Cloning such a
    // `SeenPeer` must not panic, and the clone must be unseen too.
    #[test]
    fn clone_after_remove() {
        let seen_peers = SeenPeers::new();
        let peer_addr = PeerAddr::Quic((Ipv4Addr::LOCALHOST, 1234).into());
        let peer = seen_peers.insert(peer_addr).unwrap();

        seen_peers.remove(&peer_addr);

        let Ok(peer_clone) = panic::catch_unwind(AssertUnwindSafe(|| peer.clone())) else {
            // The panic poisoned the lock, so dropping `peer` would panic again during unwinding
            // and abort the whole test binary.
            mem::forget(peer);
            panic!("cloning a removed peer panicked");
        };

        assert!(peer.addr_if_seen().is_none());
        assert!(peer_clone.addr_if_seen().is_none());
    }

    // `SeenPeer`s created before a peer was removed must not affect the entry created when the
    // peer is re-inserted (e.g. a user-provided peer removed and added again while the connection
    // task for the old one is still running). Otherwise dropping them corrupts the new entry's
    // ref count and the re-inserted peer becomes unseen.
    #[test]
    fn drop_stale_after_reinsert() {
        let seen_peers = SeenPeers::new();
        let peer_addr = PeerAddr::Quic((Ipv4Addr::LOCALHOST, 1234).into());
        let stale_peer = seen_peers.insert(peer_addr).unwrap();

        seen_peers.remove(&peer_addr);
        let stale_peer_clone = stale_peer.clone();

        let peer = seen_peers.insert(peer_addr).unwrap();

        // The stale `SeenPeer`s stay unseen even though the address is seen again (see the comment
        // on `SeenPeer::generation`), and so do their clones made after the re-insert.
        let stale_peer_late_clone = stale_peer.clone();

        assert!(stale_peer.addr_if_seen().is_none());
        assert!(stale_peer_clone.addr_if_seen().is_none());
        assert!(stale_peer_late_clone.addr_if_seen().is_none());

        drop(stale_peer);
        drop(stale_peer_clone);
        drop(stale_peer_late_clone);

        assert!(peer.addr_if_seen().is_some());
        assert!(peer.on_unseen().now_or_never().is_none());
    }
}
