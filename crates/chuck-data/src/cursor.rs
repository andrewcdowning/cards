//! Paging cursors. A cursor names the last card of a page by its sort key, so the next page starts right after it,
//! whatever was added or removed in between. Any backend can use it: it needs only "rows after this key", no row counts.
//!
//! On the wire a cursor is an opaque hex string; clients must not parse it.

use crate::store::StoreError;

/// Where the next page starts: just after this sort key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    /// Display order: open-todo cards first, then `position` highest first, then newest id first.
    Display { pinned: bool, position: String, id: String },
    /// Reminder order: soonest `remind_at` first, then id.
    Reminder { at: i64, id: String },
}

impl After {
    pub fn encode(&self) -> String {
        let raw = match self {
            After::Display { pinned, position, id } => format!("d {} {position} {id}", *pinned as u8),
            After::Reminder { at, id } => format!("r {at} {id}"),
        };
        raw.bytes().map(|b| format!("{b:02x}")).collect()
    }

    pub fn decode(s: &str) -> Result<After, StoreError> {
        let bad = || StoreError::Invalid("bad cursor".into());
        if s.len() % 2 != 0 || s.len() > 400 || !s.is_ascii() {
            return Err(bad());
        }
        let bytes: Vec<u8> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16)).collect::<Result<_, _>>().map_err(|_| bad())?;
        let text = String::from_utf8(bytes).map_err(|_| bad())?;
        let parts: Vec<&str> = text.split(' ').collect();
        match parts.as_slice() {
            ["d", p, pos, id] if (*p == "0" || *p == "1") && !pos.is_empty() && !id.is_empty() => {
                Ok(After::Display { pinned: *p == "1", position: pos.to_string(), id: id.to_string() })
            }
            ["r", at, id] if !id.is_empty() => Ok(After::Reminder { at: at.parse().map_err(|_| bad())?, id: id.to_string() }),
            _ => Err(bad()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_junk() {
        for a in [
            After::Display { pinned: true, position: "aZ9".into(), id: "01ABC".into() },
            After::Reminder { at: -5, id: "01ABC".into() },
        ] {
            assert_eq!(After::decode(&a.encode()).unwrap(), a);
        }
        for junk in ["", "zz", "abc", "6400", "7820312032", &"61".repeat(300)] {
            assert!(After::decode(junk).is_err(), "{junk}");
        }
    }
}
