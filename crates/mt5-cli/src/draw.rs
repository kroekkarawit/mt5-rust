//! Chart drawings: horizontal and vertical lines, trend lines, arrows, circles and triangles.
//!
//! A drawing is pinned to (bar time, price), not to screen cells, so it stays on the same candles
//! through scrolling, zooming and timeframe changes. They are kept per symbol in drawings.json.
//! Lines and shapes are drawn with braille dots (2 × 4 dots per cell), which is the finest grid a
//! terminal offers.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::accounts;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    HLine,
    VLine,
    Line,
    Arrow,
    Circle,
    Triangle,
}

impl Tool {
    pub const ALL: [Tool; 6] = [Tool::HLine, Tool::VLine, Tool::Line, Tool::Arrow, Tool::Circle, Tool::Triangle];

    pub fn name(self) -> &'static str {
        match self {
            Tool::HLine => "Horizontal line",
            Tool::VLine => "Vertical line",
            Tool::Line => "Trend line",
            Tool::Arrow => "Arrow",
            Tool::Circle => "Circle",
            Tool::Triangle => "Triangle",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Tool::HLine => "─",
            Tool::VLine => "│",
            Tool::Line => "╱",
            Tool::Arrow => "↗",
            Tool::Circle => "○",
            Tool::Triangle => "△",
        }
    }

    /// Points to place: lines and arrows go from one point to another; a circle or triangle takes
    /// its centre, then a point that sets its size (the same spot again: the standard size);
    /// horizontal and vertical lines need one.
    pub fn points(self) -> usize {
        match self {
            Tool::HLine | Tool::VLine => 1,
            _ => 2,
        }
    }

    /// A circle or triangle: its second point is optional.
    pub fn sized(self) -> bool {
        matches!(self, Tool::Circle | Tool::Triangle)
    }
}

