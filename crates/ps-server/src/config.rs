//! Server configuration (`server.toml` + command-line overrides).

use ps_hitreg::LagCompPolicy;
use ps_sim::bots::BotTuning;
use ps_visibility::VisibilityConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub name: String,
    /// UDP game address.
    pub bind: String,
    /// HTTP admin/metrics address (keep it private: localhost or an internal network).
    pub admin_bind: Option<String>,
    pub map: String,
    /// Rules profile from `configs/rules.toml`.
    pub profile: String,
    pub tick_rate: u32,
    /// Snapshot every N ticks (1 = 128 Hz at 128 tick).
    pub snapshot_divider: u32,
    pub max_clients: usize,
    /// Bots added at start (filled up to the team size in competitive).
    pub bots: u32,
    /// Legacy single difficulty, used only without a `[bot]` table.
    pub bot_difficulty: f32,
    /// `[bot]`: mechanical skill, game sense, teamwork… (named `bot` because
    /// `bots` is already the bot count).
    pub bot: Option<BotTuning>,
    pub fill_with_bots: bool,
    /// Data directory (configs/ and maps/); empty = auto-detect.
    pub data_dir: Option<PathBuf>,
    /// Write deterministic replays here (one file per match).
    pub replay_dir: Option<PathBuf>,
    pub lag_compensation: LagCompPolicy,
    pub visibility: VisibilityConfig,
    pub motd: String,
    /// Local listen server: the loopback client may use host commands.
    pub listen_host: bool,
    pub seed: Option<u64>,
    /// `[core]`: server id and Core public keys, to verify connection
    /// tickets (see [`crate::identity`]).
    pub core: crate::identity::CoreConfig,
    /// Ed25519 seed (32 bytes, hexadecimal) in this file signs the SHA-256 of
    /// every replay (trailer of the PSRP v2 container). Keep it out of any
    /// repository; the matching public key goes to the ingestion's
    /// `official_servers`.
    pub replay_signing_key: Option<PathBuf>,
    /// Practice session instead of a match (local server): Replay & Retry
    /// from a replay, or a training scenario. Never counted as a match.
    pub session: Option<SessionLaunch>,
}

/// A practice session the server starts with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SessionLaunch {
    /// Take back control of `slot` at `tick` of `replay`.
    Retry {
        replay: PathBuf,
        tick: u32,
        slot: u8,
        /// `recorded` (ghosts), `reactive` (bots).
        opponents: String,
    },
    /// Play a scenario (JSON, `ps_sim_net::scenario`).
    Scenario { file: PathBuf },
    /// Watch `replay` from `tick` in the game: every recorded player plays
    /// back, clients join as spectators.
    Playback { replay: PathBuf, tick: u32 },
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            name: "Projet S".into(),
            bind: "0.0.0.0:27015".into(),
            admin_bind: Some("127.0.0.1:27016".into()),
            map: "ps_citadel".into(),
            profile: "competitive".into(),
            tick_rate: 128,
            snapshot_divider: 1,
            max_clients: 16,
            bots: 0,
            bot_difficulty: 0.5,
            bot: None,
            fill_with_bots: false,
            data_dir: None,
            replay_dir: None,
            lag_compensation: LagCompPolicy::default(),
            visibility: VisibilityConfig::default(),
            motd: "Bienvenue sur Projet S (alpha)".into(),
            listen_host: false,
            seed: None,
            core: Default::default(),
            replay_signing_key: None,
            session: None,
        }
    }
}

impl ServerConfig {
    pub fn from_toml(text: &str) -> Result<ServerConfig, String> {
        toml::from_str(text).map_err(|e| format!("server.toml: {e}"))
    }

    pub fn validate(&self) -> Result<(), String> {
        ps_sim_core::TickRate::new(self.tick_rate)?;
        if self.snapshot_divider == 0 || self.snapshot_divider > 8 {
            return Err("snapshot_divider doit être entre 1 et 8".into());
        }
        if self.max_clients == 0 || self.max_clients > 64 {
            return Err("max_clients doit être entre 1 et 64".into());
        }
        if !(0.0..=1.0).contains(&self.bot_difficulty) {
            return Err("bot_difficulty doit être entre 0 et 1".into());
        }
        if let Some(b) = &self.bot {
            b.validate()?;
        }
        self.core.validate()?;
        if let Some(SessionLaunch::Retry { opponents, .. }) = &self.session
            && !matches!(opponents.as_str(), "recorded" | "reactive")
        {
            return Err("adversaires d'une reprise : recorded ou reactive".into());
        }
        Ok(())
    }

