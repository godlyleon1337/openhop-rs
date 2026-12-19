//! OpenCode integration: database reads, chat handoff, auto-resume ('continue') and limit clearing.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::net::proxy_env;
use crate::sqlite;
use crate::util::{append_log, now, now_i, Cfg};
use crate::win::CREATE_NO_WINDOW;

pub const TITLE: &str = "DeepSeek Heaven · IP test";
pub const CONTINUE_MSG: &str = "DeepSeek Heaven: the previous chat reached OpenCode's free limit, so the work continues here. Read the attached file and carry on from where it stopped.";

/// Default number of free-model calls one IP normally allows. Calibrated from observed walls.
pub const DEFAULT_FREE_LIMIT_CALLS: i64 = 450;

/// Count free-model assistant rows in OpenCode's DB since `since_ms` (local estimate basis).
pub fn free_model_calls_since(cfg: &Cfg, since_ms: i64) -> i64 {
    let db = db_path(cfg);
    if !db.is_file() {
        return 0;
    }
    let sql = "SELECT COUNT(*) FROM session_message WHERE type='assistant' AND time_created >= ? \
               AND data LIKE '%\"deepseek-v4.1-flash-free\"%' AND data LIKE '%\"providerID\":\"opencode\"%' \
               AND data NOT LIKE '%\"error\"%'";
    match sqlite::query(&db.to_string_lossy(), sql, &[&since_ms.to_string()]) {
        Ok(rows) => rows.first().map(|r| sqlite::col_i64(r, 0)).unwrap_or(0),
        Err(_) => 0,
    }
}

pub fn db_path(cfg: &Cfg) -> PathBuf {
    let default = cfg.opencode_data_dir.join("opencode.db");
    let mut best = default.clone();
    let mut best_t = -1.0f64;
    if let Ok(rd) = fs::read_dir(&cfg.opencode_data_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("opencode") && name.ends_with(".db")) {
                continue;
            }
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let mut t = crate::warp::unix_mtime(&p);
            let wal = p.with_file_name(format!("{name}-wal"));
            if wal.is_file() {
                t = t.max(crate::warp::unix_mtime(&wal));
            }
            if t > best_t {
                best = p;
                best_t = t;
            }
        }
    }
    best
}

