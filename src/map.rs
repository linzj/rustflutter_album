//! The travel map: where the photographs were taken, the journey between those
//! places, and a playhead that walks the journey in time.
//!
//! This is the model half. It owns no widgets -- the drawing lives in
//! `map_view.rs` -- for the same reason [`Album`](crate::album::Album) owns no
//! widgets: the frame loop pumps this object once per frame, and a build reads
//! what the pump settled.
//!
//! Three kinds of background work report through channels, the same
//! arrangement as the scanner and the thumbnail pipeline:
//!
//! - the **EXIF walk**, which reads GPS and time out of every photograph the
//!   album found, filters the fixes that jumped an ocean and back (a phone
//!   that briefly locks onto the wrong satellite geometry is a ordinary
//!   thing), and clusters what is left into the places the trip actually
//!   stopped;
//! - the **route planner**, which asks the public OSRM endpoint for the road
//!   between each pair of stops, so the line on the map follows roads rather
//!   than leaping across terrain;
//! - the **tile fetchers**, which download map tiles on demand and hand the
//!   bytes back to be decoded on the UI thread, where engine images are made.
//!
//! Coordinates: photographs are WGS-84; the tiles (AutoNavi) are GCJ-02. Every
//! stored point is converted to GCJ-02 and then to web-mercator world pixels
//! at zoom 0, once, so painting is arithmetic on f64s and nothing else.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use rustflutter::painting::Image;

// ---------------------------------------------------------------------------
// The debug log. Enabled by the ALBUM_MAP_DEBUG environment variable or by an
// empty `map_debug.on` file beside the executable -- the second form exists so
// a double-clicked build can be diagnosed without a terminal. Lines go to
// stderr and to `map_debug.log` beside the executable.
// ---------------------------------------------------------------------------

static DEBUG_LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
    std::sync::OnceLock::new();

fn debug_log() -> Option<&'static std::sync::Mutex<std::fs::File>> {
    DEBUG_LOG
        .get_or_init(|| {
            let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
            let on =
                std::env::var_os("ALBUM_MAP_DEBUG").is_some() || dir.join("map_debug.on").exists();
            if !on {
                return None;
            }
            std::fs::File::create(dir.join("map_debug.log"))
                .ok()
                .map(std::sync::Mutex::new)
        })
        .as_ref()
}

/// One line to the debug log, when it is on.
pub fn debug_line(args: std::fmt::Arguments) {
    use std::io::Write;
    if let Some(file) = debug_log() {
        if let Ok(mut guard) = file.lock() {
            let _ = writeln!(guard, "{args}");
            let _ = guard.flush();
        }
        eprintln!("{args}");
    }
}

/// One line to the debug log, when it is on.
macro_rules! map_dbg {
    ($($arg:tt)*) => { crate::map::debug_line(format_args!($($arg)*)) };
}
pub(crate) use map_dbg;

// ---------------------------------------------------------------------------
// A local date-time, second resolution. The album only ever orders, diffs and
// displays these; treating the wall-clock reading as UTC answers all three.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Dt {
    pub y: i64,
    pub mo: u32,
    pub d: u32,
    pub h: u32,
    pub mi: u32,
    pub s: u32,
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

impl Dt {
    pub fn parse(s: &str) -> Option<Dt> {
        // "2023:07:19 11:27:05" (EXIF) or "2023-07-19 11:27:05".
        let s = s.trim();
        let (date, time) = s.split_once(' ').unwrap_or((s, "00:00:00"));
        let dp: Vec<&str> = date.split(|c| c == ':' || c == '-').collect();
        let tp: Vec<&str> = time.split(':').collect();
        if dp.len() != 3 || tp.len() < 2 {
            return None;
        }
        Some(Dt {
            y: dp[0].parse().ok()?,
            mo: dp[1].parse().ok()?,
            d: dp[2].parse().ok()?,
            h: tp[0].parse().ok()?,
            mi: tp[1].parse().ok()?,
            s: tp.get(2).and_then(|x| x.parse().ok()).unwrap_or(0),
        })
    }

    pub fn from_epoch_ms(ms: i64) -> Dt {
        let secs = ms.div_euclid(1000);
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let z = days + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let mo = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        Dt {
            y: if mo <= 2 { y + 1 } else { y },
            mo,
            d,
            h: (rem / 3600) as u32,
            mi: ((rem % 3600) / 60) as u32,
            s: (rem % 60) as u32,
        }
    }

    pub fn ts_ms(&self) -> i64 {
        (days_from_civil(self.y, self.mo, self.d) * 86400
            + self.h as i64 * 3600
            + self.mi as i64 * 60
            + self.s as i64)
            * 1000
    }

    pub fn display(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            self.y, self.mo, self.d, self.h, self.mi
        )
    }

    /// "10-25 08:20" -- the compact form the photo strip's header uses.
    pub fn md_hm(&self) -> String {
        format!("{:02}-{:02} {:02}:{:02}", self.mo, self.d, self.h, self.mi)
    }
}

// ---------------------------------------------------------------------------
// Geography: distance, the WGS-84 to GCJ-02 shift, outlier filtering,
// stop clustering, and the web-mercator projection.
// ---------------------------------------------------------------------------

const WGS_A: f64 = 6378245.0;
const WGS_EE: f64 = 0.00669342162296594323;

/// Great-circle distance in metres.
pub fn hav(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let r = 6371000.0_f64;
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lng2 - lng1).to_radians();
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * r * h.sqrt().asin()
}

fn tlat(x: f64, y: f64) -> f64 {
    let mut r = -100.0 + 2.0 * x + 3.0 * y + 0.2 * y * y + 0.1 * x * y + 0.2 * x.abs().sqrt();
    r += (20.0 * (6.0 * x * std::f64::consts::PI).sin()
        + 20.0 * (2.0 * x * std::f64::consts::PI).sin())
        * 2.0
        / 3.0;
    r += (20.0 * (y * std::f64::consts::PI).sin() + 40.0 * (y / 3.0 * std::f64::consts::PI).sin())
        * 2.0
        / 3.0;
    r += (160.0 * (y / 12.0 * std::f64::consts::PI).sin()
        + 320.0 * (y * std::f64::consts::PI / 30.0).sin())
        * 2.0
        / 3.0;
    r
}

fn tlng(x: f64, y: f64) -> f64 {
    let mut r = 300.0 + x + 2.0 * y + 0.1 * x * x + 0.1 * x * y + 0.1 * x.abs().sqrt();
    r += (20.0 * (6.0 * x * std::f64::consts::PI).sin()
        + 20.0 * (2.0 * x * std::f64::consts::PI).sin())
        * 2.0
        / 3.0;
    r += (20.0 * (x * std::f64::consts::PI).sin() + 40.0 * (x / 3.0 * std::f64::consts::PI).sin())
        * 2.0
        / 3.0;
    r += (150.0 * (x / 12.0 * std::f64::consts::PI).sin()
        + 300.0 * (x / 30.0 * std::f64::consts::PI).sin())
        * 2.0
        / 3.0;
    r
}

/// WGS-84 -> GCJ-02. Coordinates outside China are returned unchanged, which
/// is what the tile provider does with them too.
pub fn wgs2gcj(lng: f64, lat: f64) -> (f64, f64) {
    if !(72.0..=138.0).contains(&lng) || !(0.8..=54.0).contains(&lat) {
        return (lng, lat);
    }
    let mut dlat = tlat(lng - 105.0, lat - 35.0);
    let mut dlng = tlng(lng - 105.0, lat - 35.0);
    let radlat = lat / 180.0 * std::f64::consts::PI;
    let magic = 1.0 - WGS_EE * radlat.sin().powi(2);
    let sq = magic.sqrt();
    dlat = (dlat * 180.0) / ((WGS_A * (1.0 - WGS_EE)) / (magic * sq) * std::f64::consts::PI);
    dlng = (dlng * 180.0) / (WGS_A / sq * radlat.cos() * std::f64::consts::PI);
    (lng + dlng, lat + dlat)
}

/// The most latitude the web-mercator projection reaches.
const MAX_LATITUDE: f64 = 85.05112878;

/// Web-mercator world pixels at zoom 0 (the whole world is 256 px square).
pub fn project(lng: f64, lat: f64) -> (f64, f64) {
    let lat = lat.clamp(-MAX_LATITUDE, MAX_LATITUDE);
    let x = (lng + 180.0) / 360.0 * 256.0;
    let sin = lat.to_radians().sin();
    let y = (0.5 - ((1.0 + sin) / (1.0 - sin)).ln() / (4.0 * std::f64::consts::PI)) * 256.0;
    (x, y)
}

/// The inverse of [`project`]; the tests pin the round-trip.
#[allow(dead_code)]
pub fn unproject(x: f64, y: f64) -> (f64, f64) {
    let lng = x / 256.0 * 360.0 - 180.0;
    let n = std::f64::consts::PI - 2.0 * std::f64::consts::PI * y / 256.0;
    let lat = 180.0 / std::f64::consts::PI * (0.5 * (n.exp() - (-n).exp())).atan();
    (lng, lat)
}

/// One photograph's fix: when, where (WGS-84), which file.
#[derive(Clone)]
struct GpsRow {
    t: Dt,
    lat: f64,
    lng: f64,
    file: PathBuf,
}

