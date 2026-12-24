//! The line of text that adds a helper to a download.

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD as B64};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "braid1:";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Ticket {
    #[serde(rename = "u")]
    pub url: String,
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "s")]
    pub size: u64,
    #[serde(rename = "p")]
    pub piece: u64,
    #[serde(rename = "f")]
    pub print: String,
    #[serde(rename = "k")]
    pub secret: String,
    #[serde(rename = "i")]
    pub slot: u8,
    #[serde(rename = "c")]
    pub crew: u8,
}

impl Ticket {
    pub fn encode(&self) -> String {
        let body = serde_json::to_vec(self).unwrap();
        let sum = blake3::hash(&body);
        let mut raw = sum.as_bytes()[..4].to_vec();
        raw.extend(body);
        format!("{PREFIX}{}", B64.encode(raw))
    }

    /// Accepts tickets that a messaging app has wrapped or padded with spaces.
    pub fn decode(text: &str) -> Result<Self> {
        let t: String = text.split_whitespace().collect();
        let body = t.strip_prefix(PREFIX).context("that is not a braid ticket")?;
        let raw = B64.decode(body).ok().filter(|r| r.len() > 4).context("the ticket is damaged or incomplete")?;
        if raw[..4] != blake3::hash(&raw[4..]).as_bytes()[..4] {
            bail!("the ticket is damaged or incomplete");
        }
        let t: Ticket = serde_json::from_slice(&raw[4..]).context("the ticket is from a different braid version")?;
        let sane = t.size > 0
            && (1 << 16..=1 << 26).contains(&t.piece)
            && t.size.div_ceil(t.piece) <= 1 << 20
            && t.slot > 0
            && t.slot < t.crew
            && unhex(&t.secret).is_some_and(|s| s.len() == 32)
            && unhex(&t.print).is_some_and(|s| s.len() == 32);
        if !sane {
            bail!("the ticket contains invalid values");
        }
        Ok(t)
    }

    pub fn is_ticket(text: &str) -> bool {
        text.trim_start().starts_with(PREFIX)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// Shared by all machines in a crew, and safe to announce on the network.
pub fn crew_id(secret: &[u8]) -> String {
    hex(&blake3::derive_key("braid 2026 crew id", secret)[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Ticket {
        Ticket {
            url: "https://example.com/a?token=x_y_z".into(),
            name: "a.iso".into(),
            size: 5 << 30,
            piece: 4 << 20,
            print: hex(&[3; 32]),
            secret: hex(&[9; 32]),
            slot: 1,
            crew: 2,
        }
    }

    #[test]
    fn survives_messaging_apps() {
        let t = sample();
        let mut s = t.encode();
        assert!(!s.contains(['_', '*', '~', '`']), "messaging apps treat these as formatting");
        s.insert_str(40, "\n  ");
        assert_eq!(Ticket::decode(&format!("  {s}\n")).unwrap(), t);
    }

    #[test]
    fn rejects_damage_and_nonsense() {
        let s = sample().encode();
        assert!(Ticket::decode(&s[..s.len() - 3]).is_err());
        assert!(Ticket::decode("https://example.com").is_err());
        assert!(Ticket::decode(&Ticket { slot: 2, ..sample() }.encode()).is_err());
        assert!(Ticket::decode(&Ticket { piece: 1, ..sample() }.encode()).is_err());
    }
}