pub fn find_opencode_cli(cfg: &Cfg) -> Option<String> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        cands.push(PathBuf::from(&local).join("Programs/ai.opencode.desktop/resources/opencode-cli.exe"));
        cands.push(PathBuf::from(&local).join("opencode/opencode.exe"));
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        cands.push(PathBuf::from(&home).join(".opencode/bin/opencode.exe"));
        cands.push(PathBuf::from(&home).join(".bun/bin/opencode.exe"));
    }
    let _ = cfg;
    for c in cands {
        if c.is_file() && !c.to_string_lossy().to_lowercase().ends_with("ai.opencode.desktop\\opencode.exe") {
            return Some(c.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn session_id_in(line: &str) -> String {
    let needle = "sessionID=";
    let Some(i) = line.find(needle) else { return String::new() };
    let rest = &line[i + needle.len()..];
    let rest = rest.strip_prefix("ses_").unwrap_or(rest);
    let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    if id.len() >= 8 {
        format!("ses_{id}")
    } else {
        String::new()
    }
}

pub fn parse_json(s: &str) -> Value {
    serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
}

pub fn root_chat(db: &Path, sid: &str) -> String {
    if sid.is_empty() || !db.is_file() {
        return sid.to_string();
    }
    let p = db.to_string_lossy().into_owned();
    let mut cur = sid.to_string();
    for _ in 0..10 {
        match sqlite::query(&p, "SELECT parent_id FROM session_v2 WHERE id = ?", &[&cur]) {
            Ok(rows) if !rows.is_empty() => {
                let parent = sqlite::col_str(&rows[0], 0);
                if parent.is_empty() {
                    return cur;
                }
                cur = parent;
            }
            _ => return cur,
        }
    }
    cur
}

#[derive(Clone, Debug, Default)]
pub struct ChatInfo {
    pub title: String,
    pub directory: String,
    pub agent: String,
    pub model: String,
    pub archived: bool,
}

pub fn chat_info(db: &Path, sid: &str) -> Option<ChatInfo> {
    if sid.is_empty() || !db.is_file() {
        return None;
    }
    let p = db.to_string_lossy().into_owned();
    let rows = sqlite::query(
        &p,
        "SELECT title, directory, agent, model, time_archived FROM session_v2 WHERE id = ?",
        &[sid],
    )
    .ok()?;
    let row = rows.first()?;
    let title = sqlite::col_str(row, 0);
    let directory = sqlite::col_str(row, 1);
    let agent = sqlite::col_str(row, 2);
    let model_raw = sqlite::col_str(row, 3);
    let archived = row.get(4).map(|v| v.is_some()).unwrap_or(false);
    let m = parse_json(&model_raw);
    let mut model = String::new();
    if let (Some(pid), Some(mid)) = (m.get("providerID").and_then(|v| v.as_str()), m.get("id").and_then(|v| v.as_str())) {
        model = format!("{pid}/{mid}");
        if let Some(var) = m.get("variant").and_then(|v| v.as_str()) {
            if !var.is_empty() && var != "default" {
                model.push('#');
                model.push_str(var);
            }
        }
    }
    Some(ChatInfo { title, directory, agent, model, archived })
}

pub fn answers(db: &Path, sid: &str) -> i32 {
    if sid.is_empty() || !db.is_file() {
        return -1;
    }
    let p = db.to_string_lossy().into_owned();
    let Ok(rows) = sqlite::query(
        &p,
        "SELECT data FROM session_message WHERE session_id = ? AND type = 'assistant'",
        &[sid],
    ) else {
        return -1;
    };
    let mut n = 0;
    for row in rows {
        let d = parse_json(&sqlite::col_str(&row, 0));
        if d.get("error").map(|e| !e.is_null()).unwrap_or(false) {
            continue;
        }
        let has_content = match d.get("content") {
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            _ => false,
        };
        if has_content {
            n += 1;
        }
    }
    n
}

fn short(text: &str, n: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= n {
        t.to_string()
    } else {
        let mut s: String = t.chars().take(n.saturating_sub(1)).collect();
        s = s.trim_end().to_string();
        s.push('…');
        s
    }
}

fn clean_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tool_line(part: &Value) -> String {
    let name = part.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
    let st = part.get("state").cloned().unwrap_or(Value::Null);
    let inp = st.get("input").cloned().unwrap_or(Value::Null);
    let mut what = String::new();
    for key in ["description", "command", "filePath", "path", "pattern", "url", "query", "prompt"] {
        if let Some(v) = inp.get(key) {
            if !v.is_null() {
                what = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !what.is_empty() {
                    break;
                }
            }
        }
    }
    let what = clean_ws(&what);
    if what.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {}", short(&what, 140))
    }
}

fn extract_description(text: &str) -> Option<String> {
    let needle = "description=\"";
    let i = text.find(needle)?;
    let rest = &text[i + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

pub fn build_handoff(db: &Path, sid: &str, original_request: &str) -> String {
    let Some(info) = chat_info(db, sid) else { return String::new() };
    let p = db.to_string_lossy().into_owned();
    let Ok(rows) = sqlite::query(
        &p,
        "SELECT seq, type, data FROM session_message WHERE session_id = ? ORDER BY seq",
        &[sid],
    ) else {
        return String::new();
    };
    if rows.is_empty() {
        return String::new();
    }
    let msgs: Vec<(i64, String, Value)> = rows
        .iter()
        .map(|r| (sqlite::col_i64(r, 0), sqlite::col_str(r, 1), parse_json(&sqlite::col_str(r, 2))))
        .collect();

    let mut first = original_request.to_string();
    if first.is_empty() {
        for (_, typ, d) in &msgs {
            if typ == "user" {
                let text = d.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if !text.is_empty() {
                    first = text;
                    break;
                }
            }
        }
    }

    let mut summary = String::new();
    let mut summary_seq: i64 = -1;
    for (seq, typ, d) in &msgs {
        if typ == "compaction" {
            let s = d.get("summary").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if !s.is_empty() {
                summary = s;
                summary_seq = *seq;
            }
        }
    }

    let mut blocks: Vec<String> = Vec::new();
    let mut last_thought = String::new();
    let mut last_assistant: Option<(usize, String)> = None;
    for (seq, typ, d) in &msgs {
        if *seq <= summary_seq {
            continue;
        }
        if typ == "user" {
            let text = d.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let low = text.to_lowercase();
            if !text.is_empty() && low != "continue" && low != CONTINUE_MSG.to_lowercase() && !low.contains("the work continues in the chat") {
                blocks.push(format!("**User:** {}", short(&text, 3000)));
            }
        } else if typ == "assistant" {
            let mut texts: Vec<String> = Vec::new();
            let mut tools: Vec<String> = Vec::new();
            if let Some(content) = d.get("content").and_then(|v| v.as_array()) {
                for part in content {
                    let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if ptype == "text" {
                        let t = part.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                        if !t.is_empty() {
                            texts.push(t);
                        }
                    } else if ptype == "tool" {
                        tools.push(tool_line(part));
                    }
                }
                for part in content {
                    if part.get("type").and_then(|v| v.as_str()) == Some("reasoning") {
                        let t = part.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                        if !t.is_empty() {
                            last_thought = t;
                        }
                    }
                }
            } else if let Some(t) = d.get("text").and_then(|v| v.as_str()) {
                if !t.trim().is_empty() {
                    texts.push(t.trim().to_string());
                }
            }
            if !texts.is_empty() {
                let joined = texts.join(" ");
                last_assistant = Some((blocks.len(), joined.clone()));
                blocks.push(format!("**Assistant:** {}", short(&joined, 2500)));
            }
            if !tools.is_empty() {
                let line = tools.iter().map(|t| short(t, 160)).collect::<Vec<_>>().join("; ");
                let can_append = blocks.last().map(|b| b.starts_with("*Tools used:* ") && b.chars().count() < 1500).unwrap_or(false);
                if can_append {
                    if let Some(last) = blocks.last_mut() {
                        last.push_str("; ");
                        last.push_str(&line);
                    }
                } else {
                    blocks.push(format!("*Tools used:* {line}"));
                }
            }
        } else if typ == "synthetic" {
            if let Some(desc) = extract_description(d.get("text").and_then(|v| v.as_str()).unwrap_or("")) {
                blocks.push(format!("*Sub-agent finished:* {}", short(&desc, 200)));
            }
        }
    }

    // The final assistant output is the most important continuity artifact: keep it (almost) whole
    // instead of truncating it at the normal per-message limit, and always include it in the tail.
    const LAST_OUTPUT_CAP: usize = 24_000;
    const RECENT_BUDGET: usize = 36_000;
    let last_assistant_idx = last_assistant.as_ref().map(|(i, _)| *i);
    if let Some((idx, raw)) = last_assistant {
        if let Some(b) = blocks.get_mut(idx) {
            *b = format!("**Assistant:** {}", short(&raw, LAST_OUTPUT_CAP));
        }
    }

    let mut recent: Vec<String> = Vec::new();
    let mut size = 0usize;
    for (i, b) in blocks.iter().enumerate().rev() {
        let is_last_output = Some(i) == last_assistant_idx;
        if !is_last_output && size + b.len() > RECENT_BUDGET {
            recent.push("*(older messages left out)*".into());
            break;
        }
        recent.push(b.clone());
        size += b.len();
    }
    recent.reverse();

    let title = if info.title.is_empty() { "the previous chat".to_string() } else { info.title.clone() };
    let mut out: Vec<String> = vec![
        "# Continuing an earlier chat".into(),
        String::new(),
        format!(
            "DeepSeek Heaven opened this chat because the previous one (\"{title}\") reached OpenCode's free usage limit. That chat stays blocked until the daily reset, but new chats work, so the work continues here."
        ),
        String::new(),
        "**What to do:** pick up exactly where the previous chat stopped. Don't start over and don't redo finished steps: look at the files in this folder to see the current state, then carry on with the next step. Keep answering in the language the user was using.".into(),
        String::new(),
        "## What the user asked at the start".into(),
        String::new(),
        if first.trim().is_empty() { "(not found)".into() } else { short(&first, 4000) },
    ];
    if !summary.is_empty() {
        out.push(String::new());
        out.push("## Summary of the work so far (written by OpenCode when it compacted the chat)".into());
        out.push(String::new());
        out.push(short(&summary, 24_000));
    }
    if !recent.is_empty() {
        out.push(String::new());
        out.push("## The latest part of the previous chat".into());
        out.push(String::new());
        for r in recent {
            out.push(format!("{r}\n"));
        }
    }
    if !last_thought.is_empty() {
        out.push("## The assistant's last thought before the limit".into());
        out.push(String::new());
        out.push(short(&last_thought, 2000));
    }
    format!("{}\n", out.join("\n").trim_end())
}

// ------------------------------------------------------------------ chat move map

fn load_map(cfg: &Cfg) -> serde_json::Map<String, Value> {
    crate::util::read_json(&cfg.chat_moves_file)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_map(cfg: &Cfg, map: &mut serde_json::Map<String, Value>) {
    let t = now();
    map.retain(|_, v| v.get("at").and_then(|a| a.as_f64()).map(|a| t - a < 3.0 * 86400.0).unwrap_or(false));
    crate::util::write_json(&cfg.chat_moves_file, &Value::Object(map.clone()));
}

pub fn moved_from(cfg: &Cfg, new_sid: &str) -> Option<Value> {
    load_map(cfg).get(new_sid).cloned()
}

pub fn already_moved(cfg: &Cfg, old_sid: &str) -> String {
    for (new, v) in load_map(cfg) {
        if v.get("from").and_then(|f| f.as_str()) == Some(old_sid) {
            return new;
        }
    }
    String::new()
}

pub fn save_move(cfg: &Cfg, new_sid: &str, old_sid: &str, root: &str, request: &str) {
    let mut m = load_map(cfg);
    m.insert(new_sid.to_string(), json!({"from": old_sid, "at": now(), "root": root, "request": request}));
    save_map(cfg, &mut m);
}

fn new_title(title: &str) -> String {
    let t = if title.trim().is_empty() { "Chat" } else { title.trim() };
    let suffixes = [" (continued)", " (continued 2)", " (continued 3)"];
    let _ = suffixes;
    if let Some(pos) = t.rfind(" (continued") {
        if t.ends_with(')') {
            let inner = &t[pos + " (continued".len()..t.len() - 1];
            let n = inner.trim().parse::<u32>().unwrap_or(1) + 1;
            return format!("{} (continued {n})", t[..pos].trim_end());
        }
    }
    format!("{t} (continued)")
}

pub fn spawn_cli(
    cfg: &Cfg,
    args: &[String],
    cwd: Option<&Path>,
    log_path: &Path,
    extra_env: &[(String, String)],
) -> std::io::Result<Child> {
    let cli = find_opencode_cli(cfg).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "OpenCode CLI not found"))?;
    let mut cmd = Command::new(cli);
    cmd.args(args);
    if let Some(d) = cwd {
        if d.is_dir() {
            cmd.current_dir(d);
        }
    }
    if let Some(p) = log_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let env = proxy_env(cfg.service_port, cwd);
    cmd.env_clear();
    cmd.envs(env);
    cmd.envs(extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    cmd.stdin(Stdio::null());
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(log_path) {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(Stdio::from(f));
            cmd.stderr(Stdio::from(f2));
        }
    } else {
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
    }
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW | 0x0000_0008);
    cmd.spawn()
}

fn read_tail(path: &Path, limit: usize) -> String {
    let Ok(mut f) = fs::File::open(path) else { return String::new() };
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let start = buf.len().saturating_sub(limit);
    String::from_utf8_lossy(&buf[start..]).into_owned()
}

pub fn extract_session_from_log(path: &Path) -> String {
    let text = read_tail(path, 64 * 1024);
    let mut idx = 0usize;
    while let Some(pos) = text[idx..].find("\"sessionID\"") {
        let after = &text[idx + pos + "\"sessionID\"".len()..];
        let after = after.trim_start();
        if let Some(rest) = after.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                if let Some(id) = rest.strip_prefix("ses_") {
                    let id: String = id.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                    if !id.is_empty() {
                        return format!("ses_{id}");
                    }
                }
            }
        }
        idx += pos + 11;
    }
    String::new()
}

