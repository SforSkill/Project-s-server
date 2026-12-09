//! Verified identities of the players of a replay.
//!
//! The replay (`.psrp`) only knows in-match slots and names. A player becomes
//! an account only through a connection ticket signed by the Core
//! (`ps_core_protocol::ticket::SignedTicket`, Ed25519) and checked here
//! against the public keys of `[core]` in `server.toml`. The result is written
//! beside the replay as `<replay>.identity.json`, an append-only list of
//! events (join, leave, verified, rejected) keyed by tick and slot, so the
//! analysis can map a slot reused by another player to the right account.
//!
//! A name or anything else declared by the client is never an identity: a
//! player without a valid ticket stays `unverified` and is kept out of the
//! official rankings by the ingestion.
//!
//! Cost on the game loop: one Ed25519 verification per ticket received (tens of
//! microseconds) and one small file rewrite per join, leave or ticket.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use ps_core_protocol::ids::{AccountId, ServerId, SessionId};
use ps_core_protocol::ticket::SignedTicket;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Version of the `.identity.json` document.
pub const IDENTITY_FORMAT: u32 = 1;

/// `[core]` table of `server.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreConfig {
    /// Identity of this server instance, as the Core knows it. Without it no
    /// ticket can be accepted (a ticket names the server it opens).
    pub server_id: Option<uuid::Uuid>,
    /// Core public keys (Ed25519, 32 bytes in hexadecimal) by `key_id`.
    pub public_keys: BTreeMap<String, String>,
    /// Core API (`http://host:port`), reached from a private network: the
    /// server sends its heartbeat there and learns the match to host. Off
    /// when absent (community server).
    pub url: Option<String>,
    /// File holding the server secret given by `POST /v1/admin/servers`
    /// (mode 0600). Never in `server.toml`.
    pub secret_file: Option<PathBuf>,
    /// Content version installed with this server (e.g. `v0.6.1`), compared
    /// by the Core with the one official matches need.
    pub content_version: Option<String>,
}

impl CoreConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (id, k) in &self.public_keys {
            parse_key(k).map_err(|e| format!("[core] clé « {id} » : {e}"))?;
        }
        if !self.public_keys.is_empty() && self.server_id.is_none() {
            return Err("[core] server_id est requis avec public_keys".into());
        }
        if let Some(url) = &self.url {
            if !url.starts_with("http://") {
                return Err("[core] url : http://hôte:port sur le réseau privé attendu (le lien n'embarque pas TLS)".into());
            }
            if self.public_keys.is_empty()
                || self.secret_file.is_none()
                || self.content_version.is_none()
            {
                return Err(
                    "[core] url exige server_id, public_keys, secret_file et content_version"
                        .into(),
                );
            }
        }
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        self.server_id.is_some() && !self.public_keys.is_empty()
    }
}

fn parse_key(hex_key: &str) -> Result<VerifyingKey, String> {
    let bytes = hex::decode(hex_key.trim()).map_err(|_| "hexadécimal attendu".to_string())?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "32 octets attendus".to_string())?;
    VerifyingKey::from_bytes(&arr).map_err(|_| "clé Ed25519 invalide".to_string())
}

/// What a ticket proved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub account_id: AccountId,
    pub session_id: SessionId,
    pub ticket_id: uuid::Uuid,
    pub key_id: String,
    pub ranked: bool,
    /// Issue time of the ticket (Unix ms): of two tickets for one account,
    /// only the newest is honoured (reconnection, replay of a copy).
    #[serde(default)]
    pub issued_at: i64,
    /// Match the ticket opens (nil for a ticket outside matchmaking).
    #[serde(default)]
    pub match_id: uuid::Uuid,
    /// Starting team of the account in that match.
    #[serde(default)]
    pub team: Option<ps_types::Team>,
}

/// Checks tickets: key, signature, version, server and validity window.
/// Which ticket wins for an account is decided by `Server::authenticate`:
/// only the newest one issued by the Core (`issued_at`) is honoured.
pub struct TicketVerifier {
    server_id: Option<ServerId>,
    keys: BTreeMap<String, VerifyingKey>,
}

impl TicketVerifier {
    pub fn new(cfg: &CoreConfig) -> Result<Self, String> {
        cfg.validate()?;
        let mut keys = BTreeMap::new();
        for (id, k) in &cfg.public_keys {
            keys.insert(id.clone(), parse_key(k)?);
        }
        Ok(Self {
            server_id: cfg.server_id.map(ServerId),
            keys,
        })
    }

    pub fn enabled(&self) -> bool {
        self.server_id.is_some() && !self.keys.is_empty()
    }

