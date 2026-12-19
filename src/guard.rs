//! DeepSeek Heaven guard: watches OpenCode's log/database, rotates the exit when the free limit hits,
//! checks the new address with a zero-quota reachability probe, then continues waiting chats / moves
//! them to a new chat.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::oc;
use crate::pacing;
use crate::probe;
use crate::sqlite;
use crate::tor;
use crate::util::{self, append_log, egress_mode, fmt_local_hhmm, get_egress, next_free_reset, normalize_block, now, now_i, save_egress, setting_bool, Cfg};
use crate::warp::{self, find_warp_cli, hop_once, warp_path_leaking};
use crate::win;

type State = Map<String, Value>;

const POLL_SECONDS: u64 = 10;
const OPENCODE_IDLE_EXIT_SECONDS: f64 = 90.0;
const COOLDOWN_SECONDS: i64 = 75;
const REWALL_SECONDS: i64 = 180;
const FAILED_HOPS_MAX: i64 = 10;
const CUSTOM_RETRIES_MAX: i64 = 3;
const HUNT_GAP_SECONDS: i64 = 20;
const BACKOFF_SECONDS: i64 = 300;
const TOR_TRIES: usize = 4;
const TOR_PREFETCH_AT: i64 = 5;
const TOR_EARLY_AT: i64 = 6;
const TOR_WAIT_MAX: i64 = 30 * 60;
const MAX_HOP_TRIES: usize = 8;
const PENDING_MAX_AGE: f64 = 30.0 * 60.0;
const STUCK_LOOKBACK: i64 = 30 * 60;
const HELP_WINDOW: f64 = 3.0 * 3600.0;
const WAIT_FOR_BACK_SECONDS: f64 = 150.0;
const BACK_MARGIN_SECONDS: f64 = 5.0;
const CHAT_MOVE_FRESH: f64 = 150.0;
const CHAT_MOVES_PER_HOUR: usize = 10;
const BLACKLIST_MAX: usize = 200;
const MAX_READ_BYTES: u64 = 50_000_000;
const PROBE_RETRY_BASE_SECONDS: i64 = 15;
const PROBE_RETRY_MAX_TRIES: i64 = 3;
const PROBE_RETRY_CAP_SECONDS: i64 = 120;
const STARTUP_RESUME_GRACE: f64 = 180.0;

// ------------------------------------------------------------------ state helpers

fn gi(st: &State, k: &str) -> i64 {
    st.get(k)
        .map(|v| match v {
            Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|f| f as i64).unwrap_or(0)),
            Value::String(s) => s.trim().parse::<f64>().map(|f| f as i64).unwrap_or(0),
            Value::Bool(b) => *b as i64,
            _ => 0,
        })
        .unwrap_or(0)
}

fn gf(st: &State, k: &str) -> f64 {
    st.get(k)
        .map(|v| match v {
            Value::Number(n) => n.as_f64().unwrap_or(0.0),
            Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
            Value::Bool(b) => *b as i64 as f64,
            _ => 0.0,
        })
        .unwrap_or(0.0)
}

fn gs(st: &State, k: &str) -> String {
    st.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn set_i(st: &mut State, k: &str, v: i64) {
    st.insert(k.to_string(), json!(v));
}

fn set_f(st: &mut State, k: &str, v: f64) {
    st.insert(k.to_string(), json!(v));
}

fn set_s(st: &mut State, k: &str, v: &str) {
    st.insert(k.to_string(), Value::String(v.to_string()));
}

fn pending_add(st: &mut State, sid: &str, now: i64) {
    if sid.is_empty() {
        return;
    }
    let mut map = st
        .get("pending")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if !map.contains_key(sid) {
        map.insert(sid.to_string(), json!(now));
    }
    st.insert("pending".to_string(), Value::Object(map));
}

fn pending_remove(st: &mut State, sid: &str) {
    if let Some(obj) = st.get_mut("pending").and_then(|v| v.as_object_mut()) {
        obj.remove(sid);
    }
}

fn pending_empty(st: &State) -> bool {
    st.get("pending").and_then(|v| v.as_object()).map(|m| m.is_empty()).unwrap_or(true)
}

fn pending_keys(st: &State) -> Vec<String> {
    st.get("pending")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn probe_retry_delay(tries: i64) -> i64 {
    let shift = (tries.saturating_sub(1)).clamp(0, 4) as u32;
    (PROBE_RETRY_BASE_SECONDS.saturating_mul(1i64 << shift)).min(PROBE_RETRY_CAP_SECONDS)
}

fn clear_probe_unknown(st: &mut State) {
    for key in ["probe_unknown_at", "probe_unknown_tries", "probe_unknown_hop"] {
        st.remove(key);
    }
}

fn resumed_get(st: &State, sid: &str) -> f64 {
    st.get("resumed")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get(sid))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
}

fn resumed_set(st: &mut State, sid: &str, at: f64) {
    let mut map = st.get("resumed").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    map.insert(sid.to_string(), json!(at));
    st.insert("resumed".to_string(), Value::Object(map));
}

fn chat_move_enabled(cfg: &Cfg) -> bool {
    setting_bool(&cfg.settings_file, "new_chat_on_limit", true)
}

fn auto_resume_enabled(cfg: &Cfg) -> bool {
    let flag = cfg.lane_dir.join("auto_resume.flag");
    if flag.is_file() {
        return fs::read_to_string(&flag).map(|s| s.trim() != "0").unwrap_or(true);
    }
    true
}

fn auto_tor_enabled(cfg: &Cfg) -> bool {
    setting_bool(&cfg.settings_file, "auto_tor", true)
}

// ------------------------------------------------------------------ state file

fn default_state(offset: i64) -> State {
    let mut st = State::new();
    st.insert("blacklist".into(), json!([]));
    st.insert("offset".into(), json!(offset));
    st.insert("last_hop".into(), json!(0));
    st.insert("hops".into(), json!(0));
    st.insert("current".into(), json!(""));
    st.insert("pending".into(), json!({}));
    st.insert("resumed".into(), json!({}));
    st.insert("failed_hops".into(), json!(0));
    st.insert("backoff_until".into(), json!(0));
    st.insert("hop_counted".into(), json!(0));
    st.insert("backoff_logged".into(), json!(0));
    st.insert("pause_started".into(), json!(0));
    st.insert("day_key".into(), json!(0));
    st.insert("day_hops".into(), json!(0));
    st
}

fn load_state(cfg: &Cfg) -> State {
    if !cfg.guard_state_file.is_file() {
        let offset = fs::metadata(&cfg.opencode_log).map(|m| m.len() as i64).unwrap_or(0);
        let st = default_state(offset);
        save_state(cfg, &st);
        return st;
    }
    let parsed = fs::read_to_string(&cfg.guard_state_file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned());
    if let Some(data) = parsed {
        let mut st = default_state(0);
        for (k, v) in data {
            st.insert(k, v);
        }
        return st;
    }
    default_state(0)
}

fn save_state(cfg: &Cfg, st: &State) {
    util::write_json(&cfg.guard_state_file, &Value::Object(st.clone()));
}

fn backfill_good_hops(cfg: &Cfg, st: &mut State) {
    if st.contains_key("good_hops") {
        return;
    }
    let failed = fs::read_to_string(&cfg.guard_log_file)
        .map(|t| t.lines().filter(|l| l.contains("after the last IP change (failed attempt")).count() as i64)
        .unwrap_or(0);
    let hops = gi(st, "hops");
    set_i(st, "good_hops", (hops - failed).max(0));
    save_state(cfg, st);
}

fn heartbeat(cfg: &Cfg) {
    util::write_text(&cfg.heartbeat_guard, &now_i().to_string());
    util::rotation_gate_refresh(cfg);
}

/// Arm the pause: stop new OpenCode requests on our proxy while the exit rotates.
/// The optional OpenCode-WARP helper is moved to its fresh exit through its control API but is
/// NOT suspended: freezing the process tears down responses that are already streaming through
/// 8118, which shows up in OpenCode as ECONNRESET / "Connection lost while reading".
fn activate_gate(cfg: &Cfg, reason: &str, title: &str, body: &str) {
    util::rotation_gate_on(cfg, reason);
    warp::bump_egress_epoch(cfg);
    let mut notes: Vec<String> = Vec::new();
    if crate::helper::listening() {
        let (ok, msg) = crate::helper::rotate_egress();
        notes.push(if ok {
            format!("opencode-warp rotated to {msg}")
        } else {
            format!("opencode-warp rotate failed ({msg})")
        });
    }
    append_log(
        &cfg.guard_log_file,
        &format!(
            "rotation gate ON: {reason}{}",
            if notes.is_empty() { String::new() } else { format!(" [{}]", notes.join("; ")) }
        ),
    );
    crate::ui::notify(title, body);
}

/// Lift the pause (idempotent): resume the helper first, then let our proxy through.
fn release_gate(cfg: &Cfg, why: &str) {
    let had_gate = cfg.rotation_gate_file.is_file();
    let resumed = crate::helper::resume(cfg);
    util::rotation_gate_off(cfg);
    if had_gate || resumed.is_some() {
        let extra = if let Some(pid) = resumed {
            format!(" [opencode-warp resumed (pid {pid})]")
        } else if had_gate {
            String::new()
        } else {
            String::new()
        };
        append_log(
            &cfg.guard_log_file,
            &format!("rotation gate OFF: {why}{extra}"),
        );
    }
}

/// Holds the proxy's OpenCode pause gate for the duration of a rotation attempt.
struct RotationGate<'a> {
    cfg: &'a Cfg,
    open: bool,
}