pub fn post_pointer(cfg: &Cfg, db: &Path, old_sid: &str, new_sid: &str) -> bool {
    let Some(info) = chat_info(db, old_sid) else { return false };
    let new_info = chat_info(db, new_sid).unwrap_or_default();
    if info.archived {
        return false;
    }
    if !Path::new(&info.directory).is_dir() {
        return false;
    }
    let title = if new_info.title.is_empty() { "continued" } else { new_info.title.as_str() };
    let msg = format!(
        "DeepSeek Heaven: this chat hit OpenCode's free limit. The work continues in the chat «{title}». No hagas nada más aquí, responde solo OK. / Don't do anything else here, just reply OK."
    );
    let mut args: Vec<String> = vec!["run".into(), "--format".into(), "json".into(), "--session".into(), old_sid.into()];
    if !info.model.is_empty() {
        args.extend(["--model".into(), info.model.clone()]);
    }
    args.push(msg);
    let safe: String = old_sid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
    let log_path = cfg.handoff_dir.join(format!("{safe}.pointer.log"));
    spawn_cli(cfg, &args, Some(Path::new(&info.directory)), &log_path, &[]).is_ok()
}

pub fn move_to_new_chat(cfg: &Cfg, db: &Path, session_id: &str) -> (String, String) {
    let sid = root_chat(db, session_id);
    let done = already_moved(cfg, &sid);
    if !done.is_empty() {
        return (done, "already moved".into());
    }
    let Some(info) = chat_info(db, &sid) else {
        return (String::new(), "that chat isn't in OpenCode's database".into());
    };
    if info.archived {
        return (String::new(), "that chat is archived".into());
    }
    if find_opencode_cli(cfg).is_none() {
        return (String::new(), "OpenCode CLI not found".into());
    }
    let prev = moved_from(cfg, &sid).unwrap_or(Value::Null);
    let prev_req = prev.get("request").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let text = build_handoff(db, &sid, &prev_req);
    if text.is_empty() {
        return (String::new(), "couldn't read that chat".into());
    }
    let _ = fs::create_dir_all(&cfg.handoff_dir);
    let _ = cleanup_old_handoffs(&cfg.handoff_dir);
    let safe: String = sid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
    let md = cfg.handoff_dir.join(format!("{safe}.md"));
    let log_path = cfg.handoff_dir.join(format!("{safe}.log"));
    if fs::write(&md, text.as_bytes()).is_err() {
        return (String::new(), "can't write the handoff file".into());
    }
    let mut args: Vec<String> = vec![
        "run".into(), "--format".into(), "json".into(), "--title".into(), new_title(&info.title),
        "--file".into(), md.to_string_lossy().into_owned(),
    ];
    if !info.model.is_empty() {
        args.extend(["--model".into(), info.model.clone()]);
    }
    if !info.agent.is_empty() {
        args.extend(["--agent".into(), info.agent.clone()]);
    }
    args.push(CONTINUE_MSG.into());
    let directory = PathBuf::from(&info.directory);
    if info.directory.is_empty() || !directory.is_dir() {
        return (String::new(), "that chat's folder doesn't exist any more".into());
    }
    let mut child = match spawn_cli(cfg, &args, Some(&directory), &log_path, &[]) {
        Ok(c) => c,
        Err(e) => return (String::new(), format!("couldn't start OpenCode: {e}")),
    };
    let _ = fs::remove_file(&log_path);
    let deadline = now() + 45.0;
    let mut new_sid = String::new();
    while now() < deadline && new_sid.is_empty() {
        thread::sleep(Duration::from_secs(1));
        let found = extract_session_from_log(&log_path);
        if !found.is_empty() && found != sid {
            new_sid = found;
        } else if child.try_wait().map(|s| s.is_some()).unwrap_or(true) {
            break;
        }
    }
    if new_sid.is_empty() {
        let _ = child.kill();
        let tail = read_tail(&log_path, 2000);
        let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
        let tail_txt = lines.iter().rev().take(2).cloned().collect::<Vec<_>>().join(" | ");
        return (String::new(), format!("OpenCode didn't open the new chat{}", if tail_txt.is_empty() { String::new() } else { format!(" ({})", short(&tail_txt, 200)) }));
    }
    let mut first_req = prev_req;
    if first_req.is_empty() {
        if let Ok(rows) = sqlite::query(
            &db.to_string_lossy(),
            "SELECT data FROM session_message WHERE session_id = ? AND type = 'user' ORDER BY seq LIMIT 20",
            &[sid.as_str()],
        ) {
            for r in rows {
                let d = parse_json(&sqlite::col_str(&r, 0));
                let t = d.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if !t.is_empty() {
                    first_req = short(&t, 4000);
                    break;
                }
            }
        }
    }
    let root = prev.get("root").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(&sid).to_string();
    save_move(cfg, &new_sid, &sid, &root, &first_req);
    let _ = post_pointer(cfg, db, &sid, &new_sid);
    (new_sid, "ok".into())
}

