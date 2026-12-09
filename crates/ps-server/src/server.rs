//! Sans-IO authoritative server: feed it datagrams and a clock, it returns
//! datagrams. The socket loop lives in [`crate::run`]; tests drive it directly.

use crate::config::{ServerConfig, SessionLaunch};
use crate::hosting::{AUTH_GRACE, CoreOut, Hosting};
use crate::identity::{IDENTITY_FORMAT, IdentityDoc, IdentityEvent, IdentityLog, TicketVerifier};
use crate::stats::ServerStats;
use crate::training::{self, Action};
use glam::Vec3;
use ps_core_protocol::heartbeat::{Allocation, Presence};
use ps_core_protocol::ids::AccountId;
use ps_rules::Mode;
use ps_sim::bots::BotTuning;
use ps_sim::{BombState, Controller, GameData, GameEvent, Level, ShotReport, Sim, SimConfig};
use ps_sim_core::cmd::{Buttons, UserCmd};
use ps_sim_core::{MAX_PLAYERS, PlayerId, Team};
use ps_sim_net::branch::Timeline;
use ps_sim_net::proto::{
    self, BombNet, ClientMsg, DropQ, EntityQ, GrenadeQ, PlayerInfo, SelfState, ServerMsg, ShotNet,
    SmokeNet, Snapshot, Welcome, eflags,
};
use ps_sim_net::record::{
    Origin, OriginKind, Recorder, ReplayFrame, ReplayHeader, SimInput, apply,
};
use ps_sim_net::retry::{Feed, Opponents, RetryPlan, prepare};
use ps_sim_net::scenario::{Attempt, Driver, Scenario, Setup};
use ps_transport::{Channel, MAX_MESSAGE, ServerEndpoint, ServerEvent};
use ps_visibility::{Target, Viewer, potentially_visible};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::BufWriter;
use std::net::SocketAddr;
use std::sync::Arc;

/// Commands further ahead than this are refused (ticks).
const MAX_CMD_AHEAD: u32 = 64;
/// Snapshot baselines kept per client.
const BASELINES: usize = 64;
/// Seconds a disconnected player keeps their slot in round-based modes.
const RECONNECT_GRACE: f64 = 120.0;
const FOOTSTEP_RANGE: f32 = 1100.0;
const SHOT_RANGE: f32 = 3500.0;

pub type Datagrams = Vec<(SocketAddr, Vec<u8>)>;

struct Client {
    conn: u32,
    player: Option<PlayerId>,
    name: String,
    host: bool,
    joined: bool,
    cmds: BTreeMap<u32, UserCmd>,
    newest_cmd: u32,
    snapshot_ack: u32,
    interp_ticks: f32,
    baselines: VecDeque<(u32, HashMap<u8, EntityQ>)>,
    /// Last time each other player passed the visibility test.
    seen: HashMap<u8, f64>,
    token: u64,
    late_cmds: u64,
    /// Rate limit of the training commands.
    training: training::Budget,
    /// Account proved by a Core ticket on this connection.
    verified: Option<crate::identity::Verified>,
    /// When the client joined (official matches: ticket deadline).
    joined_at: f64,
}

/// Slot kept for a disconnected player.
struct Reserved {
    player: PlayerId,
    token: u64,
    since: f64,
}

pub struct Server {
    pub cfg: ServerConfig,
    pub data: Arc<GameData>,
    pub sim: Sim,
    endpoint: ServerEndpoint,
    clients: HashMap<u32, Client>,
    /// Last placement each player asked for (`reset_position`), by slot;
    /// forgotten when the slot is freed.
    training_homes: HashMap<u8, ps_sim::training::Teleport>,
    reserved: Vec<Reserved>,
    recorder: Option<Recorder<BufWriter<File>>>,
    /// Verified identities of the current replay (`<replay>.identity.json`).
    identity: Option<IdentityLog>,
    tickets: TicketVerifier,
    /// Newest ticket seen per account since the server started:
    /// `(issued_at, ticket_id)`. The Core issues a new ticket for every
    /// reconnection, so an older one is a copy or a replay.
    newest_ticket: HashMap<ps_core_protocol::ids::AccountId, (i64, uuid::Uuid)>,
    /// Official match allocated by the Core, if any.
    hosting: Option<Hosting>,
    /// Reports for the Core, sent by the link thread.
    core_out: Vec<CoreOut>,
    pub stats: ServerStats,
    last_players_sent: f64,
    ended_at: Option<f64>,
    pub log: Vec<String>,
    /// Datagrams produced outside `receive`/`tick` (admin kicks).
    pending: Datagrams,
    /// Weapon inspection (cosmetic): end tick and weapon, per player slot.
    inspect: Vec<Option<(u32, u8)>>,
    /// Practice session (Replay & Retry, scenario) instead of a match.
    session: Option<Session>,
    /// Signs the SHA-256 of every replay (`replay_signing_key`).
    signer: Option<ed25519_dalek::SigningKey>,
    replay_path: Option<std::path::PathBuf>,
}

/// A practice session: never a match, never in the official pool (its
/// replays carry an origin and no identity document).
enum Session {
    /// The first client takes `slot`; `feed` plays what the recording still
    /// dictates (ghosts).
    Retry {
        feed: Feed,
        slot: u8,
        claimed: bool,
    },
    Scenario {
        driver: Box<Driver>,
        claimed: bool,
    },
    /// Every recorded player plays back; clients watch as spectators.
    Playback {
        feed: Feed,
    },
}

fn load_signer(path: &std::path::Path) -> Result<ed25519_dalek::SigningKey, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bytes = hex::decode(text.trim())
        .map_err(|_| "clé de signature : hexadécimal attendu".to_string())?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "clé de signature : 32 octets attendus".to_string())?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
}

/// Length of a weapon inspection (matches the client animation).
const INSPECT_SECS: f32 = 2.2;

