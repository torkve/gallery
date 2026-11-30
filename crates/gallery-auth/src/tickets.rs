//! Login tickets: the bearer handle between the password step and the second factor.
//!
//! One store under one lock holds the tickets and the per-account index, so every
//! operation is atomic: an account has at most one live ticket (issuing a new one
//! revokes the previous, even when two logins finish at once), each ticket allows
//! [`MAX_ATTEMPTS`] second-factor attempts reserved before any work, and a ticket is
//! consumed exactly once.
//!
//! A second-factor attempt **claims** its ticket exclusively ([`TicketStore::claim`])
//! for as long as it runs; concurrent attempts are refused. The successful attempt
//! takes (consumes) the ticket *before* it consumes the factor (TOTP step, recovery
//! code), so a lost race never burns a factor.

use std::collections::HashMap;
use std::sync::Mutex;

use gallery_types::{Timestamp, UserId};

use crate::ttl::Full;

/// Second-factor attempts per ticket.
pub const MAX_ATTEMPTS: u32 = 5;

/// What a ticket stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginTicket {
    /// The user who passed the password step.
    pub user_id: UserId,
    /// Limiter key of the account.
    pub account_key: String,
    /// Attempts reserved so far.
    pub attempts: u32,
    /// SHA-256 of the password hash the password step verified. The second step
    /// checks it against the account's current hash, so a ticket obtained with a
    /// password that was changed or removed meanwhile is worthless.
    pub credential: [u8; 32],
}

struct Entry {
    ticket: LoginTicket,
    expires: Timestamp,
    busy: bool,
    /// Attempts reserved with `reserve` whose uncounted claim has not arrived yet.
    reserved: u32,
}

impl Entry {
    /// An attempt was granted and its outcome has not been recorded yet.
    fn in_flight(&self) -> bool {
        self.busy || self.reserved > 0
    }
}

#[derive(Default)]
struct Inner {
    by_ticket: HashMap<String, Entry>,
    by_user: HashMap<UserId, String>,
}

/// Why a ticket cannot be claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    /// Unknown, expired, superseded or out of attempts.
    Gone,
    /// Another attempt with this ticket is running.
    Busy,
}

impl Inner {
    fn remove(&mut self, ticket: &str) -> Option<LoginTicket> {
        let t = self.by_ticket.remove(ticket)?.ticket;
        if self
            .by_user
            .get(&t.user_id)
            .is_some_and(|cur| cur == ticket)
        {
            self.by_user.remove(&t.user_id);
        }
        Some(t)
    }
}