impl<'a> RotationGate<'a> {
    fn arm(cfg: &'a Cfg) -> Self {
        if util::rotation_gate_active(cfg) {
            util::rotation_gate_on(cfg, "Changing to a new IP");
            crate::ui::notify(
                "Rotating IP now",
                "OpenCode is paused until the new address is ready.",
            );
        } else {
            activate_gate(
                cfg,
                "Changing to a new IP",
                "Rotating IP now",
                "OpenCode is paused until the new address is ready.",
            );
        }
        Self { cfg, open: true }
    }

    fn applied(&mut self, target: &str) {
        if !self.open {
            return;
        }
        self.open = false;
        release_gate(self.cfg, "new IP applied");
        let label = if target.is_empty() { "a new address" } else { target };
        crate::ui::notify(
            "New IP live",
            &format!("Rotated to {label} - OpenCode is unblocked."),
        );
    }
}

impl Drop for RotationGate<'_> {
    fn drop(&mut self) {
        if self.open {
            self.open = false;
            release_gate(self.cfg, "rotation attempt ended without a new IP");
            if util::notify_throttle("guard-rot-end", 3.0) {
                crate::ui::notify(
                    "Rotation ended",
                    "The IP did not change - OpenCode is unblocked again.",
                );
            }
        }
    }
}

/// Pause OpenCode while a detected wall waits for its rotation (only when a chat is waiting).
fn arm_rotation_gate(cfg: &Cfg, st: &State, reason: &str) -> bool {
    if pending_empty(st) {
        return false;
    }
    if util::rotation_gate_active(cfg) {
        util::rotation_gate_on(cfg, reason);
    } else {
        activate_gate(
            cfg,
            reason,
            "Free limit reached",
            "Rotating to a new IP - OpenCode is paused until the new address is ready.",
        );
    }
    true
}

// ------------------------------------------------------------------ Tor download status

struct TorDl {
    downloading: bool,
    ok: Option<bool>,
    msg: String,
    at: f64,
}

fn tor_dl() -> &'static Mutex<TorDl> {
    static DL: OnceLock<Mutex<TorDl>> = OnceLock::new();
    DL.get_or_init(|| {
        Mutex::new(TorDl {
            downloading: false,
            ok: None,
            msg: String::new(),
            at: 0.0,
        })
    })
}

fn tor_available(cfg: &Cfg) -> (bool, String) {
    if tor::get_active_tor_target().is_some() || tor::find_tor_exe(cfg).is_some() {
        return (true, String::new());
    }
    (false, "Tor isn't installed yet".to_string())
}

fn tor_downloading() -> bool {
    tor_dl().lock().map(|d| d.downloading).unwrap_or(false)
}

fn prefetch_tor(cfg: &Cfg, why: &str) {
    let mode = egress_mode(cfg);
    if tor_downloading() || !auto_tor_enabled(cfg) || !matches!(mode.as_str(), "warp" | "clean") {
        return;
    }
    if tor_available(cfg).0 {
        return;
    }
    {
        let Ok(mut d) = tor_dl().lock() else { return };
        if d.ok == Some(false) && now() - d.at < 600.0 {
            return;
        }
        if d.downloading {
            return;
        }
        d.downloading = true;
        d.ok = None;
        d.msg.clear();
        d.at = now();
    }
    append_log(
        &cfg.guard_log_file,
        &format!(
            "{why} — downloading Tor (~15 MB) in the background, so DeepSeek Heaven can switch to it by itself if WARP's addresses stay used up"
        ),
    );
    let cfg2 = cfg.clone();
    thread::spawn(move || {
        let (ok, msg) = tor::download_and_extract_tor(&cfg2);
        if let Ok(mut d) = tor_dl().lock() {
            d.downloading = false;
            d.ok = Some(ok);
            d.msg = msg.clone();
            d.at = now();
        }
        append_log(
            &cfg2.guard_log_file,
            &format!("Tor download {}: {msg}", if ok { "finished" } else { "failed" }),
        );
    });
}

// ------------------------------------------------------------------ DB filters

fn archived_chats(cfg: &Cfg, sids: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    if sids.is_empty() {
        return out;
    }
    let db = oc::db_path(cfg);
    if !db.is_file() {
        return out;
    }
    let marks = vec!["?"; sids.len()].join(",");
    let sql = format!("SELECT id FROM session_v2 WHERE time_archived IS NOT NULL AND id IN ({marks})");
    let params: Vec<&str> = sids.iter().map(|s| s.as_str()).collect();
    if let Ok(rows) = sqlite::query(&db.to_string_lossy(), &sql, &params) {
        for r in rows {
            let id = sqlite::col_str(&r, 0);
            if !id.is_empty() {
                out.insert(id);
            }
        }
    }
    out
}

fn stale_chats(cfg: &Cfg, sids: &[String], now: f64) -> HashSet<String> {
    let mut out = HashSet::new();
    let sids: Vec<&String> = sids.iter().filter(|s| !s.is_empty()).collect();
    if sids.is_empty() {
        return out;
    }
    let db = oc::db_path(cfg);
    if !db.is_file() {
        return out;
    }
    let marks = vec!["?"; sids.len()].join(",");
    let sql = format!(
        "SELECT session_id, MAX(time_created) FROM session_message WHERE session_id IN ({marks}) AND (\
         (type = 'user' AND REPLACE(data, ' ', '') NOT LIKE '%\"text\":\"continue\"%') \
         OR (type = 'idle' AND REPLACE(data, ' ', '') LIKE '%\"outcome\":\"succeeded\"%')) GROUP BY session_id"
    );
    let params: Vec<&str> = sids.iter().map(|s| s.as_str()).collect();
    let Ok(rows) = sqlite::query(&db.to_string_lossy(), &sql, &params) else {
        return out;
    };
    let cutoff = (now - HELP_WINDOW) * 1000.0;
    for r in rows {
        let sid = sqlite::col_str(&r, 0);
        let last_s = sqlite::col_str(&r, 1);
        let last: f64 = last_s.trim().parse().unwrap_or(0.0);
        if !sid.is_empty() && last > 0.0 && last < cutoff {
            out.insert(sid);
        }
    }
    out
}

fn stuck_sessions(cfg: &Cfg, max_age: i64, min_age: i64) -> Vec<String> {
    let db = oc::db_path(cfg);
    if !db.is_file() {
        return Vec::new();
    }
    let tmin = ((now() - max_age as f64) * 1000.0).floor() as i64;
    let tmax = ((now() - min_age as f64) * 1000.0).floor() as i64;
    let sql = "SELECT m.session_id, m.data FROM session_message m JOIN (\
        SELECT session_id, MAX(seq) AS s FROM session_message WHERE session_id IN (\
        SELECT DISTINCT session_id FROM session_message WHERE type = 'idle' AND time_created >= ?\
        ) GROUP BY session_id\
        ) last ON m.session_id = last.session_id AND m.seq = last.s\
        WHERE m.type = 'idle' AND m.time_created >= ? AND m.time_created <= ?\
        AND m.session_id NOT IN (SELECT id FROM session_v2 WHERE time_archived IS NOT NULL)";
    let p1 = tmin.to_string();
    let p2 = tmax.to_string();
    let Ok(rows) = sqlite::query(&db.to_string_lossy(), sql, &[&p1, &p1, &p2]) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for r in rows {
        let sid = sqlite::col_str(&r, 0);
        let data = sqlite::col_str(&r, 1);
        if !sid.is_empty() && data.contains("provider.free-limit") && !out.contains(&sid) {
            out.push(sid);
        }
    }
    let stale = stale_chats(cfg, &out, now());
    out.retain(|s| !stale.contains(s));
    if !chat_move_enabled(cfg) {
        return out;
    }
    out.retain(|sid| {
        let root = oc::root_chat(&db, sid);
        oc::already_moved(cfg, &root).is_empty()
    });
    out
}

/// Drop waiting chats that are no longer actually stuck: archived chats, the hidden probe chat,
/// and any chat whose latest message is no longer a free-limit idle row (for example because the
/// user or a previous 'continue' already moved it on). This is what prevents duplicate resumes.
fn sync_pending(cfg: &Cfg, st: &mut State) -> usize {
    if pending_empty(st) {
        return 0;
    }
    let db = oc::db_path(cfg);
    let ours: HashSet<String> = probe::test_chats(cfg).into_iter().collect();
    let keys = pending_keys(st);
    let archived = archived_chats(cfg, &keys);
    let mut removed = 0usize;
    let t = now();
    for sid in keys {
        let inflight = t - resumed_get(st, &sid) < 90.0;
        if ours.contains(&sid) || archived.contains(&sid) || (!oc::needs_resume(&db, &sid) && !inflight) {
            pending_remove(st, &sid);
            removed += 1;
        }
    }
    if pending_empty(st) {
        clear_probe_unknown(st);
        st.remove("probe_spent");
        st.remove("next_address_at");
    }
    if removed > 0 {
        save_state(cfg, st);
    }
    removed
}

