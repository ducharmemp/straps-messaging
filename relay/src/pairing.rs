use axum::body::Bytes;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

pub const MAX_SLOTS: usize = 16;
pub const MAX_MESSAGE: usize = 4096;
pub const PREFIX: usize = 32;
pub const MESSAGES: u8 = 5;
pub const WRITE_LIFETIME: Duration = Duration::from_secs(270);
pub const READ_LIFETIME: Duration = Duration::from_secs(300);

struct Slot {
    created: Instant,
    write_digest: [u8; 32],
    messages: [Option<Bytes>; MESSAGES as usize],
}

#[derive(Clone, Default)]
pub struct Slots(Arc<Mutex<HashMap<String, Slot>>>);

#[derive(Debug, PartialEq)]
pub enum Write {
    Created(u64),
    Duplicate(u64),
    Conflict,
    Forbidden,
    Missing,
    TooLarge,
    Full,
    Invalid,
}

#[derive(Debug, PartialEq)]
pub enum Read {
    Message(Bytes, u64),
    Empty(u64),
    Missing,
}

pub fn valid_slot(slot: &str) -> bool {
    slot.len() == 32
        && slot
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn writes_left(slot: &Slot, now: Instant) -> u64 {
    (slot.created + WRITE_LIFETIME)
        .saturating_duration_since(now)
        .as_secs()
}

fn writable(slot: &Slot, now: Instant) -> bool {
    now < slot.created + WRITE_LIFETIME
}

fn readable(slot: &Slot, now: Instant) -> bool {
    now < slot.created + READ_LIFETIME
}

impl Slots {
    pub fn prune(&self, now: Instant) {
        self.0.lock().unwrap().retain(|_, slot| readable(slot, now));
    }

    pub fn write(&self, slot: &str, index: u8, body: &[u8], now: Instant) -> Write {
        if !valid_slot(slot) || !(1..=MESSAGES).contains(&index) {
            return Write::Invalid;
        }
        if body.len() < PREFIX {
            return if index == 1 {
                Write::Invalid
            } else {
                Write::Forbidden
            };
        }
        let (prefix, message) = body.split_at(PREFIX);
        if message.is_empty() {
            return Write::Invalid;
        }
        if message.len() > MAX_MESSAGE {
            return Write::TooLarge;
        }
        let mut slots = self.0.lock().unwrap();
        slots.retain(|_, slot| readable(slot, now));
        if index == 1 {
            if slots.contains_key(slot) {
                return Write::Conflict;
            }
            if slots.len() >= MAX_SLOTS {
                return Write::Full;
            }
            let mut created = Slot {
                created: now,
                write_digest: [0; 32],
                messages: Default::default(),
            };
            created.write_digest.copy_from_slice(prefix);
            created.messages[0] = Some(Bytes::copy_from_slice(message));
            let left = writes_left(&created, now);
            slots.insert(slot.into(), created);
            return Write::Created(left);
        }
        let Some(existing) = slots.get_mut(slot) else {
            return Write::Missing;
        };
        if !writable(existing, now) {
            return Write::Missing;
        }
        let left = writes_left(existing, now);
        let digest: [u8; 32] = Sha256::digest(prefix).into();
        if !bool::from(digest.ct_eq(&existing.write_digest)) {
            return Write::Forbidden;
        }
        match &existing.messages[index as usize - 1] {
            Some(stored) if stored.as_ref() == message => Write::Duplicate(left),
            Some(_) => Write::Conflict,
            None => {
                existing.messages[index as usize - 1] = Some(Bytes::copy_from_slice(message));
                Write::Created(left)
            }
        }
    }

    pub fn read(&self, slot: &str, index: u8, now: Instant) -> Read {
        if !valid_slot(slot) || !(1..=MESSAGES).contains(&index) {
            return Read::Missing;
        }
        let slots = self.0.lock().unwrap();
        match slots.get(slot) {
            Some(existing) if readable(existing, now) => {
                let left = writes_left(existing, now);
                match &existing.messages[index as usize - 1] {
                    Some(message) => Read::Message(message.clone(), left),
                    None => Read::Empty(left),
                }
            }
            _ => Read::Missing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_tests::check;

    fn digest(write: &[u8; 32]) -> [u8; 32] {
        Sha256::digest(write).into()
    }

    fn slot(n: u8) -> String {
        format!("{n:032x}")
    }

    fn first(write: &[u8; 32], message: &[u8]) -> Vec<u8> {
        [digest(write).as_slice(), message].concat()
    }

    fn later(write: &[u8; 32], message: &[u8]) -> Vec<u8> {
        [write.as_slice(), message].concat()
    }

    #[test]
    fn writes_once_and_authorizes_with_prefix() {
        let slots = Slots::default();
        let now = Instant::now();
        let write = [7; 32];
        let id = slot(1);
        check(
            "pairing-create",
            slots.write(&id, 1, &first(&write, b"m1"), now) == Write::Created(270),
        );
        check(
            "pairing-create-again",
            slots.write(&id, 1, &first(&write, b"m1"), now) == Write::Conflict,
        );
        check(
            "pairing-read-first",
            slots.read(&id, 1, now) == Read::Message(Bytes::from_static(b"m1"), 270),
        );
        check(
            "pairing-read-empty",
            slots.read(&id, 2, now) == Read::Empty(270),
        );
        check(
            "pairing-write-second",
            slots.write(&id, 2, &later(&write, b"m2"), now) == Write::Created(270),
        );
        check(
            "pairing-identical-rewrite",
            slots.write(&id, 2, &later(&write, b"m2"), now) == Write::Duplicate(270),
        );
        check(
            "pairing-different-rewrite",
            slots.write(&id, 2, &later(&write, b"m2x"), now) == Write::Conflict,
        );
        check(
            "pairing-stored-unchanged",
            slots.read(&id, 2, now) == Read::Message(Bytes::from_static(b"m2"), 270),
        );
        check(
            "pairing-wrong-prefix",
            slots.write(&id, 3, &later(&[8; 32], b"m3"), now) == Write::Forbidden,
        );
        check(
            "pairing-digest-as-prefix",
            slots.write(&id, 3, &later(&digest(&write), b"m3"), now) == Write::Forbidden,
        );
        check(
            "pairing-short-prefix",
            slots.write(&id, 3, &write[..31], now) == Write::Forbidden,
        );
        check(
            "pairing-missing-prefix",
            slots.write(&id, 3, b"", now) == Write::Forbidden,
        );
        check(
            "pairing-rejected-not-stored",
            slots.read(&id, 3, now) == Read::Empty(270),
        );
        check(
            "pairing-unknown-slot",
            slots.write(&slot(2), 2, &later(&write, b"m2"), now) == Write::Missing,
        );
        check(
            "pairing-unknown-read",
            slots.read(&slot(2), 1, now) == Read::Missing,
        );
    }

    #[test]
    fn bounds_requests() {
        let slots = Slots::default();
        let now = Instant::now();
        let write = [7; 32];
        check(
            "pairing-index-zero",
            slots.write(&slot(1), 0, &first(&write, b"m"), now) == Write::Invalid,
        );
        check(
            "pairing-index-six",
            slots.write(&slot(1), 6, &first(&write, b"m"), now) == Write::Invalid,
        );
        check(
            "pairing-read-index-six",
            slots.read(&slot(1), 6, now) == Read::Missing,
        );
        check(
            "pairing-bad-slot",
            slots.write(
                "ABCDEF00000000000000000000000000",
                1,
                &first(&write, b"m"),
                now,
            ) == Write::Invalid,
        );
        check(
            "pairing-short-first",
            slots.write(&slot(1), 1, &digest(&write)[..31], now) == Write::Invalid,
        );
        check(
            "pairing-empty-message",
            slots.write(&slot(1), 1, &digest(&write), now) == Write::Invalid,
        );
        check(
            "pairing-max-message",
            slots.write(&slot(1), 1, &first(&write, &[1; MAX_MESSAGE]), now) == Write::Created(270),
        );
        check(
            "pairing-oversized",
            slots.write(&slot(1), 2, &later(&write, &[1; MAX_MESSAGE + 1]), now) == Write::TooLarge,
        );
        for n in 2..=MAX_SLOTS as u8 {
            assert_eq!(
                slots.write(&slot(n), 1, &first(&write, b"m"), now),
                Write::Created(270)
            );
        }
        check(
            "pairing-cap",
            slots.write(&slot(100), 1, &first(&write, b"m"), now) == Write::Full,
        );
    }

    #[test]
    fn expires_writes_then_reads() {
        let slots = Slots::default();
        let start = Instant::now();
        let write = [7; 32];
        let id = slot(1);
        slots.write(&id, 1, &first(&write, b"m1"), start);
        let at = |s: u64| start + Duration::from_secs(s);
        check(
            "pairing-header-counts-down",
            slots.read(&id, 2, at(100)) == Read::Empty(170),
        );
        check(
            "pairing-write-before-cutoff",
            slots.write(&id, 2, &later(&write, b"m2"), at(269)) == Write::Created(1),
        );
        check(
            "pairing-write-last-second",
            slots.write(
                &id,
                4,
                &later(&write, b"m4"),
                start + Duration::from_millis(269_500),
            ) == Write::Created(0),
        );
        check(
            "pairing-write-after-cutoff",
            slots.write(&id, 3, &later(&write, b"m3"), at(270)) == Write::Missing,
        );
        check(
            "pairing-read-after-writes",
            slots.read(&id, 2, at(299)) == Read::Message(Bytes::from_static(b"m2"), 0),
        );
        check(
            "pairing-read-expired",
            slots.read(&id, 1, at(300)) == Read::Missing,
        );
        for n in 2..=MAX_SLOTS as u8 {
            slots.write(&slot(n), 1, &first(&write, b"m"), at(299));
        }
        check(
            "pairing-expired-frees-cap",
            slots.write(&slot(100), 1, &first(&write, b"m"), at(300)) == Write::Created(270),
        );
        slots.prune(at(600));
        check("pairing-prune", slots.0.lock().unwrap().is_empty());
    }
}
