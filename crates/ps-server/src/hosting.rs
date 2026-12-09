//! Official match hosting: the match the Core allocated to this server
//! (`ps_core_protocol::heartbeat::Allocation`, learnt from the heartbeat
//! reply). Sans-IO: the server fills an outbox of reports, the Core link
//! thread ([`crate::core_link`]) sends them.
//!
//! Rules while a match is allocated:
//! - only the accounts of the roster may play, each with a Core ticket for
//!   this `match_id`; a client that has not proved its account within
//!   [`AUTH_GRACE`] seconds is excluded;
//! - each player is put on the side of their roster team (the team that
//!   starts on attack is squad 0, whatever the side swaps);
//! - departures and returns are reported (`PresenceReport`);
//! - the result is reported once, at the end of the match.

use ps_core_protocol::heartbeat::{Allocation, Presence, PresenceReport};
use ps_core_protocol::ids::{AccountId, MatchId};
use ps_core_protocol::results::MatchResult;
use ps_types::Team;
use std::collections::BTreeSet;

/// Seconds a joined client has to present a valid ticket in an official match.
pub const AUTH_GRACE: f64 = 10.0;

/// Reports for the Core, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum CoreOut {
    Presence(PresenceReport),
    Result(Box<MatchResult>),
}

#[derive(Debug, Clone)]
pub struct Hosting {
    pub alloc: Allocation,
    /// Unix ms when the first roster player proved their account: the match
    /// is then reported `InMatch`.
    pub started_at: Option<i64>,
    /// Roster accounts currently disconnected.
    pub away: BTreeSet<AccountId>,
    pub reported: bool,
}

impl Hosting {
    pub fn new(alloc: Allocation) -> Hosting {
        Hosting {
            alloc,
            started_at: None,
            away: BTreeSet::new(),
            reported: false,
        }
    }

    pub fn match_id(&self) -> MatchId {
        self.alloc.match_id
    }

    /// Starting team of an account, if it is on the roster.
    pub fn team_of(&self, account: AccountId) -> Option<Team> {
        self.alloc
            .roster
            .iter()
            .find(|r| r.account_id == account)
            .map(|r| r.team)
    }

    /// Squad index of a starting team: the team that starts on attack is
    /// squad 0 (`ps_rules::Match::new`).
    pub fn squad_of(team: Team) -> u8 {
        u8::from(team != Team::Attack)
    }

    pub fn presence(&self, account_id: AccountId, event: Presence) -> CoreOut {
        CoreOut::Presence(PresenceReport {
            match_id: self.alloc.match_id,
            account_id,
            event,
        })
    }
}
