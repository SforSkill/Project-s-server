//! Server counters (exported as Prometheus metrics and in `/status`).

use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize)]
pub struct ServerStats {
    pub uptime: f64,
    pub tick: u32,
    pub clients: u32,
    pub players: u32,
    pub bots: u32,
    pub packets_in: u64,
    pub packets_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub rejected_packets: u64,
    pub bad_messages: u64,
    /// Connection tickets received, and those that passed verification.
    pub tickets: u64,
    pub tickets_verified: u64,
    pub missing_cmds: u64,
    pub snapshots: u64,
    pub snapshot_bytes: u64,
    pub culled_entities: u64,
    pub kills: u64,
    /// Ticks that started later than one tick period after their deadline.
    pub late_ticks: u64,
    /// Simulation step durations over the last window (seconds).
    pub tick_last: f64,
    pub tick_avg: f64,
    pub tick_max: f64,
    pub tick_p99: f64,
    /// All-time step-duration histogram buckets (upper bounds in ms: 0.25, 0.5, 1, 2, 4, 7.8, +inf).
    pub tick_hist: [u64; 7],
    pub tick_sum: f64,
    pub tick_count: u64,
    #[serde(skip)]
    window: Vec<f64>,
}

pub const TICK_BUCKETS_MS: [f64; 6] = [0.25, 0.5, 1.0, 2.0, 4.0, 7.8125];

impl ServerStats {
    pub fn record_tick(&mut self, secs: f64) {
        self.tick_last = secs;
        self.tick_sum += secs;
        self.tick_count += 1;
        let ms = secs * 1000.0;
        let b = TICK_BUCKETS_MS
            .iter()
            .position(|&u| ms <= u)
            .unwrap_or(TICK_BUCKETS_MS.len());
        self.tick_hist[b] += 1;
        self.window.push(secs);
        if self.window.len() >= 128 {
            let mut w = std::mem::take(&mut self.window);
            w.sort_by(f64::total_cmp);
            self.tick_avg = w.iter().sum::<f64>() / w.len() as f64;
            self.tick_max = *w.last().unwrap_or(&0.0);
            self.tick_p99 = w[((w.len() as f64 * 0.99) as usize).min(w.len() - 1)];
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub name: String,
    pub version: String,
    pub map: String,
    pub profile: String,
    pub tick_rate: u32,
    pub tick: u32,
    pub phase: String,
    pub round: u16,
    pub scores: [u16; 2],
    /// (name, team, kills, deaths, bot)
    pub players: Vec<(String, String, u32, u32, bool)>,
    pub stats: ServerStats,
    /// Official match allocated by the Core, and whether it started (a
    /// roster player proved their account).
    pub core_match: Option<ps_core_protocol::ids::MatchId>,
    pub core_started: bool,
    /// Identity of the server for the Core (`[core] server_id`), if configured.
    pub server_id: Option<uuid::Uuid>,
    pub max_players: u32,
    pub game_protocol: u32,
    /// Fingerprint of the game data the server runs (hex).
    pub data_fingerprint: String,
}

impl Status {
    /// The public health report (`ps_core_protocol::heartbeat`): counts and
    /// versions only, no player names, scores or tactical state.
    pub fn heartbeat(&self, sent_at: i64) -> ps_core_protocol::heartbeat::ServerHeartbeat {
        use ps_core_protocol::heartbeat::{ServerHeartbeat, ServerState};
        let humans = self.players.iter().filter(|p| !p.4).count() as u32;
        ServerHeartbeat {
            server_id: ps_core_protocol::ids::ServerId(self.server_id.unwrap_or_default()),
            match_id: None,
            state: if humans > 0 {
                ServerState::InMatch
            } else {
                ServerState::Ready
            },
            build: self.version.clone(),
            game_protocol: ps_types::ProtocolVersion {
                major: self.game_protocol as _,
                minor: 0,
            },
            content_version: format!("data:{}", self.data_fingerprint),
            tick_rate: self.tick_rate,
            players: humans,
            max_players: self.max_players,
            tick_p99_us: (self.stats.tick_p99 * 1e6) as u32,
            sent_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_counts_humans_and_carries_no_names() {
        let st = Status {
            name: "Duel EU".into(),
            version: "0.6.0".into(),
            map: "aim_redline_ps".into(),
            profile: "duel".into(),
            tick_rate: 128,
            tick: 10,
            phase: "Live".into(),
            round: 3,
            scores: [2, 1],
            players: vec![
                ("Alice".into(), "Attack".into(), 3, 1, false),
                ("Bot 1".into(), "Defense".into(), 1, 3, true),
            ],
            stats: ServerStats {
                tick_p99: 0.0012,
                ..Default::default()
            },
            core_match: None,
            core_started: false,
            server_id: None,
            max_players: 10,
            game_protocol: 2,
            data_fingerprint: "00ff".into(),
        };
        let hb = st.heartbeat(42);
        assert_eq!(hb.players, 1);
        assert_eq!(hb.max_players, 10);
        assert_eq!(hb.tick_p99_us, 1200);
        assert_eq!(hb.game_protocol.major, 2);
        let json = serde_json::to_string(&hb).unwrap();
        assert!(
            !json.contains("Alice") && !json.contains("aim_redline_ps"),
            "{json}"
        );
        // The protocol's own decoder reads it back.
        let back: ps_core_protocol::heartbeat::ServerHeartbeat =
            serde_json::from_str(&json).unwrap();
        assert_eq!(back, hb);
    }
}