/// See the module docs.
pub struct TicketStore {
    capacity: usize,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for TicketStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TicketStore")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl TicketStore {
    /// A store for at most `capacity` live tickets.
    pub fn new(capacity: usize) -> TicketStore {
        TicketStore {
            capacity: capacity.max(1),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // Every operation leaves both maps consistent before it can panic.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Stores a new ticket of `t.user_id`, revoking that account's previous ticket.
    pub fn issue(
        &self,
        ticket: String,
        t: LoginTicket,
        expires: Timestamp,
        now: Timestamp,
    ) -> Result<(), Full> {
        let mut inner = self.lock();
        if let Some(previous) = inner.by_user.get(&t.user_id).cloned() {
            inner.remove(&previous);
        }
        if inner.by_ticket.len() >= self.capacity {
            let expired: Vec<String> = inner
                .by_ticket
                .iter()
                .filter(|(_, e)| e.expires <= now)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired {
                inner.remove(&k);
            }
            if inner.by_ticket.len() >= self.capacity {
                return Err(Full);
            }
        }
        inner.by_user.insert(t.user_id, ticket.clone());
        inner.by_ticket.insert(
            ticket,
            Entry {
                ticket: t,
                expires,
                busy: false,
                reserved: 0,
            },
        );
        Ok(())
    }

    /// Reserves one attempt without claiming the ticket (starting a passkey second
    /// factor); `None` when the ticket is unknown, expired, superseded or out of
    /// attempts.
    pub fn reserve(&self, ticket: &str, now: Timestamp) -> Option<LoginTicket> {
        let mut inner = self.lock();
        let e = inner.by_ticket.get_mut(ticket)?;
        if e.expires <= now {
            inner.remove(ticket);
            return None;
        }
        if e.ticket.attempts >= MAX_ATTEMPTS {
            // An attempt already granted may still be in flight; its claimant must be
            // able to consume the ticket, so only an idle exhausted ticket is dropped.
            if !e.in_flight() {
                inner.remove(ticket);
            }
            return None;
        }
        e.ticket.attempts += 1;
        e.reserved += 1;
        Some(e.ticket.clone())
    }

    /// Claims the ticket exclusively for one attempt, counting it when `count` (an
    /// attempt reserved earlier with [`TicketStore::reserve`] is not counted twice).
    /// Release with [`TicketStore::release`] on failure; consume with
    /// [`TicketStore::take`] on success.
    pub fn claim(
        &self,
        ticket: &str,
        now: Timestamp,
        count: bool,
    ) -> Result<LoginTicket, ClaimError> {
        let mut inner = self.lock();
        let e = inner.by_ticket.get_mut(ticket).ok_or(ClaimError::Gone)?;
        if e.expires <= now {
            inner.remove(ticket);
            return Err(ClaimError::Gone);
        }
        if count && e.ticket.attempts >= MAX_ATTEMPTS {
            // See `reserve`: never drop a ticket under an attempt still in flight.
            if !e.in_flight() {
                inner.remove(ticket);
            }
            return Err(ClaimError::Gone);
        }
        if e.busy {
            return Err(ClaimError::Busy);
        }
        e.busy = true;
        if count {
            e.ticket.attempts += 1;
        } else {
            e.reserved = e.reserved.saturating_sub(1);
        }
        Ok(e.ticket.clone())
    }

    /// Ends a claim that did not succeed (the ticket stays usable).
    pub fn release(&self, ticket: &str) {
        if let Some(e) = self.lock().by_ticket.get_mut(ticket) {
            e.busy = false;
        }
    }

    /// Consumes a ticket after a successful second factor; false when it is gone
    /// (used by a concurrent request, superseded or expired).
    pub fn take(&self, ticket: &str, now: Timestamp) -> bool {
        let mut inner = self.lock();
        let live = inner.by_ticket.get(ticket).is_some_and(|e| e.expires > now);
        inner.remove(ticket);
        live
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ms: i64) -> Timestamp {
        Timestamp::from_unix_ms(ms)
    }

    fn ticket(user: i64) -> LoginTicket {
        LoginTicket {
            user_id: UserId(user),
            account_key: format!("user:{user}"),
            attempts: 0,
            credential: [0; 32],
        }
    }

    #[test]
    fn one_live_ticket_per_account() {
        let s = TicketStore::new(10);
        s.issue("a".into(), ticket(1), t(100), t(0)).unwrap();
        s.issue("b".into(), ticket(1), t(100), t(0)).unwrap();
        s.issue("c".into(), ticket(2), t(100), t(0)).unwrap();
        assert!(s.reserve("a", t(1)).is_none(), "superseded");
        assert!(s.reserve("b", t(1)).is_some());
        // Consuming a stale handle never removes the account's current ticket.
        assert!(!s.take("a", t(1)));
        assert!(s.take("b", t(1)));
        assert!(!s.take("b", t(1)), "single use");
        assert!(s.reserve("c", t(1)).is_some(), "other accounts unaffected");
    }

    #[test]
    fn claims_are_exclusive() {
        let s = TicketStore::new(10);
        s.issue("a".into(), ticket(1), t(100), t(0)).unwrap();
        assert_eq!(s.claim("a", t(1), true).unwrap().attempts, 1);
        assert_eq!(s.claim("a", t(1), true), Err(ClaimError::Busy));
        s.release("a");
        assert_eq!(s.claim("a", t(1), true).unwrap().attempts, 2);
        // A new login supersedes a claimed ticket: its claimant's take fails.
        s.issue("b".into(), ticket(1), t(100), t(1)).unwrap();
        assert!(!s.take("a", t(2)));
        assert_eq!(s.claim("b", t(2), false).unwrap().attempts, 0);
        assert!(s.take("b", t(2)));
        assert_eq!(s.claim("b", t(2), true), Err(ClaimError::Gone));
    }

    #[test]
    fn an_exhausted_ticket_survives_its_last_attempt_in_flight() {
        let s = TicketStore::new(10);
        s.issue("a".into(), ticket(1), t(100), t(0)).unwrap();
        for _ in 1..MAX_ATTEMPTS {
            s.claim("a", t(1), true).unwrap();
            s.release("a");
        }
        // The last counted attempt is being verified...
        assert_eq!(s.claim("a", t(1), true).unwrap().attempts, MAX_ATTEMPTS);
        // ...while other requests arrive: they are refused but must not drop the ticket.
        assert!(s.reserve("a", t(1)).is_none());
        assert_eq!(s.claim("a", t(1), true), Err(ClaimError::Gone));
        assert!(s.take("a", t(1)), "the in-flight attempt still succeeds");

        // The same holds for a reserved passkey attempt whose claim has not arrived.
        s.issue("b".into(), ticket(2), t(100), t(0)).unwrap();
        for _ in 0..MAX_ATTEMPTS {
            s.reserve("b", t(1)).unwrap();
        }
        assert!(s.reserve("b", t(1)).is_none());
        assert_eq!(s.claim("b", t(1), true), Err(ClaimError::Gone));
        assert!(
            s.claim("b", t(1), false).is_ok(),
            "reserved attempt is honoured"
        );
        assert!(s.take("b", t(1)));

        // An idle exhausted ticket is still burnt.
        s.issue("c".into(), ticket(3), t(100), t(0)).unwrap();
        for _ in 0..MAX_ATTEMPTS {
            s.claim("c", t(1), true).unwrap();
            s.release("c");
        }
        assert_eq!(s.claim("c", t(1), true), Err(ClaimError::Gone));
        assert!(!s.take("c", t(1)));
    }

    #[test]
    fn attempts_expiry_and_capacity() {
        let s = TicketStore::new(1);
        s.issue("a".into(), ticket(1), t(100), t(0)).unwrap();
        for n in 1..=MAX_ATTEMPTS {
            assert_eq!(s.claim("a", t(1), true).unwrap().attempts, n);
            s.release("a");
        }
        assert!(s.reserve("a", t(1)).is_none());
        assert!(!s.take("a", t(1)), "burnt");
        s.issue("b".into(), ticket(2), t(50), t(0)).unwrap();
        assert_eq!(s.issue("c".into(), ticket(3), t(100), t(10)), Err(Full));
        s.issue("c".into(), ticket(3), t(100), t(50)).unwrap();
        assert!(!s.take("b", t(50)), "expired");
    }
}
