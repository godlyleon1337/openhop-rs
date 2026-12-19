//! Pacing for new addresses taken from shared connections (WARP, Tor).
//! Steps: (working addresses since the daily reset, seconds to leave after the last one).

use crate::sqlite;
use crate::util::{append_log, Cfg};

const RESET_OFFSET: i64 = 3900; // OpenCode's daily reset: a bit after 01:00 UTC
const KEEP_SECONDS: i64 = 3 * 86400;
const STEPS: [(i64, i64); 3] = [(20, 5 * 60), (30, 15 * 60), (50, 40 * 60)];

fn is_shared(mode: &str) -> bool {
    matches!(mode, "warp" | "clean" | "tor")
}

fn log_err(cfg: &Cfg, msg: &str) {
    append_log(&cfg.logs_dir.join("pacing.log"), &format!("could not read or update the address pacing: {msg}"));
}

fn last_reset(now: i64) -> i64 {
    let reset = now / 86400 * 86400 + RESET_OFFSET;
    if now >= reset { reset } else { reset - 86400 }
}

fn ensure_table(cfg: &Cfg) -> Result<(), String> {
    let _ = std::fs::create_dir_all(&cfg.data_dir);
    sqlite::exec(&cfg.pacing_db.to_string_lossy(), "CREATE TABLE IF NOT EXISTS working (at INTEGER PRIMARY KEY)")
}

/// 0 when a new address can be taken now, else when (Unix time). Own connections are never paced.
pub fn next_address_at(cfg: &Cfg, mode: &str, now: i64) -> i64 {
    if !is_shared(mode) {
        return 0;
    }
    let reset = last_reset(now).to_string();
    let rows = match sqlite::query(
        &cfg.pacing_db.to_string_lossy(),
        "SELECT COUNT(*), MAX(at) FROM working WHERE at >= ?",
        &[&reset],
    ) {
        Ok(r) => r,
        Err(e) => {
            // No pacing database yet means no working addresses recorded -> no wait.
            if !cfg.pacing_db.exists() {
                return 0;
            }
            log_err(cfg, &e);
            return 0;
        }
    };
    let Some(row) = rows.first() else { return 0 };
    let count = sqlite::col_i64(row, 0);
    let last_raw = sqlite::col_str(row, 1);
    let last: i64 = last_raw.trim().parse().unwrap_or(0);
    let gap = STEPS.iter().filter(|(after, _)| count >= *after).map(|(_, secs)| *secs).max().unwrap_or(0);
    if gap > 0 && last > 0 && now < last + gap {
        last + gap
    } else {
        0
    }
}

/// A new shared address really worked.
pub fn note_working(cfg: &Cfg, at: f64) {
    if let Err(e) = ensure_table(cfg).and_then(|_| {
        let a = (at as i64).to_string();
        sqlite::query_rw(
            &cfg.pacing_db.to_string_lossy(),
            "INSERT OR IGNORE INTO working VALUES (?)",
            &[&a],
        )
        .map(|_| ())?;
        sqlite::exec(
            &cfg.pacing_db.to_string_lossy(),
            &format!("DELETE FROM working WHERE at < {}", (at as i64) - KEEP_SECONDS),
        )
    }) {
        log_err(cfg, &e);
    }
}

/// The address counted by note_working() hit the limit right away after all.
pub fn forget_working(cfg: &Cfg, at: f64) {
    if let Err(e) = ensure_table(cfg).and_then(|_| {
        let a = (at as i64).to_string();
        sqlite::query_rw(&cfg.pacing_db.to_string_lossy(), "DELETE FROM working WHERE at = ?", &[&a]).map(|_| ())
    }) {
        log_err(cfg, &e);
    }
}
