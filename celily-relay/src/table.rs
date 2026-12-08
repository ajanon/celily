//! The IDs the relay sends queries under.

use std::net::SocketAddrV4;

/// One slot per possible ID.
const SLOTS: usize = 1 << 16;

/// Maps the IDs the relay sends queries under back to the client that asked,
/// and the ID it used.
///
/// IDs are handed out in order, and an answer frees its slot. A query that
/// never gets one (the host drops the queries it cannot parse or resolve)
/// keeps its slot until the counter wraps around to it. Ceiling: an answer
/// arriving after 65536 newer queries goes to the client of the newest one
/// (which checks the question section), and that client's own answer is
/// dropped. Upgrade path if that ever matters: an `Instant` per slot, and drop
/// a new query when its slot is still recent.
pub struct Table {
    /// 640 KiB: on the heap, since Rust builds a value on the stack before
    /// moving it anywhere.
    slots: Box<[Option<(SocketAddrV4, u16)>; SLOTS]>,
    next: u16,
}

impl Table {
    pub fn new() -> Self {
        Self {
            slots: vec![None; SLOTS]
                .try_into()
                .expect("the vector has SLOTS elements"),
            next: 0,
        }
    }

    /// Records a query `client` sent with `id`, returns the ID to relay it
    /// under.
    pub fn insert(&mut self, client: SocketAddrV4, id: u16) -> u16 {
        let relayed = self.next;
        self.slots[usize::from(relayed)] = Some((client, id));
        self.next = relayed.wrapping_add(1);
        relayed
    }

    /// The client and ID of the query relayed under `relayed`, once.
    pub fn take(&mut self, relayed: u16) -> Option<(SocketAddrV4, u16)> {
        self.slots[usize::from(relayed)].take()
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const CLIENT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5353);

    #[test]
    fn an_answer_is_delivered_once() {
        let mut table = Table::new();
        let relayed = table.insert(CLIENT, 7);
        assert_eq!(table.take(relayed), Some((CLIENT, 7)));
        assert_eq!(table.take(relayed), None);
    }

    #[test]
    fn the_same_client_id_gets_distinct_relay_ids() {
        let mut table = Table::new();
        let first = table.insert(CLIENT, 7);
        let second = table.insert(CLIENT, 7);
        assert_ne!(first, second);
    }

    #[test]
    fn the_counter_wraps_around_to_the_oldest_slot() {
        let mut table = Table::new();
        let oldest = table.insert(CLIENT, 1);
        for _ in 1..SLOTS {
            table.insert(CLIENT, 2);
        }
        assert_eq!(table.insert(CLIENT, 3), oldest);
        assert_eq!(table.take(oldest), Some((CLIENT, 3)));
    }
}