fn resumable(cfg: &Cfg, st: &State) -> Vec<String> {
    let last_hop = gf(st, "last_ok_hop");
    let db = oc::db_path(cfg);
    let ours: HashSet<String> = probe::test_chats(cfg).into_iter().collect();
    let mut sids: Vec<String> = Vec::new();
    for sid in pending_keys(st) {
        if ours.contains(&sid) {
            continue;
        }
        if resumed_get(st, &sid) >= last_hop && last_hop > 0.0 {
            continue;
        }
        if !oc::needs_resume(&db, &sid) {
            continue;
        }
        sids.push(sid);
    }
    let archived = archived_chats(cfg, &sids);
    let stale = stale_chats(cfg, &sids, now());
    sids.into_iter().filter(|s| !archived.contains(s) && !stale.contains(s)).collect()
}

fn prune(st: &mut State) {
    let cutoff = now() - PENDING_MAX_AGE;
    for key in ["pending", "resumed"] {
        let kept: Map<String, Value> = st
            .get(key)
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| v.as_f64().unwrap_or(0.0) >= cutoff)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        st.insert(key.to_string(), Value::Object(kept));
    }
}

// ------------------------------------------------------------------ free-limit reset time

fn free_limit_back(cfg: &Cfg, now: f64) -> (f64, f64) {
    let db = oc::db_path(cfg);
    if db.is_file() {
        if let Ok(rows) = sqlite::query(
            &db.to_string_lossy(),
            "SELECT time_created, data FROM session_message WHERE data LIKE '%provider.free-limit%' ORDER BY time_created DESC LIMIT 5",
            &[],
        ) {
            for r in rows {
                let created: f64 = sqlite::col_str(&r, 0).trim().parse().unwrap_or(0.0);
                let data: Value = serde_json::from_str(&sqlite::col_str(&r, 1)).unwrap_or(Value::Null);
                let err = data.get("error").cloned().unwrap_or(Value::Null);
                let ms = err
                    .get("retryAfterMs")
                    .or_else(|| data.get("retryAfterMs"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let at = created / 1000.0 + ms / 1000.0;
                if ms > 0.0 && now < at && at < now + 26.0 * 3600.0 {
                    return (at, 0.0);
                }
            }
        }
    }
    let mut day = (now / 86400.0).floor() * 86400.0;
    if now >= day + 3600.0 {
        day += 86400.0;
    }
    (day.max(now), day + 3600.0)
}

fn used_up_line(cfg: &Cfg, now: f64) -> String {
    let (at, to) = free_limit_back(cfg, now);
    let clock = fmt_local_hhmm(at);
    let when = if to > 0.0 {
        format!("between {clock} and {}", fmt_local_hhmm(to))
    } else {
        format!("around {clock}")
    };
    format!("every address tried today is used up. OpenCode refills them {when} (your time). DeepSeek Heaven keeps trying.")
}

// ------------------------------------------------------------------ good/burnt address bookkeeping

fn count_new_ip(st: &mut State) {
    let day = next_free_reset(now()) as i64;
    if gi(st, "day_key") != day {
        set_i(st, "day_key", day);
        set_i(st, "day_hops", 0);
    }
    let n = gi(st, "day_hops") + 1;
    set_i(st, "day_hops", n);
}

fn count_good_ip(cfg: &Cfg, st: &mut State, verified: bool) {
    let hop = gf(st, "last_ok_hop");
    if gf(st, "good_hop_at") != hop {
        set_f(st, "good_hop_at", hop);
        let n = gi(st, "good_hops") + 1;
        set_i(st, "good_hops", n);
        if matches!(egress_mode(cfg).as_str(), "warp" | "clean" | "tor") {
            pacing::note_working(cfg, hop);
        }
        if !verified {
            set_f(st, "good_unverified", hop);
            return;
        }
    }
    if verified {
        st.remove("good_unverified");
    }
}

fn uncount_unverified_ip(cfg: &Cfg, st: &mut State) {
    let hop = gf(st, "good_unverified");
    if hop != 0.0 && hop == gf(st, "last_ok_hop") {
        let n = (gi(st, "good_hops") - 1).max(0);
        set_i(st, "good_hops", n);
        pacing::forget_working(cfg, hop);
        st.remove("good_unverified");
        st.remove("good_hop_at");
    }
}

fn blacklist_add(st: &mut State, addr: &str, until: Option<f64>) {
    let prefix = normalize_block(addr);
    if prefix.is_empty() {
        return;
    }
    let now = now();
    let mut entries: Vec<(String, f64)> = st
        .get("burnt_until")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_f64().map(|x| (k.clone(), x)))
                .filter(|(_, x)| *x > now)
                .collect()
        })
        .unwrap_or_default();
    let existing = entries
        .iter()
        .position(|(k, _)| *k == prefix)
        .map(|i| entries.remove(i).1)
        .unwrap_or(0.0);
    let want = until.unwrap_or(0.0);
    let expires = if want > now {
        if existing > now { existing.min(want) } else { want }
    } else if existing > now {
        existing
    } else {
        next_free_reset(now)
    };
    entries.push((prefix, expires));
    if entries.len() > BLACKLIST_MAX {
        let drop_n = entries.len() - BLACKLIST_MAX;
        entries.drain(0..drop_n);
    }
    let mut obj = Map::new();
    for (k, v) in &entries {
        obj.insert(k.clone(), json!(v));
    }
    st.insert("blacklist".into(), json!(entries.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()));
    st.insert("burnt_until".into(), Value::Object(obj));
}

fn is_burnt(st: &State, addr: &str) -> bool {
    let prefix = normalize_block(addr);
    if prefix.is_empty() {
        return false;
    }
    st.get("burnt_until")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get(&prefix))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        > now()
}

fn ip_known_spent(st: &State) -> bool {
    let spent = gf(st, "probe_spent");
    spent != 0.0 && spent == gf(st, "last_ok_hop")
}

fn reset_mode_counters(st: &mut State, mode: &str) {
    for key in [
        "backoff_until",
        "failed_hops",
        "hop_counted",
        "pause_started",
        "probe_spent",
        "next_address_at",
        "tor_dry_rounds",
        "wait_back_until",
        "wait_back_hop",
        "hops_max",
        "last_ok_hop",
        "last_hop",
        "custom_reconnect",
        "probe_unknown_at",
        "probe_unknown_tries",
        "probe_unknown_hop",
    ] {
        st.remove(key);
    }
    if mode == "warp" {
        st.remove("auto_tor_at");
    }
}

// ------------------------------------------------------------------ wall & pause

fn hops_max(cfg: &Cfg, mode: &str) -> i64 {
    if matches!(mode, "warp" | "clean") && auto_tor_enabled(cfg) && tor_available(cfg).0 {
        TOR_EARLY_AT
    } else {
        FAILED_HOPS_MAX
    }
}

fn note_wall(cfg: &Cfg, st: &mut State, now: i64) -> bool {
    let mut backoff_until = gi(st, "backoff_until");
    if backoff_until != 0 && now >= backoff_until {
        set_i(st, "backoff_until", 0);
        set_i(st, "failed_hops", 0);
        append_log(
            &cfg.guard_log_file,
            "rotation pause is over — trying again on the next limit",
        );
        backoff_until = 0;
    }
    if backoff_until != 0 && now < backoff_until {
        if now - gi(st, "backoff_logged") >= 60 {
            set_i(st, "backoff_logged", now);
            save_state(cfg, st);
            let left = ((backoff_until - now) / 60).max(0);
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "limit seen again, but auto-rotation is paused for ~{left} more min (new IPs kept hitting the limit immediately)"
                ),
            );
        }
        return true;
    }

    let mode = egress_mode(cfg);
    let hmax = if mode == "custom" { CUSTOM_RETRIES_MAX } else { hops_max(cfg, &mode) };
    set_i(st, "hops_max", hmax);
    let last_hop = gi(st, "last_ok_hop");
    if last_hop != 0 && now - last_hop <= REWALL_SECONDS {
        if gi(st, "hop_counted") != last_hop {
            set_i(st, "hop_counted", last_hop);
            let failed = gi(st, "failed_hops") + 1;
            set_i(st, "failed_hops", failed);
            if mode == "custom" {
                if let Some(obj) = st.get_mut("custom_reconnect").and_then(|v| v.as_object_mut()) {
                    obj.insert("status".into(), json!("limited"));
                }
            }
            uncount_unverified_ip(cfg, st);
            append_log(
                &cfg.guard_log_file,
                &format!("limit came back {}s after the last IP change (failed attempt {failed} of {hmax})", now - last_hop),
            );
        }
    } else if last_hop != 0 {
        set_i(st, "failed_hops", 0);
    }

    let failed = gi(st, "failed_hops");
    if failed >= hmax {
        set_i(st, "backoff_until", now + BACKOFF_SECONDS);
        set_i(st, "backoff_logged", now);
        set_i(st, "pause_started", now);
        if mode == "custom" {
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "custom proxy: OpenCode still reports the free limit after {hmax} reconnects; waiting {} min before retrying",
                    BACKOFF_SECONDS / 60
                ),
            );
        } else if hmax < FAILED_HOPS_MAX {
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "the last {hmax} new WARP addresses were already used up and Tor is ready — switching to Tor now instead of trying more WARP addresses"
                ),
            );
        } else {
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "pausing auto-rotation for {} min: the last {hmax} new addresses hit the limit again immediately. It will try one more address by itself after that; you can also press 'New IP now' or try Tor now.",
                    BACKOFF_SECONDS / 60
                ),
            );
            let line = used_up_line(cfg, now as f64);
            append_log(&cfg.guard_log_file, &line);
        }
    }
    save_state(cfg, st);
    now < gi(st, "backoff_until")
}