/// A point on the chart: (bar open time, price).
pub type Pt = (i64, f64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Drawing {
    pub tool: Tool,
    pub a: Pt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<Pt>,
    /// price alert armed on this line, by account (`login@server`): that account's session
    /// watches the price and notifies once when it crosses the line (then disarms it)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<String>,
}

impl Drawing {
    pub fn new(tool: Tool, a: Pt, b: Option<Pt>) -> Self {
        Drawing { tool, a, b, alert: None }
    }

    /// Lines a price can cross: horizontal and trend lines.
    pub fn alertable(&self) -> bool {
        matches!(self.tool, Tool::HLine | Tool::Line)
    }

    /// The line's price at time `t`: a trend line goes on past its second point (like a ray), and
    /// before its first point there is none.
    pub fn level_at(&self, t: i64) -> Option<f64> {
        match (self.tool, self.b) {
            (Tool::HLine, _) => Some(self.a.1),
            (Tool::Line, Some(b)) if b.0 != self.a.0 => {
                let (a, b) = if self.a.0 <= b.0 { (self.a, b) } else { (b, self.a) };
                (t >= a.0).then(|| a.1 + (b.1 - a.1) * (t - a.0) as f64 / (b.0 - a.0) as f64)
            }
            _ => None,
        }
    }
}

fn path() -> PathBuf {
    accounts::base().join("drawings.json")
}

/// Every symbol's drawings. A file that exists but does not parse is an error, so that saving
/// never replaces it with only one symbol's list.
pub fn load_all() -> Result<BTreeMap<String, Vec<Drawing>>> {
    match std::fs::read_to_string(path()) {
        Ok(t) => serde_json::from_str(&t).with_context(|| format!("{} is not readable; fix or delete it", path().display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

/// When the file last changed (None: there is none), to pick up another window's drawings.
pub fn changed() -> Option<std::time::SystemTime> {
    std::fs::metadata(path()).and_then(|m| m.modified()).ok()
}

pub fn load(symbol: &str) -> Vec<Drawing> {
    load_all().ok().and_then(|mut a| a.remove(symbol)).unwrap_or_default()
}

/// Change one symbol's drawings as they are in the file now (another window may have added some
/// meanwhile) and return the new list.
pub fn update(symbol: &str, change: impl FnOnce(&mut Vec<Drawing>)) -> Result<Vec<Drawing>> {
    let mut all = load_all()?;
    let list = all.entry(symbol.to_string()).or_default();
    change(list);
    let out = list.clone();
    if out.is_empty() {
        all.remove(symbol);
    }
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(&all)?)?;
    std::fs::rename(tmp, p)?;
    Ok(out)
}

// ------------------------------------------------------------------ braille raster

/// Braille dots over a `w` × `h` cell area: dot (x, y) with x in 0..2w, y in 0..4h.
#[derive(Default)]
pub struct Dots {
    w: i64,
    h: i64,
    cells: HashMap<(u16, u16), u8>,
}

/// Bit of the braille dot at column `c` (0-1), row `r` (0-3) of a cell.
const BIT: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

impl Dots {
    pub fn new(w: u16, h: u16) -> Self {
        Dots { w: w as i64, h: h as i64, cells: HashMap::new() }
    }

    pub fn dot(&mut self, x: i64, y: i64) {
        if x < 0 || y < 0 || x >= self.w * 2 || y >= self.h * 4 {
            return;
        }
        *self.cells.entry(((x / 2) as u16, (y / 4) as u16)).or_default() |= BIT[(x % 2) as usize][(y % 4) as usize];
    }

    /// Straight line between two dot positions (clipped to the area first, so a far-away end
    /// costs nothing).
    pub fn line(&mut self, (x0, y0): (f64, f64), (x1, y1): (f64, f64)) {
        let Some(((x0, y0), (x1, y1))) = clip((x0, y0), (x1, y1), (self.w * 2) as f64, (self.h * 4) as f64) else { return };
        let (mut x, mut y) = (x0.round() as i64, y0.round() as i64);
        let (x1, y1) = (x1.round() as i64, y1.round() as i64);
        let (dx, dy) = ((x1 - x).abs(), -(y1 - y).abs());
        let (sx, sy) = (if x < x1 { 1 } else { -1 }, if y < y1 { 1 } else { -1 });
        let mut err = dx + dy;
        loop {
            self.dot(x, y);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    pub fn circle(&mut self, (cx, cy): (f64, f64), r: f64) {
        let n = (r * 8.0).max(16.0) as usize;
        let mut prev = None;
        for i in 0..=n {
            let a = i as f64 / n as f64 * std::f64::consts::TAU;
            let p = (cx + r * a.cos(), cy + r * a.sin());
            if let Some(q) = prev {
                self.line(q, p);
            }
            prev = Some(p);
        }
    }

    /// Cells with at least one dot, and the braille character for each.
    pub fn cells(&self) -> impl Iterator<Item = ((u16, u16), char)> + '_ {
        self.cells.iter().map(|(k, b)| (*k, char::from_u32(0x2800 + *b as u32).unwrap_or(' ')))
    }
}

/// Liang–Barsky: the part of a segment inside [0, w) × [0, h), if any.
fn clip(a: (f64, f64), b: (f64, f64), w: f64, h: f64) -> Option<((f64, f64), (f64, f64))> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for (p, q) in [(-dx, a.0), (dx, w - 1.0 - a.0), (-dy, a.1), (dy, h - 1.0 - a.1)] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
        }
    }
    (t0 <= t1).then_some(((a.0 + t0 * dx, a.1 + t0 * dy), (a.0 + t1 * dx, a.1 + t1 * dy)))
}

/// Size of a circle or triangle placed without a size point, in dots (a dot is about as wide as
/// it is tall).
pub const SHAPE_R: f64 = 6.0;

/// Draw a trend line, arrow, circle or triangle whose points are already in dot coordinates.
/// (Horizontal and vertical lines are drawn with box characters by the chart itself.)
pub fn raster(d: &mut Dots, tool: Tool, a: (f64, f64), b: (f64, f64)) {
    match tool {
        Tool::Line => d.line(a, b),
        Tool::Arrow => {
            d.line(a, b);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = (dx * dx + dy * dy).sqrt();
            if len >= 1.0 {
                // two barbs, 30° either side of the shaft, pointing back from the tip
                let (ux, uy) = (dx / len, dy / len);
                let head = 5.0f64.min(len);
                for s in [-1.0f64, 1.0] {
                    let (c, n) = (30f64.to_radians().cos(), s * 30f64.to_radians().sin());
                    let (rx, ry) = (ux * c - uy * n, ux * n + uy * c);
                    d.line(b, (b.0 - rx * head, b.1 - ry * head));
                }
            }
        }
        Tool::Circle => {
            // through the second point; none (or on the centre): the standard size
            let r = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
            d.circle(a, if r >= 1.0 { r } else { SHAPE_R });
        }
        Tool::Triangle => {
            // centred on the first point with a corner on the second (which also turns it); none:
            // the standard size, pointing up
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = (dx * dx + dy * dy).sqrt();
            let (r, turn) = if len >= 1.0 { (len, dy.atan2(dx).to_degrees()) } else { (SHAPE_R * 1.2, -90.0) };
            let pts: Vec<(f64, f64)> = [0f64, 120.0, 240.0].iter().map(|deg| (a.0 + r * (deg + turn).to_radians().cos(), a.1 + r * (deg + turn).to_radians().sin())).collect();
            for i in 0..3 {
                d.line(pts[i], pts[(i + 1) % 3]);
            }
        }
        Tool::HLine | Tool::VLine => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(d: &Dots) -> u32 {
        d.cells.values().map(|b| b.count_ones()).sum()
    }

    #[test]
    fn line_dots_and_clipping() {
        let mut d = Dots::new(10, 5); // 20 × 20 dots
        d.line((0.0, 0.0), (19.0, 0.0));
        assert_eq!(count(&d), 20);
        assert_eq!(d.cells.get(&(0, 0)), Some(&(0x01 | 0x08)));
        // mostly off the area: only the visible part is drawn, and quickly
        let mut d = Dots::new(10, 5);
        d.line((-1e9, 10.0), (1e9, 10.0));
        assert_eq!(count(&d), 20);
        let mut d = Dots::new(10, 5);
        d.line((-50.0, -50.0), (-10.0, -10.0));
        assert_eq!(count(&d), 0);
    }

    #[test]
    fn braille_bits() {
        let mut d = Dots::new(1, 1);
        for y in 0..4 {
            d.dot(0, y);
            d.dot(1, y);
        }
        assert_eq!(d.cells().next().map(|c| c.1), Some('⣿'));
    }

    #[test]
    fn shapes_stay_round() {
        let mut d = Dots::new(20, 10);
        raster(&mut d, Tool::Circle, (20.0, 20.0), (20.0, 20.0)); // no size point
        let xs: Vec<u16> = d.cells.keys().map(|k| k.0).collect();
        let ys: Vec<u16> = d.cells.keys().map(|k| k.1).collect();
        // radius 6 dots: about 6-7 cells wide, 3-4 rows tall
        assert!((6..=8).contains(&(xs.iter().max().unwrap() - xs.iter().min().unwrap() + 1)));
        assert!((3..=5).contains(&(ys.iter().max().unwrap() - ys.iter().min().unwrap() + 1)));
        let mut d = Dots::new(20, 10);
        raster(&mut d, Tool::Arrow, (2.0, 20.0), (30.0, 20.0));
        assert!(count(&d) > 29); // shaft plus barbs
        // a size point makes it bigger: radius 12 dots, about 13 cells wide
        let mut d = Dots::new(40, 20);
        raster(&mut d, Tool::Circle, (40.0, 40.0), (52.0, 40.0));
        let xs: Vec<u16> = d.cells.keys().map(|k| k.0).collect();
        assert!((12..=14).contains(&(xs.iter().max().unwrap() - xs.iter().min().unwrap() + 1)));
        // a triangle has a corner on its size point
        let mut d = Dots::new(40, 20);
        raster(&mut d, Tool::Triangle, (40.0, 40.0), (40.0, 28.0));
        assert!(d.cells.contains_key(&(20, 7)));
    }

    #[test]
    fn alert_levels() {
        let h = Drawing::new(Tool::HLine, (100, 50.0), None);
        assert_eq!(h.level_at(0), Some(50.0));
        // a trend line from (100, 10) to (200, 20) continues to the right, not to the left
        let l = Drawing::new(Tool::Line, (200, 20.0), Some((100, 10.0)));
        assert_eq!(l.level_at(150), Some(15.0));
        assert_eq!(l.level_at(300), Some(30.0));
        assert_eq!(l.level_at(50), None);
        assert!(Drawing::new(Tool::Line, (100, 1.0), Some((100, 2.0))).level_at(100).is_none());
        assert!(!Drawing::new(Tool::Circle, (1, 1.0), None).alertable());
        // an alert survives a save and reload; none is not written
        let mut a = h.clone();
        a.alert = Some("1@X".into());
        assert_eq!(serde_json::from_str::<Drawing>(&serde_json::to_string(&a).unwrap()).unwrap(), a);
        assert!(!serde_json::to_string(&h).unwrap().contains("alert"));
    }

    #[test]
    fn stored_format() {
        let d = Drawing::new(Tool::HLine, (1_700_000_000, 3610.5), None);
        let s = serde_json::to_string(&d).unwrap();
        assert_eq!(s, r#"{"tool":"hline","a":[1700000000,3610.5]}"#);
        assert_eq!(serde_json::from_str::<Drawing>(&s).unwrap(), d);
    }
}
