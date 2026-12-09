//! Link to the Core, on its own thread: the simulation never waits for the
//! network. Every `HEARTBEAT_INTERVAL_MS` the server reports its health and
//! version, and learns the match to host from the reply; departures,
//! returns and the result are sent in order, retried until the Core
//! answers (the Core deduplicates: a result is keyed by its `match_id`).
//!
//! Plain HTTP on a private network (see `docs/core-link.md`): the server
//! secret and the reports never cross the Internet in clear.

use crate::hosting::CoreOut;
use crate::run::Control;
use crate::stats::Status;
use ps_core_protocol::heartbeat::{
    HEARTBEAT_INTERVAL_MS, HeartbeatReply, ServerHeartbeat, ServerState,
};
use ps_core_protocol::ids::ServerId;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct LinkConfig {
    /// `http://host:port` of the Core, without trailing slash.
    pub url: String,
    pub server_id: uuid::Uuid,
    pub secret: String,
    pub content_version: String,
    pub max_players: u32,
}

/// What the Core said about a request.
enum Sent {
    Ok(serde_json::Value),
    /// Refused for good (4xx): retrying would not help.
    Refused(String),
    /// Network error or 5xx: retry later.
    Retry(String),
}

struct Client {
    agent: ureq::Agent,
    cfg: LinkConfig,
}

impl Client {
    fn post(&self, path: &str, body: &impl serde::Serialize) -> Sent {
        let r = self
            .agent
            .post(&format!("{}{path}", self.cfg.url))
            .header("authorization", &format!("Bearer {}", self.cfg.secret))
            .header("x-ps-server-id", &self.cfg.server_id.to_string())
            .send_json(body);
        match r {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let text = resp.body_mut().read_to_string().unwrap_or_default();
                match status {
                    200..=299 => Sent::Ok(serde_json::from_str(&text).unwrap_or_default()),
                    400..=499 => Sent::Refused(format!("{status} {text}")),
                    _ => Sent::Retry(format!("{status} {text}")),
                }
            }
            Err(e) => Sent::Retry(e.to_string()),
        }
    }
}

fn heartbeat(cfg: &LinkConfig, s: &Status) -> ServerHeartbeat {
    let state = match (s.core_match, s.core_started) {
        (Some(_), true) => ServerState::InMatch,
        (Some(_), false) => ServerState::Allocated,
        (None, _) => ServerState::Ready,
    };
    ServerHeartbeat {
        server_id: ServerId(cfg.server_id),
        match_id: s.core_match,
        state,
        build: s.version.clone(),
        game_protocol: ps_types::ProtocolVersion {
            major: ps_sim_net::proto::GAME_PROTOCOL as u16,
            minor: 0,
        },
        content_version: cfg.content_version.clone(),
        tick_rate: s.tick_rate,
        players: s.stats.players,
        max_players: cfg.max_players,
        tick_p99_us: (s.stats.tick_p99 * 1e6) as u32,
        sent_at: crate::server::unix_now_ms(),
    }
}

/// Starts the link thread. It stops with the server (`stop`).
pub fn spawn(
    cfg: LinkConfig,
    status: Arc<Mutex<Option<Status>>>,
    control: Sender<Control>,
    reports: Receiver<CoreOut>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(4)))
        .http_status_as_error(false)
        .build()
        .into();
    let client = Client { agent, cfg };
    std::thread::Builder::new()
        .name("projet-s-core".into())
        .spawn(move || run(client, status, control, reports, stop))
        .map_err(|e| e.to_string())
}

fn run(
    client: Client,
    status: Arc<Mutex<Option<Status>>>,
    control: Sender<Control>,
    reports: Receiver<CoreOut>,
    stop: Arc<AtomicBool>,
) {
    let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS as u64);
    let mut next_beat = Instant::now();
    let mut pending: VecDeque<CoreOut> = VecDeque::new();
    let mut last_incompatible: Option<String> = None;
    let mut retry_at = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_beat {
            next_beat = Instant::now() + interval;
            let snapshot = status.lock().ok().and_then(|s| s.clone());
            if let Some(s) = snapshot {
                match client.post("/v1/server/heartbeat", &heartbeat(&client.cfg, &s)) {
                    Sent::Ok(v) => match serde_json::from_value::<HeartbeatReply>(v) {
                        Ok(reply) => {
                            if reply.incompatible != last_incompatible {
                                if let Some(why) = &reply.incompatible {
                                    tracing::warn!("Core : serveur incompatible : {why}");
                                }
                                last_incompatible = reply.incompatible.clone();
                            }
                            if control.send(Control::Allocation(reply.allocation)).is_err() {
                                return;
                            }
                        }
                        Err(e) => tracing::warn!("Core : réponse au heartbeat illisible : {e}"),
                    },
                    Sent::Refused(e) => tracing::error!("Core : heartbeat refusé : {e}"),
                    Sent::Retry(e) => tracing::warn!("Core injoignable : {e}"),
                }
            }
        }
        while let Ok(r) = reports.try_recv() {
            pending.push_back(r);
        }
        while Instant::now() >= retry_at
            && let Some(r) = pending.front()
        {
            let sent = match r {
                CoreOut::Presence(p) => client.post("/v1/server/player", p),
                CoreOut::Result(m) => client.post("/v1/server/result", m.as_ref()),
            };
            match sent {
                Sent::Ok(_) => {
                    pending.pop_front();
                }
                Sent::Refused(e) => {
                    tracing::error!("Core : compte rendu refusé, abandonné : {e} ({r:?})");
                    pending.pop_front();
                }
                Sent::Retry(e) => {
                    tracing::warn!(
                        "Core : compte rendu en attente ({} en file) : {e}",
                        pending.len()
                    );
                    retry_at = Instant::now() + Duration::from_secs(2);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_reports_the_hosting_state() {
        let cfg = LinkConfig {
            url: "http://10.0.0.2:8090".into(),
            server_id: uuid::Uuid::from_u128(1),
            secret: "pss_x".into(),
            content_version: "v0.6.1".into(),
            max_players: 10,
        };
        let mut s = Status {
            name: "s".into(),
            version: "0.4.0".into(),
            map: "ps_citadel".into(),
            profile: "competitive".into(),
            tick_rate: 128,
            tick: 0,
            phase: "Warmup".into(),
            round: 0,
            scores: [0, 0],
            players: vec![],
            stats: Default::default(),
            core_match: None,
            core_started: false,
            server_id: None,
            max_players: 10,
            game_protocol: 2,
            data_fingerprint: "00ff".into(),
        };
        assert_eq!(heartbeat(&cfg, &s).state, ServerState::Ready);
        s.core_match = Some(ps_core_protocol::ids::MatchId::from_u128(9));
        assert_eq!(heartbeat(&cfg, &s).state, ServerState::Allocated);
        s.core_started = true;
        let hb = heartbeat(&cfg, &s);
        assert_eq!(
            (hb.state, hb.match_id, hb.tick_rate),
            (ServerState::InMatch, s.core_match, 128)
        );
        assert_eq!(hb.content_version, "v0.6.1");
    }
}
