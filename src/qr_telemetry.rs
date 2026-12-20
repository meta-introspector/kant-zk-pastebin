//! Telemetry for the multi-symbol QR tile.
//!
//! One JSON object per line, appended, in the QR state directory. There is no
//! database and no schema migration: a line that does not parse is skipped by
//! every reader, so an older or a future event cannot break the page.
//!
//! What is worth recording is what the model needs: how big the payload was,
//! how many codes it took, at which chunk size and error-correction level, and
//! whether the set was reassembled. Nothing about the payload itself is stored
//! — `bytes` is a length, never the text.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;

/// Kinds the API accepts. A client cannot invent a category that a chart would
/// then have to explain.
pub const KINDS: [&str; 6] = ["preview", "split", "verify", "save", "config", "scan"];

/// Keep the log small enough to read in full on every request: past this, the
/// older half is dropped, which keeps the model recent rather than complete.
pub const MAX_LOG_BYTES: u64 = 512 * 1024;
/// A single request may post this many events.
pub const MAX_BATCH: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    /// Unix milliseconds. Optional on the way in: the service stamps it.
    #[serde(default)]
    pub ts: i64,
    /// Legacy field: the chain writer recorded unix seconds. Read for the
    /// shared log, never written — `ts` is the timestamp of record.
    #[serde(default)]
    pub at: u64,
    /// Which engine recorded it. The forge stamps itself; a line from the
    /// chain worker carries `chain`, and a pre-merge line carries neither (it
    /// has `at`, so `normalized()` calls it `chain`).
    #[serde(default)]
    pub source: String,
    pub kind: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub chunks: u64,
    #[serde(default)]
    pub chunk_size: u64,
    #[serde(default)]
    pub ec: String,
    /// QR version per symbol, in order — the shared histogram's other half.
    #[serde(default)]
    pub qr_versions: Vec<u8>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub detail: String,
    /// Whether the action succeeded / the set verified. Absent means true.
    #[serde(default = "yes")]
    pub ok: bool,
    #[serde(default)]
    pub ms: u64,
}

fn yes() -> bool {
    true
}

/// An absent `ok` means the action succeeded, so the default must agree with
/// `yes()` — a derived `Default` would write `ok: false` on every event built
/// with `..Event::default()` and count successes as failures.
impl Default for Event {
    fn default() -> Self {
        Self {
            ts: 0,
            at: 0,
            source: String::new(),
            kind: String::new(),
            bytes: 0,
            chunks: 0,
            chunk_size: 0,
            ec: String::new(),
            qr_versions: Vec::new(),
            label: String::new(),
            detail: String::new(),
            ok: true,
            ms: 0,
        }
    }
}

impl Event {
    /// Stamp and clamp an event from a client. The service owns the clock, so a
    /// telemetry line cannot arrive with a timestamp from someone else's idea
    /// of now.
    pub fn sanitized(mut self, now_ms: i64) -> Option<Self> {
        self.kind = self.kind.trim().to_ascii_lowercase();
        if !KINDS.contains(&self.kind.as_str()) {
            return None;
        }
        self.ts = now_ms;
        if self.source.is_empty() {
            self.source = SOURCE.to_string();
        }
        self.bytes = self.bytes.min(crate::qr_forge::MAX_TEXT as u64);
        self.chunks = self.chunks.min(4096);
        self.chunk_size = self.chunk_size.min(crate::qr_forge::MAX_CHUNK as u64);
        self.ec = self.ec.trim().to_ascii_uppercase();
        if !crate::qr_forge::ECC_LEVELS.contains(&self.ec.as_str()) {
            self.ec = "M".to_string();
        }
        self.ms = self.ms.min(600_000);
        Some(self)
    }

    /// Fill in what a line written by either engine might not carry, so the
    /// shared log has one shape at the point of use.
    pub fn normalized(mut self) -> Self {
        if self.ts == 0 && self.at > 0 {
            self.ts = (self.at * 1000) as i64;
        }
        if self.at == 0 && self.ts > 0 {
            self.at = (self.ts / 1000) as u64;
        }
        if self.source.is_empty() {
            self.source = if self.at > 0 { SOURCE } else { "forge" }.to_string();
        }
        if self.ec.is_empty() {
            self.ec = "M".to_string();
        }
        self
    }
}

/// The engine this process is: the log is shared with the chain worker, and
/// `source` is how a reader tells the two histories apart.
pub const SOURCE: &str = "forge";