fn end_pause(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, now: i64) -> bool {
    let backoff = gi(st, "backoff_until");
    if backoff == 0 || now < backoff {
        return false;
    }
    set_i(st, "backoff_until", 0);
    set_i(st, "failed_hops", 0);
    set_i(st, "backoff_logged", 0);
    set_i(st, "hop_counted", 0);
    save_state(cfg, st);
    append_log(&cfg.guard_log_file, "rotation pause is over");
    sync_pending(cfg, st);
    if pending_empty(st) {
        save_state(cfg, st);
        return false;
    }
    append_log(
        &cfg.guard_log_file,
        &format!("trying a fresh IP for {} chat(s) that are still waiting", pending_keys(st).len()),
    );
    rotate(cfg, st, warp_bin, false, true);
    true
}

fn retry_waiting_address(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, now: i64) {
    let retry_at = gi(st, "next_address_at");
    if retry_at == 0 || now < retry_at {
        return;
    }
    if pending_empty(st) {
        st.remove("next_address_at");
        save_state(cfg, st);
    } else if now >= gi(st, "backoff_until") {
        rotate(cfg, st, warp_bin, false, true);
    }
}

fn forget_stale_waiting(cfg: &Cfg, st: &mut State, now: i64) {
    static LAST_CHECK: OnceLock<Mutex<f64>> = OnceLock::new();
    let lock = LAST_CHECK.get_or_init(|| Mutex::new(0.0));
    if pending_empty(st) {
        return;
    }
    {
        let mut last = lock.lock().unwrap();
        if (now as f64) - *last < 60.0 {
            return;
        }
        *last = now as f64;
    }
    let sids = pending_keys(st);
    let stale = stale_chats(cfg, &sids, now as f64);
    if stale.is_empty() {
        return;
    }
    for sid in &stale {
        pending_remove(st, sid);
    }
    if pending_empty(st) {
        st.remove("next_address_at");
        st.remove("probe_spent");
    }
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "stopped helping {} chat(s) nobody has used for {} h — no more new IPs or 'continue' for them",
            stale.len(),
            (HELP_WINDOW as i64) / 3600
        ),
    );
}

// ------------------------------------------------------------------ IP reachability + waiting for the address to come back

/// Verify the rotated exit with a zero-quota reachability check. Never sends a model request:
/// a hidden probe chat would spend the new address's small free allowance before the user's
/// own chats get their single `continue`.
fn test_ip_first(cfg: &Cfg, st: &State, _sids: &[String]) -> String {
    if !setting_bool(&cfg.settings_file, "test_ip_first", true) {
        return probe::WORKS.to_string();
    }
    let mode = egress_mode(cfg);
    heartbeat(cfg);
    let actual = warp::get_egress_ip(cfg, 8.0);
    heartbeat(cfg);
    if actual.is_empty() {
        append_log(
            &cfg.guard_log_file,
            "new address failed the lightweight reachability check — NOT sending 'continue' yet",
        );
        return probe::UNKNOWN.to_string();
    }
    let want = gs(st, "current");
    if matches!(mode.as_str(), "warp" | "clean")
        && !want.is_empty()
        && normalize_block(&actual) != normalize_block(&want)
    {
        append_log(
            &cfg.guard_log_file,
            &format!("traffic is still leaving from {actual}, not the new address {want} — NOT sending 'continue' yet"),
        );
        return probe::UNKNOWN.to_string();
    }
    append_log(
        &cfg.guard_log_file,
        &format!("new address passed the lightweight reachability check: {actual} ✓"),
    );
    probe::WORKS.to_string()
}

fn wait_for_back(cfg: &Cfg, st: &mut State) -> bool {
    let back = probe::last_back_at(cfg);
    let now = now();
    if back <= 0.0 || back - now <= 0.0 || back - now > WAIT_FOR_BACK_SECONDS {
        return false;
    }
    set_f(st, "wait_back_until", back + BACK_MARGIN_SECONDS);
    set_f(st, "wait_back_hop", gf(st, "last_ok_hop"));
    st.remove("probe_spent");
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "this address gets its free messages back in {}s — waiting for it instead of skipping it, then testing it again",
            (back - now) as i64 + 1
        ),
    );
    true
}

fn check_wait_for_back(cfg: &Cfg, st: &mut State, now: i64, sessions: &[String]) -> bool {
    let until = gf(st, "wait_back_until");
    if until == 0.0 {
        return false;
    }
    if gf(st, "wait_back_hop") != gf(st, "last_ok_hop") {
        st.remove("wait_back_until");
        st.remove("wait_back_hop");
        save_state(cfg, st);
        return false;
    }
    if !sessions.is_empty() {
        for sid in sessions {
            pending_add(st, sid, now);
        }
        save_state(cfg, st);
    }
    if (now as f64) < until {
        return true;
    }
    st.remove("wait_back_until");
    st.remove("wait_back_hop");
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        "the address should have its free messages back now — testing it again",
    );
    dispatch_auto_resume(cfg, st);
    true
}

// ------------------------------------------------------------------ auto-resume dispatch

fn dispatch_auto_resume(cfg: &Cfg, st: &mut State) {
    let mode = egress_mode(cfg);
    if mode == "vpn" {
        return;
    }
    let _ = oc::clear_opencode_free_limit();
    sync_pending(cfg, st);
    let sids = resumable(cfg, st);
    if sids.is_empty() {
        save_state(cfg, st);
        return;
    }
    if !auto_resume_enabled(cfg) {
        count_good_ip(cfg, st, false);
        prune(st);
        save_state(cfg, st);
        return;
    }
    thread::sleep(Duration::from_secs(3));
    let verified = mode != "custom";
    let verdict = if verified {
        test_ip_first(cfg, st, &sids)
    } else {
        probe::WORKS.to_string()
    };
    if verdict == probe::SPENT {
        clear_probe_unknown(st);
        if wait_for_back(cfg, st) {
            return;
        }
        let back = probe::last_back_at(cfg);
        let cur = gs(st, "current");
        blacklist_add(st, &cur, if back > 0.0 { Some(back) } else { None });
        append_log(&cfg.guard_log_file, "trying the next address");
        set_f(st, "probe_spent", gf(st, "last_ok_hop"));
        save_state(cfg, st);
        return;
    }
    if verdict != probe::WORKS {
        // No confirmation that this address can answer. Never blind-send 'continue'
        // on it: retry the reachability check with backoff, then move on without resuming.
        let tries = gi(st, "probe_unknown_tries") + 1;
        let t = now_i();
        if tries >= PROBE_RETRY_MAX_TRIES {
            append_log(
                &cfg.guard_log_file,
                &format!("still couldn't confirm this address after {tries} checks — moving to another address without sending 'continue'"),
            );
            clear_probe_unknown(st);
            set_f(st, "probe_spent", gf(st, "last_ok_hop"));
            save_state(cfg, st);
            return;
        }
        let delay = probe_retry_delay(tries);
        set_i(st, "probe_unknown_at", t + delay);
        set_i(st, "probe_unknown_tries", tries);
        set_f(st, "probe_unknown_hop", gf(st, "last_ok_hop"));
        save_state(cfg, st);
        append_log(
            &cfg.guard_log_file,
            &format!("checking this address again in {delay}s before sending any 'continue'"),
        );
        return;
    }
    clear_probe_unknown(st);
    if verified {
        count_good_ip(cfg, st, true);
    } else {
        count_good_ip(cfg, st, false);
    }
    let db = oc::db_path(cfg);
    let send: Vec<String> = sids.into_iter().filter(|sid| oc::needs_resume(&db, sid)).collect();
    if send.is_empty() {
        sync_pending(cfg, st);
        save_state(cfg, st);
        return;
    }
    let (ok, msg) = oc::resume_active_session(cfg, &db, Some(&send));
    let dispatch_status = if ok { "request started" } else { "request not started" };
    append_log(&cfg.guard_log_file, &format!("[auto-resume] {dispatch_status}: {msg}"));
    let t = now();
    for sid in &send {
        resumed_set(st, sid, t);
        pending_remove(st, sid);
    }
    prune(st);
    save_state(cfg, st);
}

// ------------------------------------------------------------------ chat move

fn short_id(s: &str) -> String {
    let mut out: String = s.chars().take(12).collect();
    if s.chars().count() > 12 {
        out.push('…');
    }
    out
}