/// Drops fixes that disagree with their neighbours in time. A point more than
/// `jump_km` from both the trusted fix before it and the trusted fix after it,
/// while those two agree with each other, is a receiver glitch -- the camera
/// did not cross an ocean and come back. Repeat until stable, because one
/// glitch can hide another; then check the two ends against the median, where
/// there is no sandwich to make.
///
/// The dropped fixes come back with the kept ones rather than being thrown
/// away: the photograph is real even when its coordinates are not, and it
/// belongs on the map at the time it was taken. See `scan_photos`.
fn filter_outliers(rows: &[GpsRow], jump_km: f64) -> (Vec<GpsRow>, Vec<GpsRow>) {
    let j = jump_km * 1000.0;
    let mut trusted = vec![true; rows.len()];
    let mut changed = true;
    while changed {
        changed = false;
        let idxs: Vec<usize> = (0..rows.len()).filter(|&i| trusted[i]).collect();
        for k in 1..idxs.len().saturating_sub(1) {
            let (a, i, b) = (idxs[k - 1], idxs[k], idxs[k + 1]);
            let d1 = hav(rows[a].lat, rows[a].lng, rows[i].lat, rows[i].lng);
            let d2 = hav(rows[i].lat, rows[i].lng, rows[b].lat, rows[b].lng);
            let d3 = hav(rows[a].lat, rows[a].lng, rows[b].lat, rows[b].lng);
            if d1 > j && d2 > j && d3 < j {
                trusted[i] = false;
                changed = true;
            }
        }
    }
    let idxs: Vec<usize> = (0..rows.len()).filter(|&i| trusted[i]).collect();
    if idxs.len() >= 3 {
        let mut lats: Vec<f64> = idxs.iter().map(|&i| rows[i].lat).collect();
        let mut lngs: Vec<f64> = idxs.iter().map(|&i| rows[i].lng).collect();
        lats.sort_by(|x, y| x.partial_cmp(y).unwrap());
        lngs.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let (mlat, mlng) = (lats[lats.len() / 2], lngs[lngs.len() / 2]);
        for &(edge, nxt) in &[
            (idxs[0], idxs[1]),
            (idxs[idxs.len() - 1], idxs[idxs.len() - 2]),
        ] {
            let dn = hav(rows[edge].lat, rows[edge].lng, rows[nxt].lat, rows[nxt].lng);
            let dm = hav(rows[edge].lat, rows[edge].lng, mlat, mlng);
            if dn > j && dm > j {
                trusted[edge] = false;
            }
        }
    }
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for (row, ok) in rows.iter().zip(&trusted) {
        if *ok {
            kept.push(row.clone());
        } else {
            dropped.push(row.clone());
        }
    }
    (kept, dropped)
}

/// A place the trip stopped, in the coordinates the painter wants: GCJ-02
/// projected to world pixels, times in epoch milliseconds.
pub struct MapStop {
    pub x: f64,
    pub y: f64,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Every photograph taken here, GPS'd ones and the ones placed by time.
    pub photos: Vec<PathBuf>,
}

/// One point of the journey: world pixels and the moment the traveller was
/// there. Built from the road geometry where a route was found, from a
/// straight line where it was not.
#[derive(Clone)]
pub struct TrackPoint {
    pub x: f64,
    pub y: f64,
    pub t: i64,
}

// ---------------------------------------------------------------------------
// EXIF reading (runs on the scan thread).
// ---------------------------------------------------------------------------

fn dms_to_deg(v: &exif::Value, reference: &str) -> Option<f64> {
    if let exif::Value::Rational(rs) = v {
        if rs.len() >= 3 {
            let d = rs[0].to_f64() + rs[1].to_f64() / 60.0 + rs[2].to_f64() / 3600.0;
            return Some(if reference == "S" || reference == "W" {
                -d
            } else {
                d
            });
        }
    }
    None
}

fn read_exif(path: &Path) -> Option<(Option<Dt>, Option<(f64, f64)>)> {
    let file = std::fs::File::open(path).ok()?;
    let exif = exif::Reader::new()
        .read_from_container(&mut std::io::BufReader::new(file))
        .ok()?;
    let mut dt: Option<Dt> = None;
    let mut lat_ref = String::new();
    let mut lng_ref = String::new();
    let mut lat_v: Option<exif::Value> = None;
    let mut lng_v: Option<exif::Value> = None;
    for f in exif.fields() {
        match f.tag {
            exif::Tag::DateTimeOriginal | exif::Tag::DateTime => {
                if dt.is_none() {
                    dt = Dt::parse(&f.display_value().to_string());
                }
            }
            exif::Tag::GPSLatitudeRef => lat_ref = f.display_value().to_string(),
            exif::Tag::GPSLongitudeRef => lng_ref = f.display_value().to_string(),
            exif::Tag::GPSLatitude => lat_v = Some(f.value.clone()),
            exif::Tag::GPSLongitude => lng_v = Some(f.value.clone()),
            _ => {}
        }
    }
    let gps = match (lat_v, lng_v) {
        (Some(lv), Some(gv)) => match (dms_to_deg(&lv, &lat_ref), dms_to_deg(&gv, &lng_ref)) {
            (Some(a), Some(o)) => Some((a, o)),
            _ => None,
        },
        _ => None,
    };
    Some((dt, gps))
}

/// A time from the file's name, for photographs whose EXIF is unreadable
/// (HEIC containers the reader does not follow) or absent. `20251024_…` and
/// WeChat's `mmexport<millis>` are the two shapes worth knowing.
fn dt_from_filename(name: &str) -> Option<Dt> {
    if let Some(pos) = name.find("mmexport") {
        let s = &name[pos + 8..];
        if s.len() >= 13 && s[..13].bytes().all(|c| c.is_ascii_digit()) {
            if let Ok(ms) = s[..13].parse::<i64>() {
                return Some(Dt::from_epoch_ms(ms));
            }
        }
    }
    let b = name.as_bytes();
    if b.len() >= 9
        && b[..8].iter().all(|c| c.is_ascii_digit())
        && !b[8].is_ascii_digit()
        && &name[..2] == "20"
    {
        let (y, mo, d) = (
            name[0..4].parse().ok()?,
            name[4..6].parse().ok()?,
            name[6..8].parse().ok()?,
        );
        return Some(Dt {
            y,
            mo,
            d,
            h: 12,
            mi: 0,
            s: 0,
        });
    }
    None
}

/// What the scan thread sends back: the stops, the bare facts for the status
/// line, and the stop centres in WGS-84 for the route planner.
struct ScanOutcome {
    stops: Vec<MapStop>,
    stops_wgs: Vec<(f64, f64)>, // (lat, lng) per stop
    n_gps: usize,
    n_drift: usize,
    n_orphan: usize,
    n_photos: usize,
    /// How many of `n_photos` reached a stop. Every photograph with a time
    /// does; the ones with neither a time nor a date in their name cannot be
    /// placed on a journey and are counted here so the map can say so.
    n_placed: usize,
    /// How many calendar days the placed photographs span.
    n_days: usize,
}

/// Two photographs within this distance and time of each other are the same
/// stop: 250 metres and two hours, the values the standalone tool settled on.
const STOP_DIST_M: f64 = 250.0;
const STOP_GAP_SECS: i64 = 2 * 3600;
/// A fix further than this from both trusted neighbours is a glitch.
const JUMP_KM: f64 = 300.0;

fn scan_photos(photos: &[PathBuf]) -> ScanOutcome {
    let mut rows: Vec<GpsRow> = Vec::new();
    let mut orphans: Vec<(Dt, PathBuf)> = Vec::new();

    for path in photos {
        match read_exif(path) {
            Some((Some(t), Some((lat, lng)))) => rows.push(GpsRow {
                t,
                lat,
                lng,
                file: path.clone(),
            }),
            Some((Some(t), None)) => orphans.push((t, path.clone())),
            _ => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if let Some(t) = dt_from_filename(&name) {
                    orphans.push((t, path.clone()));
                }
            }
        }
    }
    rows.sort_by_key(|r| r.t);

    let (rows, drifted) = filter_outliers(&rows, JUMP_KM);
    let n_gps = rows.len();
    let n_drift = drifted.len();
    // A drifted fix loses its coordinates, not its place in the trip: the
    // photograph joins the ones that never had a fix and is placed by the
    // time it was taken. Dropping it outright would take a picture off the
    // map for the sake of a receiver's bad minute.
    orphans.extend(drifted.into_iter().map(|r| (r.t, r.file)));
    orphans.sort_by_key(|o| o.0);
    let n_orphan = orphans.len();
    let n_days = count_days(rows.iter().map(|r| r.t));

    let (stops, stops_wgs) = cluster_stops(&rows, orphans);
    let n_placed: usize = stops.iter().map(|s| s.photos.len()).sum();

    ScanOutcome {
        stops,
        stops_wgs,
        n_gps,
        n_drift,
        n_orphan,
        n_photos: photos.len(),
        n_placed,
        n_days,
    }
}