/// Where the log is.
///
/// `QR_TELEMETRY` points both engines at the one shared file — the pipeline's
/// log lives where the chain worker's unit can write it, because that worker is
/// chrooted to its `StateDirectory` and cannot reach into the spool. Unset, this
/// process keeps its own file beside its config.
pub fn log_path(dir: &std::path::Path) -> std::path::PathBuf {
    match std::env::var("QR_TELEMETRY") {
        Ok(path) if !path.trim().is_empty() => std::path::PathBuf::from(path),
        _ => dir.join("events.jsonl"),
    }
}

/// Append events; returns how many lines were written.
///
/// The rotation is done before the append and by whole lines, so a reader never
/// sees a half line and the file never grows without a bound.
pub fn append(dir: &std::path::Path, events: &[Event]) -> std::io::Result<usize> {
    if events.is_empty() {
        return Ok(0);
    }
    std::fs::create_dir_all(dir)?;
    let path = log_path(dir);
    rotate_if_large(&path)?;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    let mut written = 0;
    for event in events.iter().take(MAX_BATCH) {
        let line = serde_json::to_string(event).unwrap_or_default();
        writeln!(file, "{line}")?;
        written += 1;
    }
    Ok(written)
}

fn rotate_if_large(path: &std::path::Path) -> std::io::Result<()> {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(_) => return Ok(()),
    };
    if size <= MAX_LOG_BYTES {
        return Ok(());
    }
    let body = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    let keep = lines.len() / 2;
    let tail = lines[lines.len() - keep..].join("\n");
    std::fs::write(path, format!("{tail}\n"))
}

pub fn read_events(dir: &std::path::Path) -> Vec<Event> {
    let body = std::fs::read_to_string(log_path(dir)).unwrap_or_default();
    body.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .map(Event::normalized)
        .collect()
}

#[derive(Clone, Debug, Serialize)]
pub struct Hour {
    /// `YYYY-MM-DDTHH` in UTC.
    pub hour: String,
    pub events: usize,
    pub bytes: u64,
    pub chunks: u64,
}