fn move_limited_chats(cfg: &Cfg, st: &mut State, sessions: &[String], now: i64) -> (Vec<String>, usize) {
    if sessions.is_empty() || !chat_move_enabled(cfg) || !auto_resume_enabled(cfg) {
        return (sessions.to_vec(), 0);
    }
    let db = oc::db_path(cfg);
    let mut moves: Vec<i64> = st
        .get("chat_moves_at")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
                .filter(|t| now - *t < 3600)
                .collect()
        })
        .unwrap_or_default();
    let mut left: Vec<String> = Vec::new();
    let mut handled = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    let unique: Vec<String> = sessions.iter().filter(|s| !s.is_empty() && seen.insert((*s).clone())).cloned().collect();
    for sid in unique {
        let root = oc::root_chat(&db, &sid);
        if !oc::already_moved(cfg, &root).is_empty() {
            handled += 1;
            pending_remove(st, &sid);
            continue;
        }
        let came = oc::moved_from(cfg, &root);
        let came_at = came.as_ref().and_then(|v| v.get("at")).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let came_fresh = came.is_some() && (now as f64 - came_at) < CHAT_MOVE_FRESH;
        if came_fresh || oc::answers(&db, &root) == 0 {
            left.push(sid);
            continue;
        }
        if moves.len() >= CHAT_MOVES_PER_HOUR {
            if now - gi(st, "chat_move_cap_logged") > 600 {
                set_i(st, "chat_move_cap_logged", now);
                append_log(
                    &cfg.guard_log_file,
                    &format!(
                        "already opened {} new chats in the last hour — not opening more for now (trying a new IP instead)",
                        moves.len()
                    ),
                );
            }
            left.push(sid);
            continue;
        }
        let (new, note) = oc::move_to_new_chat(cfg, &db, &root);
        if !new.is_empty() {
            moves.push(now);
            handled += 1;
            pending_remove(st, &sid);
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "chat {} hit the free limit — opened a new chat {} that carries on with its work ✓",
                    short_id(&root),
                    short_id(&new)
                ),
            );
        } else {
            append_log(
                &cfg.guard_log_file,
                &format!("couldn't open a new chat for {}: {note} — trying a new IP", short_id(&root)),
            );
            left.push(sid);
        }
    }
    st.insert("chat_moves_at".into(), json!(moves));
    save_state(cfg, st);
    (left, handled)
}

// ------------------------------------------------------------------ auto Tor

fn tor_used_up_exits(st: &State, now: f64) -> Vec<String> {
    st.get("burnt_until")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter(|(k, v)| !k.is_empty() && !k.contains(':') && v.as_f64().unwrap_or(0.0) > now)
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn tor_skip_used_up(cfg: &Cfg, st: &State) -> usize {
    let used = tor_used_up_exits(st, now());
    let (done, _fresh, used_count) = tor::set_tor_fresh_exit_nodes(cfg, &used);
    if done {
        return used_count;
    }
    let (done, count) = tor::set_tor_exclude_exits(cfg, &used);
    if done { count } else { 0 }
}

fn switch_to_tor(cfg: &Cfg, wait: bool, auto_until: f64) -> (bool, String) {
    let mut msg = String::new();
    if wait {
        let (ok, m) = tor::start_portable_tor(cfg);
        if !ok {
            return (false, m);
        }
        msg = m;
    }
    let old = get_egress(cfg);
    let mut e = old.clone();
    e.mode = "tor".into();
    if auto_until > 0.0 {
        e.auto_tor_until = Some(auto_until);
        e.auto_tor_since = Some(now());
    } else {
        e.auto_tor_until = None;
        e.auto_tor_since = None;
    }
    save_egress(cfg, &e);
    if !wait && tor::get_active_tor_target().is_none() {
        let c2 = cfg.clone();
        thread::spawn(move || {
            let _ = tor::start_portable_tor(&c2);
        });
    }
    warp::bump_egress_epoch(cfg);
    (true, msg)
}

/// If the guard itself switched to Tor as a fallback and Tor turns out not to have a usable exit,
/// go straight back to WARP and pause rotation. Never keep looping on a broken fallback.
fn leave_broken_tor(cfg: &Cfg, st: &mut State, why: &str) -> bool {
    let e = get_egress(cfg);
    if e.mode != "tor" || e.auto_tor_until.is_none() {
        return false;
    }
    let mut ne = e.clone();
    ne.mode = "warp".into();
    ne.auto_tor_until = None;
    ne.auto_tor_since = None;
    save_egress(cfg, &ne);
    warp::bump_egress_epoch(cfg);
    let t = now_i();
    set_i(st, "backoff_until", t + BACKOFF_SECONDS);
    set_i(st, "failed_hops", FAILED_HOPS_MAX);
    set_i(st, "backoff_logged", t);
    set_i(st, "pause_started", t);
    st.remove("next_address_at");
    st.remove("auto_tor_at");
    st.remove("auto_tor_wanted");
    clear_probe_unknown(st);
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "auto Tor couldn't get a working exit ({why}) — switched back to WARP and paused rotation for {} min",
            BACKOFF_SECONDS / 60
        ),
    );
    true
}

fn pause_bad_tor_exit(cfg: &Cfg, st: &mut State, why: &str) {
    let t = now_i();
    set_i(st, "backoff_until", t + BACKOFF_SECONDS);
    set_i(st, "failed_hops", FAILED_HOPS_MAX);
    set_i(st, "backoff_logged", t);
    set_i(st, "pause_started", t);
    st.remove("next_address_at");
    clear_probe_unknown(st);
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "Tor couldn't get a working new exit ({why}) — not sending 'continue'; paused Tor rotation for {} min",
            BACKOFF_SECONDS / 60
        ),
    );
}

fn recover_bad_auto_tor(cfg: &Cfg, st: &mut State) -> bool {
    let e = get_egress(cfg);
    if e.mode != "tor" || e.auto_tor_until.is_none() {
        return false;
    }
    let usable = tor::get_active_tor_target()
        .map(|(h, p)| {
            let info = crate::warp::trace_via_socks(&h, p, 6.0);
            !info.get("ip").map(|s| s.trim().is_empty()).unwrap_or(true)
        })
        .unwrap_or(false);
    if usable {
        return false;
    }
    leave_broken_tor(cfg, st, "Tor has no usable exit")
}

fn auto_tor_back(cfg: &Cfg, st: &mut State, now: i64) -> bool {
    let e = get_egress(cfg);
    let until = e.auto_tor_until.unwrap_or(0.0);
    if e.mode != "tor" || until == 0.0 || (now as f64) < until {
        return false;
    }
    let mut new_e = e.clone();
    new_e.mode = "warp".into();
    new_e.auto_tor_until = None;
    new_e.auto_tor_since = None;
    save_egress(cfg, &new_e);
    set_i(st, "backoff_until", 0);
    set_i(st, "failed_hops", 0);
    set_i(st, "hop_counted", 0);
    set_i(st, "backoff_logged", 0);
    st.remove("auto_tor_at");
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        "the free limit has reset for the day, so DeepSeek Heaven switched back from Tor to WARP (it had switched to Tor by itself)",
    );
    true
}

fn auto_tor_when_ready(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, now: i64) -> bool {
    let wanted = gi(st, "auto_tor_wanted");
    if wanted == 0 {
        return false;
    }
    if now - wanted > TOR_WAIT_MAX || now >= gi(st, "backoff_until") {
        st.remove("auto_tor_wanted");
        save_state(cfg, st);
        return false;
    }
    if tor_downloading() || !tor_available(cfg).0 {
        return false;
    }
    st.remove("auto_tor_wanted");
    save_state(cfg, st);
    auto_tor(cfg, st, warp_bin, now, &[], true)
}

fn auto_tor(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, now: i64, sessions: &[String], waited: bool) -> bool {
    if (!waited && gi(st, "pause_started") != now) || now >= gi(st, "backoff_until") {
        return false;
    }
    if !matches!(egress_mode(cfg).as_str(), "warp" | "clean") {
        return false;
    }
    if !auto_tor_enabled(cfg) {
        append_log(&cfg.guard_log_file, "not switching to Tor by itself: that setting is off in the app");
        return false;
    }
    let (ok, why) = tor_available(cfg);
    if !ok {
        for sid in sessions {
            pending_add(st, sid, now);
        }
        prefetch_tor(cfg, "WARP's addresses are used up");
        let (downloading, dl_msg) = tor_dl().lock().map(|d| (d.downloading, d.msg.clone())).unwrap_or((false, String::new()));
        if downloading {
            set_i(st, "auto_tor_wanted", now);
            save_state(cfg, st);
            append_log(
                &cfg.guard_log_file,
                "WARP's addresses are used up and Tor is still downloading — DeepSeek Heaven switches to Tor by itself as soon as it's ready",
            );
        } else {
            save_state(cfg, st);
            let reason = if dl_msg.is_empty() { why } else { dl_msg };
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "WARP's addresses are used up, but DeepSeek Heaven can't switch to Tor by itself: {reason}. Waiting instead; 'Try Tor' in the app sets it up."
                ),
            );
        }
        return false;
    }
    let wait_until = pacing::next_address_at(cfg, "tor", now);
    if wait_until != 0 {
        for sid in sessions {
            pending_add(st, sid, now);
        }
        if !pending_empty(st) {
            set_i(st, "next_address_at", wait_until.min(now + 60));
        }
        save_state(cfg, st);
        return false;
    }
    activate_auto_tor(cfg, st, warp_bin, now, sessions)
}

fn activate_auto_tor(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, now: i64, sessions: &[String]) -> bool {
    let until = next_free_reset(now as f64);
    let back_at = fmt_local_hhmm(until);
    let failed = if gi(st, "failed_hops") != 0 { gi(st, "failed_hops") } else { FAILED_HOPS_MAX };
    append_log(
        &cfg.guard_log_file,
        &format!(
            "WARP's shared addresses are used up right now ({failed} in a row hit the limit) — switching to Tor by itself instead of pausing. It goes back to WARP after the daily reset ({back_at})."
        ),
    );
    let backoff_until = gi(st, "backoff_until");
    set_i(st, "backoff_until", 0);
    set_i(st, "failed_hops", 0);
    set_i(st, "hop_counted", 0);
    set_i(st, "backoff_logged", 0);
    for sid in sessions {
        pending_add(st, sid, now);
    }
    save_state(cfg, st);
    heartbeat(cfg);
    arm_rotation_gate(cfg, st, "Free limit reached - switching to Tor for a new IP");
    let (switched, msg) = switch_to_tor(cfg, true, until);
    heartbeat(cfg);
    if !switched {
        release_gate(cfg, "Tor switch failed");
        let t = now_i();
        set_i(st, "backoff_until", backoff_until.max(t + 60));
        set_i(st, "failed_hops", FAILED_HOPS_MAX);
        set_i(st, "backoff_logged", t);
        save_state(cfg, st);
        append_log(
            &cfg.guard_log_file,
            &format!("couldn't start Tor ({msg}) — staying on WARP and waiting instead"),
        );
        return false;
    }
    set_i(st, "auto_tor_at", now_i());
    st.remove("next_address_at");
    save_state(cfg, st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "switched to Tor by itself ({}) — getting a Tor address and sending 'continue'",
            if msg.is_empty() { "Tor is running" } else { &msg }
        ),
    );
    rotate_connection(cfg, st, warp_bin, "tor", true, true);
    true
}

