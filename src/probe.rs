//! Test a new IP in DeepSeek Heaven's own hidden test chat before sending 'continue' to the user's chats.

use serde_json::{Map, Value};
use std::fs;
use std::thread;
use std::time::Duration;

use crate::oc;
use crate::sqlite;
use crate::util::{fmt_local_hhmm, now, read_json, write_json, Cfg};
use crate::warp::utc_day;

pub const WORKS: &str = "works";
pub const SPENT: &str = "spent";
pub const UNKNOWN: &str = "unknown";

const TITLE: &str = "DeepSeek Heaven · IP test";
const MESSAGE: &str = "hola (DeepSeek Heaven IP test: reply only with OK)";
const MAX_MESSAGES: i64 = 40;
const SAME_BACK_SECONDS: f64 = 5.0;

fn load(cfg: &Cfg) -> Map<String, Value> {
    read_json(&cfg.ip_probe_file)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(cfg: &Cfg, st: &Map<String, Value>) {
    write_json(&cfg.ip_probe_file, &Value::Object(st.clone()));
}

pub fn test_chats(cfg: &Cfg) -> Vec<String> {
    load(cfg)
        .get("recent")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

pub fn last_back_at(cfg: &Cfg) -> f64 {
    load(cfg)
        .get("last_spent")
        .and_then(|v| v.get("back_at"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn last_seq(db: &std::path::Path, sid: &str) -> i64 {
    if sid.is_empty() || !db.is_file() {
        return -1;
    }
    match sqlite::query(
        &db.to_string_lossy(),
        "SELECT MAX(seq) FROM session_message WHERE session_id = ?",
        &[sid],
    ) {
        Ok(rows) if !rows.is_empty() => {
            let v = sqlite::col_str(&rows[0], 0);
            let v = v.trim();
            if v.is_empty() { -1 } else { v.parse::<i64>().unwrap_or(-1) }
        }
        _ => -1,
    }
}

/// (verdict, back_at, note) from the first answer row after since_ms / after_seq, or None.
fn answer(db: &std::path::Path, sid: &str, since_ms: f64, after_seq: i64) -> Option<(String, f64, String)> {
    if sid.is_empty() || !db.is_file() {
        return None;
    }
    let since = (since_ms as i64).to_string();
    let after = after_seq.to_string();
    let rows = sqlite::query(
        &db.to_string_lossy(),
        "SELECT time_created, data FROM session_message WHERE session_id = ? AND type = 'assistant' \
         AND time_created >= ? AND seq > ? ORDER BY seq",
        &[sid, &since, &after],
    )
    .ok()?;
    for row in rows {
        let created: f64 = sqlite::col_str(&row, 0).trim().parse().unwrap_or(0.0);
        let data = sqlite::col_str(&row, 1);
        let d: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        let err = d.get("error").cloned().unwrap_or(Value::Null);
        if truthy(&err) {
            let etype = err
                .get("type")
                .and_then(|v| v.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("");
            if etype == "provider.free-limit" {
                let ms = err
                    .get("retryAfterMs")
                    .and_then(|v| v.as_f64())
                    .or_else(|| d.get("retryAfterMs").and_then(|v| v.as_f64()))
                    .unwrap_or(0.0);
                let back = if ms > 0.0 { (created + ms) / 1000.0 } else { 0.0 };
                return Some((SPENT.to_string(), back, String::new()));
            }
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let note = if !etype.is_empty() {
                etype.to_string()
            } else if !msg.is_empty() {
                msg.to_string()
            } else {
                "another error".to_string()
            };
            let note: String = note.chars().take(120).collect();
            return Some((UNKNOWN.to_string(), 0.0, note));
        }
        let has_content = match d.get("content") {
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            _ => false,
        };
        let out_tokens = d
            .get("tokens")
            .and_then(|t| t.get("output"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if has_content || out_tokens > 0.0 {
            return Some((WORKS.to_string(), 0.0, String::new()));
        }
    }
    None
}

/// Send the test message through the new IP. Returns (WORKS | SPENT | UNKNOWN, plain-words note).
pub fn check_ip(cfg: &Cfg, model: &str, ip: &str, wait: f64) -> (String, String) {
    if model.is_empty() {
        return (UNKNOWN.to_string(), "no model to test with".to_string());
    }
    if oc::find_opencode_cli(cfg).is_none() {
        return (UNKNOWN.to_string(), "OpenCode CLI not found".to_string());
    }
    let db = oc::db_path(cfg);
    let mut st = load(cfg);
    let day = utc_day(now());
    let mut sid = st.get("sid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let st_model = st.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let st_day = st.get("day").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let count = st.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
    let drop_flag = st.get("drop").and_then(|v| v.as_bool()).unwrap_or(false);
    if sid.is_empty() || st_model != model || st_day != day || count >= MAX_MESSAGES || drop_flag {
        sid.clear();
    }
    if fs::create_dir_all(&cfg.ip_probe_dir).is_err() {
        return (UNKNOWN.to_string(), "can't make the test chat's folder".to_string());
    }

    let mut args: Vec<String> = vec![
        "run".into(),
        "--format".into(),
        "json".into(),
        "--model".into(),
        model.to_string(),
    ];
    if !sid.is_empty() {
        args.push("--session".into());
        args.push(sid.clone());
    } else {
        args.push("--archived".into());
        args.push("--title".into());
        args.push(TITLE.to_string());
    }
    args.push(MESSAGE.to_string());

    let after_seq = last_seq(&db, &sid);
    let since_ms = now() * 1000.0 - 1500.0;
    let _ = fs::remove_file(&cfg.ip_probe_log);
    let mut child = match oc::spawn_cli(cfg, &args, Some(&cfg.ip_probe_dir), &cfg.ip_probe_log, &[]) {
        Ok(c) => c,
        Err(e) => return (UNKNOWN.to_string(), format!("couldn't start OpenCode: {e}")),
    };

    let mut found: Option<(String, f64, String)> = None;
    let mut ended_at = 0.0f64;
    let deadline = now() + wait;
    let mut dropped = drop_flag;
    while now() < deadline {
        thread::sleep(Duration::from_secs(1));
        if sid.is_empty() {
            let got = oc::extract_session_from_log(&cfg.ip_probe_log);
            if !got.is_empty() {
                sid = got;
                st.insert("sid".into(), Value::String(sid.clone()));
                st.insert("model".into(), Value::String(model.to_string()));
                st.insert("day".into(), Value::String(day.clone()));
                st.insert("count".into(), Value::Number(0.into()));
                st.insert("drop".into(), Value::Bool(false));
                dropped = false;
                let mut recent = vec![Value::String(sid.clone())];
                if let Some(old) = st.get("recent").and_then(|v| v.as_array()) {
                    for x in old {
                        if x.as_str() != Some(sid.as_str()) && recent.len() < 5 {
                            recent.push(x.clone());
                        }
                    }
                }
                st.insert("recent".into(), Value::Array(recent));
                save(cfg, &st);
            }
        }
        found = answer(&db, &sid, since_ms, after_seq);
        if found.is_some() {
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            if ended_at == 0.0 {
                ended_at = now();
            }
            if now() - ended_at > 3.0 {
                break;
            }
        }
    }
    let still_running = child.try_wait().ok().flatten().is_none();
    let _ = child.kill();

    // Persist the current chat fields + message count.
    let mut st = load(cfg);
    st.insert("sid".into(), Value::String(sid.clone()));
    st.insert("model".into(), Value::String(model.to_string()));
    st.insert("day".into(), Value::String(day));
    st.insert("drop".into(), Value::Bool(dropped));
    let c = st.get("count").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
    st.insert("count".into(), Value::Number(c.into()));

    let Some((verdict, back_at, note)) = found else {
        save(cfg, &st);
        let tail = fs::read_to_string(&cfg.ip_probe_log).unwrap_or_default();
        let last_line = tail.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).last().unwrap_or("").to_string();
        let msg = if still_running || last_line.is_empty() {
            "no answer in time".to_string()
        } else {
            last_line.chars().take(160).collect()
        };
        return (UNKNOWN.to_string(), msg);
    };

    if verdict == SPENT {
        let last = st.get("last_spent").cloned().unwrap_or(Value::Null);
        let last_ip = last.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        let last_back = last.get("back_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if !ip.is_empty() && !last_ip.is_empty() && last_ip != ip && back_at > 0.0 && last_back > 0.0
            && (last_back - back_at).abs() <= SAME_BACK_SECONDS
        {
            st.insert("drop".into(), Value::Bool(true));
            st.remove("last_spent");
            save(cfg, &st);
            return (UNKNOWN.to_string(), "the test chat itself is limited (a new one is made next time)".to_string());
        }
        st.insert(
            "last_spent".into(),
            serde_json::json!({"ip": ip, "back_at": back_at}),
        );
        save(cfg, &st);
        let clock = if back_at > 0.0 { fmt_local_hhmm(back_at) } else { "?".to_string() };
        return (SPENT.to_string(), format!("its free messages are used up (back around {clock})"));
    }
    st.remove("last_spent");
    save(cfg, &st);
    let note = if note.is_empty() && verdict == WORKS { "it answered".to_string() } else { note };
    (verdict, note)
}
