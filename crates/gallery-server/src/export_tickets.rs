//! Single-use download tickets for ZIP exports (`POST /export/tickets`,
//! `GET /export/tickets/{ticket}`).
//!
//! `POST /export` needs a JSON body and the CSRF header, so a browser can only read it
//! through `fetch` and has to buffer the whole archive. A ticket lets the browser
//! navigate to a plain `GET` instead, which streams to disk. The ticket is 256 random
//! bits (hex), lives [`TICKET_TTL`], is redeemed at most once and only by the caller that
//! created it (the same browser session, the same device, or — under the development
//! stub — the same user). Tickets are in memory: a restart forgets them, which only
//! costs the client a new `POST`.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use gallery_types::api::media::ExportRequest;
use gallery_types::{DeviceId, SessionId, Timestamp, UserId};

/// How long a ticket can be redeemed.
pub const TICKET_TTL: Duration = Duration::from_secs(60);
/// Most outstanding tickets per caller; older ones are dropped first.
const MAX_PER_OWNER: usize = 8;
/// Most outstanding tickets overall.
const MAX_TOTAL: usize = 1024;

/// Who may redeem a ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TicketOwner {
    /// The user.
    pub user: UserId,
    /// The browser session, for cookie-authenticated callers.
    pub session: Option<SessionId>,
    /// The device, for device-token callers.
    pub device: Option<DeviceId>,
}

#[derive(Debug)]
struct Ticket {
    owner: TicketOwner,
    request: ExportRequest,
    expires: Timestamp,
    issued: Timestamp,
}

/// Outstanding tickets.
#[derive(Debug, Default)]
pub struct ExportTickets {
    tickets: Mutex<HashMap<String, Ticket>>,
}

/// Why a ticket could not be issued.
#[derive(Debug, thiserror::Error)]
pub enum TicketError {
    /// Too many tickets are outstanding.
    #[error("too many pending exports")]
    TooMany,
    /// No randomness.
    #[error("random number generator failed")]
    Random,
}

impl ExportTickets {
    /// Issues a ticket for `request`; returns it with its expiry.
    pub fn issue(
        &self,
        owner: TicketOwner,
        request: ExportRequest,
        now: Timestamp,
    ) -> Result<(String, Timestamp), TicketError> {
        let raw: [u8; 32] =
            gallery_auth::crypto::random_bytes().map_err(|_| TicketError::Random)?;
        let ticket: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let ttl_ms = i64::try_from(TICKET_TTL.as_millis()).unwrap_or(i64::MAX);
        let expires = Timestamp::from_unix_ms(now.as_unix_ms().saturating_add(ttl_ms));
        let mut map = self.tickets.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, t| t.expires > now);
        let mut own: Vec<(String, Timestamp)> = map
            .iter()
            .filter(|(_, t)| t.owner == owner)
            .map(|(k, t)| (k.clone(), t.issued))
            .collect();
        if own.len() >= MAX_PER_OWNER {
            own.sort_by_key(|(_, issued)| *issued);
            for (k, _) in own.iter().take(own.len() + 1 - MAX_PER_OWNER) {
                map.remove(k);
            }
        }
        if map.len() >= MAX_TOTAL {
            return Err(TicketError::TooMany);
        }
        map.insert(
            ticket.clone(),
            Ticket {
                owner,
                request,
                expires,
                issued: now,
            },
        );
        Ok((ticket, expires))
    }

    /// Redeems a ticket: its export request when it exists, has not expired and
    /// belongs to `owner`. A redeemed ticket is gone; another caller's attempt leaves
    /// it in place (it cannot be guessed, and must not be burnt by a stranger).
    pub fn redeem(
        &self,
        ticket: &str,
        owner: TicketOwner,
        now: Timestamp,
    ) -> Option<ExportRequest> {
        let mut map = self.tickets.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, t| t.expires > now);
        let matches = map.get(ticket).is_some_and(|t| t.owner == owner);
        if matches {
            map.remove(ticket).map(|t| t.request)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use gallery_types::MediaId;
    use gallery_types::api::media::{DownloadVariant, ExportOptions};

    use super::*;

    fn req() -> ExportRequest {
        ExportRequest {
            media: vec![MediaId(1)],
            options: ExportOptions {
                variant: DownloadVariant::Original,
                format: None,
                max_dimension: None,
                max_width: None,
                max_height: None,
                quality: None,
                include_metadata: false,
            },
        }
    }

    fn owner(session: i64) -> TicketOwner {
        TicketOwner {
            user: UserId(1),
            session: Some(SessionId(session)),
            device: None,
        }
    }

    #[test]
    fn single_use_owner_bound_and_expiring() {
        let t = ExportTickets::default();
        let now = Timestamp::from_unix_secs(1000);
        let (a, exp) = t.issue(owner(1), req(), now).unwrap();
        assert_eq!(exp, Timestamp::from_unix_secs(1060));
        assert!(t.redeem(&a, owner(2), now).is_none(), "another session");
        assert_eq!(t.redeem(&a, owner(1), now), Some(req()));
        assert!(t.redeem(&a, owner(1), now).is_none(), "single use");
        let (b, _) = t.issue(owner(1), req(), now).unwrap();
        assert!(
            t.redeem(&b, owner(1), Timestamp::from_unix_secs(1060))
                .is_none(),
            "expired"
        );
        assert!(t.redeem("nope", owner(1), now).is_none());
    }

    #[test]
    fn per_owner_cap_drops_the_oldest() {
        let t = ExportTickets::default();
        let mut issued = Vec::new();
        for i in 0..=MAX_PER_OWNER {
            let now = Timestamp::from_unix_secs(1000 + i as i64);
            issued.push(t.issue(owner(1), req(), now).unwrap().0);
        }
        let now = Timestamp::from_unix_secs(1010);
        assert!(t.redeem(&issued[0], owner(1), now).is_none());
        assert!(t.redeem(&issued[MAX_PER_OWNER], owner(1), now).is_some());
    }
}