/// Groups the fixes into the places the trip stopped, and hands every
/// photograph without a fix to the stop it was taken during.
///
/// Two photographs are the same stop when they are within [`STOP_DIST_M`] of
/// the stop's running centroid *and* within [`STOP_GAP_SECS`] of the last one
/// taken there -- near in place and near in time, both, which is why a hotel
/// visited on the way out and again on the way back is two stops rather than
/// one long one.
fn cluster_stops(rows: &[GpsRow], orphans: Vec<(Dt, PathBuf)>) -> (Vec<MapStop>, Vec<(f64, f64)>) {
    struct RawStop {
        lat: f64,
        lng: f64,
        start: Dt,
        end: Dt,
        n: usize,
        photos: Vec<(Dt, PathBuf)>,
    }
    let mut raw: Vec<RawStop> = Vec::new();
    for r in rows {
        if let Some(s) = raw.last_mut() {
            let close = hav(r.lat, r.lng, s.lat, s.lng) < STOP_DIST_M;
            let soon = r.t.ts_ms() - s.end.ts_ms() < STOP_GAP_SECS * 1000;
            if close && soon {
                s.lat = (s.lat * s.n as f64 + r.lat) / (s.n + 1) as f64;
                s.lng = (s.lng * s.n as f64 + r.lng) / (s.n + 1) as f64;
                s.n += 1;
                s.end = r.t;
                s.photos.push((r.t, r.file.clone()));
                continue;
            }
        }
        raw.push(RawStop {
            lat: r.lat,
            lng: r.lng,
            start: r.t,
            end: r.t,
            n: 1,
            photos: vec![(r.t, r.file.clone())],
        });
    }

    // Photographs with a time but no fix join the stop they were taken in, or
    // the nearest one in time. They are why the map shows every photograph
    // rather than only the ones the phone happened to geotag.
    for (t, f) in orphans {
        if raw.is_empty() {
            break;
        }
        let idx = (0..raw.len())
            .find(|&i| raw[i].start <= t && t <= raw[i].end)
            .unwrap_or_else(|| {
                (0..raw.len())
                    .min_by_key(|&i| {
                        (t.ts_ms() - raw[i].start.ts_ms())
                            .abs()
                            .min((t.ts_ms() - raw[i].end.ts_ms()).abs())
                    })
                    .unwrap()
            });
        raw[idx].photos.push((t, f));
    }

    let mut stops = Vec::with_capacity(raw.len());
    let mut stops_wgs = Vec::with_capacity(raw.len());
    for mut s in raw {
        s.photos.sort_by_key(|p| p.0);
        let (glng, glat) = wgs2gcj(s.lng, s.lat);
        let (x, y) = project(glng, glat);
        stops.push(MapStop {
            x,
            y,
            start_ms: s.start.ts_ms(),
            end_ms: s.end.ts_ms(),
            photos: s.photos.into_iter().map(|(_, f)| f).collect(),
        });
        stops_wgs.push((s.lat, s.lng));
    }
    (stops, stops_wgs)
}

/// How many calendar days the trip covers: the days the photographs were
/// taken on, counted once each.
fn count_days(times: impl Iterator<Item = Dt>) -> usize {
    let mut days: Vec<(i64, u32, u32)> = times.map(|t| (t.y, t.mo, t.d)).collect();
    days.sort_unstable();
    days.dedup();
    days.len()
}

// ---------------------------------------------------------------------------
// Route planning (runs on its own thread; results come back on a channel).
// ---------------------------------------------------------------------------

/// What the route workers report as they work. Legs are planned in parallel
/// and can land out of order; the model buffers them and appends in order, so
/// the line on the map still grows from the start of the trip forward.
enum RouteMsg {
    /// A leg's worth of track points, in time order within the leg, and how
    /// long the leg is on the ground -- the road when the server answered,
    /// the straight line when it did not.
    Leg {
        index: usize,
        points: Vec<TrackPoint>,
        metres: f64,
    },
    /// `done` of `total` legs planned.
    Progress { done: usize, total: usize },
    /// Every leg has reported; the track is complete.
    Done,
}

/// Asks OSRM for the driving route a(lat,lng) -> b(lat,lng); None when the
/// service cannot answer, which the caller turns into a straight line. Two
/// attempts at twelve seconds: a public endpoint that has not answered by
/// then is rate-limiting, and waiting longer holds the whole trip hostage.
fn osrm_route(a: (f64, f64), b: (f64, f64)) -> Option<Vec<(f64, f64)>> {
    let url = format!(
        "https://router.project-osrm.org/route/v1/driving/{},{};{},{}?overview=full&geometries=geojson",
        a.1, a.0, b.1, b.0
    );
    for attempt in 0..2 {
        let result = ureq::get(&url)
            .set("User-Agent", "rustflutter_album/0.1")
            .timeout(Duration::from_secs(12))
            .call();
        match result {
            Ok(resp) => {
                let json = resp.into_json::<serde_json::Value>().ok()?;
                if json.get("code").and_then(|c| c.as_str()) != Some("Ok") {
                    return None;
                }
                let coords = json.pointer("/routes/0/geometry/coordinates")?.as_array()?;
                let line: Vec<(f64, f64)> = coords
                    .iter()
                    .filter_map(|c| Some((c.get(1)?.as_f64()?, c.get(0)?.as_f64()?)))
                    .collect();
                return if line.is_empty() { None } else { Some(line) };
            }
            Err(_) if attempt + 1 < 2 => std::thread::sleep(Duration::from_secs(2)),
            Err(_) => return None,
        }
    }
    None
}

/// Legs are independent questions to the same server, so they are asked in
/// parallel: four workers, the same count as the tile fetchers.
const ROUTE_WORKERS: usize = 4;

/// The shortest leg worth asking the server about. Below it the two stops are
/// the same street corner, and a straight line is the honest answer -- the
/// value the standalone tool settled on.
const ROUTE_MIN_M: f64 = 800.0;

/// When a road answer is a detour rather than a route. OSRM will return a
/// hundred kilometres between two points a mile apart when the road that
/// actually joins them is not in OpenStreetMap -- villages on opposite banks
/// of a river are the usual case. Neither the line on the map nor the trip's
/// total should believe such an answer, so it is thrown back for the straight
/// line between the two stops.
///
/// An answer is only questioned when it is out of proportion to the ground it
/// covers: under [`ROUTE_SUSPECT_RATIO`] times the crow-flies distance it is
/// a road, and that is the end of it. Roads wander; that is what roads do.
///
/// Past that, the evidence is the clock. Every leg is bounded by the
/// photograph that ended one stop and the one that began the next, so a road
/// answer implies a speed, and 113 km between two photographs two minutes
/// apart was not driven. The clock is what a ratio test cannot replace -- a
/// hairpin climb honestly runs ten times its crow-flies distance -- so the
/// ratio only backs it up, for the legs whose two ends carry no usable gap.
const ROUTE_SUSPECT_RATIO: f64 = 4.0;
const ROUTE_MAX_SPEED_MPS: f64 = 150_000.0 / 3600.0;
const ROUTE_MAX_RATIO: f64 = 20.0;
const ROUTE_MAX_EXCESS_M: f64 = 10_000.0;

fn road_is_plausible(direct_m: f64, road_m: f64, seconds: f64) -> bool {
    if road_m <= direct_m * ROUTE_SUSPECT_RATIO {
        return true;
    }
    if seconds > 0.0 && road_m / seconds > ROUTE_MAX_SPEED_MPS {
        return false;
    }
    road_m <= direct_m * ROUTE_MAX_RATIO || road_m - direct_m <= ROUTE_MAX_EXCESS_M
}

/// How long a line of (lat, lng) is on the ground, in metres. This is what
/// the trip's total distance is made of: the road geometry summed leg by leg
/// where a road was found, the straight line between the two stops where it
/// was not. Summing the geometry rather than trusting the server's own
/// `distance` field keeps the number consistent with the cached legs, which
/// keep geometry and nothing else.
fn polyline_metres(line: &[(f64, f64)]) -> f64 {
    line.windows(2)
        .map(|w| hav(w[0].0, w[0].1, w[1].0, w[1].1))
        .sum()
}

/// One leg of the journey as timed track points. Times along the leg are
/// spread linearly between leaving one stop and arriving at the next; at the
/// far stop the track holds still. Leg 0 also carries the trip's first point.
///
/// `line` is the road geometry when OSRM has answered, or the two stop
/// centres when it has not -- the straight stand-in the map shows while the
/// real road is still being fetched.
fn leg_points(
    i: usize,
    times: &[(i64, i64)],
    stops_wgs: &[(f64, f64)],
    line: &[(f64, f64)],
) -> Vec<TrackPoint> {
    let mut leg: Vec<TrackPoint> = Vec::new();
    let mut last: Option<(f64, f64)> = None;
    let mut push = |lat: f64, lng: f64, t: i64| {
        let (glng, glat) = wgs2gcj(lng, lat);
        let (x, y) = project(glng, glat);
        let keep = last
            .map(|(lx, ly)| (lx - x).abs() > 1e-6 || (ly - y).abs() > 1e-6)
            .unwrap_or(true);
        if keep {
            leg.push(TrackPoint { x, y, t });
            last = Some((x, y));
        }
    };

    if i == 0 {
        push(stops_wgs[0].0, stops_wgs[0].1, times[0].0);
    }
    let leave = times[i].1;
    let arrive = times[i + 1].0.max(leave + 1);
    let n = line.len();
    for (k, &(lat, lng)) in line.iter().enumerate() {
        let t = leave + (arrive - leave) * k as i64 / n.max(1) as i64;
        push(lat, lng, t);
    }
    push(stops_wgs[i + 1].0, stops_wgs[i + 1].1, arrive);
    // Held still for the length of the stop.
    push(
        stops_wgs[i + 1].0,
        stops_wgs[i + 1].1,
        times[i + 1].1.max(arrive),
    );
    leg
}

/// The straight stand-in for a leg, shown until the road answer lands (or
/// forever, if none does).
fn straight_leg(i: usize, times: &[(i64, i64)], stops_wgs: &[(f64, f64)]) -> Vec<TrackPoint> {
    leg_points(i, times, stops_wgs, &[stops_wgs[i], stops_wgs[i + 1]])
}

// ---------------------------------------------------------------------------
// The route cache.
//
// Every answered leg is kept on disk, keyed by its endpoints, so opening the
// same album -- or any album that shares a drive -- never asks the server
// twice. Failures are not cached: a leg the server could not answer deserves
// another try next time.
// ---------------------------------------------------------------------------

/// The cache key for a leg: its two endpoints at ~1 m precision.
fn leg_key(a: (f64, f64), b: (f64, f64)) -> String {
    format!("{:.5},{:.5}>{:.5},{:.5}", a.0, a.1, b.0, b.1)
}

/// Beside the executable -- one cache for every album this binary opens.
fn route_cache_path() -> Option<std::path::PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .parent()?
            .join("route_cache.json"),
    )
}