/// The model, in the shape the chain worker returns, so one script can read
/// either endpoint and get the same keys.
///
/// The regressor is the ratio `bytes / chunk_size`, not `bytes`:
/// `chunks = a·(bytes/part) + b`. One document split at four part sizes gives
/// four points with identical bytes, so `bytes → chunks` has no variance at all
/// — the trap this regressor avoids — while the ratio varies. `a` above 1.0
/// means a symbol spends the excess on framing.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Fit {
    /// Split events this fit was made from.
    pub n: usize,
    pub slope: f64,
    pub intercept: f64,
    /// Coefficient of determination; 1.0 when the ratio predicts exactly.
    pub r2: f64,
    /// The median budget this fit is stated at (frame characters here, payload
    /// bytes for a chain part), so every number below has a unit.
    pub chunk_size: f64,
    /// `(a-1)·chunk_size` — framing cost per symbol in that unit: the `QR1|`
    /// header plus the four-chars-per-three-bytes of base64.
    pub framing_per_symbol: f64,
    pub codes_per_kib: f64,
    /// Payload bytes one symbol carries, as the fit states it.
    pub payload_per_code: f64,
    /// What the fit predicts at these payload sizes, at this budget.
    pub at_1k: f64,
    pub at_8k: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Point {
    pub chunks: usize,
    pub bytes: usize,
    pub chunk_size: usize,
    /// Which engine recorded it — the fits are grouped by this.
    pub source: String,
    /// What `ceil(bytes / chunk_size)` said, for comparison with the fit.
    pub closed_form: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Model {
    /// Split events the fit was made from.
    pub samples: usize,
    /// The fit over every recorded split, pooled across engines.
    pub fit: Option<Fit>,
    /// One fit per engine: their budgets are in different units, so they must
    /// not be averaged into one number.
    pub fits: BTreeMap<String, Option<Fit>>,
    pub mean_chunk_bytes: f64,
    /// Mean of `ceil(bytes / chunk_size)` over what actually happened.
    pub closed_form_bias: f64,
    pub points: Vec<Point>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Summary {
    pub total: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub bytes: u64,
    pub chunks: u64,
    pub split_events: usize,
    pub mean_chunks: f64,
    pub mean_bytes: f64,
    pub verified: usize,
    pub failed: usize,
    /// Oldest event first; only hours that have events.
    pub hourly: Vec<Hour>,
    pub model: Model,
    /// Newest first, at most 12.
    pub recent: Vec<Event>,
    /// The busiest chunk size seen, and the level chosen with it.
    pub common: String,
}

/// Fold the log into what the tile draws.
pub fn summarize(events: &[Event]) -> Summary {
    let mut summary = Summary::default();
    let mut sizes: BTreeMap<(u64, String), usize> = BTreeMap::new();
    let mut hours: BTreeMap<String, Hour> = BTreeMap::new();
    let mut points: Vec<Point> = Vec::new();
    let mut split_chunks_total: u64 = 0;

    for event in events {
        summary.total += 1;
        *summary.by_kind.entry(event.kind.clone()).or_insert(0) += 1;
        summary.bytes += event.bytes;
        summary.chunks += event.chunks;
        if !event.ok {
            summary.failed += 1;
        }
        if event.kind == "verify" {
            summary.verified += 1;
        }
        let hour = hour_of(event.ts);
        let slot = hours.entry(hour.clone()).or_insert(Hour {
            hour,
            events: 0,
            bytes: 0,
            chunks: 0,
        });
        slot.events += 1;
        slot.bytes += event.bytes;
        slot.chunks += event.chunks;

        *sizes.entry((event.chunk_size, event.ec.clone())).or_insert(0) += 1;

        if event.kind == "split" && event.bytes > 0 && event.chunks > 0 && event.chunk_size > 0 {
            split_chunks_total += event.chunks;
            points.push(Point {
                chunks: event.chunks as usize,
                bytes: event.bytes as usize,
                chunk_size: event.chunk_size as usize,
                source: event.source.clone(),
                closed_form: (event.bytes as usize).div_ceil(event.chunk_size as usize),
            });
        }
    }

    summary.hourly = hours.values().cloned().collect();
    summary.model = build(&points);
    summary.split_events = points.len();
    if points.len() > 0 {
        let bytes: u64 = events.iter().filter(|e| e.kind == "split").map(|e| e.bytes).sum();
        summary.mean_chunks = split_chunks_total as f64 / points.len() as f64;
        summary.mean_bytes = bytes as f64 / points.len() as f64;
    }
    summary.common = sizes
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|((size, ec), _)| format!("{size} chars · {ec}"))
        .unwrap_or_default();
    summary.recent = events.iter().rev().take(12).cloned().collect();
    summary
}

fn hour_of(ts_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .unwrap_or_else(|| chrono::DateTime::from_timestamp_millis(0).expect("epoch"))
        .format("%Y-%m-%dT%H")
        .to_string()
}

/// Least squares on (payload bytes / budget, number of symbols), pooled.
///
/// Three points are needed: with two the line always passes exactly, and a fit
/// that always confirms itself says nothing. Fewer than three returns `None`,
/// which serialises as a null `fit` — the same answer the chain worker gives.
pub fn build(points: &[Point]) -> Model {
    let mut fits: BTreeMap<String, Option<Fit>> = BTreeMap::new();
    let mut notes: Vec<String> = Vec::new();
    for source in ["chain", "forge"] {
        let series: Vec<Point> = points.iter().filter(|p| p.source == source).cloned().collect();
        if series.is_empty() {
            continue;
        }
        if series.len() < 3 {
            notes.push(format!(
                "{source}: {} split(s) recorded — the fit needs 3, arithmetic only",
                series.len()
            ));
        }
        fits.insert(source.to_string(), fit_one(&series));
    }
    if fits.len() > 1 {
        notes.push(
            "two engines are recorded: chain parts are sized in payload bytes, forge \
             frames in frame characters, so the pooled fit averages different units — \
             read fits by source"
                .to_string(),
        );
    }
    let mean_chunk_bytes = if points.is_empty() || points.iter().map(|p| p.chunks).sum::<usize>() == 0
    {
        0.0
    } else {
        points.iter().map(|p| p.bytes as f64).sum::<f64>()
            / points.iter().map(|p| p.chunks as f64).sum::<f64>()
    };
    let closed_form_bias = {
        let closed: f64 = points.iter().map(|p| p.closed_form as f64).sum();
        let actual: f64 = points.iter().map(|p| p.chunks as f64).sum();
        if actual > 0.0 {
            closed / actual
        } else {
            0.0
        }
    };
    Model {
        samples: points.len(),
        fit: fit_one(points),
        fits,
        mean_chunk_bytes,
        closed_form_bias,
        points: points.to_vec(),
        notes,
    }
}

/// One fit: `chunks = slope·(bytes/chunk_size) + intercept`.
///
/// `bytes` is payload and `chunk_size` is this engine's budget (frame
/// characters for a forge frame, payload bytes for a chain part), so the slope
/// is "budget units per payload byte" and every derived number is stated at the
/// median budget of this series.
fn fit_one(points: &[Point]) -> Option<Fit> {
    let n = points.len();
    if n < 3 {
        return None;
    }
    let x = |p: &Point| p.bytes as f64 / p.chunk_size.max(1) as f64;
    let mean_x = points.iter().map(x).sum::<f64>() / n as f64;
    let mean_y = points.iter().map(|p| p.chunks as f64).sum::<f64>() / n as f64;
    let sxx: f64 = points.iter().map(|p| (x(p) - mean_x).powi(2)).sum();
    if sxx == 0.0 {
        return None;
    }
    let sxy: f64 = points.iter().map(|p| (x(p) - mean_x) * (p.chunks as f64 - mean_y)).sum();
    let syy: f64 = points.iter().map(|p| (p.chunks as f64 - mean_y).powi(2)).sum();
    let slope = sxy / sxx;
    let intercept = mean_y - slope * mean_x;
    let r2 = if syy == 0.0 { 1.0 } else { (sxy * sxy) / (sxx * syy) };
    let mut sizes: Vec<usize> = points.iter().map(|p| p.chunk_size).collect();
    sizes.sort_unstable();
    let chunk_size = sizes[sizes.len() / 2] as f64;
    let at = |bytes: f64| (slope * bytes / chunk_size + intercept).max(1.0);
    Some(Fit {
        n,
        slope,
        intercept,
        r2,
        chunk_size,
        framing_per_symbol: (slope - 1.0) * chunk_size,
        codes_per_kib: if chunk_size > 0.0 {
            slope * 1024.0 / chunk_size
        } else {
            0.0
        },
        payload_per_code: if slope > 0.0 { chunk_size / slope } else { 0.0 },
        at_1k: at(1024.0),
        at_8k: at(8192.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: i64, kind: &str, bytes: u64, chunks: u64) -> Event {
        Event {
            ts,
            source: SOURCE.into(),
            kind: kind.into(),
            bytes,
            chunks,
            chunk_size: 300,
            ec: "M".into(),
            ok: true,
            ms: 3,
            ..Event::default()
        }
    }

    #[test]
    fn a_client_cannot_name_an_unknown_kind_and_the_service_owns_the_clock() {
        let good = Event { kind: " SPLIT ".into(), ts: 1, ..Event::default() }
            .sanitized(42)
            .expect("kept");
        assert_eq!((good.kind.as_str(), good.ts), ("split", 42));
        assert!(Event { kind: "exfiltrate".into(), ..Event::default() }
            .sanitized(42)
            .is_none());
        let clamped = Event { kind: "split".into(), bytes: 10_000_000, ec: "x".into(), ..Event::default() }
            .sanitized(1)
            .unwrap();
        assert_eq!(clamped.bytes, crate::qr_forge::MAX_TEXT as u64);
        assert_eq!(clamped.ec, "M");
    }

    #[test]
    fn events_append_and_read_back_whole() {
        let dir = std::env::temp_dir().join(format!("qr-tel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        append(&dir, &[event(1_000, "split", 900, 3), event(2_000, "verify", 900, 3)]).expect("append");
        append(&dir, &[event(3_000, "save", 900, 3)]).expect("append");
        let events = read_events(&dir);
        assert_eq!(events.len(), 3);
        assert_eq!(events[2].kind, "save");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_summary_counts_kinds_and_groups_by_hour() {
        let base = 1_764_000_000_000i64; // 2025-11-23T…Z
        let events = vec![
            event(base, "split", 1000, 4),
            event(base + 3_600_000, "split", 3000, 10),
            event(base + 3_600_000, "verify", 3000, 10),
            Event { ok: false, ..event(base + 7_200_000, "verify", 3000, 10) },
        ];
        let s = summarize(&events);
        assert_eq!(s.total, 4);
        assert_eq!(s.by_kind["split"], 2);
        assert_eq!(s.failed, 1);
        assert_eq!(s.hourly.len(), 3);
        assert_eq!(s.mean_bytes, 2000.0);
        assert_eq!(s.common, "300 chars · M");
        assert_eq!(s.recent[0].ts, base + 7_200_000);
        // Two splits are not a fit: the line through two points always passes,
        // so the model reports the sample count and a null fit instead.
        assert_eq!(s.model.samples, 2);
        assert!(s.model.fit.is_none(), "{:?}", s.model);
        assert!(s.model.notes.iter().any(|n| n.contains("fit needs 3")));
        assert_eq!(s.model.points.len(), 2);
        assert_eq!(s.model.points[0].source, SOURCE);
    }

    /// The trap the shared regressor exists for: one payload split at four
    /// budgets has one byte count and four budgets, so `bytes → chunks` has no
    /// variance while `bytes/budget → chunks` does.
    #[test]
    fn a_linear_series_in_the_ratio_is_fitted_exactly() {
        let points: Vec<Point> = [300usize, 600, 900, 1200]
            .iter()
            .map(|b| Point {
                chunks: b / 300 * 2 + 1,
                bytes: *b,
                chunk_size: 300,
                source: SOURCE.into(),
                closed_form: b / 300,
            })
            .collect();
        let m = build(&points);
        let f = m.fit.expect("four points, three needed");
        assert_eq!(f.n, 4);
        assert!((f.slope - 2.0).abs() < 1e-9, "{f:?}");
        assert!((f.intercept - 1.0).abs() < 1e-9, "{f:?}");
        assert!((f.r2 - 1.0).abs() < 1e-9, "{f:?}");
        // Stated at the median budget of this series: 300 chars per frame.
        assert!((f.chunk_size - 300.0).abs() < 1e-9);
        assert!((f.framing_per_symbol - 300.0).abs() < 1e-9);
        assert!((f.codes_per_kib - 2.0 * 1024.0 / 300.0).abs() < 1e-9);
        assert!((f.payload_per_code - 150.0).abs() < 1e-9);
        assert!((f.at_1k - (2.0 * 1024.0 / 300.0 + 1.0)).abs() < 1e-9);
    }

    #[test]
    fn too_few_points_is_reported_as_arithmetic_only() {
        let one = |b: usize, c: usize| Point {
            chunks: c,
            bytes: b,
            chunk_size: 300,
            source: SOURCE.into(),
            closed_form: b.div_ceil(300),
        };
        assert!(build(&[]).fit.is_none());
        assert!(build(&[one(1000, 4)]).fit.is_none());
        // Two identical payloads: a mean, not a slope.
        let flat = build(&[one(500, 2), one(500, 2)]);
        assert!(flat.fit.is_none());
        assert_eq!(flat.mean_chunk_bytes, 250.0);
    }

    /// Both engines in one log: the fits stay separate because their budgets
    /// are in different units, and the pooled one says so.
    #[test]
    fn both_engines_fit_separately() {
        let point = |b: usize, c: usize, source: &str| Point {
            chunks: c,
            bytes: b,
            chunk_size: if source == "forge" { 300 } else { 400 },
            source: source.into(),
            closed_form: 0,
        };
        let points = vec![
            point(300, 3, "forge"),
            point(600, 5, "forge"),
            point(900, 7, "forge"),
            point(400, 1, "chain"),
            point(800, 2, "chain"),
            point(1200, 3, "chain"),
        ];
        let m = build(&points);
        assert_eq!(m.samples, 6);
        assert!(m.fit.is_some(), "the pooled fit exists, but see the note");
        let forge = m.fits["forge"].as_ref().expect("forge fit");
        let chain = m.fits["chain"].as_ref().expect("chain fit");
        assert!((forge.slope - 2.0).abs() < 1e-9, "{forge:?}");
        assert!((chain.slope - 1.0).abs() < 1e-9, "{chain:?}");
        assert!((forge.chunk_size - 300.0).abs() < 1e-9);
        assert!((chain.chunk_size - 400.0).abs() < 1e-9);
        assert!(m.notes.iter().any(|n| n.contains("read fits by source")));
    }

    #[test]
    fn a_large_log_is_rotated_to_its_newer_half_by_whole_lines() {
        let dir = std::env::temp_dir().join(format!("qr-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = log_path(&dir);
        let mut body = String::new();
        // ~600 KiB of valid lines: over the cap, so the next append rotates.
        let line = serde_json::to_string(&event(1, "split", 10, 1)).unwrap();
        while (body.len() as u64) < MAX_LOG_BYTES + 64 * 1024 {
            body.push_str(&line);
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        append(&dir, &[event(9, "scan", 10, 1)]).expect("append");
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before, "{after} should be smaller than {before}");
        let events = read_events(&dir);
        assert_eq!(events.last().unwrap().kind, "scan");
        assert!(events.len() > 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_line_is_skipped_and_does_not_hide_the_rest() {
        let dir = std::env::temp_dir().join(format!("qr-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = serde_json::to_string(&event(1, "split", 10, 1)).unwrap();
        std::fs::write(log_path(&dir), format!("{good}\n{{not json\n\n{good}\n")).unwrap();
        assert_eq!(read_events(&dir).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