    /// Verifies the JSON of a `SignedTicket` at `now_ms` (Unix milliseconds).
    pub fn verify(&self, json: &str, now_ms: i64) -> Result<Verified, String> {
        let Some(server) = self.server_id else {
            return Err("serveur sans [core] : tickets non vérifiables".into());
        };
        if json.len() > ps_sim_net::proto::TICKET_MAX {
            return Err("ticket trop long".into());
        }
        let t: SignedTicket = serde_json::from_str(json).map_err(|_| "ticket illisible")?;
        let key = self
            .keys
            .get(&t.key_id)
            .ok_or_else(|| format!("clé inconnue « {} »", t.key_id))?;
        let sig: [u8; 64] = t
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| "signature de longueur invalide")?;
        key.verify(&t.claims.signing_payload(), &Signature::from_bytes(&sig))
            .map_err(|_| "signature invalide")?;
        t.claims
            .validate(server, now_ms)
            .map_err(|e| format!("ticket refusé : {e:?}"))?;
        Ok(Verified {
            account_id: t.claims.account_id,
            session_id: t.claims.session_id,
            ticket_id: t.claims.ticket_id,
            key_id: t.key_id,
            ranked: t.claims.ranked,
            issued_at: t.claims.issued_at,
            match_id: t.claims.match_id.0,
            team: Some(t.claims.team),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityEvent {
    Join {
        tick: u32,
        slot: u8,
        name: String,
        bot: bool,
    },
    Leave {
        tick: u32,
        slot: u8,
    },
    Verified {
        tick: u32,
        slot: u8,
        #[serde(flatten)]
        who: Verified,
    },
    Rejected {
        tick: u32,
        slot: u8,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdentityDoc {
    pub format: u32,
    /// File name of the replay this document belongs to.
    pub replay: String,
    pub server_id: Option<uuid::Uuid>,
    pub server_version: String,
    pub game_protocol: u32,
    /// Data fingerprint of the server (hexadecimal, as in `match.json`).
    pub data_fingerprint: String,
    pub started_unix: u64,
    /// Set when the replay was closed cleanly (match over, map change,
    /// shutdown): the ingestion takes the pair from then on.
    pub closed_unix: Option<u64>,
    pub end_tick: Option<u32>,
    pub events: Vec<IdentityEvent>,
}

/// Writes `<replay>.identity.json` next to the replay, rewritten whole
/// (write to a temporary file, then rename) on every event.
pub struct IdentityLog {
    path: PathBuf,
    pub doc: IdentityDoc,
}

pub fn sidecar_path(replay: &Path) -> PathBuf {
    let mut s = replay.as_os_str().to_owned();
    s.push(".identity.json");
    PathBuf::from(s)
}

impl IdentityLog {
    pub fn new(replay: &Path, doc: IdentityDoc) -> Self {
        let l = Self {
            path: sidecar_path(replay),
            doc,
        };
        l.write();
        l
    }

    pub fn push(&mut self, e: IdentityEvent) {
        self.doc.events.push(e);
        self.write();
    }

    pub fn close(&mut self, end_tick: u32, unix: u64) {
        self.doc.end_tick = Some(end_tick);
        self.doc.closed_unix = Some(unix);
        self.write();
    }

    fn write(&self) {
        let tmp = self.path.with_extension("json.tmp");
        let res = serde_json::to_vec_pretty(&self.doc)
            .map_err(|e| e.to_string())
            .and_then(|b| std::fs::write(&tmp, b).map_err(|e| e.to_string()))
            .and_then(|_| std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string()));
        if let Err(e) = res {
            tracing::warn!("identités non écrites ({}) : {e}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use ps_core_protocol::ids::MatchId;
    use ps_core_protocol::ticket::{TICKET_VERSION, TicketClaims};
    use ps_types::{ProtocolVersion, Team};

    const SERVER: u128 = 0x5e5e;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn cfg() -> CoreConfig {
        let mut public_keys = BTreeMap::new();
        public_keys.insert("k1".into(), hex::encode(key().verifying_key().to_bytes()));
        CoreConfig {
            server_id: Some(uuid::Uuid::from_u128(SERVER)),
            public_keys,
            ..Default::default()
        }
    }

    fn ticket(id: u128, server: u128, issued: i64, signer: &SigningKey) -> String {
        let claims = TicketClaims {
            version: TICKET_VERSION,
            ticket_id: uuid::Uuid::from_u128(id),
            account_id: AccountId::from_u128(42),
            session_id: SessionId::from_u128(43),
            match_id: MatchId::from_u128(0),
            server_id: ServerId::from_u128(server),
            team: Team::Spectator,
            ranked: false,
            game_protocol: ProtocolVersion { major: 2, minor: 0 },
            issued_at: issued,
            expires_at: issued + 600_000,
        };
        let signature = signer.sign(&claims.signing_payload()).to_bytes().to_vec();
        serde_json::to_string(&SignedTicket {
            claims,
            key_id: "k1".into(),
            signature,
        })
        .unwrap()
    }

    #[test]
    fn valid_ticket_is_accepted() {
        let v = TicketVerifier::new(&cfg()).unwrap();
        let t = ticket(1, SERVER, 1_000_000, &key());
        let ok = v.verify(&t, 1_000_500).unwrap();
        assert_eq!(ok.account_id, AccountId::from_u128(42));
        assert_eq!(ok.key_id, "k1");
    }

    #[test]
    fn forged_expired_and_foreign_tickets_are_refused() {
        let v = TicketVerifier::new(&cfg()).unwrap();
        let other = SigningKey::from_bytes(&[9u8; 32]);
        assert_eq!(
            v.verify(&ticket(2, SERVER, 1_000_000, &other), 1_000_500)
                .unwrap_err(),
            "signature invalide"
        );
        assert!(
            v.verify(&ticket(3, SERVER, 1_000_000, &key()), 9_000_000)
                .unwrap_err()
                .contains("Expired")
        );
        assert!(
            v.verify(&ticket(4, 0x1111, 1_000_000, &key()), 1_000_500)
                .unwrap_err()
                .contains("WrongServer")
        );
        // A claim changed after signing breaks the signature.
        let t = ticket(5, SERVER, 1_000_000, &key()).replace("\"ranked\":false", "\"ranked\":true");
        assert_eq!(v.verify(&t, 1_000_500).unwrap_err(), "signature invalide");
        assert!(v.verify("{", 0).is_err());
        assert!(v.verify(&"x".repeat(5000), 0).is_err());
    }

    #[test]
    fn no_core_section_verifies_nothing() {
        let v = TicketVerifier::new(&CoreConfig::default()).unwrap();
        assert!(!v.enabled());
        assert!(v.verify(&ticket(1, SERVER, 0, &key()), 0).is_err());
        let bad = CoreConfig {
            server_id: None,
            public_keys: cfg().public_keys,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn sidecar_is_written_and_closed() {
        let dir = std::env::temp_dir().join(format!("ps-identity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let replay = dir.join("1_map_duel.psrp");
        let mut log = IdentityLog::new(
            &replay,
            IdentityDoc {
                format: IDENTITY_FORMAT,
                replay: "1_map_duel.psrp".into(),
                server_id: None,
                server_version: "test".into(),
                game_protocol: 2,
                data_fingerprint: "00".into(),
                started_unix: 1,
                closed_unix: None,
                end_tick: None,
                events: vec![],
            },
        );
        log.push(IdentityEvent::Join {
            tick: 3,
            slot: 0,
            name: "A".into(),
            bot: false,
        });
        log.close(99, 2);
        let back: IdentityDoc =
            serde_json::from_slice(&std::fs::read(sidecar_path(&replay)).unwrap()).unwrap();
        assert_eq!(back.events.len(), 1);
        assert_eq!(back.closed_unix, Some(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Vector shared with the website ticket issuer (PHP, libsodium): the
    /// signed bytes are the context plus the JSON of the claims in field
    /// order; any other implementation must produce this exact signature.
    #[test]
    fn shared_vector_from_the_website() {
        let claims_json = r#"{"version":1,"ticket_id":"00000000-0000-0000-0000-000000000001","account_id":"00000000-0000-0000-0000-00000000002a","session_id":"00000000-0000-0000-0000-00000000002b","match_id":"00000000-0000-0000-0000-000000000000","server_id":"00000000-0000-0000-0000-000000005e5e","team":"Spectator","ranked":false,"game_protocol":{"major":2,"minor":0},"issued_at":1000000,"expires_at":1600000}"#;
        let sig_hex = "004ac4f48fb21feb1f061653d141e5d9265dc178523927eabc527f37b72bc5120575dd143e81816d889a1ee66db049487dfe2325b1e7f72c897a507a5c8cd509";
        let claims: TicketClaims = serde_json::from_str(claims_json).unwrap();
        assert_eq!(serde_json::to_string(&claims).unwrap(), claims_json);
        assert_eq!(
            hex::encode(key().verifying_key().to_bytes()),
            "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c"
        );
        assert_eq!(
            hex::encode(key().sign(&claims.signing_payload()).to_bytes()),
            sig_hex
        );
        let t = serde_json::to_string(&SignedTicket {
            claims,
            key_id: "k1".into(),
            signature: hex::decode(sig_hex).unwrap(),
        })
        .unwrap();
        let v = TicketVerifier::new(&cfg()).unwrap();
        assert_eq!(
            v.verify(&t, 1_000_001).unwrap().account_id,
            AccountId::from_u128(42)
        );
    }
}