// ------------------------------------------------------------------ rotation

fn rotate(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, fresh: bool, resume: bool) {
    let mode = egress_mode(cfg);
    let now = now_i();
    let wait_until = pacing::next_address_at(cfg, &mode, now);
    if wait_until != 0 {
        if gi(st, "pace_logged") != wait_until {
            set_i(st, "pace_logged", wait_until);
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "next new address in ~{} min (spreading use of the shared addresses)",
                    ((wait_until - now + 59) / 60).max(1)
                ),
            );
        }
        if resume && !pending_empty(st) {
            set_i(st, "next_address_at", wait_until.min(now + 60));
        }
        save_state(cfg, st);
        return;
    }
    if st.remove("next_address_at").is_some() {
        save_state(cfg, st);
    }
    rotate_connection(cfg, st, warp_bin, &mode, fresh, resume);
}

fn rotate_connection(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, mode: &str, fresh: bool, resume: bool) {
    use crate::warp::trace_via_socks;
    let mut now = now_i();
    clear_probe_unknown(st);
    heartbeat(cfg);
    let mut gate = RotationGate::arm(cfg);

    // 1. Tor Network mode: new circuit, skipping exits already used up today.
    if mode == "tor" {
        let target = tor::get_active_tor_target();
        let old_ip = target
            .as_ref()
            .map(|(h, p)| trace_via_socks(h, *p, 6.0).get("ip").cloned().unwrap_or_default())
            .unwrap_or_default();
        if fresh {
            append_log(
                &cfg.guard_log_file,
                &format!("now on Tor (exit {}) — new circuit", if old_ip.is_empty() { "?" } else { &old_ip }),
            );
        } else {
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "wall detected in Tor mode (exit {}) — new circuit",
                    if old_ip.is_empty() { "?" } else { &old_ip }
                ),
            );
        }
        if !old_ip.is_empty() && !fresh {
            blacklist_add(st, &old_ip, None);
        }
        if tor::is_portable_tor_running(cfg) {
            for _ in 0..10 {
                if tor::owns_tor_control(cfg) {
                    break;
                }
                thread::sleep(Duration::from_millis(1500));
            }
        }
        let mut skipped = tor_skip_used_up(cfg, st);
        let mut new_ip = String::new();
        let mut msg = String::new();
        let mut burnt_exit = false;
        for attempt in 1..=TOR_TRIES {
            heartbeat(cfg);
            let (_ok, m) = tor::rotate_tor_circuit(cfg, true);
            msg = m;
            let target = tor::get_active_tor_target();
            new_ip = target
                .as_ref()
                .map(|(h, p)| trace_via_socks(h, *p, 6.0).get("ip").cloned().unwrap_or_default())
                .unwrap_or_default();
            if new_ip.is_empty() && skipped > 0 {
                append_log(
                    &cfg.guard_log_file,
                    &format!(
                        "Tor found no working exit while skipping {skipped} used-up ones — letting it use all exits again"
                    ),
                );
                tor::clear_tor_exit_pin(cfg);
                tor::clear_tor_exclude_exits(cfg);
                skipped = 0;
                let target = tor::get_active_tor_target();
                new_ip = target
                    .as_ref()
                    .map(|(h, p)| trace_via_socks(h, *p, 6.0).get("ip").cloned().unwrap_or_default())
                    .unwrap_or_default();
            }
            burnt_exit = !new_ip.is_empty() && is_burnt(st, &new_ip);
            if new_ip.is_empty() || (!burnt_exit && new_ip != old_ip) {
                break;
            }
            append_log(
                &cfg.guard_log_file,
                &format!("try {attempt}: Tor exit {new_ip} was already used up today — another one"),
            );
            if attempt < TOR_TRIES {
                thread::sleep(Duration::from_secs(10));
            }
        }
        if new_ip.is_empty() || (!old_ip.is_empty() && new_ip == old_ip) {
            let why = if new_ip.is_empty() {
                "no usable exit".to_string()
            } else {
                format!("kept the same exit {new_ip}")
            };
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "Tor rotation #{try_note}: {why} — not sending 'continue'",
                    try_note = gi(st, "hops") + 1
                ),
            );
            if !leave_broken_tor(cfg, st, &why) {
                pause_bad_tor_exit(cfg, st, &why);
            }
            return;
        }
        warp::bump_egress_epoch(cfg);
        now = now_i();
        set_i(st, "last_hop", now);
        let hops = gi(st, "hops") + 1;
        set_i(st, "hops", hops);
        count_new_ip(st);
        if !new_ip.is_empty() {
            set_s(st, "current", &new_ip);
        }
        let skip_note = if skipped > 0 { format!(" — skipped {skipped} used-up exits") } else { String::new() };
        append_log(
            &cfg.guard_log_file,
            &format!(
                "Tor rotated #{hops}: {} -> {} ({msg}){skip_note}",
                if old_ip.is_empty() { "?" } else { &old_ip },
                if new_ip.is_empty() { "?" } else { &new_ip }
            ),
        );
        if burnt_exit {
            let dry = gi(st, "tor_dry_rounds") + 1;
            set_i(st, "tor_dry_rounds", dry);
            set_f(st, "last_ok_hop", now as f64);
            if dry >= 3 {
                let t = now_i();
                set_i(st, "backoff_until", t + BACKOFF_SECONDS);
                set_i(st, "backoff_logged", now);
                set_i(st, "pause_started", now);
                st.remove("next_address_at");
                set_i(st, "tor_dry_rounds", 0);
                save_state(cfg, st);
                append_log(
                    &cfg.guard_log_file,
                    &format!(
                        "Tor: {dry} rounds in a row only found used-up exits — pausing auto-rotation for {} min. {}",
                        BACKOFF_SECONDS / 60,
                        used_up_line(cfg, t as f64)
                    ),
                );
            } else {
                set_i(st, "next_address_at", now + HUNT_GAP_SECONDS);
                save_state(cfg, st);
                append_log(
                    &cfg.guard_log_file,
                    &format!(
                        "Tor: every new exit was already used up today — not sending 'continue' on it; trying again in {HUNT_GAP_SECONDS}s"
                    ),
                );
            }
            return;
        }
        st.remove("tor_dry_rounds");
        set_f(st, "last_ok_hop", now as f64);
        save_state(cfg, st);
        gate.applied(&new_ip);
        dispatch_auto_resume(cfg, st);
        return;
    }

    if mode == "vpn" {
        return;
    }

    // 3. Custom proxy pool: advance to the next proxy node.
    if mode == "custom" {
        append_log(
            &cfg.guard_log_file,
            "wall detected in Custom Proxy mode — requesting a fresh connection",
        );
        st.insert("custom_reconnect".into(), json!({"at": now, "status": "connecting"}));
        save_state(cfg, st);
        let e = get_egress(cfg);
        let entries = crate::proxy::parse_proxy_entries(&e.custom_proxy);
        let mut msg = "Reconnecting through your proxy. Check your OpenCode chat.".to_string();
        let mut ok = true;
        if entries.is_empty() {
            ok = false;
            msg = "Save your proxy in My own proxy first.".to_string();
        } else if entries.len() > 1 {
            let total = entries.len();
            let cur = fs::read_to_string(&cfg.proxy_index_file)
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0)
                % total;
            let new_idx = (cur + 1) % total;
            let _ = fs::write(&cfg.proxy_index_file, new_idx.to_string());
            let en = &entries[new_idx];
            let label = if en.host.contains(':') { format!("[{}]:{}", en.host, en.port) } else { format!("{}:{}", en.host, en.port) };
            msg = format!("Switched to proxy #{}/{}: {label}", new_idx + 1, total);
        }
        if !ok {
            if let Some(obj) = st.get_mut("custom_reconnect").and_then(|v| v.as_object_mut()) {
                obj.insert("status".into(), json!("failed"));
            }
            set_i(st, "last_hop", now);
            save_state(cfg, st);
            append_log(&cfg.guard_log_file, &format!("Custom proxy reconnect skipped: {msg}"));
            return;
        }
        warp::bump_egress_epoch(cfg);
        set_i(st, "last_hop", now);
        let hops = gi(st, "hops") + 1;
        set_i(st, "hops", hops);
        save_state(cfg, st);
        append_log(&cfg.guard_log_file, &format!("Custom proxy reconnect #{hops}: {msg}"));
        set_f(st, "last_ok_hop", now as f64);
        gate.applied(&msg);
        dispatch_auto_resume(cfg, st);
        return;
    }

    // 4. WARP / Clean Endpoint mode: rotate the IPv6 /64 subnet.
    let Some(wb) = warp_bin else {
        append_log(
            &cfg.guard_log_file,
            "wall detected but warp-cli is not installed for WARP rotation",
        );
        return;
    };
    let mut old_v6 = warp::get_egress_ip(cfg, 8.0);
    if old_v6.is_empty() {
        old_v6 = crate::net::get_warp_local_v6().unwrap_or_default();
    }
    let old_prefix = normalize_block(&old_v6);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "wall detected — rotating WARP /64 (was: {})",
            if old_v6.is_empty() { "?" } else { &old_v6 }
        ),
    );
    blacklist_add(st, &old_v6, None);
    save_state(cfg, st);

    let mut new_v6 = String::new();
    warp::set_keeper_pause(cfg, "deepseek-heaven-guard", 300);
    for attempt in 1..=MAX_HOP_TRIES {
        heartbeat(cfg);
        let cand = hop_once(cfg, wb);
        if cand.is_empty() {
            if warp_path_leaking(cfg, 60.0) {
                append_log(
                    &cfg.guard_log_file,
                    &format!(
                        "try {attempt}: WARP is connected but traffic leaves with your own IP — not rotating further; OpenCode stays blocked until WARP is repaired"
                    ),
                );
                break;
            }
            append_log(&cfg.guard_log_file, &format!("try {attempt}: tunnel repair failed"));
            continue;
        }
        if !old_prefix.is_empty() && normalize_block(&cand) == old_prefix {
            append_log(
                &cfg.guard_log_file,
                &format!("try {attempt}: WARP returned the same address again ({cand}) — not a new IP"),
            );
            continue;
        }
        if is_burnt(st, &cand) {
            append_log(
                &cfg.guard_log_file,
                &format!("try {attempt}: cloudflare returned a blacklisted /64 ({cand}) — again"),
            );
            continue;
        }
        new_v6 = cand;
        break;
    }
    if new_v6.is_empty() && !warp_path_leaking(cfg, 60.0) {
        append_log(&cfg.guard_log_file, "everything blacklisted — recycling oldest block");
        let cand = hop_once(cfg, wb);
        if !cand.is_empty() {
            new_v6 = cand;
        }
    }
    warp::clear_keeper_pause(cfg);

    set_i(st, "last_hop", now);
    let same_address = !old_prefix.is_empty() && !new_v6.is_empty() && normalize_block(&new_v6) == old_prefix;
    if !new_v6.is_empty() && !same_address {
        set_s(st, "current", &new_v6);
        let hops = gi(st, "hops") + 1;
        set_i(st, "hops", hops);
        count_new_ip(st);
        save_state(cfg, st);
        append_log(
            &cfg.guard_log_file,
            &format!("rotated #{hops}: {old_v6} -> {new_v6} ✓"),
        );
        let _ = fs::write(&cfg.edge_reroll_file, now.to_string());
        set_f(st, "last_ok_hop", now as f64);
        gate.applied(&new_v6);
        if resume {
            dispatch_auto_resume(cfg, st);
        } else {
            save_state(cfg, st);
        }
    } else if same_address {
        set_f(st, "last_ok_hop", now as f64);
        set_i(st, "hop_counted", now);
        let failed = gi(st, "failed_hops") + 1;
        set_i(st, "failed_hops", failed);
        save_state(cfg, st);
        append_log(
            &cfg.guard_log_file,
            &format!("rotation ended on the same address ({new_v6}) — chat left paused instead of looping"),
        );
    } else {
        save_state(cfg, st);
        append_log(
            &cfg.guard_log_file,
            "rotation failed — keeper will keep the tunnel alive, retrying next wall",
        );
    }
}