fn build_sim(data: &Arc<GameData>, cfg: &ServerConfig, seed: u64) -> Result<Sim, String> {
    let def = data
        .maps
        .get(&cfg.map)
        .ok_or_else(|| {
            format!(
                "carte inconnue « {} » (disponibles : {})",
                cfg.map,
                data.maps.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?
        .clone();
    let level =
        Arc::new(Level::build(def, &data.materials, &data.movement).map_err(|e| e.to_string())?);
    let rules = data.rules_profile(&cfg.profile)?;
    let sim_cfg = SimConfig {
        tick_rate: cfg.tick_rate,
        lag_comp: cfg.lag_compensation,
        bot_difficulty: cfg.bot_difficulty,
        bots: cfg.bot,
        ..SimConfig::default()
    };
    Sim::new(data.clone(), level, rules, sim_cfg, seed)
}

pub(crate) fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("OS random generator");
    u64::from_le_bytes(b)
}

impl Server {
    pub fn new(cfg: ServerConfig, data: Arc<GameData>) -> Result<Server, String> {
        cfg.validate()?;
        let seed = cfg.seed.unwrap_or_else(random_u64);
        let sim = build_sim(&data, &cfg, seed)?;
        let cfg_core = cfg.core.clone();
        let endpoint = ServerEndpoint::new(cfg.max_clients);
        let mut s = Server {
            cfg,
            data,
            sim,
            endpoint,
            clients: HashMap::new(),
            training_homes: HashMap::new(),
            reserved: Vec::new(),
            recorder: None,
            identity: None,
            tickets: TicketVerifier::new(&cfg_core)?,
            newest_ticket: HashMap::new(),
            hosting: None,
            core_out: Vec::new(),
            stats: ServerStats::default(),
            last_players_sent: 0.0,
            ended_at: None,
            log: Vec::new(),
            pending: Vec::new(),
            inspect: vec![None; MAX_PLAYERS],
            session: None,
            signer: None,
            replay_path: None,
        };
        if let Some(k) = s.cfg.replay_signing_key.clone() {
            s.signer = Some(load_signer(&k)?);
        }
        if let Some(launch) = s.cfg.session.clone() {
            s.begin_session(&launch)?;
            return Ok(s);
        }
        s.start_recording();
        for _ in 0..s.cfg.bots {
            s.add_bot(None);
        }
        s.fill_bots();
        Ok(s)
    }

    /// Sets up a practice session: the recorded match at the retry tick with
    /// the hand-over applied, or a scenario placed and equipped.
    fn begin_session(&mut self, launch: &SessionLaunch) -> Result<(), String> {
        if self.cfg.core.enabled() {
            return Err(
                "une session d'entraînement ne tourne pas sur un serveur à tickets du Core".into(),
            );
        }
        match launch {
            SessionLaunch::Retry {
                replay,
                tick,
                slot,
                opponents,
            } => {
                let bytes =
                    std::fs::read(replay).map_err(|e| format!("{}: {e}", replay.display()))?;
                let tl = Timeline::load(self.data.clone(), &bytes, 1280)?;
                let plan = RetryPlan {
                    tick: *tick,
                    slot: *slot,
                    opponents: if opponents == "reactive" {
                        Opponents::Reactive
                    } else {
                        Opponents::Recorded
                    },
                };
                let (cursor, handover, feed) = prepare(&tl, &plan)?;
                self.cfg.map = tl.header.map.clone();
                self.cfg.profile = tl.header.profile.clone();
                self.sim = cursor.sim;
                let origin = Origin {
                    kind: OriginKind::Retry,
                    parent_digest: tl.digest,
                    parent_tick: *tick,
                    slot: Some(*slot),
                    note: plan.opponents.label().into(),
                };
                let n = tl.frames().iter().take_while(|f| f.tick < *tick).count();
                self.start_recording_with(
                    tl.header.clone(),
                    Some(origin),
                    &tl.frames()[..n],
                    &tl.states()[..n],
                );
                for i in handover {
                    self.input(i)?;
                }
                self.note(format!(
                    "reprise : tick {tick}, emplacement {slot}, adversaires {}",
                    plan.opponents.label()
                ));
                self.session = Some(Session::Retry {
                    feed,
                    slot: *slot,
                    claimed: false,
                });
            }
            SessionLaunch::Playback { replay, tick } => {
                let bytes =
                    std::fs::read(replay).map_err(|e| format!("{}: {e}", replay.display()))?;
                let tl = Timeline::load(self.data.clone(), &bytes, 1280)?;
                let cursor = tl.at((*tick).min(tl.end()))?;
                self.cfg.map = tl.header.map.clone();
                self.cfg.profile = tl.header.profile.clone();
                self.sim = cursor.sim;
                let feed = Feed::playback(&tl, *tick);
                self.note(format!(
                    "relecture de {} à partir du tick {tick}",
                    replay.display()
                ));
                self.session = Some(Session::Playback { feed });
            }
            SessionLaunch::Scenario { file } => {
                let text = std::fs::read_to_string(file)
                    .map_err(|e| format!("{}: {e}", file.display()))?;
                let sc: Scenario =
                    serde_json::from_str(&text).map_err(|e| format!("scénario : {e}"))?;
                let Setup {
                    sim,
                    header,
                    origin,
                    joins,
                    placement,
                } = Driver::setup(self.data.clone(), &sc, env!("CARGO_PKG_VERSION"))?;
                self.cfg.map = sc.map.clone();
                self.cfg.profile = "training".into();
                self.sim = sim;
                self.start_recording_with(header, Some(origin), &[], &[]);
                for i in joins {
                    self.input(i)?;
                }
                // Players spawn on the first step; place them right after it.
                let mut cmds: Vec<Option<UserCmd>> = (0..MAX_PLAYERS).map(|_| None).collect();
                if let Some(r) = &mut self.recorder {
                    let _ = r.step_sim(&self.sim, &cmds);
                }
                self.sim.step(&mut cmds);
                self.sim.drain();
                for i in placement {
                    self.input(i)?;
                }
                self.note(format!("scénario « {} » ({})", sc.title, sc.id));
                self.session = Some(Session::Scenario {
                    driver: Box::new(Driver::new(sc, self.sim.tick)),
                    claimed: false,
                });
            }
        }
        Ok(())
    }

    /// The slot a joining client takes in a session (the retried player, or
    /// the scenario's player), once.
    fn session_claim(&mut self) -> Option<PlayerId> {
        let slot = match &mut self.session {
            Some(Session::Retry { slot, claimed, .. }) if !*claimed => {
                *claimed = true;
                *slot
            }
            Some(Session::Scenario { claimed, .. }) if !*claimed => {
                *claimed = true;
                ps_sim_net::scenario::PLAYER_SLOT
            }
            _ => return None,
        };
        let p = self.sim.player_mut(PlayerId(slot))?;
        p.connected = true;
        p.disconnected_at = None;
        Some(PlayerId(slot))
    }

    /// End of a scenario attempt: tells the players, writes the result next
    /// to the replay, closes the replay.
    fn end_attempt(&mut self, a: Attempt) {
        let text = format!(
            "{} : {} — {:.1} s, {} élimination(s), {} dégâts subis, {}/{} touches",
            if a.success { "Réussi" } else { "Échoué" },
            a.reason,
            a.ticks as f32 / self.sim.rate.hz() as f32,
            a.kills,
            a.damage_taken,
            a.hits,
            a.shots
        );
        self.note(text.clone());
        self.broadcast(Channel::Reliable, &ServerMsg::Notice(text));
        if let Some(p) = &self.replay_path
            && let Ok(json) = serde_json::to_string_pretty(&a)
        {
            let _ = std::fs::write(p.with_extension("attempt.json"), json);
        }
        self.finish_recording();
    }

    fn note(&mut self, msg: String) {
        tracing::info!("{msg}");
        self.log.push(msg);
        if self.log.len() > 200 {
            self.log.remove(0);
        }
    }

    fn start_recording(&mut self) {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let header = ReplayHeader {
            game_version: env!("CARGO_PKG_VERSION").into(),
            map: self.cfg.map.clone(),
            profile: self.cfg.profile.clone(),
            rules: self.sim.rules.cfg.clone(),
            sim: self.sim.cfg.clone(),
            seed: self.sim.seed,
            data_fingerprint: self.data.fingerprint(),
            started_unix: unix,
        };
        self.start_recording_with(header, None, &[], &[]);
    }

    /// Starts a replay. A practice replay (`origin`) begins with the frames
    /// of its parent (`prefix`) and has no identity document: it never enters
    /// the official pool.
    fn start_recording_with(
        &mut self,
        header: ReplayHeader,
        origin: Option<Origin>,
        prefix: &[ReplayFrame],
        prefix_states: &[Option<u64>],
    ) {
        let Some(dir) = self.cfg.replay_dir.clone() else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("replays désactivés : {e}");
            return;
        }
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let kind = match origin.as_ref().map(|o| o.kind) {
            Some(OriginKind::Retry) => "retry".to_string(),
            Some(OriginKind::Scenario) => "scenario".to_string(),
            Some(_) => "branch".to_string(),
            None => self.cfg.profile.clone(),
        };
        // Two matches can start in the same second (map change right after
        // a start): never overwrite a replay.
        let mut path = dir.join(format!("{}_{}_{}.psrp", unix, self.cfg.map, kind));
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{}_{}_{}-{n}.psrp", unix, self.cfg.map, kind));
            n += 1;
        }
        let practice = origin.is_some();
        match File::create(&path)
            .map_err(|e| e.to_string())
            .and_then(|f| {
                let mut r = Recorder::with_origin(BufWriter::new(f), &header, origin.as_ref())
                    .map_err(|e| e.to_string())?;
                r.prefix(prefix, prefix_states).map_err(|e| e.to_string())?;
                Ok(r)
            }) {
            Ok(r) => {
                self.recorder = Some(r);
                self.replay_path = Some(path.clone());
                if practice {
                    self.note(format!("enregistrement de la session : {}", path.display()));
                    return;
                }
                self.identity = Some(IdentityLog::new(
                    &path,
                    IdentityDoc {
                        format: IDENTITY_FORMAT,
                        replay: path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        server_id: self.cfg.core.server_id,
                        server_version: env!("CARGO_PKG_VERSION").into(),
                        game_protocol: proto::GAME_PROTOCOL,
                        data_fingerprint: format!("{:016x}", self.data.fingerprint()),
                        started_unix: unix,
                        closed_unix: None,
                        end_tick: None,
                        events: Vec::new(),
                    },
                ));
                self.note(format!("enregistrement du replay : {}", path.display()));
            }
            Err(e) => tracing::warn!("replay non enregistré : {e}"),
        }
    }

    /// Applies an input to the sim and records it.
    fn input(&mut self, i: SimInput) -> Result<Option<PlayerId>, String> {
        let r = apply(&mut self.sim, &i);
        if let (SimInput::Leave { slot }, Ok(_)) = (&i, &r) {
            self.training_homes.remove(slot);
        }
        if r.is_ok()
            && let Some(rec) = &mut self.recorder
        {
            let i = match (i, &r) {
                (
                    SimInput::Join {
                        name, bot, team, ..
                    },
                    Ok(Some(id)),
                ) => SimInput::Join {
                    slot: id.0,
                    name,
                    bot,
                    team,
                },
                (i, _) => i,
            };
            let tick = self.sim.tick;
            if let Some(log) = &mut self.identity {
                match (&i, &r) {
                    (
                        SimInput::Join {
                            slot, name, bot, ..
                        },
                        _,
                    ) => log.push(IdentityEvent::Join {
                        tick,
                        slot: *slot,
                        name: name.clone(),
                        bot: *bot,
                    }),
                    (SimInput::Leave { slot }, _) => {
                        log.push(IdentityEvent::Leave { tick, slot: *slot })
                    }
                    _ => {}
                }
            }
            rec.input(tick, i);
        }
        r
    }

    /// Closes the replay and its identity document (match over, map change,
    /// write error, shutdown).
    fn finish_recording(&mut self) {
        if let Some(r) = &mut self.recorder {
            let signer = self.signer.clone();
            let _ = r.finish_signed(self.sim.tick, |digest| {
                use ed25519_dalek::Signer;
                signer.map(|k| k.sign(digest).to_bytes().to_vec())
            });
        }
        self.recorder = None;
        if let Some(mut log) = self.identity.take() {
            log.close(self.sim.tick, unix_now_ms() as u64 / 1000);
        }
    }

    /// A connection ticket from a joined client: verified against the Core
    /// keys, the result is written beside the replay. Never trusted otherwise.
    ///
    /// One account, one connection, newest ticket wins:
    /// - a ticket older than the newest seen for the account is refused
    ///   (copy, replay of an intercepted ticket);
    /// - the same ticket on a second connection is refused;
    /// - a newer ticket on another connection takes over: the old connection
    ///   (usually half-open after a network loss) is closed.
    fn authenticate(&mut self, conn: u32, json: &str, now: f64, out: &mut Datagrams) {
        let Some(slot) = self.clients.get(&conn).and_then(|c| c.player) else {
            return;
        };
        let tick = self.sim.tick;
        let mut replaced = None;
        let res = self.tickets.verify(json, unix_now_ms()).and_then(|v| {
            if let Some(h) = &self.hosting {
                if v.match_id != h.match_id().0 {
                    return Err("ticket d'un autre match".to_string());
                }
                if h.team_of(v.account_id).is_none() || h.team_of(v.account_id) != v.team {
                    return Err("compte absent de l'effectif de ce match".to_string());
                }
            }
            if let Some((iat, tid)) = self.newest_ticket.get(&v.account_id)
                && (v.issued_at < *iat || (v.issued_at == *iat && v.ticket_id != *tid))
            {
                return Err("ticket remplacé par un ticket plus récent".to_string());
            }
            let holder = self.clients.iter().find(|(k, c)| {
                **k != conn
                    && c.verified
                        .as_ref()
                        .is_some_and(|o| o.account_id == v.account_id)
            });
            match holder {
                Some((k, c))
                    if c.verified
                        .as_ref()
                        .is_some_and(|o| o.issued_at < v.issued_at) =>
                {
                    replaced = Some(*k);
                    Ok(v)
                }
                Some(_) => Err("compte déjà connecté sur ce serveur".to_string()),
                None => Ok(v),
            }
        });
        if let Ok(v) = &res {
            self.newest_ticket
                .insert(v.account_id, (v.issued_at, v.ticket_id));
        }
        if let Some(old) = replaced {
            self.send(
                old,
                Channel::Reliable,
                &ServerMsg::Kicked("compte reconnecté depuis une autre connexion".into()),
            );
            self.endpoint.flush_one(old, now, out);
            self.endpoint.kick(old, "replaced", now, out);
            self.drop_client(old, "replaced", now);
        }
        if let (Ok(v), Some(c)) = (&res, self.clients.get_mut(&conn)) {
            c.verified = Some(v.clone());
        }
        if let Ok(v) = &res {
            self.on_verified(conn, v.account_id);
        }
        let (event, notice) = match res {
            Ok(v) => {
                let who = format!("compte vérifié ({})", v.account_id);
                (
                    IdentityEvent::Verified {
                        tick,
                        slot: slot.0,
                        who: v,
                    },
                    who,
                )
            }
            Err(reason) => (
                IdentityEvent::Rejected {
                    tick,
                    slot: slot.0,
                    reason: reason.clone(),
                },
                format!("ticket refusé : {reason}"),
            ),
        };
        self.stats.tickets += 1;
        if matches!(event, IdentityEvent::Verified { .. }) {
            self.stats.tickets_verified += 1;
        }
        if let Some(log) = &mut self.identity {
            log.push(event);
        }
        self.send(conn, Channel::Reliable, &ServerMsg::Notice(notice));
    }

    pub fn add_bot(&mut self, team: Option<Team>) -> Option<PlayerId> {
        let n = self
            .sim
            .iter_players()
            .filter(|p| p.controller == Controller::Bot)
            .count();
        let names = [
            "Ash", "Birch", "Cedar", "Dune", "Ember", "Flint", "Gale", "Haze", "Iris", "Jade",
            "Kite", "Lynx", "Moss", "Nova", "Onyx", "Pike",
        ];
        let name = format!("BOT {}", names[n % names.len()]);
        self.input(SimInput::Join {
            slot: u8::MAX,
            name,
            bot: true,
            team,
        })
        .ok()
        .flatten()
    }

    pub fn remove_bots(&mut self) {
        let bots: Vec<_> = self
            .sim
            .iter_players()
            .filter(|p| p.controller == Controller::Bot)
            .map(|p| p.id.0)
            .collect();
        for slot in bots {
            let _ = self.input(SimInput::Leave { slot });
        }
    }

    /// Fills teams with bots up to the profile's team size.
    fn fill_bots(&mut self) {
        if !self.cfg.fill_with_bots {
            return;
        }
        let size = self.sim.rules.cfg.team_size as usize;
        for t in [Team::Attack, Team::Defense] {
            while self.sim.team_count(t) < size {
                if self.add_bot(Some(t)).is_none() {
                    return;
                }
            }
            // Too many players: drop bots first.
            while self.sim.team_count(t) > size {
                let Some(b) = self
                    .sim
                    .iter_players()
                    .find(|p| p.team == t && p.controller == Controller::Bot)
                    .map(|p| p.id.0)
                else {
                    break;
                };
                let _ = self.input(SimInput::Leave { slot: b });
            }
        }
    }

    pub fn clients(&self) -> usize {
        self.clients.values().filter(|c| c.joined).count()
    }

    /// Feeds one received datagram.
    pub fn receive(&mut self, from: SocketAddr, pkt: &[u8], now: f64, out: &mut Datagrams) {
        self.stats.packets_in += 1;
        self.stats.bytes_in += pkt.len() as u64;
        let mut events = Vec::new();
        self.endpoint.receive(from, pkt, now, out, &mut events);
        self.handle_events(events, now, out);
    }

    fn handle_events(&mut self, events: Vec<ServerEvent>, now: f64, out: &mut Datagrams) {
        for e in events {
            match e {
                ServerEvent::Connected { addr, conn_id } => {
                    let host = self.cfg.listen_host
                        && addr.ip().is_loopback()
                        && !self.clients.values().any(|c| c.host);
                    self.clients.insert(
                        conn_id,
                        Client {
                            conn: conn_id,
                            player: None,
                            name: String::new(),
                            host,
                            joined: false,
                            cmds: BTreeMap::new(),
                            newest_cmd: 0,
                            snapshot_ack: 0,
                            interp_ticks: 0.0,
                            baselines: VecDeque::new(),
                            seen: HashMap::new(),
                            token: 0,
                            late_cmds: 0,
                            training: training::Budget::default(),
                            verified: None,
                            joined_at: 0.0,
                        },
                    );
                }
                ServerEvent::Message {
                    conn_id,
                    channel,
                    data,
                } => {
                    if channel == Channel::Input || channel == Channel::Reliable {
                        match proto::decode::<ClientMsg>(&data) {
                            Ok(m) => self.handle_msg(conn_id, m, now, out),
                            Err(_) => self.stats.bad_messages += 1,
                        }
                    }
                }
                ServerEvent::Disconnected { conn_id, reason } => {
                    self.drop_client(conn_id, &reason, now)
                }
            }
        }
    }

    fn send(&mut self, conn: u32, ch: Channel, msg: &ServerMsg) {
        if let Some(c) = self.endpoint.connection_mut(conn) {
            let _ = c.send(ch, proto::encode(msg));
        }
    }

    fn broadcast(&mut self, ch: Channel, msg: &ServerMsg) {
        let ids: Vec<u32> = self
            .clients
            .values()
            .filter(|c| c.joined)
            .map(|c| c.conn)
            .collect();
        let bytes = proto::encode(msg);
        for id in ids {
            if let Some(c) = self.endpoint.connection_mut(id) {
                let _ = c.send(ch, bytes.clone());
            }
        }
    }

    fn drop_client(&mut self, conn: u32, reason: &str, now: f64) {
        let Some(c) = self.clients.remove(&conn) else {
            return;
        };
        // A roster player left an official match: the Core keeps them on it
        // and issues a new ticket when they come back. A connection replaced
        // by a newer one is not a departure.
        if let (Some(h), Some(v)) = (&mut self.hosting, &c.verified)
            && reason != "replaced"
            && !h.reported
            && h.team_of(v.account_id).is_some()
            && h.away.insert(v.account_id)
        {
            let o = h.presence(v.account_id, Presence::Disconnected);
            self.core_out.push(o);
        }
        let Some(id) = c.player else { return };
        self.note(format!("{} s'est déconnecté ({reason})", c.name));
        let round_based = matches!(self.sim.mode(), Mode::Competitive | Mode::Duel);
        if round_based && reason != "leave" {
            if let Some(p) = self.sim.player_mut(id) {
                p.connected = false;
                p.disconnected_at = Some(now);
            }
            self.reserved.push(Reserved {
                player: id,
                token: c.token,
                since: now,
            });
        } else {
            let _ = self.input(SimInput::Leave { slot: id.0 });
            self.fill_bots();
        }
        self.broadcast(
            Channel::Reliable,
            &ServerMsg::Notice(format!("{} a quitté la partie", c.name)),
        );
    }

    fn handle_msg(&mut self, conn: u32, m: ClientMsg, now: f64, out: &mut Datagrams) {
        // A client removed earlier in the same batch (refused `Join`, kick):
        // its remaining messages are dropped. Every branch below may assume
        // `self.clients[&conn]` exists.
        let Some(joined) = self.clients.get(&conn).map(|c| c.joined) else {
            return;
        };
        match m {
            ClientMsg::Join {
                name,
                protocol,
                data_fingerprint,
                version,
                reconnect,
            } => {
                if joined {
                    return;
                }
                if protocol != proto::GAME_PROTOCOL || data_fingerprint != self.data.fingerprint() {
                    let msg = format!(
                        "version incompatible (serveur {} protocole {}, client {version} protocole {protocol}) ou données de jeu différentes",
                        env!("CARGO_PKG_VERSION"),
                        proto::GAME_PROTOCOL
                    );
                    self.send(conn, Channel::Reliable, &ServerMsg::Kicked(msg));
                    self.endpoint.kick(conn, "incompatible", now, out);
                    self.clients.remove(&conn);
                    return;
                }
                let name: String = name
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(24)
                    .collect::<String>()
                    .trim()
                    .to_string();
                let name = if name.is_empty() {
                    "Joueur".to_string()
                } else {
                    name
                };
                // Reconnection to a kept slot.
                let mut player = None;
                if let Some(tok) = reconnect
                    && let Some(i) = self.reserved.iter().position(|r| r.token == tok)
                {
                    let r = self.reserved.remove(i);
                    if let Some(p) = self.sim.player_mut(r.player) {
                        p.connected = true;
                        p.disconnected_at = None;
                        player = Some(r.player);
                    }
                }
                let token = random_u64();
                if player.is_none() {
                    player = self.session_claim();
                }
                if player.is_none() && matches!(self.session, Some(Session::Playback { .. })) {
                    player = self
                        .input(SimInput::Join {
                            slot: u8::MAX,
                            name: name.clone(),
                            bot: false,
                            team: Some(Team::Spectator),
                        })
                        .ok()
                        .flatten();
                }
                if player.is_none() {
                    // Make room by removing a bot when teams are full.
                    let auto = self.sim.auto_team();
                    let bot = self
                        .sim
                        .iter_players()
                        .find(|p| p.controller == Controller::Bot && p.team == auto)
                        .map(|p| p.id.0);
                    if self.cfg.fill_with_bots
                        && let Some(b) = bot
                    {
                        let _ = self.input(SimInput::Leave { slot: b });
                    }
                    player = self
                        .input(SimInput::Join {
                            slot: u8::MAX,
                            name: name.clone(),
                            bot: false,
                            team: None,
                        })
                        .ok()
                        .flatten();
                }
                let Some(id) = player else {
                    self.send(
                        conn,
                        Channel::Reliable,
                        &ServerMsg::Kicked("serveur complet".into()),
                    );
                    self.endpoint.kick(conn, "full", now, out);
                    self.clients.remove(&conn);
                    return;
                };
                let host = {
                    let c = self.clients.get_mut(&conn).expect("client");
                    c.player = Some(id);
                    c.name = name.clone();
                    c.joined = true;
                    c.joined_at = now;
                    c.token = token;
                    c.host
                };
                let w = Welcome {
                    you: id.0,
                    server_name: self.cfg.name.clone(),
                    tick_rate: self.sim.rate.hz(),
                    tick: self.sim.tick,
                    map: self.cfg.map.clone(),
                    profile: self.cfg.profile.clone(),
                    rules: self.sim.rules.cfg.clone(),
                    sim: self.sim.cfg.clone(),
                    data_fingerprint: self.data.fingerprint(),
                    host,
                    reconnect_token: token,
                };
                self.send(conn, Channel::Reliable, &ServerMsg::Welcome(Box::new(w)));
                let motd = self.cfg.motd.clone();
                self.send(conn, Channel::Reliable, &ServerMsg::Notice(motd));
                self.send_world_state(conn);
                self.note(format!("{name} a rejoint (slot {})", id.0));
                self.broadcast(
                    Channel::Reliable,
                    &ServerMsg::Notice(format!("{name} a rejoint la partie")),
                );
                self.fill_bots();
                self.last_players_sent = 0.0;
            }
            _ if !joined => {}
            ClientMsg::Cmds {
                cmds,
                snapshot_ack,
                interp_ticks,
            } => {
                let tick = self.sim.tick;
                let c = self.clients.get_mut(&conn).expect("client");
                if snapshot_ack > c.snapshot_ack && snapshot_ack <= tick {
                    c.snapshot_ack = snapshot_ack;
                }
                c.interp_ticks = interp_ticks.clamp(0.0, 64.0);
                // Clock feedback uses the newest command of the latest packet,
                // late or too early ones included: the client must learn either.
                if let Some(newest) = cmds.iter().map(|c| c.tick).max() {
                    c.newest_cmd = newest.clamp(tick.saturating_sub(1000), tick + 1000).max(1);
                }
                for cmd in cmds.into_iter().take(proto::CMD_REDUNDANCY * 2) {
                    if cmd.tick < tick {
                        if cmd.tick + 8 > tick && !c.cmds.contains_key(&cmd.tick) {
                            c.late_cmds += 1;
                        }
                        continue;
                    }
                    if cmd.tick > tick + MAX_CMD_AHEAD
                        || cmd.events.len() > ps_sim_core::cmd::MAX_EVENTS_PER_CMD
                    {
                        continue;
                    }
                    c.cmds.entry(cmd.tick).or_insert(cmd);
                }
            }
            ClientMsg::Team(t) => {
                let Some(id) = self.clients[&conn].player else {
                    return;
                };
                if self.hosting.is_some() {
                    self.send(
                        conn,
                        Channel::Reliable,
                        &ServerMsg::Notice(
                            "match officiel : les équipes sont fixées par le matchmaking".into(),
                        ),
                    );
                    return;
                }
                if let Err(e) = self.input(SimInput::Team {
                    slot: id.0,
                    team: t,
                }) {
                    self.send(conn, Channel::Reliable, &ServerMsg::Notice(e));
                }
                self.fill_bots();
                self.last_players_sent = 0.0;
            }
            ClientMsg::Buy(item) => {
                let Some(id) = self.clients[&conn].player else {
                    return;
                };
                if item.len() > 32 {
                    return;
                }
                if let Err(e) = self.input(SimInput::Buy { slot: id.0, item }) {
                    self.send(conn, Channel::Reliable, &ServerMsg::Notice(e));
                }
            }
            ClientMsg::Chat { team_only, text } => {
                let Some(id) = self.clients[&conn].player else {
                    return;
                };
                let text: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
                if text.trim().is_empty() {
                    return;
                }
                let ev = GameEvent::Chat {
                    from: Some(id),
                    team_only,
                    text,
                };
                let team = self.sim.player(id).map(|p| p.team);
                let ids: Vec<u32> = self
                    .clients
                    .values()
                    .filter(|c| {
                        c.joined
                            && (!team_only
                                || c.player.and_then(|p| self.sim.player(p)).map(|p| p.team)
                                    == team)
                    })
                    .map(|c| c.conn)
                    .collect();
                let msg = ServerMsg::Events(vec![ev]);
                for i in ids {
                    self.send(i, Channel::Reliable, &msg);
                }
            }
            ClientMsg::Host(cmd) => {
                if !self.clients[&conn].host {
                    self.send(
                        conn,
                        Channel::Reliable,
                        &ServerMsg::Notice("commande réservée à l'hôte".into()),
                    );
                    return;
                }
                let r = self.command(&cmd);
                self.send(conn, Channel::Reliable, &ServerMsg::Notice(r));
            }
            ClientMsg::Training(line) => self.training(conn, &line, now),
            ClientMsg::Authenticate(ticket) => {
                if joined {
                    self.authenticate(conn, &ticket, now, out);
                }
            }
            ClientMsg::Leave => {
                self.endpoint.kick(conn, "leave", now, out);
                self.drop_client(conn, "leave", now);
            }
        }
    }

    /// A training command from a connection: always for its own player.
    /// Commands past the rate limit are dropped without an answer (no reply
    /// to amplify a flood). Commands sent by the client before it received
    /// the `Placement` still carry the old aim; they apply for one round trip,
    /// then the client's commands carry the new absolute angles.
    fn training(&mut self, conn: u32, line: &str, now: f64) {
        let c = self.clients.get_mut(&conn).expect("client");
        let Some(id) = c.player else {
            return;
        };
        if !c.training.take(now) {
            return;
        }
        let msg = match self.training_line(id, line) {
            Ok(m) => m,
            Err(e) => ServerMsg::Notice(training::notice(&e)),
        };
        self.send(conn, Channel::Reliable, &msg);
    }

    /// Runs one training line for `id`. An accepted placement is applied and
    /// recorded (only then: a refused input must never reach the replay);
    /// the answer is the placement as the simulation normalized it.
    pub fn training_line(&mut self, id: PlayerId, line: &str) -> Result<ServerMsg, String> {
        // Never in a competitive match: the simulation refuses too, this is
        // the first gate.
        if self.sim.mode() != Mode::Training {
            return Err("commande réservée aux sessions d'entraînement".into());
        }
        let current = self
            .sim
            .training_placement(id)
            .ok_or("commande impossible : joueur mort")?;
        let to = match training::plan(line, current)? {
            Action::Report(block) => return Ok(ServerMsg::Notice(block)),
            Action::Query(cmd) => {
                return self
                    .sim
                    .training_report(id, &cmd)
                    .map(ServerMsg::Notice)
                    .ok_or_else(|| "commande impossible : joueur mort".into());
            }
            Action::Op(op) => {
                self.input(SimInput::Training { slot: id.0, op })?;
                tracing::debug!(slot = id.0, tick = self.sim.tick, "commande d'entraînement");
                let placed = self
                    .sim
                    .training_placement(id)
                    .ok_or("commande impossible : joueur mort")?;
                return Ok(ServerMsg::Placement(placed));
            }
            Action::LookAt(p) => current.look_at(p, &self.data.movement)?,
            Action::ResetPosition => *self
                .training_homes
                .get(&id.0)
                .ok_or("aucune position enregistrée (setpos ou lineup_load d'abord)")?,
            Action::Place(to) => to,
        };
        self.input(SimInput::Teleport { slot: id.0, to })?;
        tracing::debug!(slot = id.0, tick = self.sim.tick, "commande d'entraînement");
        let placed = self
            .sim
            .training_placement(id)
            .ok_or("commande impossible : joueur mort")?;
        self.training_homes.insert(id.0, placed);
        Ok(ServerMsg::Placement(placed))
    }

    /// Host / admin commands. Returns a human-readable result.
    pub fn command(&mut self, line: &str) -> String {
        let mut it = line.split_whitespace();
        let cmd = it.next().unwrap_or("");
        let arg = it.next();
        match cmd {
            "bots" | "addbot" => {
                let n: u32 = arg.and_then(|a| a.parse().ok()).unwrap_or(1).min(32);
                let team = match it.next() {
                    Some("attack" | "a" | "t") => Some(Team::Attack),
                    Some("defense" | "d" | "ct") => Some(Team::Defense),
                    _ => None,
                };
                let added = (0..n).filter(|_| self.add_bot(team).is_some()).count();
                self.last_players_sent = 0.0;
                format!("{added} bot(s) ajouté(s)")
            }
            "kickbots" => {
                self.remove_bots();
                self.last_players_sent = 0.0;
                "bots retirés".into()
            }
            "difficulty" => {
                let tuning = match arg {
                    Some(a) => match a.parse::<f32>() {
                        Ok(d) if (0.0..=1.0).contains(&d) => {
                            self.cfg.bot_difficulty = d;
                            self.sim.cfg.bot_difficulty = d;
                            Some(BotTuning::from_difficulty(d))
                        }
                        Ok(_) => None,
                        Err(_) => BotTuning::preset(a),
                    },
                    None => None,
                };
                match tuning {
                    Some(t) => {
                        self.cfg.bot = Some(t);
                        self.sim.set_bot_tuning(t);
                        format!(
                            "bots : visée {:.2}, tactique {:.2}",
                            t.mechanical_skill, t.tactical_intelligence
                        )
                    }
                    None => "usage : difficulty <0..1 | easy | normal | hard | expert | smart | aimer>".into(),
                }
            }
            "bot" => {
                // `bot <clé> <0..1>`: one parameter of the [bot] table.
                let mut t = self.sim.bot_tuning();
                let value = it.next().and_then(|v| v.parse::<f32>().ok());
                let field = match arg {
                    Some("mechanical_skill") => &mut t.mechanical_skill,
                    Some("tactical_intelligence") => &mut t.tactical_intelligence,
                    Some("teamwork") => &mut t.teamwork,
                    Some("aggressiveness") => &mut t.aggressiveness,
                    Some("reaction_variability") => &mut t.reaction_variability,
                    Some("human_error") => &mut t.human_error,
                    Some("personality_spread") => &mut t.personality_spread,
                    _ => return format!("réglages des bots : {t:?}"),
                };
                let Some(v) = value.filter(|v| (0.0..=1.0).contains(v)) else {
                    return "usage : bot <clé> <0..1>".into();
                };
                *field = v;
                self.cfg.bot = Some(t);
                self.sim.set_bot_tuning(t);
                format!("réglages des bots : {t:?}")
            }
            "botinfo" => {
                // Diagnostic for the host/admin only (never sent to players).
                let mut ids: Vec<_> = self.sim.bots.keys().copied().collect();
                ids.sort_unstable_by_key(|p| p.0);
                let lines: Vec<String> = ids
                    .into_iter()
                    .filter_map(|id| self.sim.bot_debug(id))
                    .map(|d| {
                        format!(
                            "#{} {} {} [{}] cible {:?} réaction {:?} ms",
                            d.id,
                            d.role,
                            d.intent,
                            d.reasons.join(", "),
                            d.target,
                            d.reaction_ms.map(|r| r.round())
                        )
                    })
                    .collect();
                if lines.is_empty() { "aucun bot".into() } else { lines.join("
") }
            }
            "start" => {
                let _ = self.input(SimInput::ForceStart);
                "partie lancée".into()
            }
            "restart" => self.change_map(None, None),
            "map" => match arg {
                Some(m) => self.change_map(Some(m.to_string()), it.next().map(str::to_string)),
                None => format!("cartes : {}", self.data.maps.keys().cloned().collect::<Vec<_>>().join(", ")),
            },
            "mode" | "profile" => match arg {
                Some(p) => self.change_map(None, Some(p.to_string())),
                None => format!("profils : {}", self.data.rules.profiles.keys().cloned().collect::<Vec<_>>().join(", ")),
            },
            "say" => {
                let text = line.trim_start_matches("say").trim().to_string();
                self.broadcast(Channel::Reliable, &ServerMsg::Notice(format!("[serveur] {text}")));
                "ok".into()
            }
            "kick" => {
                let Some(name) = arg else { return "usage : kick <nom|slot>".into() };
                let target = self.clients.values().find(|c| c.name == name || c.player.is_some_and(|p| p.0.to_string() == name)).map(|c| c.conn);
                match target {
                    Some(conn) => {
                        self.send(conn, Channel::Reliable, &ServerMsg::Kicked("exclu par l'administrateur".into()));
                        let mut out = Vec::new();
                        let now = self.stats.uptime;
                        self.endpoint.flush_one(conn, now, &mut out);
                        self.pending.extend(out);
                        self.endpoint.kick(conn, "kick", now, &mut self.pending);
                        self.drop_client(conn, "leave", now);
                        format!("{name} exclu")
                    }
                    None => format!("joueur « {name} » introuvable"),
                }
            }
            "status" => format!("{} | {} | tick {} | {} clients | {} joueurs", self.cfg.map, self.cfg.profile, self.sim.tick, self.clients(), self.sim.iter_players().filter(|p| !p.is_dummy()).count()),
            _ => "commandes : bots N [attack|defense], kickbots, difficulty X, start, restart, map NOM [profil], mode PROFIL, say TEXTE, kick NOM, status".into(),
        }
    }

    /// Rebuilds the simulation (map or profile change, restart). Humans are re-added.
    fn change_map(&mut self, map: Option<String>, profile: Option<String>) -> String {
        let mut cfg = self.cfg.clone();
        if let Some(m) = map {
            cfg.map = m;
        }
        if let Some(p) = profile {
            cfg.profile = p;
        }
        let sim = match build_sim(&self.data, &cfg, random_u64()) {
            Ok(s) => s,
            Err(e) => return e,
        };
        self.finish_recording();
        let bots = self
            .sim
            .iter_players()
            .filter(|p| p.controller == Controller::Bot)
            .map(|p| p.team)
            .collect::<Vec<_>>();
        self.cfg = cfg;
        self.sim = sim;
        self.reserved.clear();
        self.ended_at = None;
        self.start_recording();
        let mut conns: Vec<u32> = self
            .clients
            .values()
            .filter(|c| c.joined)
            .map(|c| c.conn)
            .collect();
        conns.sort();
        for conn in conns {
            let name = self.clients[&conn].name.clone();
            let id = self
                .input(SimInput::Join {
                    slot: u8::MAX,
                    name,
                    bot: false,
                    team: None,
                })
                .ok()
                .flatten();
            let token = self.clients[&conn].token;
            let host = {
                let c = self.clients.get_mut(&conn).expect("client");
                c.player = id;
                c.cmds.clear();
                c.baselines.clear();
                c.snapshot_ack = 0;
                c.seen.clear();
                c.host
            };
            if let Some(id) = id {
                // The new replay carries the accounts already proved on this
                // connection (the ticket is not sent again).
                let tick = self.sim.tick;
                if let (Some(v), Some(log)) =
                    (self.clients[&conn].verified.clone(), &mut self.identity)
                {
                    log.push(IdentityEvent::Verified {
                        tick,
                        slot: id.0,
                        who: v,
                    });
                }
                let w = Welcome {
                    you: id.0,
                    server_name: self.cfg.name.clone(),
                    tick_rate: self.sim.rate.hz(),
                    tick: self.sim.tick,
                    map: self.cfg.map.clone(),
                    profile: self.cfg.profile.clone(),
                    rules: self.sim.rules.cfg.clone(),
                    sim: self.sim.cfg.clone(),
                    data_fingerprint: self.data.fingerprint(),
                    host,
                    reconnect_token: token,
                };
                self.send(conn, Channel::Reliable, &ServerMsg::Welcome(Box::new(w)));
            }
        }
        for t in bots {
            self.add_bot(if self.sim.mode() == Mode::Deathmatch {
                None
            } else {
                Some(t)
            });
        }
        self.fill_bots();
        self.last_players_sent = 0.0;
        let msg = format!("carte {} — mode {}", self.cfg.map, self.cfg.profile);
        self.note(msg.clone());
        msg
    }

    fn send_world_state(&mut self, conn: u32) {
        let now = self.sim.now();
        let smokes: Vec<_> = self
            .sim
            .smokes
            .iter()
            .filter(|s| s.end > now)
            .map(smoke_net)
            .collect();
        for s in smokes {
            self.send(conn, Channel::Reliable, &ServerMsg::Smoke(s));
        }
        let fires: Vec<_> = self
            .sim
            .fires
            .iter()
            .filter(|f| f.end > now)
            .map(|f| ServerMsg::Fire {
                id: f.id,
                cells: f.cells.clone(),
                start: f.start,
                end: f.end,
            })
            .collect();
        for f in fires {
            self.send(conn, Channel::Reliable, &f);
        }
    }

    /// Runs one simulation tick and queues the outgoing traffic.
    pub fn tick(&mut self, now: f64, out: &mut Datagrams) {
        self.stats.uptime = now;
        out.append(&mut self.pending);
        let tick = self.sim.tick;
        // Commands for this tick.
        let mut cmds: Vec<Option<UserCmd>> = (0..MAX_PLAYERS).map(|_| None).collect();
        let mut buffers = Vec::new();
        for c in self.clients.values_mut() {
            let Some(id) = c.player else { continue };
            while let Some((&t, _)) = c.cmds.first_key_value() {
                if t < tick {
                    c.cmds.pop_first();
                } else {
                    break;
                }
            }
            match c.cmds.remove(&tick) {
                Some(cmd) => cmds[id.0 as usize] = Some(cmd),
                None => self.stats.missing_cmds += 1,
            }
            // No command yet: unknown (sent as i16::MIN), not a huge negative buffer.
            buffers.push((
                c.conn,
                if c.newest_cmd == 0 {
                    i64::MIN
                } else {
                    c.newest_cmd as i64 - tick as i64
                },
            ));
        }
        // Disconnected players stand still.
        for r in &self.reserved {
            if let Some(p) = self.sim.player(r.player) {
                cmds[r.player.0 as usize] = Some(UserCmd {
                    tick,
                    view_start: p.view,
                    view_end: p.view,
                    view_time: ps_sim_core::SimTime::new(tick, 0.0),
                    ..Default::default()
                });
            }
        }
        // Expected view lag for lag compensation (ticks).
        // A command for tick T was produced about (RTT + buffer) ticks before T,
        // while the client was showing entities `interp` ticks in the past.
        for c in self.clients.values() {
            let Some(id) = c.player else { continue };
            let rtt = self
                .endpoint
                .connection(c.conn)
                .map(|k| k.rtt())
                .unwrap_or(0.0);
            let rate = self.sim.rate.hz() as f64;
            let buffer = (c.newest_cmd as f64 - tick as f64).clamp(0.0, 32.0);
            if let Some(p) = self.sim.player_mut(id) {
                p.expected_view_lag = rtt * rate + c.interp_ticks as f64 + buffer;
            }
        }
        // Practice session: what the recording still dictates (retry), the
        // opponents' delays and scripts (scenario).
        match self.session.take() {
            Some(Session::Retry {
                mut feed,
                slot,
                claimed,
            }) => {
                let live = cmds[slot as usize].take();
                for i in feed.before_step(&mut self.sim, &mut cmds) {
                    if let Some(r) = &mut self.recorder {
                        r.input(tick, i);
                    }
                }
                if live.is_some() {
                    cmds[slot as usize] = live;
                }
                self.session = Some(Session::Retry {
                    feed,
                    slot,
                    claimed,
                });
            }
            Some(Session::Scenario {
                mut driver,
                claimed,
            }) => {
                for i in driver.before_step(&self.sim, &mut cmds) {
                    let _ = self.input(i);
                }
                self.session = Some(Session::Scenario { driver, claimed });
            }
            Some(Session::Playback { mut feed }) => {
                // Spectators' commands are kept (free camera); the recording
                // drives everyone else.
                feed.before_step(&mut self.sim, &mut cmds);
                self.session = Some(Session::Playback { feed });
            }
            None => {}
        }
        if let Some(r) = &mut self.recorder
            && r.step_sim(&self.sim, &cmds).is_err()
        {
            tracing::warn!("écriture du replay impossible, enregistrement arrêté");
            self.recorder = None;
            if let Some(mut log) = self.identity.take() {
                log.close(tick, unix_now_ms() as u64 / 1000);
            }
        }
        let t0 = std::time::Instant::now();
        self.sim.step(&mut cmds);
        self.update_inspect(tick, &cmds);
        let (events, shots) = self.sim.drain();
        self.stats.record_tick(t0.elapsed().as_secs_f64());
        if let Some(Session::Scenario { driver, .. }) = &mut self.session
            && driver.result().is_none()
            && let Some(a) = driver.after_step(&self.sim, &events).cloned()
        {
            self.end_attempt(a);
        }

        // Grace period for disconnected players.
        let expired: Vec<u8> = self
            .reserved
            .iter()
            .filter(|r| now - r.since > RECONNECT_GRACE)
            .map(|r| r.player.0)
            .collect();
        self.reserved.retain(|r| now - r.since <= RECONNECT_GRACE);
        for slot in expired {
            let _ = self.input(SimInput::Leave { slot });
            self.fill_bots();
        }

        self.dispatch_events(events);
        self.dispatch_shots(shots);
        if tick.is_multiple_of(self.cfg.snapshot_divider) {
            self.send_snapshots(&buffers);
        }
        if now - self.last_players_sent > 0.5 {
            self.last_players_sent = now;
            self.send_players();
        }
        // Back to warmup some time after the end of a match.
        if self.sim.rules.phase == ps_rules::Phase::GameOver
            && self.hosting.as_ref().is_some_and(|h| !h.reported)
        {
            self.report_result();
        }
        self.exclude_unverified(now, out);
        // An official match ends when the Core stops allocating it.
        if self.sim.rules.phase == ps_rules::Phase::GameOver && self.hosting.is_none() {
            let at = *self.ended_at.get_or_insert(now);
            if now - at > 20.0 {
                let r = self.change_map(None, None);
                self.note(format!("nouveau match : {r}"));
            }
        }
        let mut events = Vec::new();
        self.endpoint.flush(now, out, &mut events);
        self.handle_events(events, now, out);
        self.stats.clients = self.clients() as u32;
        self.stats.players = self
            .sim
            .iter_players()
            .filter(|p| p.controller == Controller::Human)
            .count() as u32;
        self.stats.bots = self
            .sim
            .iter_players()
            .filter(|p| p.controller == Controller::Bot)
            .count() as u32;
        self.stats.tick = self.sim.tick;
        self.stats.rejected_packets = self.endpoint.rejected_packets;
        for (_, p) in out.iter() {
            self.stats.packets_out += 1;
            self.stats.bytes_out += p.len() as u64;
        }
    }

    fn viewer_of(&self, c: &Client) -> Option<(ps_sim_core::PlayerId, Team)> {
        let id = c.player?;
        let p = self.sim.player(id)?;
        if p.alive {
            return Some((id, p.team));
        }
        // Dead: watch an alive team mate (or anyone in free-for-all/spectator).
        let mate = self.sim.iter_players().find(|o| {
            o.alive
                && !o.is_dummy()
                && (o.team == p.team || !p.team.is_playing() || self.sim.mode() == Mode::Deathmatch)
        });
        Some((mate.map(|m| m.id).unwrap_or(id), p.team))
    }

    fn dispatch_events(&mut self, events: Vec<GameEvent>) {
        if events.is_empty() {
            return;
        }
        for ev in &events {
            match ev {
                GameEvent::SmokeSpawned { id } => {
                    if let Some(s) = self.sim.smokes.iter().find(|s| s.id == *id).map(smoke_net) {
                        self.broadcast(Channel::Reliable, &ServerMsg::Smoke(s));
                    }
                }
                GameEvent::FireStarted { id } => {
                    if let Some(f) = self.sim.fires.iter().find(|f| f.id == *id) {
                        let m = ServerMsg::Fire {
                            id: f.id,
                            cells: f.cells.clone(),
                            start: f.start,
                            end: f.end,
                        };
                        self.broadcast(Channel::Reliable, &m);
                    }
                }
                GameEvent::Kill { killer, victim, .. } => {
                    let name = |id: Option<PlayerId>| {
                        id.and_then(|i| self.sim.player(i))
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| "le monde".into())
                    };
                    self.stats.kills += 1;
                    tracing::debug!("{} a éliminé {}", name(*killer), name(Some(*victim)));
                }
                _ => {}
            }
        }
        let conns: Vec<u32> = self
            .clients
            .values()
            .filter(|c| c.joined)
            .map(|c| c.conn)
            .collect();
        let data = self.data.clone();
        let mv = &data.movement;
        for conn in conns {
            let Some(c) = self.clients.get(&conn) else {
                continue;
            };
            let Some((viewer, team)) = self.viewer_of(c) else {
                continue;
            };
            let me = c.player;
            let eye = self
                .sim
                .player(viewer)
                .map(|p| p.mv.eye(mv))
                .unwrap_or(Vec3::ZERO);
            let mut urgent = Vec::new();
            let mut reliable = Vec::new();
            for ev in &events {
                let keep = match ev {
                    GameEvent::Footstep { pos, .. }
                    | GameEvent::Jump { pos, .. }
                    | GameEvent::Land { pos, .. } => pos.distance(eye) < FOOTSTEP_RANGE,
                    GameEvent::Shot {
                        origin, shooter, ..
                    } => Some(*shooter) == me || origin.distance(eye) < SHOT_RANGE,
                    GameEvent::Reload { player }
                    | GameEvent::DryFire { player }
                    | GameEvent::Zoom { player, .. } => self
                        .sim
                        .player(*player)
                        .is_some_and(|p| p.team == team || p.mv.origin.distance(eye) < 600.0),
                    GameEvent::Bought { player, .. } => {
                        self.sim.player(*player).is_some_and(|p| p.team == team)
                    }
                    GameEvent::PlantStarted { .. } | GameEvent::DefuseStarted { .. } => true,
                    GameEvent::Flashed { player, .. } => {
                        Some(*player) == me
                            || self.sim.player(*player).is_some_and(|p| p.team == team)
                    }
                    GameEvent::Damage {
                        attacker, victim, ..
                    } => *attacker == me || Some(*victim) == me || Some(*victim) == Some(viewer),
                    _ => true,
                };
                if !keep {
                    continue;
                }
                match ev {
                    GameEvent::Shot { .. }
                    | GameEvent::Damage { .. }
                    | GameEvent::Kill { .. }
                    | GameEvent::Flashed { .. }
                    | GameEvent::SmokeBlast { .. } => urgent.push(ev.clone()),
                    GameEvent::Footstep { .. }
                    | GameEvent::Jump { .. }
                    | GameEvent::Land { .. } => urgent.push(ev.clone()),
                    _ => reliable.push(ev.clone()),
                }
            }
            // Urgent messages must fit in one datagram.
            for chunk in chunk_events(urgent) {
                self.send(conn, Channel::Urgent, &ServerMsg::Events(chunk));
            }
            for chunk in chunk_events(reliable) {
                self.send(conn, Channel::Reliable, &ServerMsg::Events(chunk));
            }
        }
    }

    fn dispatch_shots(&mut self, shots: Vec<ShotReport>) {
        for s in shots {
            let Some(conn) = self
                .clients
                .values()
                .find(|c| c.player == Some(s.shooter))
                .map(|c| c.conn)
            else {
                continue;
            };
            let dt = self.sim.dt();
            let net = ShotNet {
                tick: s.tick,
                weapon: s.weapon,
                origin: s.origin,
                dir: s.dir,
                recoil: s.recoil,
                spread_deg: s.spread_deg,
                spread: s.spread,
                speed: s.speed,
                on_ground: s.on_ground,
                rewind_ms: ((s.tick as f64 - s.rewind_time) * dt * 1000.0) as f32,
                rewind_clamped: s.rewind_clamped,
                surfaces: s
                    .surfaces
                    .iter()
                    .take(8)
                    .map(|x| (x.material.clone(), x.thickness, x.damage_after, x.stopped))
                    .collect(),
                hit: s.hit.as_ref().map(|h| {
                    (
                        h.victim.0,
                        h.group,
                        h.distance,
                        h.health_damage,
                        h.armor_damage,
                        h.killed,
                    )
                }),
                end: s.end,
            };
            self.send(conn, Channel::Reliable, &ServerMsg::Shot(Box::new(net)));
        }
    }

    fn send_players(&mut self) {
        let conns: Vec<u32> = self
            .clients
            .values()
            .filter(|c| c.joined)
            .map(|c| c.conn)
            .collect();
        let ping: HashMap<u8, u16> = self
            .clients
            .values()
            .filter_map(|c| {
                Some((
                    c.player?.0,
                    (self.endpoint.connection(c.conn)?.rtt() * 1000.0) as u16,
                ))
            })
            .collect();
        for conn in conns {
            let team = self.clients[&conn]
                .player
                .and_then(|p| self.sim.player(p))
                .map(|p| p.team);
            let list: Vec<PlayerInfo> = self
                .sim
                .iter_players()
                .filter(|p| !p.is_dummy())
                .map(|p| PlayerInfo {
                    id: p.id.0,
                    name: p.name.clone(),
                    team: p.team,
                    kills: p.stats.kills,
                    deaths: p.stats.deaths,
                    assists: p.stats.assists,
                    score: p.stats.score,
                    mvps: p.stats.mvps,
                    headshots: p.stats.headshots,
                    damage: p.stats.damage,
                    money: (Some(p.team) == team && p.team.is_playing()).then_some(p.money),
                    ping_ms: if p.controller == Controller::Bot {
                        0
                    } else {
                        ping.get(&p.id.0).copied().unwrap_or(0)
                    },
                    bot: p.controller == Controller::Bot,
                    alive: p.alive,
                })
                .collect();
            self.send(conn, Channel::Reliable, &ServerMsg::Players(list));
        }
    }

    /// Starts / cancels the weapon inspection from the commands of this tick.
    fn update_inspect(&mut self, tick: u32, cmds: &[Option<UserCmd>]) {
        let len = (INSPECT_SECS * self.sim.rate.hz() as f32).round() as u32;
        for (i, slot) in self.inspect.iter_mut().enumerate() {
            let p = self.sim.player(PlayerId(i as u8));
            let weapon = p.and_then(|p| p.active_weapon()).map(|w| w.0);
            let busy = p.is_none_or(|p| !p.alive || p.hand.reload_until.is_some());
            let cmd = cmds.get(i).and_then(|c| c.as_ref());
            let held = |b: u32| {
                cmd.is_some_and(|c| {
                    c.buttons_start.has(b) || c.events.iter().any(|e| e.buttons.has(b))
                })
            };
            let cancel = busy
                || weapon.is_none()
                || held(Buttons::ATTACK)
                || held(Buttons::RELOAD)
                || cmd.is_some_and(|c| c.weapon_select != 0);
            if let Some((end, w)) = *slot
                && (cancel || tick >= end || weapon != Some(w))
            {
                *slot = None;
            }
            if slot.is_none() && !cancel && held(Buttons::INSPECT) {
                *slot = weapon.map(|w| (tick + len, w));
            }
        }
    }

    fn entity(&self, p: &ps_sim::Player) -> EntityQ {
        let mut f = 0u16;
        let set = |f: &mut u16, c: bool, b: u16| {
            if c {
                *f |= b
            }
        };
        set(&mut f, p.alive, eflags::ALIVE);
        set(&mut f, p.mv.ducked, eflags::DUCKED);
        set(&mut f, p.mv.on_ground, eflags::ON_GROUND);
        set(&mut f, p.planting_since.is_some(), eflags::PLANTING);
        set(&mut f, p.defusing_since.is_some(), eflags::DEFUSING);
        set(&mut f, p.inv.bomb, eflags::HAS_BOMB);
        set(&mut f, p.helmet, eflags::HELMET);
        set(&mut f, p.hand.reload_until.is_some(), eflags::RELOADING);
        set(&mut f, p.hand.zoom > 0, eflags::ZOOMED);
        set(&mut f, p.controller == Controller::Bot, eflags::BOT);
        set(&mut f, p.is_dummy(), eflags::DUMMY);
        let w = p.active_weapon();
        set(&mut f, w.is_none(), eflags::NO_WEAPON);
        let inspecting = self.inspect.get(p.id.0 as usize).copied().flatten();
        set(&mut f, inspecting.is_some(), eflags::INSPECTING);
        EntityQ {
            id: p.id.0,
            flags: f,
            pos: proto::q_pos(p.mv.origin),
            vel: proto::q_vel(p.mv.velocity),
            yaw: proto::q_yaw(p.view.yaw),
            pitch: (p.view.pitch * 100.0).round() as i16,
            duck: (p.mv.duck_amount.clamp(0.0, 1.0) * 255.0) as u8,
            team: p.team.to_u8(),
            weapon: w.map(|w| w.0).unwrap_or(0),
            health: p.health.clamp(0, 255) as u8,
            armor: p.armor,
        }
    }

    fn self_state(&self, id: PlayerId, spectating: Option<u8>) -> Option<SelfState> {
        let p = self.sim.player(id)?;
        Some(SelfState {
            alive: p.alive,
            team: p.team,
            mv: p.mv,
            health: p.health,
            armor: p.armor,
            helmet: p.helmet,
            defuse_kit: p.defuse_kit,
            money: p.money,
            active: p.active,
            primary: p.inv.primary,
            secondary: p.inv.secondary,
            knife: p.inv.knife,
            grenades: p.inv.grenades.clone(),
            grenade_index: p.grenade_index as u8,
            bomb: p.inv.bomb,
            hand: p.hand,
            flash: p.flash,
            planting_since: p.planting_since,
            defusing_since: p.defusing_since,
            can_buy: self.sim.can_buy_here(id),
            respawn_in: p.respawn_at.map(|t| (t - self.sim.now()).max(0.0) as f32),
            spectating,
        })
    }

    fn bomb_net(&self, team: Team) -> BombNet {
        let now = self.sim.now();
        match &self.sim.bomb {
            BombState::None => BombNet::default(),
            BombState::Carried(id) => {
                // Only the carrier's team knows where the bomb is.
                let p = self.sim.player(*id);
                if p.is_some_and(|p| p.team == team) {
                    BombNet {
                        kind: 1,
                        pos: p.map(|p| p.mv.origin).unwrap_or_default(),
                        carrier: id.0,
                        ..Default::default()
                    }
                } else {
                    BombNet::default()
                }
            }
            BombState::Dropped(pos) => {
                if team == Team::Attack || !team.is_playing() {
                    BombNet {
                        kind: 2,
                        pos: *pos,
                        ..Default::default()
                    }
                } else {
                    BombNet::default()
                }
            }
            BombState::Planted {
                pos,
                site,
                explode_at,
                defuser,
                ..
            } => BombNet {
                kind: 3,
                pos: *pos,
                carrier: 0,
                time_left: (*explode_at - now).max(0.0) as f32,
                defuse_left: defuser.map(|(_, t)| (t - now).max(0.0) as f32),
                site: *site,
            },
            BombState::Exploded(pos) => BombNet {
                kind: 4,
                pos: *pos,
                ..Default::default()
            },
            BombState::Defused(pos) => BombNet {
                kind: 5,
                pos: *pos,
                ..Default::default()
            },
        }
    }

    fn send_snapshots(&mut self, buffers: &[(u32, i64)]) {
        let now = self.sim.now();
        let tick = self.sim.tick;
        let data = self.data.clone();
        let mv = &data.movement;
        let vis = self.cfg.visibility.clone();
        let rate = self.sim.rate.hz() as f64;
        let grenades: Vec<GrenadeQ> = self
            .sim
            .grenades
            .iter()
            .map(|g| GrenadeQ {
                id: g.id,
                kind: g.kind,
                pos: g.pos,
            })
            .collect();
        let drops: Vec<DropQ> = self
            .sim
            .drops
            .iter()
            .take(64)
            .map(|d| DropQ {
                id: d.id,
                weapon: d.weapon,
                pos: d.pos,
            })
            .collect();
        let r = &self.sim.rules;
        let header = (
            r.phase,
            r.time_left(now) as f32,
            r.round,
            r.scores,
            r.sides[0],
        );
        let conns: Vec<u32> = self
            .clients
            .values()
            .filter(|c| c.joined && c.player.is_some())
            .map(|c| c.conn)
            .collect();
        for conn in conns {
            let c = &self.clients[&conn];
            let Some((viewer, team)) = self.viewer_of(c) else {
                continue;
            };
            let me = c.player.expect("joined");
            let rtt = self
                .endpoint
                .connection(conn)
                .map(|k| k.rtt())
                .unwrap_or(0.0);
            let delay = (rtt * 0.5 + c.interp_ticks as f64 / rate) as f32;
            let vp = self.sim.player(viewer);
            let v = Viewer {
                eye: vp.map(|p| p.mv.eye(mv)).unwrap_or_default(),
                velocity: vp.map(|p| p.mv.velocity).unwrap_or_default(),
                delay,
            };
            let mut seen = c.seen.clone();
            let mut entities = Vec::new();
            for p in self.sim.iter_players() {
                if p.id == me {
                    entities.push(self.entity(p));
                    continue;
                }
                let friendly =
                    p.team == team && team.is_playing() && self.sim.mode() != Mode::Deathmatch;
                let send = if friendly || !p.alive || !team.is_playing() || p.is_dummy() {
                    true
                } else {
                    let t = Target {
                        origin: p.mv.origin,
                        velocity: p.mv.velocity,
                        height: if p.mv.ducked { 54.0 } else { 72.0 },
                    };
                    let visible =
                        potentially_visible(&self.sim.level.world, &vis, &v, &t, &|a, b| {
                            ps_sim::smoke::smoke_blocks(
                                &self.sim.smokes,
                                a,
                                b,
                                now,
                                &self.sim.cfg.smoke,
                            )
                        });
                    if visible {
                        seen.insert(p.id.0, now);
                        true
                    } else {
                        seen.get(&p.id.0)
                            .is_some_and(|t| now - t < vis.hold_time as f64)
                    }
                };
                if send {
                    entities.push(self.entity(p));
                } else {
                    self.stats.culled_entities += 1;
                }
            }
            let spectating = (viewer != me).then_some(viewer.0);
            let snap = Snapshot {
                tick,
                baseline: c.snapshot_ack,
                last_cmd: tick.saturating_sub(1),
                cmd_buffer: buffers
                    .iter()
                    .find(|b| b.0 == conn)
                    .map(|b| {
                        if b.1 == i64::MIN {
                            i16::MIN
                        } else {
                            b.1.clamp(-1000, 1000) as i16
                        }
                    })
                    .unwrap_or(i16::MIN),
                phase: header.0,
                time_left: header.1,
                round: header.2,
                scores: header.3,
                squad0_side: header.4,
                bomb: self.bomb_net(team),
                me: self.self_state(me, spectating),
                entities,
                grenades: grenades.clone(),
                drops: drops.clone(),
            };
            let base = c
                .baselines
                .iter()
                .find(|b| b.0 == c.snapshot_ack)
                .map(|b| &b.1);
            let mut bytes = proto::encode_snapshot(&snap, base);
            if bytes.len() > MAX_MESSAGE {
                // Too big: send a full snapshot without far-away drops and grenades.
                let mut s = snap.clone();
                s.drops.clear();
                s.grenades.truncate(16);
                bytes = proto::encode_snapshot(&s, None);
            }
            let map = proto::entity_map(&snap.entities);
            let c = self.clients.get_mut(&conn).expect("client");
            c.seen = seen;
            c.baselines.push_back((tick, map));
            while c.baselines.len() > BASELINES {
                c.baselines.pop_front();
            }
            self.stats.snapshot_bytes += bytes.len() as u64;
            self.stats.snapshots += 1;
            if let Some(k) = self.endpoint.connection_mut(conn) {
                let _ = k.send(Channel::Snapshot, bytes);
            }
        }
    }

    /// Ends the current replay cleanly (server shutdown).
    pub fn shutdown(&mut self, now: f64, out: &mut Datagrams) {
        self.finish_recording();
        let ids: Vec<u32> = self.clients.keys().copied().collect();
        for id in ids {
            self.send(
                id,
                Channel::Reliable,
                &ServerMsg::Kicked("arrêt du serveur".into()),
            );
            self.endpoint.flush_one(id, now, out);
            self.endpoint.kick(id, "shutdown", now, out);
        }
    }

    /// The Core's answer to the last heartbeat. The same allocation comes
    /// back every time: only a change does something.
    pub fn set_allocation(&mut self, alloc: Option<Allocation>, now: f64, out: &mut Datagrams) {
        match alloc {
            Some(a)
                if self
                    .hosting
                    .as_ref()
                    .is_some_and(|h| h.match_id() == a.match_id) => {}
            Some(a) => {
                self.note(format!(
                    "match officiel {} alloué : {} joueurs, carte {}",
                    a.match_id.0,
                    a.roster.len(),
                    a.map
                ));
                // The server belongs to the roster now: everyone else leaves.
                let keep = |c: &Client| {
                    c.verified.as_ref().is_some_and(|v| {
                        v.match_id == a.match_id.0
                            && a.roster
                                .iter()
                                .any(|r| r.account_id == v.account_id && Some(r.team) == v.team)
                    })
                };
                let others: Vec<u32> = self
                    .clients
                    .iter()
                    .filter(|(_, c)| !keep(c))
                    .map(|(k, _)| *k)
                    .collect();
                for k in others {
                    self.exclude(k, "serveur réservé à un match officiel", now, out);
                }
                let map = a.map.clone();
                self.hosting = Some(Hosting::new(a));
                let r = self.change_map(Some(map), None);
                self.note(r);
                let kept: Vec<(u32, AccountId)> = self
                    .clients
                    .iter()
                    .filter_map(|(k, c)| c.verified.as_ref().map(|v| (*k, v.account_id)))
                    .collect();
                for (k, a) in kept {
                    self.on_verified(k, a);
                }
            }
            None if self.hosting.is_some() => {
                // Completed or aborted on the Core side: back to warmup.
                if let Some(h) = self.hosting.take() {
                    self.note(format!("fin du match officiel {}", h.match_id().0));
                }
                let r = self.change_map(None, None);
                self.note(r);
            }
            None => {}
        }
    }

    /// Reports waiting for the Core link.
    pub fn take_core_out(&mut self) -> Vec<CoreOut> {
        std::mem::take(&mut self.core_out)
    }

    /// A roster account proved itself: right side, match started, return
    /// reported.
    fn on_verified(&mut self, conn: u32, account: AccountId) {
        let Some(h) = &mut self.hosting else { return };
        let Some(team) = h.team_of(account) else {
            return;
        };
        if h.started_at.is_none() {
            h.started_at = Some(unix_now_ms());
        }
        if h.away.remove(&account) {
            let o = h.presence(account, Presence::Reconnected);
            self.core_out.push(o);
        }
        let side = self
            .sim
            .rules
            .side_of(ps_rules::Squad(Hosting::squad_of(team)));
        if let Some(id) = self.clients.get(&conn).and_then(|c| c.player)
            && self.sim.player(id).is_some_and(|p| p.team != side)
            && let Err(e) = self.input(SimInput::Team {
                slot: id.0,
                team: side,
            })
        {
            tracing::warn!("match officiel : camp de {account} non appliqué : {e}");
        }
    }

    /// Official match: a client without a valid ticket after the grace
    /// period is excluded.
    fn exclude_unverified(&mut self, now: f64, out: &mut Datagrams) {
        if self.hosting.is_none() {
            return;
        }
        let late: Vec<u32> = self
            .clients
            .iter()
            .filter(|(_, c)| c.joined && c.verified.is_none() && now - c.joined_at > AUTH_GRACE)
            .map(|(k, _)| *k)
            .collect();
        for k in late {
            self.exclude(k, "match officiel : ticket de connexion requis", now, out);
        }
    }

    fn exclude(&mut self, conn: u32, why: &str, now: f64, out: &mut Datagrams) {
        self.send(conn, Channel::Reliable, &ServerMsg::Kicked(why.into()));
        self.endpoint.flush_one(conn, now, out);
        self.endpoint.kick(conn, "excluded", now, out);
        self.drop_client(conn, "leave", now);
    }

    /// End of an official match: one result, built from the rules and the
    /// roster (a player who never came back is marked as having abandoned).
    fn report_result(&mut self) {
        use ps_core_protocol::ids::ServerId;
        use ps_core_protocol::results::{MatchOutcome, MatchResult, PlayerResult};
        let Some(h) = &self.hosting else { return };
        let rules = &self.sim.rules;
        let outcome = match rules.winner() {
            Some(Some(ps_rules::Squad(0))) => MatchOutcome::Winner(ps_types::Team::Attack),
            Some(Some(_)) => MatchOutcome::Winner(ps_types::Team::Defense),
            Some(None) => MatchOutcome::Draw,
            None => MatchOutcome::Aborted,
        };
        let rounds = u32::from(rules.scores[0]) + u32::from(rules.scores[1]);
        let ended_at = unix_now_ms();
        let players = h
            .alloc
            .roster
            .iter()
            .map(|r| {
                let stats = self
                    .clients
                    .values()
                    .find(|c| {
                        c.verified
                            .as_ref()
                            .is_some_and(|v| v.account_id == r.account_id)
                    })
                    .and_then(|c| c.player)
                    .and_then(|id| self.sim.player(id))
                    .map(|p| p.stats.clone())
                    .unwrap_or_default();
                PlayerResult {
                    account_id: r.account_id,
                    team: r.team,
                    kills: stats.kills,
                    deaths: stats.deaths,
                    assists: stats.assists,
                    damage: stats.damage,
                    rounds_played: rounds,
                    abandoned: h.away.contains(&r.account_id),
                }
            })
            .collect();
        let result = MatchResult {
            match_id: h.alloc.match_id,
            server_id: ServerId(self.cfg.core.server_id.unwrap_or_default()),
            mode: h.alloc.mode.clone(),
            config_version: format!("{} {}", self.cfg.profile, env!("CARGO_PKG_VERSION")),
            outcome,
            rounds_attack: rules.scores[0].into(),
            rounds_defense: rules.scores[1].into(),
            started_at: h.started_at.unwrap_or(ended_at - 1).min(ended_at - 1),
            ended_at,
            players,
            replay_key: None,
        };
        self.note(format!(
            "match officiel {} terminé : {}-{}",
            result.match_id.0, result.rounds_attack, result.rounds_defense
        ));
        self.core_out.push(CoreOut::Result(Box::new(result)));
        if let Some(h) = &mut self.hosting {
            h.reported = true;
        }
    }

    pub fn status(&self) -> crate::stats::Status {
        crate::stats::Status {
            name: self.cfg.name.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            map: self.cfg.map.clone(),
            profile: self.cfg.profile.clone(),
            tick_rate: self.sim.rate.hz(),
            tick: self.sim.tick,
            phase: format!("{:?}", self.sim.rules.phase),
            round: self.sim.rules.round,
            scores: self.sim.rules.scores,
            players: self
                .sim
                .iter_players()
                .filter(|p| !p.is_dummy())
                .map(|p| {
                    (
                        p.name.clone(),
                        format!("{:?}", p.team),
                        p.stats.kills,
                        p.stats.deaths,
                        p.controller == Controller::Bot,
                    )
                })
                .collect(),
            stats: self.stats.clone(),
            core_match: self.hosting.as_ref().map(Hosting::match_id),
            core_started: self
                .hosting
                .as_ref()
                .is_some_and(|h| h.started_at.is_some()),
            server_id: self.cfg.core.server_id,
            max_players: self.cfg.max_clients as u32,
            game_protocol: proto::GAME_PROTOCOL,
            data_fingerprint: format!("{:016x}", self.data.fingerprint()),
        }
    }
}

fn smoke_net(s: &ps_sim::SmokeVolume) -> SmokeNet {
    let mut bits = vec![0u8; s.filled.len().div_ceil(8)];
    for (i, f) in s.filled.iter().enumerate() {
        if *f {
            bits[i / 8] |= 1 << (i % 8);
        }
    }
    SmokeNet {
        id: s.id,
        center: s.center,
        origin: s.origin,
        dims: s.dims,
        voxel: s.voxel,
        bits,
        start: s.start,
        end: s.end,
    }
}

/// Splits events into messages that fit in one datagram.
fn chunk_events(events: Vec<GameEvent>) -> Vec<Vec<GameEvent>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut size = 8;
    for e in events {
        let n = proto::encode(&e).len();
        if n > MAX_MESSAGE - 16 {
            continue;
        }
        if size + n > MAX_MESSAGE - 16 && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            size = 8;
        }
        size += n;
        cur.push(e);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps_sim::training::Teleport;
    use ps_sim_core::ViewAngles;
    use ps_sim_net::record::{play, state_hash};

    fn data() -> Arc<GameData> {
        let dir = ps_sim_core::config::find_data_dir();
        Arc::new(GameData::load(&dir).unwrap_or_else(|e| {
            panic!(
                "game data ({}): {e}; Project-s-content voisin attendu",
                dir.display()
            )
        }))
    }

    fn server(profile: &str, replay_dir: Option<std::path::PathBuf>) -> Server {
        let mut cfg = ServerConfig::from_toml(&format!(
            "map = \"ps_citadel\"\nprofile = \"{profile}\"\nbots = 0\nfill_with_bots = false\nseed = 3\n"
        ))
        .unwrap();
        cfg.replay_dir = replay_dir;
        Server::new(cfg, data()).unwrap()
    }

    fn run(s: &mut Server, ticks: u32) {
        let mut out = Vec::new();
        for _ in 0..ticks {
            let now = s.sim.tick as f64 / 128.0;
            s.tick(now, &mut out);
        }
    }

    /// A human player, alive after a second of play.
    fn human(s: &mut Server) -> PlayerId {
        let id = s
            .input(SimInput::Join {
                slot: 0,
                name: "Joueur".into(),
                bot: false,
                team: Some(Team::Attack),
            })
            .unwrap()
            .expect("slot");
        run(s, 128);
        assert!(s.sim.training_placement(id).is_some() || s.sim.mode() != Mode::Training);
        id
    }

    /// Navigation nodes slightly above the floor: walkable spots, some of
    /// which the standing hull fits.
    fn candidates(s: &Server) -> Vec<Vec3> {
        let nodes = &s.sim.level.nav.nodes;
        (0..nodes.len())
            .map(|i| nodes[(i + nodes.len() / 2) % nodes.len()] + Vec3::Y * 2.0)
            .collect()
    }

    fn join_msg(s: &Server, conn: u32, protocol: u32) -> ServerEvent {
        ServerEvent::Message {
            conn_id: conn,
            channel: Channel::Reliable,
            data: proto::encode(&ClientMsg::Join {
                name: "x".into(),
                protocol,
                data_fingerprint: s.data.fingerprint(),
                version: "test".into(),
                reconnect: None,
            }),
        }
    }

    /// A refused `Join` removes the client; later messages of the same
    /// batch (here a valid `Join`) must be ignored, not crash the server.
    #[test]
    fn messages_after_a_refused_join_are_ignored() {
        let mut s = server("competitive", None);
        let addr: SocketAddr = "203.0.113.7:4000".parse().unwrap();
        let events = vec![
            ServerEvent::Connected { addr, conn_id: 9 },
            join_msg(&s, 9, proto::GAME_PROTOCOL + 1),
            join_msg(&s, 9, proto::GAME_PROTOCOL),
            ServerEvent::Message {
                conn_id: 9,
                channel: Channel::Reliable,
                data: proto::encode(&ClientMsg::Training("getpos".into())),
            },
        ];
        let mut out = Vec::new();
        s.handle_events(events, 0.0, &mut out);
        assert!(!s.clients.contains_key(&9));
        assert!(
            s.sim
                .iter_players()
                .all(|p| p.controller == Controller::Bot)
        );
    }

    fn psrp_files(dir: &std::path::Path, kind: &str) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "psrp")
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().contains(kind))
            })
            .collect();
        v.sort();
        v
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ps-server-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A competitive match recorded with a human in slot 0 and bots.
    fn recorded_match(dir: &std::path::Path, ticks: u32) -> std::path::PathBuf {
        let mut s = server("competitive", Some(dir.to_path_buf()));
        s.input(SimInput::Join {
            slot: 0,
            name: "Joueur".into(),
            bot: false,
            team: Some(Team::Attack),
        })
        .unwrap();
        for _ in 0..3 {
            s.add_bot(None);
        }
        run(&mut s, ticks);
        let mut out = Vec::new();
        s.shutdown(0.0, &mut out);
        psrp_files(dir, "competitive").pop().expect("replay")
    }

    #[test]
    fn match_replays_hash_the_native_state_and_are_signed() {
        use ed25519_dalek::{Signature, SigningKey, Verifier};
        let dir = tmp("signed");
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let key_file = dir.join("replay.key");
        std::fs::write(&key_file, hex::encode(key.to_bytes())).unwrap();
        let mut cfg = ServerConfig::from_toml(
            "map = \"ps_citadel\"\nprofile = \"competitive\"\nbots = 4\nseed = 3\n",
        )
        .unwrap();
        cfg.replay_dir = Some(dir.join("r"));
        cfg.replay_signing_key = Some(key_file);
        let mut s = Server::new(cfg, data()).unwrap();
        run(&mut s, 900);
        let mut out = Vec::new();
        s.shutdown(0.0, &mut out);
        let path = psrp_files(&dir.join("r"), "competitive").pop().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let rd = ps_sim_net::record::read_replay(&bytes).unwrap();
        assert_eq!(format!("{:?}", rd.status), "Complete");
        let sig = Signature::from_slice(rd.signature.as_ref().unwrap()).unwrap();
        key.verifying_key()
            .verify(&rd.digest.unwrap(), &sig)
            .unwrap();
        let summary = play(data(), &bytes[..], |_| {}).unwrap();
        assert!(summary.state_checks >= 7, "{}", summary.state_checks);
        assert_eq!(summary.first_state_mismatch, None);
    }

    #[test]
    fn retry_session_gives_the_recorded_slot_to_the_joining_client() {
        let dir = tmp("retry");
        let parent = recorded_match(&dir, 2400);
        let parent_bytes = std::fs::read(&parent).unwrap();
        let mut cfg = ServerConfig::from_toml("listen_host = true\n").unwrap();
        cfg.replay_dir = Some(dir.join("practice"));
        cfg.session = Some(SessionLaunch::Retry {
            replay: parent.clone(),
            tick: 2000,
            slot: 0,
            opponents: "reactive".into(),
        });
        let mut s = Server::new(cfg, data()).unwrap();
        assert_eq!(s.sim.tick, 2000);
        assert_eq!(s.cfg.map, "ps_citadel");
        assert_eq!(s.cfg.profile, "competitive");
        let addr: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let mut out = Vec::new();
        s.handle_events(
            vec![
                ServerEvent::Connected { addr, conn_id: 9 },
                join_msg(&s, 9, proto::GAME_PROTOCOL),
            ],
            0.0,
            &mut out,
        );
        assert_eq!(s.clients[&9].player, Some(PlayerId(0)));
        assert_eq!(
            s.sim.player(PlayerId(0)).unwrap().controller,
            Controller::Human
        );
        run(&mut s, 384);
        s.shutdown(0.0, &mut out);
        let path = psrp_files(&dir.join("practice"), "retry")
            .pop()
            .expect("retry replay");
        let bytes = std::fs::read(&path).unwrap();
        let rd = ps_sim_net::record::read_replay(&bytes).unwrap();
        let o = rd.origin.clone().unwrap();
        assert_eq!(
            (o.kind, o.parent_tick, o.slot),
            (OriginKind::Retry, 2000, Some(0))
        );
        let parent_rd = ps_sim_net::record::read_replay(&parent_bytes).unwrap();
        assert_eq!(o.parent_digest, parent_rd.digest);
        // The practice replay plays back on its own, the native states of the
        // parent's part included; no identity document.
        let summary = play(data(), &bytes[..], |_| {}).unwrap();
        assert_eq!(summary.ticks, 2384);
        assert!(summary.state_checks > 15);
        assert_eq!(summary.first_state_mismatch, None);
        assert!(!crate::identity::sidecar_path(&path).exists());
    }

    #[test]
    fn playback_session_replays_the_match_to_spectators() {
        let dir = tmp("playback");
        let parent = recorded_match(&dir, 1800);
        let t = Timeline::load(data(), &std::fs::read(&parent).unwrap(), 512).unwrap();
        let mut cfg = ServerConfig::from_toml("listen_host = true\n").unwrap();
        cfg.session = Some(SessionLaunch::Playback {
            replay: parent,
            tick: 1000,
        });
        let mut s = Server::new(cfg, data()).unwrap();
        let addr: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let mut out = Vec::new();
        s.handle_events(
            vec![
                ServerEvent::Connected { addr, conn_id: 9 },
                join_msg(&s, 9, proto::GAME_PROTOCOL),
            ],
            0.0,
            &mut out,
        );
        let me = s.clients[&9].player.unwrap();
        assert_eq!(s.sim.player(me).unwrap().team, Team::Spectator);
        run(&mut s, 300);
        // The recorded players are where they were in the match.
        let rec = t.at(1300).unwrap();
        for p in rec.sim.iter_players() {
            assert_eq!(
                s.sim.player(p.id).unwrap().mv.origin,
                p.mv.origin,
                "slot {}",
                p.id.0
            );
        }
    }

    #[test]
    fn scenario_session_ends_with_an_attempt() {
        use ps_sim::training::Loadout;
        use ps_sim_net::scenario::{Actor, Control, Opponent, Success, VERSION};
        let dir = tmp("scenario");
        let d = data();
        let level = Level::build(d.maps["ps_citadel"].clone(), &d.materials, &d.movement).unwrap();
        let (mins, maxs) = ps_movement_hull(&d);
        let free: Vec<Vec3> = level
            .nav
            .nodes
            .iter()
            .map(|n| *n + Vec3::Y * 2.0)
            .filter(|p| !level.world.box_in_solid(*p, mins, maxs))
            .take(2)
            .collect();
        let loadout = Loadout {
            health: 100,
            armor: 0,
            helmet: false,
            weapons: vec![],
        };
        let sc = Scenario {
            version: VERSION,
            id: "server.test".into(),
            title: "Test".into(),
            map: "ps_citadel".into(),
            source: None,
            player: Actor {
                feet: free[0].to_array(),
                view: [0.0, 0.0],
                crouched: false,
                loadout: loadout.clone(),
            },
            opponents: vec![Opponent {
                actor: Actor {
                    feet: free[1].to_array(),
                    view: [0.0, 0.0],
                    crouched: false,
                    loadout,
                },
                control: Control::Still,
                delay_s: 0.0,
            }],
            time_limit_s: 1.0,
            success: Success {
                kill_all: false,
                survive: true,
                max_damage_taken: None,
                min_hits: None,
            },
            metrics: vec![],
            difficulty: 0.5,
        };
        let file = dir.join("s.json");
        std::fs::write(&file, serde_json::to_string(&sc).unwrap()).unwrap();
        let mut cfg = ServerConfig::from_toml("listen_host = true\n").unwrap();
        cfg.replay_dir = Some(dir.join("practice"));
        cfg.session = Some(SessionLaunch::Scenario { file });
        let mut s = Server::new(cfg, data()).unwrap();
        let addr: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let mut out = Vec::new();
        s.handle_events(
            vec![
                ServerEvent::Connected { addr, conn_id: 9 },
                join_msg(&s, 9, proto::GAME_PROTOCOL),
            ],
            0.0,
            &mut out,
        );
        assert_eq!(s.clients[&9].player, Some(PlayerId(0)));
        run(&mut s, 200);
        let path = psrp_files(&dir.join("practice"), "scenario").pop().unwrap();
        let attempt: Attempt = serde_json::from_str(
            &std::fs::read_to_string(path.with_extension("attempt.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (attempt.success, attempt.reason.as_str()),
            (true, "time_up")
        );
        let summary = play(data(), &std::fs::read(&path).unwrap()[..], |_| {}).unwrap();
        assert_eq!(summary.first_state_mismatch, None);
    }

    fn ps_movement_hull(d: &GameData) -> (Vec3, Vec3) {
        let h = d.movement.hull_half_width;
        (
            Vec3::new(-h, 0.0, -h),
            Vec3::new(h, d.movement.hull_height, h),
        )
    }

    #[test]
    fn training_commands_are_refused_outside_training() {
        let mut s = server("competitive", None);
        let id = human(&mut s);
        let e = s.training_line(id, "setpos 0 0 0").unwrap_err();
        assert!(e.contains("entraînement"), "{e}");
        assert!(s.training_line(id, "getpos").is_err());
        // Privileged commands are blocked by the server in a match.
        for line in [
            "give smoke",
            "setvelocity 0 300 0",
            "reset_round",
            "lookat 0 0 0",
            "getpos_exact",
        ] {
            assert!(s.training_line(id, line).is_err(), "{line}");
        }
    }

    #[test]
    fn training_commands_move_the_own_player_and_replay_exactly() {
        let dir = std::env::temp_dir().join(format!("ps-server-training-{}", std::process::id()));
        let mut s = server("training", Some(dir.clone()));
        let id = human(&mut s);

        // getpos: the block of the current placement.
        let here = s.sim.training_placement(id).unwrap();
        let Ok(ServerMsg::Notice(block)) = s.training_line(id, "getpos") else {
            panic!("getpos")
        };
        assert_eq!(Teleport::parse_block(here, &block), Ok(here));

        // Accepted: applied, answered with the normalized placement. Spots
        // where the hull does not fit are refused (and not recorded).
        let (to, p) = candidates(&s)
            .into_iter()
            .find_map(|to| {
                match s.training_line(id, &format!("setpos {} {} {}", to.x, to.y, to.z)) {
                    Ok(ServerMsg::Placement(p)) => Some((to, p)),
                    _ => None,
                }
            })
            .expect("a free spot");
        assert_eq!(p.feet, to);
        assert_eq!(s.sim.training_placement(id), Some(p));
        let Ok(ServerMsg::Placement(p)) = s.training_line(id, "setang 10 400") else {
            panic!("setang")
        };
        assert_eq!(p.view, ViewAngles::new(10.0, 400.0).normalized());
        run(&mut s, 4);

        // Phase 4 commands. Queries answer without changing anything.
        let Ok(ServerMsg::Notice(exact)) = s.training_line(id, "getpos_exact") else {
            panic!("getpos_exact")
        };
        assert!(exact.contains("caméra"), "{exact}");
        for q in ["getang", "getlookat", "getstate"] {
            assert!(
                matches!(s.training_line(id, q), Ok(ServerMsg::Notice(_))),
                "{q}"
            );
        }
        // lookat: the view points from the engine's eye to the point.
        let eye = s.sim.training_placement(id).unwrap().eye(&s.data.movement);
        let aim = eye + Vec3::new(100.0, 0.0, 0.0);
        let Ok(ServerMsg::Placement(l)) =
            s.training_line(id, &format!("lookat {} {} {}", aim.x, aim.y, aim.z))
        else {
            panic!("lookat")
        };
        assert!(l.view.pitch.abs() < 1e-3, "{:?}", l.view);
        // reset_position: back to the last placement asked for (lookat's).
        assert!(matches!(
            s.training_line(id, "give smoke"),
            Ok(ServerMsg::Placement(_))
        ));
        assert!(s.training_line(id, "give rcon").is_err());
        assert!(matches!(
            s.training_line(id, "setvelocity 0 200 0"),
            Ok(ServerMsg::Placement(_))
        ));
        run(&mut s, 32);
        let Ok(ServerMsg::Placement(back)) = s.training_line(id, "reset_position") else {
            panic!("reset_position")
        };
        assert_eq!(back, l);
        assert!(matches!(
            s.training_line(id, "reset_round"),
            Ok(ServerMsg::Placement(_))
        ));
        run(&mut s, 4);

        // Refused: nothing changes, nothing is recorded.
        let before = s.sim.training_placement(id);
        assert!(s.training_line(id, "setpos 1e9 0 0").is_err());
        assert!(s.training_line(id, "setpos 1 2").is_err());
        assert!(s.training_line(id, &"x".repeat(300)).is_err());
        assert_eq!(s.sim.training_placement(id), before);
        run(&mut s, 64);

        let expected = state_hash(&s.sim);
        let mut out = Vec::new();
        s.shutdown(0.0, &mut out);
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "psrp"))
            .expect("replay written");
        let summary = play(data(), std::fs::File::open(&file).unwrap(), |_| {}).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(summary.final_hash, expected);
    }

    /// A joined client sends a Core ticket: the verified account is written
    /// beside the replay, keyed by its slot; a copied ticket is refused.
    #[test]
    fn verified_ticket_is_written_beside_the_replay() {
        use crate::identity::{IdentityDoc, IdentityEvent, sidecar_path};
        use ed25519_dalek::{Signer, SigningKey};
        use ps_core_protocol::ids::{AccountId, MatchId, ServerId, SessionId};
        use ps_core_protocol::ticket::{SignedTicket, TICKET_VERSION, TicketClaims};

        let dir = std::env::temp_dir().join(format!("ps-server-ticket-{}", std::process::id()));
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let server_id = uuid::Uuid::from_u128(77);
        let mut cfg = ServerConfig::from_toml(&format!(
            "map = \"ps_citadel\"\nprofile = \"competitive\"\nbots = 0\nseed = 3\n[core]\nserver_id = \"{server_id}\"\npublic_keys = {{ k1 = \"{}\" }}\n",
            hex::encode(key.verifying_key().to_bytes())
        ))
        .unwrap();
        cfg.replay_dir = Some(dir.clone());
        let mut s = Server::new(cfg, data()).unwrap();
        let now = unix_now_ms();
        let claims = TicketClaims {
            version: TICKET_VERSION,
            ticket_id: uuid::Uuid::from_u128(1),
            account_id: AccountId::from_u128(0xacc),
            session_id: SessionId::from_u128(2),
            match_id: MatchId::from_u128(0),
            server_id: ServerId(server_id),
            team: ps_types::Team::Spectator,
            ranked: false,
            game_protocol: ps_types::ProtocolVersion { major: 2, minor: 0 },
            issued_at: now,
            expires_at: now + 600_000,
        };
        let signature = key.sign(&claims.signing_payload()).to_bytes().to_vec();
        let ticket = serde_json::to_string(&SignedTicket {
            claims,
            key_id: "k1".into(),
            signature,
        })
        .unwrap();
        let addr: SocketAddr = "203.0.113.7:4000".parse().unwrap();
        let auth = |conn| ServerEvent::Message {
            conn_id: conn,
            channel: Channel::Reliable,
            data: proto::encode(&ClientMsg::Authenticate(ticket.clone())),
        };
        let events = vec![
            ServerEvent::Connected { addr, conn_id: 9 },
            join_msg(&s, 9, proto::GAME_PROTOCOL),
            auth(9),
            ServerEvent::Connected {
                addr: "203.0.113.8:4000".parse().unwrap(),
                conn_id: 10,
            },
            join_msg(&s, 10, proto::GAME_PROTOCOL),
            auth(10),
        ];
        let mut out = Vec::new();
        s.handle_events(events, 0.0, &mut out);
        assert_eq!((s.stats.tickets, s.stats.tickets_verified), (2, 1));
        let slot = s.clients[&9].player.unwrap().0;
        // A map change starts a new replay: the proved account follows.
        s.change_map(None, None);
        let new_slot = s.clients[&9].player.unwrap().0;
        s.shutdown(0.0, &mut out);
        let mut replays: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "psrp"))
            .collect();
        replays.sort();
        assert_eq!(replays.len(), 2);
        let docs: Vec<IdentityDoc> = replays
            .iter()
            .map(|r| serde_json::from_slice(&std::fs::read(sidecar_path(r)).unwrap()).unwrap())
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        let verified_in = |d: &IdentityDoc| -> Vec<(u8, AccountId)> {
            d.events
                .iter()
                .filter_map(|e| match e {
                    IdentityEvent::Verified { slot, who, .. } => Some((*slot, who.account_id)),
                    _ => None,
                })
                .collect()
        };
        let acc = AccountId::from_u128(0xacc);
        assert!(docs.iter().all(|d| d.closed_unix.is_some()));
        assert!(docs.iter().any(|d| verified_in(d) == vec![(slot, acc)]));
        assert!(docs.iter().any(|d| verified_in(d) == vec![(new_slot, acc)]));
        let doc = docs
            .iter()
            .find(|d| {
                d.events
                    .iter()
                    .any(|e| matches!(e, IdentityEvent::Rejected { .. }))
            })
            .expect("first replay");
        assert_eq!(doc.server_id, Some(server_id));
        assert!(
            doc.events.iter().any(
                |e| matches!(e, IdentityEvent::Join { slot: s, bot: false, .. } if *s == slot)
            )
        );
        assert!(doc.events.iter().any(|e| matches!(
            e,
            IdentityEvent::Rejected { reason, .. } if reason == "compte déjà connecté sur ce serveur"
        )));
    }

    /// Reconnection with a newer ticket takes over the old connection; the
    /// older ticket can no longer be used, even on a fresh connection.
    #[test]
    fn newest_ticket_wins_and_older_is_refused() {
        use ed25519_dalek::{Signer, SigningKey};
        use ps_core_protocol::ids::{AccountId, MatchId, ServerId, SessionId};
        use ps_core_protocol::ticket::{SignedTicket, TICKET_VERSION, TicketClaims};

        let key = SigningKey::from_bytes(&[6u8; 32]);
        let server_id = uuid::Uuid::from_u128(78);
        let cfg = ServerConfig::from_toml(&format!(
            "map = \"ps_citadel\"
profile = \"competitive\"
bots = 0
seed = 3
[core]
server_id = \"{server_id}\"
public_keys = {{ k1 = \"{}\" }}
",
            hex::encode(key.verifying_key().to_bytes())
        ))
        .unwrap();
        let mut s = Server::new(cfg, data()).unwrap();
        let now = unix_now_ms();
        let ticket = |id: u128, issued_at: i64| {
            let claims = TicketClaims {
                version: TICKET_VERSION,
                ticket_id: uuid::Uuid::from_u128(id),
                account_id: AccountId::from_u128(0xacc),
                session_id: SessionId::from_u128(2),
                match_id: MatchId::from_u128(0),
                server_id: ServerId(server_id),
                team: ps_types::Team::Spectator,
                ranked: false,
                game_protocol: ps_types::ProtocolVersion { major: 2, minor: 0 },
                issued_at,
                expires_at: issued_at + 600_000,
            };
            let signature = key.sign(&claims.signing_payload()).to_bytes().to_vec();
            serde_json::to_string(&SignedTicket {
                claims,
                key_id: "k1".into(),
                signature,
            })
            .unwrap()
        };
        let (old, new) = (ticket(1, now - 60_000), ticket(2, now - 1_000));
        let auth = |conn, t: &str| ServerEvent::Message {
            conn_id: conn,
            channel: Channel::Reliable,
            data: proto::encode(&ClientMsg::Authenticate(t.to_string())),
        };
        let connect = |conn, port: u16| ServerEvent::Connected {
            addr: format!("203.0.113.9:{port}").parse().unwrap(),
            conn_id: conn,
        };
        let mut out = Vec::new();
        let events = vec![
            connect(1, 4001),
            join_msg(&s, 1, proto::GAME_PROTOCOL),
            auth(1, &old),
        ];
        s.handle_events(events, 0.0, &mut out);
        assert!(s.clients[&1].verified.is_some());
        // Network loss: the player reconnects with the new ticket from the Core.
        let events = vec![
            connect(2, 4002),
            join_msg(&s, 2, proto::GAME_PROTOCOL),
            auth(2, &new),
        ];
        s.handle_events(events, 1.0, &mut out);
        assert!(!s.clients.contains_key(&1), "old connection closed");
        assert_eq!(
            s.clients[&2].verified.as_ref().map(|v| v.ticket_id),
            Some(uuid::Uuid::from_u128(2))
        );
        // The old ticket (copied, intercepted) is refused everywhere now.
        let events = vec![
            connect(3, 4003),
            join_msg(&s, 3, proto::GAME_PROTOCOL),
            auth(3, &old),
        ];
        s.handle_events(events, 2.0, &mut out);
        assert!(s.clients[&3].verified.is_none());
        assert!(s.clients[&2].verified.is_some());
        // The same new ticket on yet another connection is refused too.
        let events = vec![
            connect(4, 4004),
            join_msg(&s, 4, proto::GAME_PROTOCOL),
            auth(4, &new),
        ];
        s.handle_events(events, 3.0, &mut out);
        assert!(s.clients[&4].verified.is_none());
        assert_eq!(s.stats.tickets_verified, 2);
    }

    /// Official match: roster only (ticket for this match, right team),
    /// sides from the roster, intruders excluded, departures and returns
    /// reported, one result at the end.
    #[test]
    fn official_match_follows_the_core_allocation() {
        use crate::hosting::CoreOut;
        use ed25519_dalek::{Signer, SigningKey};
        use ps_core_protocol::heartbeat::{Allocation, Presence, RosterEntry};
        use ps_core_protocol::ids::{AccountId, MatchId, ServerId, SessionId};
        use ps_core_protocol::results::MatchOutcome;
        use ps_core_protocol::ticket::{SignedTicket, TICKET_VERSION, TicketClaims};
        use ps_types::Team as T;

        let key = SigningKey::from_bytes(&[8u8; 32]);
        let server_id = uuid::Uuid::from_u128(79);
        let cfg = ServerConfig::from_toml(&format!(
            "map = \"ps_citadel\"\nprofile = \"competitive\"\nbots = 0\nseed = 3\nfill_with_bots = false\n[core]\nserver_id = \"{server_id}\"\npublic_keys = {{ k1 = \"{}\" }}\n",
            hex::encode(key.verifying_key().to_bytes())
        ))
        .unwrap();
        let mut s = Server::new(cfg, data()).unwrap();
        let (mid, other_mid) = (MatchId::from_u128(500), MatchId::from_u128(501));
        let (a, b, stranger) = (
            AccountId::from_u128(1),
            AccountId::from_u128(2),
            AccountId::from_u128(3),
        );
        let now = unix_now_ms();
        let ticket = |id: u128, acc: AccountId, m: MatchId, team: T, issued_at: i64| {
            let claims = TicketClaims {
                version: TICKET_VERSION,
                ticket_id: uuid::Uuid::from_u128(id),
                account_id: acc,
                session_id: SessionId::from_u128(id),
                match_id: m,
                server_id: ServerId(server_id),
                team,
                ranked: true,
                game_protocol: ps_types::ProtocolVersion { major: 2, minor: 0 },
                issued_at,
                expires_at: issued_at + 600_000,
            };
            let signature = key.sign(&claims.signing_payload()).to_bytes().to_vec();
            serde_json::to_string(&SignedTicket {
                claims,
                key_id: "k1".into(),
                signature,
            })
            .unwrap()
        };
        let auth = |conn, t: String| ServerEvent::Message {
            conn_id: conn,
            channel: Channel::Reliable,
            data: proto::encode(&ClientMsg::Authenticate(t)),
        };
        let connect = |conn: u32| ServerEvent::Connected {
            addr: format!("203.0.113.7:{}", 5000 + conn).parse().unwrap(),
            conn_id: conn,
        };
        let mut out = Vec::new();
        // A casual player is there before the allocation: excluded by it.
        s.handle_events(
            vec![connect(1), join_msg(&s, 1, proto::GAME_PROTOCOL)],
            0.0,
            &mut out,
        );
        s.set_allocation(
            Some(Allocation {
                match_id: mid,
                mode: "competitive".into(),
                ranked: true,
                map: "ps_citadel".into(),
                roster: vec![
                    RosterEntry {
                        account_id: a,
                        team: T::Attack,
                    },
                    RosterEntry {
                        account_id: b,
                        team: T::Defense,
                    },
                ],
                start_before: now + 300_000,
            }),
            1.0,
            &mut out,
        );
        assert!(!s.clients.contains_key(&1));
        assert!(s.status().core_match == Some(mid) && !s.status().core_started);
        // The same allocation again changes nothing.
        let before = s.sim.tick;
        s.set_allocation(s.hosting.as_ref().map(|h| h.alloc.clone()), 1.5, &mut out);
        assert_eq!(s.sim.tick, before);

        // Roster players with tickets for this match, on their side.
        let events = vec![
            connect(2),
            join_msg(&s, 2, proto::GAME_PROTOCOL),
            auth(2, ticket(10, a, mid, T::Attack, now - 5_000)),
            connect(3),
            join_msg(&s, 3, proto::GAME_PROTOCOL),
            auth(3, ticket(11, b, mid, T::Defense, now - 5_000)),
            // Wrong match, wrong team, not on the roster: refused.
            connect(4),
            join_msg(&s, 4, proto::GAME_PROTOCOL),
            auth(4, ticket(12, stranger, mid, T::Attack, now - 5_000)),
            connect(5),
            join_msg(&s, 5, proto::GAME_PROTOCOL),
            auth(5, ticket(13, a, other_mid, T::Attack, now - 4_000)),
        ];
        s.handle_events(events, 2.0, &mut out);
        assert!(s.clients[&2].verified.is_some() && s.clients[&3].verified.is_some());
        assert!(s.clients[&4].verified.is_none() && s.clients[&5].verified.is_none());
        assert!(s.status().core_started);
        let side =
            |s: &Server, conn: u32| s.sim.player(s.clients[&conn].player.unwrap()).unwrap().team;
        assert_eq!((side(&s, 2), side(&s, 3)), (Team::Attack, Team::Defense));
        // Changing team is refused in an official match.
        let msg = ServerEvent::Message {
            conn_id: 2,
            channel: Channel::Reliable,
            data: proto::encode(&ClientMsg::Team(Team::Defense)),
        };
        s.handle_events(vec![msg], 2.5, &mut out);
        assert_eq!(side(&s, 2), Team::Attack);
        // Without a valid ticket after the grace period: excluded.
        s.tick(2.0 + AUTH_GRACE_TEST, &mut out);
        assert!(!s.clients.contains_key(&4) && !s.clients.contains_key(&5));
        assert!(s.clients.contains_key(&2));

        // B drops and comes back with a newer ticket.
        s.handle_events(
            vec![ServerEvent::Disconnected {
                conn_id: 3,
                reason: "timeout".into(),
            }],
            20.0,
            &mut out,
        );
        let events = vec![
            connect(6),
            join_msg(&s, 6, proto::GAME_PROTOCOL),
            auth(6, ticket(14, b, mid, T::Defense, now - 1_000)),
        ];
        s.handle_events(events, 21.0, &mut out);
        assert!(s.clients[&6].verified.is_some());
        let presence: Vec<(AccountId, Presence)> = s
            .take_core_out()
            .into_iter()
            .filter_map(|o| match o {
                CoreOut::Presence(p) => Some((p.account_id, p.event)),
                CoreOut::Result(_) => None,
            })
            .collect();
        assert_eq!(
            presence,
            vec![(b, Presence::Disconnected), (b, Presence::Reconnected)]
        );

        // End of the match: one result with the whole roster.
        s.sim.rules.scores = [13, 7];
        s.report_result();
        let out_core = s.take_core_out();
        let [CoreOut::Result(r)] = out_core.as_slice() else {
            panic!("one result expected: {out_core:?}")
        };
        assert_eq!(
            (r.match_id, r.rounds_attack, r.rounds_defense),
            (mid, 13, 7)
        );
        assert!(matches!(
            r.outcome,
            MatchOutcome::Aborted | MatchOutcome::Winner(_)
        ));
        assert_eq!(r.players.len(), 2);
        assert!(r.players.iter().all(|p| !p.abandoned));
        assert!(r.started_at < r.ended_at);

        // The Core no longer allocates the match: back to normal.
        s.set_allocation(None, 30.0, &mut out);
        assert!(s.status().core_match.is_none());
    }

    const AUTH_GRACE_TEST: f64 = crate::hosting::AUTH_GRACE + 0.5;
}