    /// Applies `--key value` style overrides.
    pub fn apply_arg(&mut self, key: &str, value: &str) -> Result<(), String> {
        let num = |v: &str| {
            v.parse::<u64>()
                .map_err(|_| format!("--{key}: nombre attendu"))
        };
        match key {
            "name" => self.name = value.into(),
            "bind" | "port" => {
                self.bind = if key == "port" {
                    format!("0.0.0.0:{}", num(value)?)
                } else {
                    value.into()
                };
            }
            "admin" => {
                self.admin_bind = if value == "off" {
                    None
                } else {
                    Some(value.into())
                }
            }
            "map" => self.map = value.into(),
            "replay-signing-key" => self.replay_signing_key = Some(value.into()),
            "playback" => {
                self.session = Some(SessionLaunch::Playback {
                    replay: value.into(),
                    tick: 0,
                });
            }
            "playback-tick" => {
                let Some(SessionLaunch::Playback { tick, .. }) = &mut self.session else {
                    return Err("--playback-tick : donner d'abord --playback FICHIER".into());
                };
                *tick = num(value)? as u32;
            }
            "scenario" => {
                self.session = Some(SessionLaunch::Scenario { file: value.into() });
            }
            // `--retry FILE --retry-tick N --retry-slot S [--retry-opponents reactive]`
            "retry" => {
                self.session = Some(SessionLaunch::Retry {
                    replay: value.into(),
                    tick: 0,
                    slot: 0,
                    opponents: "recorded".into(),
                });
            }
            "retry-tick" | "retry-slot" | "retry-opponents" => {
                let Some(SessionLaunch::Retry {
                    tick,
                    slot,
                    opponents,
                    ..
                }) = &mut self.session
                else {
                    return Err(format!("--{key} : donner d'abord --retry FICHIER"));
                };
                match key {
                    "retry-tick" => *tick = num(value)? as u32,
                    "retry-slot" => *slot = num(value)? as u8,
                    _ => *opponents = value.into(),
                }
            }
            "profile" | "mode" => self.profile = value.into(),
            "tick" | "tickrate" => self.tick_rate = num(value)? as u32,
            "snapshot-divider" => self.snapshot_divider = num(value)? as u32,
            "max-clients" => self.max_clients = num(value)? as usize,
            "bots" => self.bots = num(value)? as u32,
            "bot-difficulty" => {
                self.bot_difficulty = value
                    .parse()
                    .map_err(|_| "--bot-difficulty: nombre attendu")?
            }
            "bot-preset" => {
                self.bot = Some(
                    BotTuning::preset(value)
                        .ok_or("--bot-preset : easy, normal, hard, expert, smart ou aimer")?,
                )
            }
            "fill-bots" => self.fill_with_bots = value == "true" || value == "1",
            "data" => self.data_dir = Some(value.into()),
            "replays" => {
                self.replay_dir = if value == "off" {
                    None
                } else {
                    Some(value.into())
                }
            }
            "seed" => self.seed = Some(num(value)?),
            "lagcomp" => self.lag_compensation.enabled = value != "off",
            "pim" => self.visibility.enabled = value != "off",
            _ => return Err(format!("option inconnue --{key}")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_table_is_read_and_validated() {
        let cfg = ServerConfig::from_toml("bots = 4\n[bot]\nmechanical_skill = 0.2\n").unwrap();
        assert_eq!(cfg.bots, 4);
        let b = cfg.bot.unwrap();
        assert_eq!(b.mechanical_skill, 0.2);
        assert_eq!(
            b.tactical_intelligence,
            BotTuning::default().tactical_intelligence
        );
        cfg.validate().unwrap();
        let bad = ServerConfig::from_toml("[bot]\nhuman_error = 1.5\n").unwrap();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn bot_preset_argument() {
        let mut cfg = ServerConfig::default();
        cfg.apply_arg("bot-preset", "smart").unwrap();
        assert_eq!(cfg.bot, BotTuning::preset("smart"));
        assert!(cfg.apply_arg("bot-preset", "godlike").is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../deploy/server.example.toml");
        ServerConfig::from_toml(text).unwrap().validate().unwrap();
    }
}