// ------------------------------------------------------------------ log tailing

fn read_new_log_bytes(cfg: &Cfg, st: &mut State, scan: bool) -> (bool, Vec<String>) {
    if !cfg.opencode_log.is_file() {
        return (false, Vec::new());
    }
    let Ok(size) = fs::metadata(&cfg.opencode_log).map(|m| m.len()) else {
        return (false, Vec::new());
    };
    let mut offset = gi(st, "offset") as u64;
    if !scan {
        if size != offset {
            set_i(st, "offset", size as i64);
            save_state(cfg, st);
        }
        return (false, Vec::new());
    }
    if size < offset {
        offset = 0;
    }
    let delta = size.saturating_sub(offset);
    let mut wall = false;
    let mut sessions: Vec<String> = Vec::new();
    if delta > 0 && delta < MAX_READ_BYTES {
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(mut fh) = fs::File::open(&cfg.opencode_log) {
            if fh.seek(SeekFrom::Start(offset)).is_ok() {
                let mut buf = vec![0u8; delta as usize];
                if fh.read_exact(&mut buf).is_ok() {
                    let chunk = String::from_utf8_lossy(&buf);
                    let chunk_lower = chunk.to_lowercase();
                    let wall_patterns = [
                        "quotaexceeded",
                        "quota exceeded",
                        "quota_exceeded",
                        "free usage limit",
                        "free usage exceeded",
                        "rate limit exceeded",
                        "rate_limit_exceeded",
                        "429 too many requests",
                        "free-tier usage limit",
                        "too many requests",
                        "exceeded your current quota",
                        "usage limit reached",
                        "credits exhausted",
                        "status=429",
                        "status: 429",
                        "status 429",
                        "code=429",
                        "resource_exhausted",
                        "ratelimit",
                    ];
                    if wall_patterns.iter().any(|p| chunk_lower.contains(p)) {
                        let ours: HashSet<String> = probe::test_chats(cfg).into_iter().collect();
                        for line in chunk.lines() {
                            let low = line.to_lowercase();
                            if wall_patterns.iter().any(|p| low.contains(p)) {
                                let sid = oc::session_id_in(line);
                                if !sid.is_empty() && ours.contains(&sid) {
                                    continue;
                                }
                                wall = true;
                                if !sid.is_empty() && !sessions.contains(&sid) {
                                    sessions.push(sid);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    set_i(st, "offset", size as i64);
    save_state(cfg, st);
    (wall, sessions)
}

// ------------------------------------------------------------------ stuck sessions rescue

fn rescue_stuck_at_start(cfg: &Cfg, st: &mut State, warp_bin: Option<&str>, asked: bool) {
    if !auto_resume_enabled(cfg) {
        if asked {
            append_log(&cfg.guard_log_file, "auto-resume is disabled in the app — not resuming chats");
        }
        return;
    }
    let now = now_i();
    if asked {
        if now < gi(st, "backoff_until") {
            set_i(st, "backoff_until", 0);
            set_i(st, "failed_hops", 0);
            set_i(st, "backoff_logged", 0);
            set_i(st, "hop_counted", 0);
        }
    } else if now < gi(st, "backoff_until") {
        return;
    }
    let db = oc::db_path(cfg);
    let mut stuck = stuck_sessions(cfg, STUCK_LOOKBACK, 0);
    if !asked {
        stuck.retain(|sid| oc::needs_resume(&db, sid) && (now as f64) - resumed_get(st, sid) >= STARTUP_RESUME_GRACE);
    }
    if !asked && !stuck.is_empty() && now - gi(st, "last_hop") < COOLDOWN_SECONDS {
        let _ = move_limited_chats(cfg, st, &stuck, now);
        return;
    }
    if stuck.is_empty() {
        if asked {
            append_log(
                &cfg.guard_log_file,
                "asked to help chats stopped at the free limit, but none are stopped now",
            );
        }
        return;
    }
    if asked {
        append_log(
            &cfg.guard_log_file,
            &format!(
                "the user asked to help {} chat(s) stopped at the free limit — getting a new IP and sending them 'continue'",
                stuck.len()
            ),
        );
    } else {
        append_log(
            &cfg.guard_log_file,
            &format!(
                "{} chat(s) were already stuck on the free limit when the guard started — getting a new IP and sending them 'continue'",
                stuck.len()
            ),
        );
    }
    let (stuck, handled) = move_limited_chats(cfg, st, &stuck, now);
    if handled > 0 && stuck.is_empty() {
        return;
    }
    for sid in &stuck {
        pending_add(st, sid, now);
    }
    save_state(cfg, st);
    rotate(cfg, st, warp_bin, false, true);
}

// ------------------------------------------------------------------ main loop

pub fn run_guard(cfg: Cfg) -> i32 {
    struct GateCleanup<'a>(&'a Cfg);
    impl Drop for GateCleanup<'_> {
        fn drop(&mut self) {
            let _ = crate::helper::resume(self.0);
            util::rotation_gate_off(self.0);
        }
    }
    util::rotation_gate_off(&cfg);
    let _ = crate::helper::resume_stale(&cfg);
    let _gate_cleanup = GateCleanup(&cfg);
    let warp_bin = find_warp_cli();
    let mut st = load_state(&cfg);
    backfill_good_hops(&cfg, &mut st);
    // The hidden-chat IP probe is retired: it spent the new address's free messages.
    // Clear any probe/wait state left behind by an older build so it cannot trigger a
    // bogus wall or a resume loop on startup.
    for key in [
        "probe_spent",
        "probe_unknown_at",
        "probe_unknown_tries",
        "probe_unknown_hop",
        "wait_back_until",
        "wait_back_hop",
    ] {
        st.remove(key);
    }
    save_state(&cfg, &st);
    append_log(
        &cfg.guard_log_file,
        &format!(
            "guard up (poll {POLL_SECONDS}s, cooldown {COOLDOWN_SECONDS}s, warp={})",
            if warp_bin.is_some() { "found" } else { "none" }
        ),
    );
    heartbeat(&cfg);
    recover_bad_auto_tor(&cfg, &mut st);
    sync_pending(&cfg, &mut st);
    rescue_stuck_at_start(&cfg, &mut st, warp_bin.as_deref(), false);

    let mut previous_mode = egress_mode(&cfg);
    if gs(&st, "guard_mode") != previous_mode {
        reset_mode_counters(&mut st, &previous_mode);
        set_s(&mut st, "guard_mode", &previous_mode);
        save_state(&cfg, &st);
    }
    let mut idle_since: Option<f64> = None;

    loop {
        thread::sleep(Duration::from_secs(POLL_SECONDS));
        heartbeat(&cfg);
        if cfg.openhop_off_file.is_file() {
            append_log(&cfg.guard_log_file, "DeepSeek Heaven was turned off — guard stopping");
            return 0;
        }
        if !win::opencode_running() {
            if cfg.rotation_gate_file.is_file() {
                release_gate(&cfg, "OpenCode closed");
            }
            let t = now();
            match idle_since {
                None => idle_since = Some(t),
                Some(since) => {
                    if t - since >= OPENCODE_IDLE_EXIT_SECONDS {
                        append_log(
                            &cfg.guard_log_file,
                            "OpenCode is closed — guard stopping to save memory; DeepSeek Heaven's tray starts it again when OpenCode opens",
                        );
                        return 0;
                    }
                }
            }
            continue;
        }
        idle_since = None;
        let now = now_i();
        sync_pending(&cfg, &mut st);
        if util::rotation_gate_active(&cfg) && pending_empty(&st) {
            release_gate(&cfg, "no chats waiting");
        }
        let mode = egress_mode(&cfg);
        if mode != previous_mode || gs(&st, "guard_mode") != mode {
            reset_mode_counters(&mut st, &mode);
            set_s(&mut st, "guard_mode", &mode);
            previous_mode = mode.clone();
            save_state(&cfg, &st);
        }
        if mode == "vpn" {
            let _ = read_new_log_bytes(&cfg, &mut st, false);
            continue;
        }
        if gi(&st, "probe_unknown_at") > 0 {
            if pending_empty(&st) || gf(&st, "probe_unknown_hop") != gf(&st, "last_ok_hop") {
                clear_probe_unknown(&mut st);
                save_state(&cfg, &st);
            } else if now >= gi(&st, "probe_unknown_at") {
                append_log(&cfg.guard_log_file, "re-checking the current address before sending any 'continue'");
                dispatch_auto_resume(&cfg, &mut st);
                continue;
            }
        }
        if cfg.kick_file.is_file() {
            let _ = fs::remove_file(&cfg.kick_file);
            if gi(&st, "backoff_until") > now {
                append_log(&cfg.guard_log_file, "the user asked to try again now");
                set_i(&mut st, "backoff_until", now);
            }
        }
        if cfg.rescue_file.is_file() {
            let _ = fs::remove_file(&cfg.rescue_file);
            rescue_stuck_at_start(&cfg, &mut st, warp_bin.as_deref(), true);
            continue;
        }
        if cfg.newip_file.is_file() {
            let _ = fs::remove_file(&cfg.newip_file);
            set_i(&mut st, "backoff_until", 0);
            set_i(&mut st, "failed_hops", 0);
            set_i(&mut st, "last_hop", 0);
            set_i(&mut st, "last_ok_hop", 0);
            st.remove("next_address_at");
            st.remove("auto_tor_wanted");
            clear_probe_unknown(&mut st);
            save_state(&cfg, &st);
            append_log(&cfg.guard_log_file, "the user asked for a new address now");
            if matches!(mode.as_str(), "warp" | "clean" | "tor" | "custom") {
                // Only send 'continue' when chats are actually waiting; a proactive fresh IP never pings chats.
                let resume = !pending_empty(&st);
                rotate_connection(&cfg, &mut st, warp_bin.as_deref(), &mode, true, resume);
            }
            continue;
        }
        auto_tor_back(&cfg, &mut st, now);
        if auto_tor_when_ready(&cfg, &mut st, warp_bin.as_deref(), now) {
            continue;
        }
        forget_stale_waiting(&cfg, &mut st, now);
        end_pause(&cfg, &mut st, warp_bin.as_deref(), now);
        retry_waiting_address(&cfg, &mut st, warp_bin.as_deref(), now);

        let (mut wall, mut sessions) = read_new_log_bytes(&cfg, &mut st, true);
        let log_wall = wall;
        if check_wait_for_back(&cfg, &mut st, now, &sessions) {
            continue;
        }
        let mut probe_wall = ip_known_spent(&st);
        if probe_wall && !wall && pending_empty(&st) {
            st.remove("probe_spent");
            save_state(&cfg, &st);
            append_log(
                &cfg.guard_log_file,
                "no chat is waiting any more — not looking for another address",
            );
            probe_wall = false;
        }
        wall = wall || probe_wall;
        if !wall {
            continue;
        }
        if log_wall {
            // A real free-limit wall just appeared: learn this IP's capacity from its call count.
            let reset_boundary = (next_free_reset(now as f64) - 86400.0) as i64;
            let anchor = (gf(&st, "last_ok_hop") as i64).max(reset_boundary);
            if anchor > 0 {
                let calls = oc::free_model_calls_since(&cfg, anchor * 1000);
                if (50..=5000).contains(&calls) && gi(&st, "limit_est_cap") != calls {
                    set_i(&mut st, "limit_est_cap", calls);
                    save_state(&cfg, &st);
                }
            }
        }
        if !sessions.is_empty() {
            let (left, handled) = move_limited_chats(&cfg, &mut st, &sessions, now);
            sessions = left;
            if handled > 0 && sessions.is_empty() {
                continue;
            }
        }
        if note_wall(&cfg, &mut st, now) {
            st.remove("probe_spent");
            save_state(&cfg, &st);
            if cfg.rotation_gate_file.is_file() {
                release_gate(&cfg, "auto-rotation paused (backoff)");
            }
            auto_tor(&cfg, &mut st, warp_bin.as_deref(), now, &sessions, false);
            continue;
        }
        for sid in &sessions {
            pending_add(&mut st, sid, now);
        }
        save_state(&cfg, &st);
        if gi(&st, "next_address_at") != 0 {
            arm_rotation_gate(&cfg, &st, "Free limit reached - waiting for the next address");
            continue;
        }
        if gi(&st, "failed_hops") >= TOR_PREFETCH_AT {
            let why = format!("{} new WARP addresses in a row were already used up", gi(&st, "failed_hops"));
            prefetch_tor(&cfg, &why);
        }
        let last_hop = gi(&st, "last_hop");
        let age = now - last_hop;
        let hunting = gi(&st, "failed_hops") > 0 && now - gi(&st, "last_ok_hop") <= REWALL_SECONDS;
        if age >= COOLDOWN_SECONDS || (hunting && age >= HUNT_GAP_SECONDS) {
            if hunting && age < COOLDOWN_SECONDS {
                append_log(
                    &cfg.guard_log_file,
                    "that address was already used up — trying the next one right away",
                );
            }
            st.remove("probe_spent");
            rotate(&cfg, &mut st, warp_bin.as_deref(), false, true);
        } else if probe_wall {
            arm_rotation_gate(&cfg, &st, "Free limit reached - waiting to rotate");
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "that address was already used up — trying the next one in {}s",
                    (HUNT_GAP_SECONDS - age).max(1)
                ),
            );
        } else if !resumable(&cfg, &st).is_empty() {
            let n = resumable(&cfg, &st).len();
            append_log(
                &cfg.guard_log_file,
                &format!("{n} more chat(s) hit the limit around the last IP change ({age}s ago) — sending them 'continue'"),
            );
            dispatch_auto_resume(&cfg, &mut st);
        } else if !pending_empty(&st) {
            let wait = (gi(&st, "last_hop") + COOLDOWN_SECONDS + 1).max(now + 1);
            set_i(&mut st, "next_address_at", wait);
            save_state(&cfg, &st);
            arm_rotation_gate(&cfg, &st, "Free limit reached - waiting for rotation cooldown");
            append_log(
                &cfg.guard_log_file,
                &format!(
                    "wall seen but in cooldown ({age}s < {COOLDOWN_SECONDS}s) — rotating in {}s; OpenCode paused",
                    (wait - now).max(1)
                ),
            );
        } else {
            append_log(
                &cfg.guard_log_file,
                &format!("wall seen but in cooldown ({age}s < {COOLDOWN_SECONDS}s) — waiting"),
            );
        }
    }
}

/// Standalone guard process (`--guard`): own mutex, honours the master off switch.
pub fn run_guard_standalone(cfg: Cfg) -> i32 {
    if cfg.openhop_off_file.is_file() {
        return 0;
    }
    if !win::acquire_single_instance("deepseek-heaven-Guard") {
        return 0;
    }
    run_guard(cfg)
}

/// Test hook: reveal state path used by the UI/status helpers.
pub fn state_summary(cfg: &Cfg) -> HashMap<String, Value> {
    let st = load_state(cfg);
    let mut out = HashMap::new();
    for k in [
        "current",
        "hops",
        "good_hops",
        "failed_hops",
        "backoff_until",
        "last_ok_hop",
        "last_hop",
        "day_hops",
        "day_key",
        "limit_est_cap",
        "next_address_at",
    ] {
        if let Some(v) = st.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    out
}
