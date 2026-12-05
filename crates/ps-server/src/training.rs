//! Training console commands (`setpos`, `setang`, `setstance`, `getpos`)
//! received as `ClientMsg::Training` (game protocol 2).
//!
//! The simulation owns the rules of the placement (`ps_sim::training`:
//! training mode only, human and alive, inside the map, hull not in a wall).
//! The server adds what the simulation cannot know: whose player it is (the
//! connection's own slot, never one named by the client), how often a client
//! may send them, how long a line may be and how much of a refusal is echoed
//! back. Rules: `docs/training-commands.md`.

use ps_sim::training::{Teleport, TrainingCmd};
use ps_sim_net::proto::TRAINING_LINE_MAX;

/// Commands accepted at once: a pasted `getpos` block is three lines.
pub const BURST: f64 = 8.0;
/// Sustained rate once the burst is spent, in commands per second.
pub const PER_SECOND: f64 = 4.0;
/// Longest refusal text sent back to the client, in characters.
pub const NOTICE_MAX: usize = 120;

/// Per-client token bucket.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    tokens: f64,
    at: f64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            tokens: BURST,
            at: 0.0,
        }
    }
}

impl Budget {
    /// Spends one command at `now` (seconds); `false` when the budget is
    /// spent (the command is dropped).
    pub fn take(&mut self, now: f64) -> bool {
        if now > self.at {
            self.tokens = (self.tokens + (now - self.at) * PER_SECOND).min(BURST);
            self.at = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What a valid line asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Move the player to this placement (`setpos`, `setang`, `setstance`).
    Place(Teleport),
    /// `getpos`: the command block of the current placement.
    Report(String),
}

/// Reads one line for a player currently at `current`. Too long lines are
/// refused before parsing.
pub fn plan(line: &str, current: Teleport) -> Result<Action, String> {
    if line.len() > TRAINING_LINE_MAX {
        return Err(format!(
            "commande trop longue (plus de {TRAINING_LINE_MAX} octets)"
        ));
    }
    Ok(match TrainingCmd::parse(line)? {
        TrainingCmd::GetPos => Action::Report(current.console()),
        cmd => Action::Place(current.with(cmd)),
    })
}

/// A refusal as sent back: control and invisible formatting characters
/// (bidi overrides, zero-width marks) removed, at most [`NOTICE_MAX`]
/// characters (the parser quotes the offending word).
pub fn notice(text: &str) -> String {
    let mut chars = text.chars().filter(|&c| !c.is_control() && !invisible(c));
    let mut out: String = chars.by_ref().take(NOTICE_MAX).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Unicode format characters (category Cf) a client could use to make a
/// quoted word render differently from what it is.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps_sim_core::{Vec3, ViewAngles};

    fn here() -> Teleport {
        Teleport {
            feet: Vec3::new(1.0, 2.0, 3.0),
            view: ViewAngles::new(5.0, 6.0),
            crouched: false,
        }
    }

    #[test]
    fn budget_allows_a_burst_then_the_rate() {
        let mut b = Budget::default();
        let accepted = (0..20).filter(|_| b.take(10.0)).count();
        assert_eq!(accepted, BURST as usize);
        assert!(!b.take(10.1));
        assert!(b.take(10.0 + 1.0 / PER_SECOND));
        // A clock going backwards gives nothing back.
        assert!(!b.take(5.0));
        // Idle time refills up to the burst only.
        let refill = (0..20).filter(|_| b.take(1000.0)).count();
        assert_eq!(refill, BURST as usize);
    }

    #[test]
    fn lines_are_planned_from_the_current_placement() {
        assert_eq!(
            plan("setpos 7 8 9", here()),
            Ok(Action::Place(Teleport {
                feet: Vec3::new(7.0, 8.0, 9.0),
                ..here()
            }))
        );
        assert_eq!(
            plan("setstance crouched", here()),
            Ok(Action::Place(Teleport {
                crouched: true,
                ..here()
            }))
        );
        assert_eq!(plan("getpos", here()), Ok(Action::Report(here().console())));
        assert!(plan("setpos 1 2", here()).is_err());
        assert!(plan("setpos NaN 0 0", here()).is_err());
        assert!(plan("noclip", here()).is_err());
        let long = format!("setpos 1 2 3{}", " ".repeat(TRAINING_LINE_MAX));
        assert!(plan(&long, here()).unwrap_err().contains("trop longue"));
    }

    #[test]
    fn notices_are_bounded_and_printable() {
        assert_eq!(notice("a\u{7}b\nc"), "abc");
        assert_eq!(notice("a\u{202E}b\u{200B}c\u{FEFF}"), "abc");
        let n = notice(&"x".repeat(1000));
        assert_eq!(n.chars().count(), NOTICE_MAX + 1);
        assert!(n.ends_with('…'));
    }
}