fn load_route_cache(path: &std::path::Path) -> std::collections::HashMap<String, Vec<(f64, f64)>> {
    let mut out = std::collections::HashMap::new();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return out,
    };
    let json: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(json) => json,
        Err(_) => return out,
    };
    if let Some(map) = json.as_object() {
        for (key, value) in map {
            let line: Vec<(f64, f64)> = value
                .as_array()
                .map(|points| {
                    points
                        .iter()
                        .filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?)))
                        .collect()
                })
                .unwrap_or_default();
            if !line.is_empty() {
                out.insert(key.clone(), line);
            }
        }
    }
    out
}

fn save_route_cache(
    path: &std::path::Path,
    cache: &std::collections::HashMap<String, Vec<(f64, f64)>>,
) {
    let json: serde_json::Map<String, serde_json::Value> = cache
        .iter()
        .map(|(key, line)| {
            let points: Vec<serde_json::Value> = line
                .iter()
                .map(|(lat, lng)| serde_json::json!([lat, lng]))
                .collect();
            (key.clone(), serde_json::Value::Array(points))
        })
        .collect();
    // A torn write is worse than no write: a reader would lose every leg,
    // not just the new ones. Write to a sibling and rename over the old file.
    if let Ok(bytes) = serde_json::to_vec(&serde_json::Value::Object(json)) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// One leg resolved to a road line -- from the cache or the server -- and is
/// reported to the model. Returns false when the model has gone away.
fn send_leg(
    i: usize,
    line: &[(f64, f64)],
    times: &[(i64, i64)],
    stops_wgs: &[(f64, f64)],
    resolved: &std::sync::atomic::AtomicUsize,
    total: usize,
    tx: &mpsc::Sender<RouteMsg>,
) -> bool {
    use std::sync::atomic::Ordering;
    let (a, b) = (stops_wgs[i], stops_wgs[i + 1]);
    let direct = hav(a.0, a.1, b.0, b.1);
    let road = polyline_metres(line);
    let seconds = (times[i + 1].0 - times[i].1).max(0) as f64 / 1000.0;
    let straight = [a, b];
    let line = if road_is_plausible(direct, road, seconds) {
        line
    } else {
        map_dbg!(
            "leg {i}: {:.1} km of road for {:.1} km in {:.0} min -- straight line instead",
            road / 1000.0,
            direct / 1000.0,
            seconds / 60.0
        );
        &straight[..]
    };
    let points = leg_points(i, times, stops_wgs, line);
    let metres = polyline_metres(line);
    if tx
        .send(RouteMsg::Leg {
            index: i,
            points,
            metres,
        })
        .is_err()
    {
        return false;
    }
    let d = resolved.fetch_add(1, Ordering::Relaxed) + 1;
    let _ = tx.send(RouteMsg::Progress { done: d, total });
    true
}

/// Plans every leg and returns only when the journey is settled: the map is
/// not drawn from half a route. An orchestrator thread runs the whole thing,
/// so the UI thread never blocks; inside it, a worker pool asks the server,
/// then the orchestrator itself retries the legs that failed -- slowly, one
/// at a time, twice -- before giving the journey up as done. Answered legs
/// go into the disk cache; `Done` is the last message, after the cache is
/// saved.
fn plan_routes(times: &[(i64, i64)], stops_wgs: &[(f64, f64)], tx: &mpsc::Sender<RouteMsg>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let total = times.len() - 1;
    if total == 0 {
        let _ = tx.send(RouteMsg::Done);
        return;
    }
    let times: Arc<[(i64, i64)]> = times.to_vec().into();
    let stops_wgs: Arc<[(f64, f64)]> = stops_wgs.to_vec().into();
    let tx = tx.clone();
    let _ = std::thread::Builder::new()
        .name(String::from("album.map.route"))
        .spawn(move || {
            let cache_path = route_cache_path();
            let cache: std::collections::HashMap<String, Vec<(f64, f64)>> = cache_path
                .as_deref()
                .map(load_route_cache)
                .unwrap_or_default();
            map_dbg!(
                "route cache: {} legs loaded for {} legs planned",
                cache.len(),
                total
            );
            let fetched: Mutex<std::collections::HashMap<String, Vec<(f64, f64)>>> =
                Mutex::new(std::collections::HashMap::new());
            let failed: Mutex<Vec<usize>> = Mutex::new(Vec::new());
            let resolved = AtomicUsize::new(0);

            // First pass: a pool of workers, cache first, server second. A
            // scope lets the workers borrow the piles above; when the scope
            // ends every worker has come home.
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for worker in 0..ROUTE_WORKERS.min(total) {
                    let tx = tx.clone();
                    let next = &next;
                    let resolved = &resolved;
                    let fetched = &fetched;
                    let failed = &failed;
                    let cache = &cache;
                    let times = &times;
                    let stops_wgs = &stops_wgs;
                    std::thread::Builder::new()
                        .name(format!("album.map.route.{worker}"))
                        .spawn_scoped(scope, move || {
                            loop {
                                let i = next.fetch_add(1, Ordering::Relaxed);
                                if i >= total {
                                    return;
                                }
                                let (a, b) = (stops_wgs[i], stops_wgs[i + 1]);
                                let line = if hav(a.0, a.1, b.0, b.1) < ROUTE_MIN_M {
                                    Some(vec![a, b])
                                } else {
                                    let key = leg_key(a, b);
                                    cache.get(&key).cloned().or_else(|| {
                                        let line = osrm_route(a, b);
                                        if let Some(line) = &line {
                                            fetched.lock().unwrap().insert(key, line.clone());
                                        }
                                        line
                                    })
                                };
                                match line {
                                    Some(line) => {
                                        if !send_leg(
                                            i, &line, times, stops_wgs, resolved, total, &tx,
                                        ) {
                                            return;
                                        }
                                    }
                                    None => failed.lock().unwrap().push(i),
                                }
                            }
                        })
                        .expect("route worker");
                }
            });

            // Second pass: the legs the server would not answer get two more
            // tries, slowly and in single file -- a burst is usually what
            // made it say no.
            for _ in 0..2 {
                let todo: Vec<usize> = std::mem::take(&mut *failed.lock().unwrap());
                if todo.is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(4));
                for i in todo {
                    let (a, b) = (stops_wgs[i], stops_wgs[i + 1]);
                    match osrm_route(a, b) {
                        Some(line) => {
                            fetched.lock().unwrap().insert(leg_key(a, b), line.clone());
                            if !send_leg(i, &line, &times, &stops_wgs, &resolved, total, &tx) {
                                return;
                            }
                        }
                        None => failed.lock().unwrap().push(i),
                    }
                }
            }

            // The cache is saved before Done: the moment the map draws, the
            // next opening is already allowed to be instant. The file is
            // re-read and unioned rather than overwritten blind: a second
            // instance -- or this one started while the file was mid-write
            // -- must never shrink what is already saved.
            let mut merged = cache_path
                .as_deref()
                .map(load_route_cache)
                .unwrap_or_default();
            merged.extend(cache);
            merged.extend(fetched.into_inner().unwrap());
            if let Some(path) = &cache_path {
                map_dbg!("route cache: {} legs saved", merged.len());
                save_route_cache(path, &merged);
            }
            let _ = tx.send(RouteMsg::Done);
        });
}

// ---------------------------------------------------------------------------
// Tiles.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TileKey {
    pub z: i32,
    pub x: i32,
    pub y: i32,
}

impl TileKey {
    fn url(&self) -> String {
        // AutoNavi's raster tiles: GCJ-02, Chinese labels, and reachable from
        // here, which openstreetmap.org is not.
        let server = (self.x.wrapping_add(self.y).rem_euclid(4)) + 1;
        format!(
            "https://webrd0{server}.is.autonavi.com/appmaptile?lang=zh_cn&size=1&scale=1&style=7&x={}&y={}&z={}",
            self.x, self.y, self.z
        )
    }
}

// ---------------------------------------------------------------------------
// The tile disk cache.
//
// Bytes are kept as they came off the wire, one file per tile, beside the
// executable. A tile never changes, so there is no expiry and no eviction:
// a heavily browsed trip is a few megabytes. Network answers land here on
// the way in; the next opening of the same view reads from disk, which is
// what makes the map work offline and costs the server nothing.
// ---------------------------------------------------------------------------

fn tile_cache_dir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::current_exe().ok()?.parent()?.join("tile_cache");
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    })
    .as_ref()
}

fn tile_cache_file(dir: &Path, key: TileKey) -> PathBuf {
    dir.join(format!("z{}_x{}_y{}", key.z, key.x, key.y))
}

fn tile_cache_read(key: TileKey) -> Option<Vec<u8>> {
    let path = tile_cache_file(tile_cache_dir()?, key);
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() { None } else { Some(bytes) }
}