fn cleanup_old_handoffs(dir: &Path) -> std::io::Result<()> {
    let mut files: Vec<(f64, PathBuf)> = Vec::new();
    for e in fs::read_dir(dir)?.flatten() {
        let p = e.path();
        if p.extension().map(|x| x == "md").unwrap_or(false) {
            files.push((crate::warp::unix_mtime(&p), p));
        }
    }
    files.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if files.len() > 30 {
        for (_, p) in files.iter().take(files.len() - 30) {
            let _ = fs::remove_file(p);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ auto-resume

pub fn clear_opencode_free_limit() -> usize {
    let mut deleted = 0usize;
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        cands.push(PathBuf::from(appdata).join("ai.opencode.desktop").join("drafts.sqlite"));
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        cands.push(PathBuf::from(&home).join(".config/ai.opencode.desktop/drafts.sqlite"));
        cands.push(PathBuf::from(&home).join(".local/share/opencode/drafts.sqlite"));
    }
    for p in cands {
        if !p.is_file() {
            continue;
        }
        let sp = p.to_string_lossy().into_owned();
        if let Ok(n) = sqlite::query_rw(
            &sp,
            "DELETE FROM state WHERE key IN ('free-limit', 'go-upsell') OR key LIKE '%free%limit%' OR key LIKE '%quota%exceeded%' OR key LIKE '%upsell%'",
            &[],
        ) {
            deleted += n;
        }
    }
    deleted
}

pub fn get_latest_session_info(cfg: &Cfg, db: &Path) -> Option<(String, String, String)> {
    if !db.is_file() {
        return None;
    }
    let _ = cfg;
    let rows = sqlite::query(
        &db.to_string_lossy(),
        "SELECT id, directory, title FROM session_v2 WHERE time_archived IS NULL ORDER BY time_updated DESC LIMIT 1",
        &[],
    )
    .ok()?;
    let row = rows.first()?;
    let id = sqlite::col_str(row, 0);
    if id.is_empty() {
        return None;
    }
    Some((id, sqlite::col_str(row, 1), sqlite::col_str(row, 2)))
}

/// True only when this chat's latest message is an idle row caused by the free limit.
/// A chat that already received a user/assistant message after that wall is not waiting.
pub fn needs_resume(db: &Path, sid: &str) -> bool {
    if sid.is_empty() || !db.is_file() {
        return false;
    }
    let p = db.to_string_lossy().into_owned();
    let Ok(rows) = sqlite::query(
        &p,
        "SELECT type, data FROM session_message WHERE session_id = ? ORDER BY seq DESC LIMIT 1",
        &[sid],
    ) else {
        return false;
    };
    let Some(row) = rows.first() else {
        return false;
    };
    sqlite::col_str(row, 0) == "idle" && sqlite::col_str(row, 1).contains("provider.free-limit")
}

pub fn continue_arrived(db: &Path, sid: &str, since_ms: f64) -> Option<bool> {
    if !db.is_file() {
        return None;
    }
    let p = db.to_string_lossy().into_owned();
    let exists = sqlite::query(&p, "SELECT 1 FROM session_v2 WHERE id = ?", &[sid]).ok()?;
    if exists.is_empty() {
        return None;
    }
    let rows = sqlite::query(
        &p,
        "SELECT 1 FROM session_message WHERE session_id = ? AND type = 'user' AND time_created >= ? LIMIT 1",
        &[sid, &format!("{}", since_ms as i64)],
    )
    .ok()?;
    Some(!rows.is_empty())
}

pub fn load_results(cfg: &Cfg) -> serde_json::Map<String, Value> {
    crate::util::read_json(&cfg.resume_result_file)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn save_result(cfg: &Cfg, sid: &str, ok: Option<bool>, reason: &str) {
    let mut data = load_results(cfg);
    let t = now();
    data.retain(|_, v| v.get("at").and_then(|a| a.as_f64()).map(|a| t - a < 1800.0).unwrap_or(false));
    data.insert(sid.to_string(), json!({"at": t, "ok": ok, "reason": reason}));
    crate::util::write_json(&cfg.resume_result_file, &Value::Object(data));
}

pub fn resume_sessions(cfg: &Cfg, db: &Path, sids: &[String], retry: bool) -> (usize, Vec<String>) {
    let mut sent = 0usize;
    let mut notes: Vec<String> = Vec::new();
    let Some(cli) = find_opencode_cli(cfg) else {
        for sid in sids {
            save_result(cfg, sid, Some(false), "OpenCode CLI not found");
        }
        return (0, vec!["OpenCode CLI not found".into()]);
    };
    let _ = fs::create_dir_all(&cfg.continue_dir);
    let mut jobs: Vec<(String, Child, f64, PathBuf, bool)> = Vec::new();
    for sid in sids {
        if sid.is_empty() {
            continue;
        }
        let info = chat_info(db, sid);
        let dir = info.as_ref().map(|i| i.directory.clone()).unwrap_or_default();
        let cwd = if !dir.is_empty() && Path::new(&dir).is_dir() { Some(PathBuf::from(dir)) } else { None };
        let safe: String = sid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
        let log_path = cfg.continue_dir.join(format!("{safe}.log"));
        // remove stale log so the tail is fresh
        let _ = fs::remove_file(&log_path);
        let since_ms = now() * 1000.0 - 1500.0;
        let args: Vec<String> = vec!["run".into(), "--session".into(), sid.clone(), "continue".into()];
        match spawn_cli(cfg, &args, cwd.as_deref(), &log_path, &[]) {
            Ok(child) => {
                let _ = &cli;
                jobs.push((sid.clone(), child, since_ms, log_path, retry));
                sent += 1;
            }
            Err(e) => {
                save_result(cfg, sid, Some(false), &e.to_string());
                notes.push(format!("{}…: {e}", short(sid, 12)));
            }
        }
    }
    if !jobs.is_empty() {
        let cfg2 = cfg.clone();
        let db2 = db.to_path_buf();
        thread::spawn(move || verify_jobs(cfg2, db2, jobs));
    }
    (sent, notes)
}

fn verify_jobs(cfg: Cfg, db: PathBuf, mut jobs: Vec<(String, Child, f64, PathBuf, bool)>) {
    let deadline = now() + 45.0;
    while !jobs.is_empty() && now() < deadline {
        thread::sleep(Duration::from_secs(2));
        let mut still = Vec::new();
        for (sid, mut child, since_ms, log_path, retried) in jobs {
            let got = continue_arrived(&db, &sid, since_ms);
            match got {
                Some(true) => {
                    append_log(&cfg.guard_log_file, &format!("[auto-resume] 'continue' arrived in chat {}… ✓", short(&sid, 12)));
                    save_result(&cfg, &sid, Some(true), "");
                }
                None => {
                    append_log(&cfg.guard_log_file, &format!("[auto-resume] couldn't check whether 'continue' arrived in chat {}… (chat isn't in OpenCode's database)", short(&sid, 12)));
                    save_result(&cfg, &sid, None, "");
                }
                Some(false) => {
                    let exited = child.try_wait().map(|s| s.is_some()).unwrap_or(true);
                    if exited && now() - since_ms / 1000.0 > 6.0 {
                        thread::sleep(Duration::from_secs(2));
                        if continue_arrived(&db, &sid, since_ms) == Some(true) {
                            append_log(&cfg.guard_log_file, &format!("[auto-resume] 'continue' arrived in chat {}… ✓", short(&sid, 12)));
                            save_result(&cfg, &sid, Some(true), "");
                        } else {
                            failed_job(&cfg, &db, &sid, &mut child, &log_path, retried, false);
                        }
                    } else {
                        still.push((sid, child, since_ms, log_path, retried));
                    }
                }
            }
        }
        jobs = still;
    }
    for (sid, mut child, _since_ms, log_path, retried) in jobs {
        failed_job(&cfg, &db, &sid, &mut child, &log_path, retried, true);
    }
}

fn failed_job(cfg: &Cfg, db: &Path, sid: &str, child: &mut Child, log_path: &Path, retried: bool, timed_out: bool) {
    let code = child.try_wait().ok().flatten().and_then(|s| s.code()).unwrap_or(-1);
    let tail = read_tail(log_path, 4000);
    let lines: Vec<&str> = tail.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let reason_tail = lines.iter().rev().take(3).cloned().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
    let reason = if !reason_tail.is_empty() {
        short(&reason_tail, 300)
    } else if timed_out {
        "OpenCode didn't take it within 45 s".into()
    } else {
        format!("the OpenCode CLI stopped (code {code})")
    };
    if !retried && !timed_out {
        if !needs_resume(db, sid) {
            append_log(&cfg.guard_log_file, &format!("[auto-resume] chat {}… already moved on — not retrying", short(sid, 12)));
            save_result(cfg, sid, Some(true), "");
            return;
        }
        append_log(&cfg.guard_log_file, &format!("[auto-resume] 'continue' didn't arrive in chat {}… ({reason}) — trying once more", short(sid, 12)));
        resume_sessions(cfg, db, &[sid.to_string()], true);
        return;
    }
    append_log(&cfg.guard_log_file, &format!("[auto-resume] 'continue' did NOT arrive in chat {}…: {reason}", short(sid, 12)));
    save_result(cfg, sid, Some(false), &reason);
}

pub fn resume_active_session(cfg: &Cfg, db: &Path, session_ids: Option<&[String]>) -> (bool, String) {
    let cleared = clear_opencode_free_limit();
    let mut details: Vec<String> = Vec::new();
    if cleared > 0 {
        details.push(format!("cleared {cleared} rate limit entries from database"));
    }
    if let Some(sids) = session_ids {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let clean: Vec<String> = sids
            .iter()
            .filter(|s| !s.is_empty() && seen.insert((*s).clone()) && needs_resume(db, s))
            .cloned()
            .collect();
        if clean.is_empty() {
            details.push("no chats are waiting at the free limit".into());
            return (false, details.join(" · "));
        }
        let (sent, notes) = resume_sessions(cfg, db, &clean, false);
        details.push(format!("started 'continue' for {sent} of {} chat(s), awaiting confirmation", clean.len()));
        details.extend(notes);
        return (sent > 0, details.join(" · "));
    }
    let Some(_) = find_opencode_cli(cfg) else {
        if let Some((sid, _, _)) = get_latest_session_info(cfg, db) {
            save_result(cfg, &sid, Some(false), "OpenCode CLI not found");
        }
        return (false, "OpenCode CLI not found".into());
    };
    if let Some((sid, _, _)) = get_latest_session_info(cfg, db) {
        if !needs_resume(db, &sid) {
            return (false, "the latest chat is not waiting at the free limit".into());
        }
        let (sent, _) = resume_sessions(cfg, db, &[sid.clone()], false);
        details.push(format!("dispatched CLI resume to session {}...", &sid[..sid.len().min(8)]));
        return (sent > 0, details.join(" · "));
    }
    (false, "No chat resumed.".into())
}

pub fn failed_resumes(cfg: &Cfg, db: &Path, max_age: f64) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let t = now();
    for (sid, v) in load_results(cfg) {
        if v.get("ok").and_then(|o| o.as_bool()) != Some(false) {
            continue;
        }
        let at = v.get("at").and_then(|a| a.as_f64()).unwrap_or(0.0);
        if t - at > max_age {
            continue;
        }
        if continue_arrived(db, &sid, at * 1000.0) == Some(true) {
            continue;
        }
        out.insert(sid, v);
    }
    out
}

pub fn _unused(_: i64) {
    let _ = now_i();
}
