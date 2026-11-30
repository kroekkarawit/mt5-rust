//! MT5 timeframe ids: minutes as-is, hours `0x4000 | h`, `W1 = 0x8001`, `MN1 = 0xC001`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timeframe(pub u16);

impl Timeframe {
    pub fn seconds(self) -> u32 {
        match self.0 {
            m @ 1..=59 => m as u32 * 60,
            h if h & 0xC000 == 0x4000 => (h & 0x3FFF) as u32 * 3600,
            0x8001 => 7 * 86400,
            0xC001 => 30 * 86400,
            _ => 0,
        }
    }
}

impl std::str::FromStr for Timeframe {
    type Err = crate::Error;
    fn from_str(s: &str) -> crate::Result<Self> {
        let u = s.to_ascii_uppercase();
        let bad = || crate::Error::Invalid(format!("unknown timeframe {s:?} (use M1..M30, H1..H12, D1, W1, MN1)"));
        let id = match u.as_str() {
            "W1" => 0x8001,
            "MN1" | "MN" => 0xC001,
            "D1" => 0x4018,
            _ if u.starts_with('M') => {
                let m: u16 = u[1..].parse().map_err(|_| bad())?;
                if ![1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30].contains(&m) {
                    return Err(bad());
                }
                m
            }
            _ if u.starts_with('H') => {
                let h: u16 = u[1..].parse().map_err(|_| bad())?;
                if ![1, 2, 3, 4, 6, 8, 12].contains(&h) {
                    return Err(bad());
                }
                0x4000 | h
            }
            _ => return Err(bad()),
        };
        Ok(Timeframe(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse() {
        assert_eq!("h1".parse::<Timeframe>().unwrap().0, 0x4001);
        assert_eq!("D1".parse::<Timeframe>().unwrap().0, 0x4018);
        assert_eq!("M5".parse::<Timeframe>().unwrap().seconds(), 300);
        assert_eq!("D1".parse::<Timeframe>().unwrap().seconds(), 86400);
        assert!("M7".parse::<Timeframe>().is_err());
    }
}