fn tile_cache_write(key: TileKey, bytes: &[u8]) {
    let Some(dir) = tile_cache_dir() else { return };
    let path = tile_cache_file(dir, key);
    // A torn write would read back as a corrupt tile: sibling, then rename.
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn fetch_tile(key: TileKey) -> Option<Vec<u8>> {
    if let Some(bytes) = tile_cache_read(key) {
        return Some(bytes);
    }
    let resp = ureq::get(&key.url())
        .set("User-Agent", "rustflutter_album/0.1")
        .timeout(Duration::from_secs(15))
        .call()
        .ok()?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    tile_cache_write(key, &bytes);
    Some(bytes)
}

/// The most tile downloads in the air at once. Beyond this the map is being
/// dragged faster than the network answers, and the stale end of the queue is
/// better dropped than delivered.
const MAX_INFLIGHT: usize = 24;
/// Tiles held decoded. Past this the cache is emptied wholesale -- the tiles
/// on screen are re-asked for on the very next frame, so a clear costs one
/// frame of placeholders rather than an eviction policy.
const MAX_CACHED_TILES: usize = 600;
/// Bytes of decoded tile held, as the other half of the same limit.
///
/// The count alone does not bound the memory, because it says nothing about
/// how big a tile is: six hundred 256-pixel tiles are 157 MB and six hundred
/// 512-pixel ones are four times that, and which arrives is the tile server's
/// decision rather than ours. Each is a GPU texture with a system-memory
/// backing besides, so the true cost is roughly twice what the pixels say.
///
/// 64 MB is about 250 tiles at 256 pixels -- twice what a 4K window shows at
/// once, so the screenful is never what trips the limit.
const MAX_CACHED_TILE_BYTES: usize = 64 * 1024 * 1024;
const TILE_WORKERS: usize = 4;

// ---------------------------------------------------------------------------
// The model.
// ---------------------------------------------------------------------------

/// How far the pipeline has got. The view reads this to decide between the
/// map and a one-line explanation.
#[derive(Clone, PartialEq, Eq)]
pub enum MapPhase {
    /// No folder, or the folder's scan has not finished yet.
    Empty,
    Scanning,
    Routing,
    Ready,
}

/// A replay of the trip runs the whole span in this many real seconds at 1x.
const PLAY_SECONDS_AT_1X: f64 = 90.0;

pub struct MapModel {
    pub phase: MapPhase,
    /// The line the map page shows while work is running, or when there is
    /// nothing to map.
    pub status: String,
    pub stops: Vec<MapStop>,
    pub track: Vec<TrackPoint>,
    pub t0: i64,
    pub t1: i64,
    /// Where the viewport looks: world pixels at zoom 0, and a continuous
    /// zoom. Continuous because a wheel notch of 0.1 looks right and a snap
    /// to integers does not; the tiles are drawn at the rounded zoom, scaled.
    pub center_x: f64,
    pub center_y: f64,
    pub zoom: f32,
    fitted: bool,
    /// The last size the painter drew at, so playback can tell whether the
    /// marker is still on screen.
    view_size: (f32, f32),
    // Playback.
    pub playing: bool,
    pub speed: u32,
    pub playhead: i64,
    /// The last frame's timestamp. `advance` is handed absolute frame times,
    /// not deltas -- the delta is this minus the previous call.
    last_frame: Option<i64>,
    /// A background poll task is in flight. While loading, `begin_frame`
    /// spawns a short sleep task whose wake buys one frame -- the frame whose
    /// `pump` drains whatever arrived. A delayed wake is the only way to ask
    /// for a *later* frame: `request_frame` only chains frame to frame, so a
    /// throttled request is a stopped clock.
    pub poll_armed: bool,
    /// A finger down on the timeline, dragging the playhead.
    pub seeking: bool,
    // The photo strip: which stop it shows (a tap chooses; otherwise it
    // follows the playhead), how far it is scrolled, and whether a finger is
    // dragging it rather than the map.
    pub selected: Option<usize>,
    pub strip_scroll: f32,
    pub strip_dragging: bool,
    // Pipelines.
    scan_rx: Option<mpsc::Receiver<ScanOutcome>>,
    route_rx: Option<mpsc::Receiver<RouteMsg>>,
    /// One entry per leg: the straight stand-in until the road answer lands,
    /// the road geometry after. `track` is always the flattening of these, so
    /// the whole journey is on screen from the first frame and upgrades to
    /// roads leg by leg.
    legs: Vec<Vec<TrackPoint>>,
    /// How many legs have their road answer, for the status line.
    legs_routed: usize,
    /// How long each leg is, in metres: the straight line between its two
    /// stops until the road answer lands, the road afterwards. Summed for the
    /// trip's total.
    leg_metres: Vec<f64>,
    /// What the scan found, for the summary card: photographs seen, placed,
    /// carrying their own fix, placed by time, and the days they span.
    pub n_photos: usize,
    pub n_placed: usize,
    pub n_gps: usize,
    pub n_orphan: usize,
    pub n_days: usize,
    // Tiles.
    tiles: HashMap<TileKey, Rc<Image>>,
    /// What `tiles` holds, in bytes of decoded RGBA.
    tile_bytes: usize,
    inflight: HashSet<TileKey>,
    /// Failed fetches and when. A failure is not a verdict -- the tile server
    /// rate-limits bursts -- so after a cooldown the key may be asked again.
    failed: HashMap<TileKey, std::time::Instant>,
    tile_req: Option<mpsc::Sender<TileKey>>,
    tile_rx: mpsc::Receiver<(TileKey, Option<Vec<u8>>)>,
    tile_results: mpsc::Sender<(TileKey, Option<Vec<u8>>)>,
}

impl MapModel {
    pub fn new() -> MapModel {
        let (tile_results, tile_rx) = mpsc::channel();
        MapModel {
            phase: MapPhase::Empty,
            status: String::new(),
            stops: Vec::new(),
            track: Vec::new(),
            t0: 0,
            t1: 0,
            center_x: 128.0,
            center_y: 128.0,
            zoom: 4.0,
            fitted: false,
            view_size: (0.0, 0.0),
            playing: false,
            speed: 1,
            playhead: 0,
            last_frame: None,
            poll_armed: false,
            seeking: false,
            selected: None,
            strip_scroll: 0.0,
            strip_dragging: false,
            scan_rx: None,
            route_rx: None,
            legs: Vec::new(),
            legs_routed: 0,
            leg_metres: Vec::new(),
            n_photos: 0,
            n_placed: 0,
            n_gps: 0,
            n_orphan: 0,
            n_days: 0,
            tiles: HashMap::new(),
            tile_bytes: 0,
            inflight: HashSet::new(),
            failed: HashMap::new(),
            tile_req: None,
            tile_rx,
            tile_results,
        }
    }

    /// Starts the EXIF walk over the album's photographs. Called when the
    /// folder scan finishes -- the map works from the same list the grid
    /// shows, so subfolders are included exactly once.
    pub fn start(&mut self, photos: Vec<PathBuf>) {
        self.phase = MapPhase::Scanning;
        self.status = String::from("正在读取照片位置…");
        self.stops.clear();
        self.track.clear();
        self.legs.clear();
        self.legs_routed = 0;
        self.leg_metres.clear();
        self.playing = false;
        self.playhead = 0;
        self.selected = None;
        self.strip_scroll = 0.0;
        self.strip_dragging = false;
        self.scan_rx = None;
        self.route_rx = None;

        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(String::from("album.map.scan"))
            .spawn(move || {
                let _ = tx.send(scan_photos(&photos));
            })
            .expect("scan thread");
        self.scan_rx = Some(rx);
    }

    /// Collects whatever the background threads produced since the last
    /// frame. Engine images are made here, on the UI thread; the fetchers
    /// only ever move bytes.
    pub fn pump(&mut self) -> bool {
        let mut changed = false;

        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.scan_rx = None;
                    self.apply_scan(outcome);
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.phase = MapPhase::Ready;
                    self.status = String::from("读取照片位置失败");
                    changed = true;
                }
            }
        }

        if let Some(rx) = &self.route_rx {
            let mut finished = false;
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(RouteMsg::Leg {
                        index,
                        points,
                        metres,
                    }) => {
                        // The road answer replaces the straight stand-in and
                        // the track is re-flattened -- a memcpy-grade rebuild
                        // a few times a second while planning runs. The leg's
                        // length is replaced with it, so the total on the card
                        // grows from crow-flies towards the real drive.
                        if index < self.legs.len() {
                            self.legs[index] = points;
                            self.leg_metres[index] = metres;
                            self.legs_routed += 1;
                            self.track = self.legs.concat();
                        }
                        changed = true;
                    }
                    Ok(RouteMsg::Progress { done, total }) => {
                        self.status =
                            format!("正在沿路网规划行车路线 {done}/{total}，完成后显示全程…");
                        changed = true;
                    }
                    Ok(RouteMsg::Done) => finished = true,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if finished || disconnected {
                self.route_rx = None;
                self.phase = MapPhase::Ready;
                self.status = String::new();
                map_dbg!(
                    "route done: {}/{} legs on roads, {:.1} km total",
                    self.legs_routed,
                    self.legs.len(),
                    self.total_km()
                );
                if debug_log().is_some() {
                    // The legs that make up most of the total, when the
                    // number on the card is being questioned.
                    let mut longest: Vec<(usize, f64)> =
                        self.leg_metres.iter().copied().enumerate().collect();
                    longest.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    for (i, m) in longest.into_iter().take(6) {
                        map_dbg!("  leg {i}: {:.1} km", m / 1000.0);
                    }
                }
                changed = true;
            }
        }

        while let Ok((key, bytes)) = self.tile_rx.try_recv() {
            self.inflight.remove(&key);
            match bytes.and_then(|b| Image::decode(&b)) {
                Some(image) => {
                    let (width, height) = image.size();
                    let bytes = (width.max(0) as usize)
                        .saturating_mul(height.max(0) as usize)
                        .saturating_mul(4);
                    if self.tiles.len() >= MAX_CACHED_TILES
                        || self.tile_bytes.saturating_add(bytes) > MAX_CACHED_TILE_BYTES
                    {
                        self.tiles.clear();
                        self.tile_bytes = 0;
                    }
                    self.tile_bytes += bytes;
                    if let Some(replaced) = self.tiles.insert(key, Rc::new(image)) {
                        let (w, h) = replaced.size();
                        self.tile_bytes -= (w.max(0) as usize)
                            .saturating_mul(h.max(0) as usize)
                            .saturating_mul(4);
                    }
                }
                None => {
                    self.failed.insert(key, std::time::Instant::now());
                }
            }
            changed = true;
        }

        changed
    }

    fn apply_scan(&mut self, outcome: ScanOutcome) {
        let ScanOutcome {
            stops,
            stops_wgs,
            n_gps,
            n_drift,
            n_orphan,
            n_photos,
            n_placed,
            n_days,
        } = outcome;
        self.stops = stops;
        self.n_photos = n_photos;
        self.n_placed = n_placed;
        self.n_gps = n_gps;
        self.n_orphan = n_orphan;
        self.n_days = n_days;
        if self.stops.len() < 2 {
            self.phase = MapPhase::Ready;
            self.status =
                format!("带定位的照片不足（{n_gps} 张有 GPS，共 {n_photos} 张），无法生成行程");
            return;
        }
        self.t0 = self.stops[0].start_ms;
        self.t1 = self.stops.last().map(|s| s.end_ms).unwrap_or(self.t0);
        if self.t1 <= self.t0 {
            self.t1 = self.t0 + 1;
        }
        self.playhead = self.t0;
        self.phase = MapPhase::Routing;
        self.status = format!(
            "正在沿路网规划行车路线（{} 个停留点，{n_gps} 张定位照片，{n_drift} 个漂移点已剔除，{n_orphan} 张按时间归入），完成后显示全程…",
            self.stops.len()
        );

        // The route planner spawns its own worker pool and needs only the
        // times and the WGS coordinates -- not the photo lists.
        let times: Vec<(i64, i64)> = self.stops.iter().map(|s| (s.start_ms, s.end_ms)).collect();
        // Straight stand-ins first: the whole journey is drawable and the
        // replay playable from this moment, and each leg upgrades to the real
        // road as its answer lands.
        self.legs_routed = 0;
        self.legs = (0..times.len() - 1)
            .map(|i| straight_leg(i, &times, &stops_wgs))
            .collect();
        // Crow-flies to begin with, for the same reason the straight legs are
        // drawn: the card has a number from the first frame, and each road
        // answer corrects its own leg.
        self.leg_metres = (0..times.len() - 1)
            .map(|i| {
                hav(
                    stops_wgs[i].0,
                    stops_wgs[i].1,
                    stops_wgs[i + 1].0,
                    stops_wgs[i + 1].1,
                )
            })
            .collect();
        self.track = self.legs.concat();
        map_dbg!(
            "scan applied: stops={} gps={n_gps} drift={n_drift} orphan={n_orphan}",
            self.stops.len()
        );
        if debug_log().is_some() {
            for (i, (s, w)) in self.stops.iter().zip(&stops_wgs).enumerate() {
                map_dbg!(
                    "  stop {i}: {:.5},{:.5} {} ~ {} {} photos, first {}",
                    w.0,
                    w.1,
                    Dt::from_epoch_ms(s.start_ms).md_hm(),
                    Dt::from_epoch_ms(s.end_ms).md_hm(),
                    s.photos.len(),
                    s.photos
                        .first()
                        .map(|p| p
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned())
                        .unwrap_or_default()
                );
            }
        }
        let (tx, rx) = mpsc::channel();
        plan_routes(&times, &stops_wgs, &tx);
        self.route_rx = Some(rx);
    }

    /// The tile for `key`, or None -- and a request on its way when this is
    /// the first time anyone asked.
    pub fn tile(&mut self, key: TileKey) -> Option<Rc<Image>> {
        if let Some(image) = self.tiles.get(&key) {
            return Some(Rc::clone(image));
        }
        let max = (1i32 << key.z) - 1;
        if key.x < 0 || key.y < 0 || key.x > max || key.y > max {
            return None;
        }
        if self.inflight.contains(&key) {
            return None;
        }
        // A recent failure stands down; an old one may be retried.
        if let Some(when) = self.failed.get(&key) {
            if when.elapsed() < Duration::from_secs(5) {
                return None;
            }
            self.failed.remove(&key);
        }
        if self.inflight.len() >= MAX_INFLIGHT {
            return None;
        }
        self.ensure_tile_workers();
        if let Some(tx) = &self.tile_req {
            if tx.send(key).is_ok() {
                self.inflight.insert(key);
            }
        }
        None
    }

    fn ensure_tile_workers(&mut self) {
        if self.tile_req.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<TileKey>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        for worker in 0..TILE_WORKERS {
            let rx = std::sync::Arc::clone(&rx);
            let results = self.tile_results.clone();
            let _ = std::thread::Builder::new()
                .name(format!("album.map.tile.{worker}"))
                .spawn(move || {
                    loop {
                        let key = match rx.lock() {
                            Ok(guard) => guard.recv(),
                            Err(_) => return,
                        };
                        match key {
                            Ok(key) => {
                                let bytes = fetch_tile(key);
                                if results.send((key, bytes)).is_err() {
                                    return;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                });
        }
        self.tile_req = Some(tx);
    }

    // -- View ---------------------------------------------------------------

    /// Zooms by a wheel delta (positive is zoom-out, matching the grid's
    /// scroll direction), keeping the world point under `focal` under it.
    pub fn zoom_by(&mut self, dy: f32, focal: (f32, f32), size: (f32, f32)) {
        let old = self.zoom;
        let new = (old - dy * 0.002).clamp(3.0, 18.5);
        if (new - old).abs() < f32::EPSILON {
            return;
        }
        let (fx, fy) = focal;
        let (w, h) = size;
        // World point under the cursor before the zoom.
        let scale_old = 2f64.powf(old as f64);
        let wx = self.center_x + (fx as f64 - w as f64 / 2.0) / scale_old;
        let wy = self.center_y + (fy as f64 - h as f64 / 2.0) / scale_old;
        let scale_new = 2f64.powf(new as f64);
        self.center_x = wx - (fx as f64 - w as f64 / 2.0) / scale_new;
        self.center_y = wy - (fy as f64 - h as f64 / 2.0) / scale_new;
        self.zoom = new;
    }

    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        let scale = 2f64.powf(self.zoom as f64);
        self.center_x -= dx as f64 / scale;
        self.center_y -= dy as f64 / scale;
    }

    /// Fits every stop into a viewport of `size`, once. Called from the
    /// painter, which is the first place that knows the size.
    pub fn fit_if_needed(&mut self, width: f32, height: f32) {
        if self.fitted || self.stops.is_empty() || width <= 0.0 || height <= 0.0 {
            return;
        }
        self.fitted = true;
        let mut min_x = f64::MAX;
        let mut min_y = f64::MAX;
        let mut max_x = f64::MIN;
        let mut max_y = f64::MIN;
        for s in &self.stops {
            min_x = min_x.min(s.x);
            min_y = min_y.min(s.y);
            max_x = max_x.max(s.x);
            max_y = max_y.max(s.y);
        }
        let span_x = (max_x - min_x).max(1e-9);
        let span_y = (max_y - min_y).max(1e-9);
        let margin = 80.0_f64;
        let zx = ((width as f64 - margin * 2.0).max(1.0) / span_x).log2();
        let zy = ((height as f64 - margin * 2.0).max(1.0) / span_y).log2();
        self.zoom = (zx.min(zy) as f32).clamp(3.0, 15.0);
        self.center_x = (min_x + max_x) / 2.0;
        self.center_y = (min_y + max_y) / 2.0;
    }

    /// The painter says how big the surface is, each frame, so playback can
    /// tell whether the marker has wandered towards the edge.
    pub fn note_view_size(&mut self, width: f32, height: f32) {
        self.view_size = (width, height);
    }

    // -- Playback -----------------------------------------------------------

    /// Advances the playhead. `frame_micros` is the frame clock's absolute
    /// time, as the scroll's `advance` receives it -- the frame delta is the
    /// difference from the last call, clamped so a stalled frame (a hang, a
    /// resume from pause) moves the playhead by a frame, not by the stall.
    /// Returns whether anything moved, which is what keeps frames coming
    /// while a replay runs.
    pub fn advance(&mut self, frame_micros: i64) -> bool {
        let dt = self
            .last_frame
            .replace(frame_micros)
            .map(|last| (frame_micros - last).clamp(0, 100_000))
            .unwrap_or(0);
        if !self.playing || self.track.len() < 2 {
            return false;
        }
        let span = (self.t1 - self.t0) as f64;
        let step = dt as f64 / 1_000.0 // -> ms
            * self.speed as f64
            * span
            / (PLAY_SECONDS_AT_1X * 1000.0);
        self.playhead += step as i64;
        if self.playhead >= self.t1 {
            self.playhead = self.t1;
            self.playing = false;
        }
        // Keep the marker on screen: only when it strays outside the middle
        // of the viewport does the camera drift after it -- a gentle pull,
        // not a lock, so a hand dragging the map still wins, and a trip that
        // stays inside the frame leaves the view where the user put it.
        if let Some((x, y)) = self.position_at(self.playhead) {
            let (w, h) = self.view_size;
            if w > 0.0 && h > 0.0 {
                let scale = 2f64.powf(self.zoom as f64);
                let px = ((x - self.center_x) * scale + w as f64 / 2.0) as f32;
                let py = ((y - self.center_y) * scale + h as f64 / 2.0) as f32;
                let outside = px < w * 0.25 || px > w * 0.75 || py < h * 0.25 || py > h * 0.75;
                if outside {
                    self.center_x += (x - self.center_x) * 0.05;
                    self.center_y += (y - self.center_y) * 0.05;
                }
            }
        }
        true
    }

    /// Where the traveller was at `t`, interpolated along the track. World
    /// pixels at zoom 0.
    pub fn position_at(&self, t: i64) -> Option<(f64, f64)> {
        if self.track.is_empty() {
            return None;
        }
        if t <= self.track[0].t {
            return Some((self.track[0].x, self.track[0].y));
        }
        let last = self.track.last().unwrap();
        if t >= last.t {
            return Some((last.x, last.y));
        }
        let idx = self.track.partition_point(|p| p.t <= t);
        let b = &self.track[idx];
        let a = &self.track[idx - 1];
        let span = (b.t - a.t).max(1) as f64;
        let f = (t - a.t) as f64 / span;
        Some((a.x + (b.x - a.x) * f, a.y + (b.y - a.y) * f))
    }

    pub fn toggle_play(&mut self) {
        if !self.route_ready() {
            return;
        }
        if !self.playing && self.playhead >= self.t1 {
            // At the end, play means again.
            self.playhead = self.t0;
        }
        self.playing = !self.playing;
    }

    pub fn cycle_speed(&mut self) {
        self.speed = match self.speed {
            1 => 2,
            2 => 4,
            4 => 8,
            _ => 1,
        };
    }

    /// Seeks to `fraction` of the trip, 0 at the first stop and 1 at the last.
    pub fn seek(&mut self, fraction: f32) {
        if self.track.is_empty() {
            return;
        }
        let f = fraction.clamp(0.0, 1.0) as f64;
        self.playhead = self.t0 + ((self.t1 - self.t0) as f64 * f) as i64;
    }

    /// The stop within `radius` screen pixels of the point, if any. Screen
    /// coordinates arrive already mapped by the caller, which owns the size.
    pub fn stop_at(&self, sx: f32, sy: f32, size: (f32, f32), radius: f32) -> Option<usize> {
        let scale = 2f64.powf(self.zoom as f64);
        let (w, h) = size;
        let mut best: Option<(usize, f32)> = None;
        for (i, s) in self.stops.iter().enumerate() {
            let px = ((s.x - self.center_x) * scale + w as f64 / 2.0) as f32;
            let py = ((s.y - self.center_y) * scale + h as f64 / 2.0) as f32;
            let d = ((px - sx).powi(2) + (py - sy).powi(2)).sqrt();
            if d <= radius && best.map(|(_, bd)| d < bd).unwrap_or(true) {
                best = Some((i, d));
            }
        }
        best.map(|(i, _)| i)
    }

    /// The stop the playhead is at: the last one that started before it,
    /// which during a leg between two stops is the one just left.
    pub fn current_stop(&self) -> Option<usize> {
        if self.track.is_empty() {
            return None;
        }
        self.stops.iter().rposition(|s| s.start_ms <= self.playhead)
    }

    /// The stop the photo strip shows: the one a tap chose, or the one the
    /// playhead is at. This is what puts the photographs on the route.
    pub fn display_stop(&self) -> Option<usize> {
        self.selected.or_else(|| self.current_stop())
    }

    /// Chooses the stop under a tap (or clears the choice when the tap lands
    /// on open map), resetting the strip's scroll when the stop changes.
    pub fn tap_select(&mut self, stop: Option<usize>) {
        if self.selected != stop {
            self.selected = stop;
            self.strip_scroll = 0.0;
        }
    }

    /// Scrolls the photo strip by `dx` pixels, clamped against what the stop
    /// actually has: `photo_count` photos at `pitch` pixels each, showing
    /// `visible` pixels of width.
    pub fn scroll_strip_by(&mut self, dx: f32, photo_count: usize, pitch: f32, visible: f32) {
        let max = (photo_count as f32 * pitch - visible).max(0.0);
        self.strip_scroll = (self.strip_scroll + dx).clamp(0.0, max);
    }

    /// The strip header for a stop: when it started and ended, and how many
    /// photographs were taken there.
    pub fn stop_title(&self, index: usize) -> Option<String> {
        let s = self.stops.get(index)?;
        Some(format!(
            "停留点 {}/{} · {} ~ {} · {} 张",
            index + 1,
            self.stops.len(),
            Dt::from_epoch_ms(s.start_ms).md_hm(),
            Dt::from_epoch_ms(s.end_ms).md_hm(),
            s.photos.len(),
        ))
    }

    /// The whole journey, in kilometres: every leg's length added up.
    pub fn total_km(&self) -> f64 {
        self.leg_metres.iter().sum::<f64>() / 1000.0
    }

    /// The summary card, one line per element -- what the standalone tool
    /// prints in the corner of its page: how many photographs are on the map,
    /// how many places they were taken, how long the trip took and how far it
    /// went, and the photographs that could not be placed at all.
    ///
    /// Empty until the journey is settled: a total that is still crow-flies
    /// for half the legs is a wrong number, not an early one.
    pub fn summary(&self) -> Vec<String> {
        if !self.route_ready() {
            return Vec::new();
        }
        let mut lines = vec![
            format!("照片 {} 张 · 停留点 {} 个", self.n_placed, self.stops.len()),
            format!("{} 天 · 全程约 {:.1} 公里", self.n_days, self.total_km()),
            format!(
                "{} → {}",
                Dt::from_epoch_ms(self.t0).md_hm(),
                Dt::from_epoch_ms(self.t1).md_hm()
            ),
        ];
        let mut notes = Vec::new();
        if self.n_orphan > 0 {
            notes.push(format!("{} 张按时间归位", self.n_orphan));
        }
        if self.n_photos > self.n_placed {
            notes.push(format!(
                "{} 张无拍摄时间未上图",
                self.n_photos - self.n_placed
            ));
        }
        if !notes.is_empty() {
            lines.push(notes.join(" · "));
        }
        lines
    }

    /// The playhead's clock, formatted for the control bar.
    pub fn playhead_display(&self) -> String {
        if self.track.is_empty() {
            return String::new();
        }
        Dt::from_epoch_ms(self.playhead).display()
    }

    pub fn playhead_fraction(&self) -> f32 {
        if self.t1 <= self.t0 {
            return 0.0;
        }
        ((self.playhead - self.t0) as f64 / (self.t1 - self.t0) as f64) as f32
    }

    /// Whether the background half of the model still has work outstanding.
    /// Loading repaints on arrival -- `pump` collects a message and marks the
    /// page dirty -- so this must NOT hold the frame loop open: route
    /// planning runs for minutes on a slow network, and pacing frames at
    /// 60 Hz for the whole of it is a fan-spinning bug, not a progress
    /// report. The headless renderer waits on this.
    pub fn loading(&self) -> bool {
        self.scan_rx.is_some() || self.route_rx.is_some() || !self.inflight.is_empty()
    }

    /// Whether the model animates frame to frame. A replay is a promise that
    /// the next frame differs; nothing else here is.
    pub fn is_busy(&self) -> bool {
        self.playing
    }

    /// Whether the journey is settled enough to draw and play: the planner
    /// has finished (every leg answered or given up on) and a track exists.
    /// While it runs the map shows tiles, stops and the status line, but no
    /// half-straight route.
    pub fn route_ready(&self) -> bool {
        self.phase == MapPhase::Ready && self.track.len() >= 2
    }
}

impl Default for MapModel {
    fn default() -> MapModel {
        MapModel::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(y: i64, d: u32, h: u32, lat: f64, lng: f64, name: &str) -> GpsRow {
        GpsRow {
            t: Dt {
                y,
                mo: 7,
                d,
                h,
                mi: 0,
                s: 0,
            },
            lat,
            lng,
            file: PathBuf::from(name),
        }
    }

    #[test]
    fn a_fix_across_the_pacific_is_dropped_and_its_neighbours_kept() {
        // The 2023-northwest failure: two photographs whose GPS said the
        // South American Pacific, between days that say Gansu.
        let rows = vec![
            row(2023, 19, 10, 38.0, 102.0, "a.jpg"),
            row(2023, 19, 11, -5.0, -90.0, "drift1.jpg"),
            row(2023, 19, 12, 38.1, 102.1, "b.jpg"),
        ];
        let (kept, dropped) = filter_outliers(&rows, JUMP_KM);
        assert_eq!(dropped.len(), 1);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|r| r.lat > 0.0));
    }

    #[test]
    fn real_travel_is_not_mistaken_for_drift() {
        // Genuinely moving 400 km between fixes: the neighbours disagree with
        // each other too, so the middle one stays.
        let rows = vec![
            row(2023, 19, 10, 38.0, 102.0, "a.jpg"),
            row(2023, 19, 14, 36.0, 103.5, "b.jpg"),
            row(2023, 19, 18, 34.0, 105.0, "c.jpg"),
        ];
        let (kept, dropped) = filter_outliers(&rows, JUMP_KM);
        assert!(dropped.is_empty());
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn a_drifted_fix_keeps_its_photograph_on_the_map() {
        // The fix is thrown away; the photograph is not. It rejoins the trip
        // at the time it was taken, the way one with no fix at all does.
        let rows = vec![
            row(2023, 19, 10, 38.0, 102.0, "a.jpg"),
            row(2023, 19, 11, -5.0, -90.0, "drift.jpg"),
            row(2023, 19, 12, 38.1, 102.1, "b.jpg"),
        ];
        let (kept, dropped) = filter_outliers(&rows, JUMP_KM);
        let orphans: Vec<(Dt, PathBuf)> = dropped.into_iter().map(|r| (r.t, r.file)).collect();
        let (stops, _) = cluster_stops(&kept, orphans);
        let placed: Vec<&PathBuf> = stops.iter().flat_map(|s| s.photos.iter()).collect();
        assert_eq!(placed.len(), 3, "every photograph is somewhere");
        assert!(placed.iter().any(|p| p.ends_with("drift.jpg")));
    }

    #[test]
    fn near_in_place_and_near_in_time_is_one_stop() {
        // Two photographs metres apart an hour apart are one stop; the same
        // place a day later is another; and a hundred kilometres away is a
        // third however close in time.
        let rows = vec![
            row(2023, 19, 10, 38.0000, 102.0000, "a.jpg"),
            row(2023, 19, 11, 38.0005, 102.0005, "b.jpg"),
            row(2023, 19, 13, 39.0000, 103.0000, "c.jpg"),
            row(2023, 20, 10, 38.0000, 102.0000, "d.jpg"),
        ];
        let (stops, _) = cluster_stops(&rows, Vec::new());
        assert_eq!(stops.len(), 3);
        assert_eq!(stops[0].photos.len(), 2);
        assert_eq!(count_days(rows.iter().map(|r| r.t)), 2);
    }

    #[test]
    fn photographs_without_a_fix_land_in_the_stop_they_were_taken_during() {
        let rows = vec![
            row(2023, 19, 10, 38.0, 102.0, "a.jpg"),
            row(2023, 19, 20, 39.0, 103.0, "b.jpg"),
        ];
        let orphans = vec![(
            Dt {
                y: 2023,
                mo: 7,
                d: 19,
                h: 19,
                mi: 30,
                s: 0,
            },
            PathBuf::from("nogps.jpg"),
        )];
        let (stops, _) = cluster_stops(&rows, orphans);
        assert_eq!(stops.len(), 2);
        assert!(stops[1].photos.iter().any(|p| p.ends_with("nogps.jpg")));
    }

    #[test]
    fn a_hundred_kilometre_answer_between_neighbours_is_not_believed() {
        // The 川西 case: two stops 1.9 km apart, photographs two minutes
        // apart, and a road answer of 112.8 km because the bridge between
        // them is not in OpenStreetMap.
        assert!(!road_is_plausible(1_900.0, 112_800.0, 120.0));
        // A hairpin climb ten times its crow-flies distance, driven in the
        // fifty minutes the photographs say it took, is a road.
        assert!(road_is_plausible(3_000.0, 32_000.0, 50.0 * 60.0));
        // A long way round a short block: the ratio is wild, the excess is
        // metres, and nothing was driven impossibly fast.
        assert!(road_is_plausible(120.0, 2_000.0, 300.0));
        // Motorway pace over a long leg stays plausible.
        assert!(road_is_plausible(300_000.0, 380_000.0, 4.0 * 3600.0));
        // A road in proportion to the ground is never questioned, however
        // impossible the minute between the two photographs bounding it: the
        // clocks are what is wrong there, not the route.
        assert!(road_is_plausible(5_400.0, 8_300.0, 60.0));
        // With no gap between the two stops to reason about, the ratio is
        // all there is.
        assert!(!road_is_plausible(1_900.0, 112_800.0, 0.0));
    }

    #[test]
    fn the_trip_length_is_every_leg_added_up() {
        let mut model = MapModel::new();
        model.leg_metres = vec![1_000.0, 2_500.0, 500.0];
        assert!((model.total_km() - 4.0).abs() < 1e-9);
    }

    #[test]
    fn a_road_answer_corrects_its_own_leg_of_the_total() {
        // The straight stand-in counts until the road lands, then the road
        // does -- the total is never the sum of both.
        let mut model = MapModel::new();
        model.legs = vec![Vec::new(), Vec::new()];
        model.leg_metres = vec![10_000.0, 10_000.0];
        let (tx, rx) = mpsc::channel();
        model.route_rx = Some(rx);
        tx.send(RouteMsg::Leg {
            index: 1,
            points: Vec::new(),
            metres: 14_000.0,
        })
        .expect("send");
        drop(tx);
        model.pump();
        assert!((model.total_km() - 24.0).abs() < 1e-9);
    }

    #[test]
    fn the_summary_accounts_for_every_photograph_the_album_scanned() {
        let mut model = MapModel::new();
        model.phase = MapPhase::Ready;
        model.track = vec![
            TrackPoint {
                x: 0.0,
                y: 0.0,
                t: 0,
            },
            TrackPoint {
                x: 1.0,
                y: 1.0,
                t: 1,
            },
        ];
        model.stops = vec![
            MapStop {
                x: 0.0,
                y: 0.0,
                start_ms: 0,
                end_ms: 1,
                photos: Vec::new(),
            },
            MapStop {
                x: 1.0,
                y: 1.0,
                start_ms: 2,
                end_ms: 3,
                photos: Vec::new(),
            },
        ];
        model.leg_metres = vec![12_345.0];
        model.n_photos = 100;
        model.n_placed = 97;
        model.n_orphan = 9;
        model.n_days = 4;
        let summary = model.summary();
        assert!(summary[0].contains("97"), "{summary:?}");
        assert!(summary[0].contains('2'), "two stops: {summary:?}");
        assert!(summary[1].contains("12.3"), "{summary:?}");
        assert!(summary[1].contains('4'), "{summary:?}");
        assert!(
            summary[3].contains('9') && summary[3].contains('3'),
            "{summary:?}"
        );

        // Nothing is claimed while the planner is still working: a total that
        // is half crow-flies is a wrong number, not an early one.
        model.phase = MapPhase::Routing;
        assert!(model.summary().is_empty());
    }

    #[test]
    fn the_projection_round_trips() {
        let (x, y) = project(102.7, 25.0);
        let (lng, lat) = unproject(x, y);
        assert!((lng - 102.7).abs() < 1e-9);
        assert!((lat - 25.0).abs() < 1e-9);
    }

    #[test]
    fn gcj_shift_moves_chinese_coordinates_and_leaves_others_alone() {
        let (lng, lat) = wgs2gcj(102.7, 25.0);
        assert!((lng - 102.7).abs() > 1e-5, "Kunming should be shifted");
        let (lng2, lat2) = wgs2gcj(-122.4, 37.8);
        assert_eq!((lng2, lat2), (-122.4, 37.8), "San Francisco should not");
    }

    #[test]
    fn filename_dates_cover_wechat_and_datestamped_names() {
        let dt = dt_from_filename("mmexport1698000000000.jpg").expect("wechat name");
        assert_eq!(dt.y, 2023);
        let dt = dt_from_filename("20251024_143000.jpg").expect("datestamped");
        assert_eq!((dt.y, dt.mo, dt.d), (2025, 10, 24));
        assert!(dt_from_filename("IMG_0042.jpg").is_none());
    }

    #[test]
    fn exif_times_parse_both_punctuations() {
        let a = Dt::parse("2023:07:19 11:27:05").expect("exif style");
        let b = Dt::parse("2023-07-19 11:27:05").expect("iso style");
        assert_eq!(a, b);
        assert_eq!(Dt::from_epoch_ms(a.ts_ms()), a);
    }

    #[test]
    fn the_playhead_interpolates_between_track_points() {
        let mut model = MapModel::new();
        model.track = vec![
            TrackPoint {
                x: 0.0,
                y: 0.0,
                t: 0,
            },
            TrackPoint {
                x: 10.0,
                y: 0.0,
                t: 1000,
            },
        ];
        model.t0 = 0;
        model.t1 = 1000;
        let (x, _) = model.position_at(500).expect("between the points");
        assert!((x - 5.0).abs() < 1e-9);
        let (x, _) = model.position_at(5000).expect("past the end clamps");
        assert_eq!(x, 10.0);
    }

    #[test]
    fn playback_advances_to_the_end_and_stops() {
        let mut model = MapModel::new();
        model.track = vec![
            TrackPoint {
                x: 0.0,
                y: 0.0,
                t: 0,
            },
            TrackPoint {
                x: 10.0,
                y: 0.0,
                t: 1_000_000,
            },
        ];
        model.t0 = 0;
        model.t1 = 1_000_000;
        model.playhead = 0;
        model.speed = 8;
        model.playing = true;
        // The frame clock is absolute: advancing is fed increasing timestamps.
        for frame in 1..=10_000i64 {
            model.advance(frame * 16_667);
        }
        assert_eq!(model.playhead, model.t1);
        assert!(!model.playing, "the replay stops at the last stop");
    }

    #[test]
    fn the_first_frame_and_a_stalled_frame_do_not_jump_the_playhead() {
        // The bug this pins: the frame clock is an absolute timestamp, so
        // treating it as a delta threw the playhead to the end on frame one.
        let mut model = MapModel::new();
        model.track = vec![
            TrackPoint {
                x: 0.0,
                y: 0.0,
                t: 0,
            },
            TrackPoint {
                x: 10.0,
                y: 0.0,
                t: 1_000_000,
            },
        ];
        model.t0 = 0;
        model.t1 = 1_000_000;
        model.playhead = 0;
        model.speed = 1;
        model.playing = true;

        model.advance(1_700_000_000_000_000); // a wall-clock-sized timestamp
        assert_eq!(model.playhead, 0, "the first frame has no delta");

        model.advance(1_700_000_000_016_667); // one frame later
        let after_one = model.playhead;
        model.advance(1_700_000_010_000_000); // a ten-second stall
        assert!(
            model.playhead - after_one <= 2000,
            "a stall moved the playhead {} ms",
            model.playhead - after_one
        );
    }

    #[test]
    fn background_loading_does_not_hold_the_frame_loop_open() {
        // The bug this pins: `is_busy` feeds `begin_frame`'s request_frame,
        // so counting background loading there paced frames at 60 Hz for the
        // whole of route planning -- minutes on a slow network -- while the
        // user sat looking at a still page. Loading repaints on arrival
        // through `pump`; only a replay animates.
        let mut model = MapModel::new();
        let (_tx, rx) = mpsc::channel::<RouteMsg>();
        model.route_rx = Some(rx);
        assert!(model.loading(), "planning is outstanding work");
        assert!(!model.is_busy(), "but it must not request frames");

        model.route_rx = None;
        model.playing = true;
        assert!(model.is_busy(), "a replay is the one animation");
        assert!(!model.loading(), "and it is not loading");
    }
}
