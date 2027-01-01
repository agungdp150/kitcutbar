use crate::adapters::{profile_dirs, profile_subdirs};
use chrono::{DateTime, Local, TimeZone};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::Mutex;

#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub label: String,
    pub used_percent: f64,
    pub resets_at: u64,
}

/// One login of an agent. Found on disk, so any number of them works without setup.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Default)]
pub struct Account {
    /// What the owner called it, such as `work` for `~/.claude-work`. Can be empty.
    pub name: String,
    pub plan: String,
    /// The one a new session would use, where the agent keeps one login at a time.
    pub active: bool,
    pub windows: Vec<Window>,
    pub updated_at: Option<u64>,
}

#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Usage {
    pub agent: String,
    pub connected: bool,
    /// Those of the account in use, or of the one heard from last.
    pub windows: Vec<Window>,
    pub accounts: Vec<Account>,
    pub tokens_today: Option<u64>,
    pub updated_at: Option<u64>,
    pub note: String,
}

pub fn collect(home: &Path, exe: &Path, now: u64) -> Vec<Usage> {
    vec![codex(home, now), claude(home, exe, now), qwen(home, now)]
}

fn primary(accounts: &[Account]) -> Option<&Account> {
    let known = accounts.iter().filter(|a| !a.windows.is_empty());
    known.max_by_key(|a| (a.active, a.updated_at))
}

fn window(label: String, used: &Value, reset: &Value, now: u64) -> Option<Window> {
    let mut used_percent = used.as_f64()?;
    let mut resets_at = reset.as_u64()?;
    if resets_at <= now {
        used_percent = 0.0;
        resets_at = 0;
    }
    Some(Window {
        label,
        used_percent,
        resets_at,
    })
}

fn sessions(dir: &Path, files: &mut Vec<(std::time::SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            sessions(&e.path(), files);
        } else if kind.is_file() && e.path().extension().is_some_and(|s| s == "jsonl") {
            if let Ok(t) = e.metadata().and_then(|m| m.modified()) {
                files.push((t, e.path()));
            }
        }
    }
}

type Time = DateTime<chrono::FixedOffset>;

enum Event {
    Limits(Value),
    /// The account ran out. Codex then records no percentages, only when to try again.
    Out(Option<u64>),
}

/// What a rollout says last: its newest limits, and a later "ran out" if there is one.
#[derive(Default)]
struct Latest {
    limits: Option<(Time, Value)>,
    out: Option<(Time, Option<u64>)>,
}

#[derive(Deserialize)]
struct Rollout {
    timestamp: String,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default)]
    rate_limits: Value,
    #[serde(default)]
    error: Value,
}

impl Rollout {
    fn event(self) -> Option<(Time, Event)> {
        let at = DateTime::parse_from_rfc3339(&self.timestamp).ok()?;
        let Payload { rate_limits: limits, error } = self.payload;
        if error["codex_error_info"] == "usage_limit_exceeded" {
            let until = retry_at(error["message"].as_str().unwrap_or_default(), at);
            return Some((at, Event::Out(until)));
        }
        if !limits.is_object() || limits["limit_id"].as_str().is_some_and(|s| s != "codex") {
            return None;
        }
        Some((at, Event::Limits(limits)))
    }
}

// Codex ends the message with "try again at Dec 31st, 2026 12:11 AM." or, on the
// same day, "try again at 12:11 AM.", in this Mac's time zone.
fn retry_at(message: &str, at: Time) -> Option<u64> {
    let text = message.rsplit_once("try again at ")?.1.trim().trim_end_matches('.');
    let said = at.with_timezone(&Local).naive_local();
    let when = match text.split_once(',') {
        Some((day, rest)) => {
            let day = day.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            chrono::NaiveDateTime::parse_from_str(&format!("{day},{rest}"), "%b %d, %Y %I:%M %p").ok()?
        }
        None => {
            let time = chrono::NaiveTime::parse_from_str(text, "%I:%M %p").ok()?;
            let when = said.date().and_time(time);
            if when < said { when + chrono::Duration::days(1) } else { when }
        }
    };
    Local.from_local_datetime(&when).earliest()?.timestamp().try_into().ok()
}

fn contains(line: &[u8], word: &[u8]) -> bool {
    line.windows(word.len()).any(|s| s == word)
}

// Rollouts append chronologically. Stream split lines separately so even a
// very large tool result need not be assembled in memory.
fn latest(path: &Path) -> io::Result<Latest> {
    let mut found = Latest::default();
    let mut f = File::open(path)?;
    let mut end = f.metadata()?.len();
    let mut pos = end;
    let mut buf = [0; 65536];
    while pos > 0 {
        let n = pos.min(buf.len() as u64) as usize;
        pos -= n as u64;
        f.read_exact_at(&mut buf[..n], pos)?;
        let starts = buf[..n]
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(i, b)| (*b == b'\n').then_some(i + 1))
            .chain((pos == 0).then_some(0));
        for i in starts {
            let start = pos + i as u64;
            let row = if end <= pos + n as u64 {
                let line = &buf[i..(end - pos) as usize];
                if contains(line, b"\"rate_limits\"") || contains(line, b"usage_limit_exceeded") {
                    serde_json::from_slice::<Rollout>(line).ok()
                } else {
                    None
                }
            } else {
                f.seek(SeekFrom::Start(start))?;
                serde_json::from_reader(BufReader::new((&mut f).take(end - start))).ok()
            };
            match row.and_then(Rollout::event) {
                Some((at, Event::Limits(limits))) => {
                    found.limits = Some((at, limits));
                    return Ok(found);
                }
                Some((at, Event::Out(until))) if found.out.is_none() => found.out = Some((at, until)),
                _ => (),
            }
            end = start.saturating_sub(1);
        }
    }
    Ok(found)
}

#[derive(Deserialize)]
struct Meta {
    payload: Creator,
}

#[derive(Deserialize)]
struct Creator {
    creator_account_id: Option<String>,
}

// The account that started a rollout, from its first line. That line never
// changes, so each file is read for it once.
fn owner(path: &Path) -> String {
    static SEEN: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    if let Some(id) = SEEN.lock().unwrap().get(path) {
        return id.clone();
    }
    let mut line = vec![];
    let read = File::open(path)
        .and_then(|f| BufReader::new(f.take(4 << 20)).read_until(b'\n', &mut line));
    if read.is_err() || !line.ends_with(b"\n") {
        return String::new(); // still being written
    }
    let id = serde_json::from_slice::<Meta>(&line)
        .ok()
        .and_then(|m| m.payload.creator_account_id)
        .unwrap_or_default();
    let mut seen = SEEN.lock().unwrap();
    if seen.len() > 4096 {
        seen.clear()
    }
    seen.insert(path.into(), id.clone());
    id
}

#[derive(Deserialize)]
struct Auth {
    tokens: AuthTokens,
}

#[derive(Deserialize)]
struct AuthTokens {
    account_id: String,
}

// Only the account id is taken from a login file. The tokens beside it are not kept.
fn login(path: &Path) -> Option<String> {
    let auth: Auth = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(auth.tokens.account_id)
}

// The switcher's saved profiles define the roster, even if old profile
// directories and sessions from other accounts are still on disk.
fn codex_names(home: &Path) -> (BTreeMap<String, String>, bool) {
    let mut names = BTreeMap::new();
    for e in fs::read_dir(home.join(".codex")).into_iter().flatten().flatten() {
        let file = e.file_name();
        let file = file.to_string_lossy();
        let Some(name) = file.strip_prefix("auth-").and_then(|s| s.strip_suffix(".json")) else { continue };
        if let Some(id) = login(&e.path()).filter(|id| !id.is_empty() && !name.is_empty()) {
            names.insert(id, name.to_string());
        }
    }
    if !names.is_empty() {
        return (names, true);
    }
    for dir in profile_dirs(home, ".codex") {
        let folder = dir.file_name().unwrap_or_default().to_string_lossy();
        if let (Some(name), Some(id)) = (folder.strip_prefix(".codex-"), login(&dir.join("auth.json"))) {
            names.insert(id, name.to_string());
        }
    }
    (names, false)
}

fn codex_windows(limits: &Value, now: u64) -> Vec<Window> {
    let mut out = vec![];
    for key in ["primary", "secondary"] {
        let v = &limits[key];
        let label = match v["window_minutes"].as_u64() {
            Some(10080) => "Week".into(),
            Some(43200) => "Month".into(),
            Some(60) => "1 hour".into(),
            Some(n) if n % 1440 == 0 && n > 1440 => format!("{} days", n / 1440),
            Some(n) if n % 60 == 0 => format!("{} hours", n / 60),
            Some(n) => format!("{n} min"),
            None => key.into(),
        };
        out.extend(window(label, &v["used_percent"], &v["resets_at"], now));
    }
    out
}

fn codex(home: &Path, now: u64) -> Usage {
    let (mut names, switched) = codex_names(home);
    let mut files = vec![];
    for dir in profile_subdirs(home, ".codex", "sessions") {
        sessions(&dir, &mut files);
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    // Account id -> rollouts read, and the newest of each kind among them. A file's
    // last write is not its last limits event, so a few are compared.
    let mut found: BTreeMap<String, (u8, Latest)> = BTreeMap::new();
    for (_, path) in files.iter().take(200) {
        let id = owner(path);
        if switched && !names.contains_key(&id) {
            continue;
        }
        let (tried, last) = found.entry(id).or_default();
        if *tried == 8 {
            continue;
        }
        *tried += 1;
        let Ok(next) = latest(path) else { continue };
        if next.limits.as_ref().is_some_and(|n| last.limits.as_ref().is_none_or(|l| l.0 < n.0)) {
            last.limits = next.limits
        }
        if next.out.as_ref().is_some_and(|n| last.out.as_ref().is_none_or(|l| l.0 < n.0)) {
            last.out = next.out
        }
    }
    let active = switched.then(|| login(&home.join(".codex/auth.json"))).flatten();
    let mut accounts = vec![];
    for (id, (_, last)) in found {
        let read = last.limits.as_ref().map(|(t, _)| *t);
        // Running out counts until Codex's retry time, or a week when it gave none,
        // and only while no later reply shows the account working again.
        let out = last.out.filter(|(t, until)| {
            read.is_none_or(|r| r < *t)
                && until.map_or(t.timestamp() + 7 * 86400 > now as i64, |u| u > now)
        });
        let Some(at) = out.map(|(t, _)| t).or(read) else { continue };
        let limits = last.limits.map(|(_, v)| v).unwrap_or_default();
        accounts.push(Account {
            name: names.remove(&id).unwrap_or_default(),
            plan: limits["plan_type"].as_str().unwrap_or_default().into(),
            active: active.as_deref() == Some(id.as_str()),
            windows: match out {
                Some((_, until)) => vec![Window {
                    label: "Limit reached".into(),
                    used_percent: 100.,
                    resets_at: until.unwrap_or(0),
                }],
                None => codex_windows(&limits, now),
            },
            updated_at: at.timestamp().try_into().ok(),
        });
    }
    let connected = !accounts.is_empty();
    // Old rollouts name no account. Once their limits have reset they say nothing
    // that the named accounts beside them don't.
    let current = |a: &Account| !a.name.is_empty() || a.windows.iter().any(|w| w.resets_at > 0 || w.used_percent > 0.);
    if accounts.iter().any(current) || !names.is_empty() {
        accounts.retain(current);
    }
    // Named accounts with nothing recorded lately are still worth a line.
    accounts.extend(names.into_iter().map(|(id, name)| Account {
        name,
        active: active.as_deref() == Some(id.as_str()),
        ..Default::default()
    }));
    accounts.sort_by(|a, b| (&a.name, &a.plan).cmp(&(&b.name, &b.plan)));
    let first = primary(&accounts).cloned().unwrap_or_default();
    Usage {
        agent: "codex".into(),
        connected,
        note: if first.windows.is_empty() { "No Codex limits recorded yet." } else { "" }.into(),
        windows: first.windows,
        accounts,
        tokens_today: None,
        updated_at: first.updated_at,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens<'a> {
    local_date: &'a str,
    total_tokens: u64,
}

fn qwen(home: &Path, now: u64) -> Usage {
    let mut out = Usage {
        agent: "qwen".into(),
        connected: false,
        windows: vec![],
        accounts: vec![],
        tokens_today: None,
        updated_at: None,
        note: "Qwen records tokens but no usage limits.".into(),
    };
    let Some(t) = Local.timestamp_opt(now as i64, 0).single() else {
        return out;
    };
    let today = t.date_naive().to_string();
    let path = home.join(format!(
        ".qwen/usage/token-usage-{}.jsonl",
        t.format("%Y-%m")
    ));
    let Ok(file) = File::open(path) else {
        return out;
    };
    out.connected = true;
    out.updated_at = file
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let mut reader = BufReader::new(file);
    let mut line = vec![];
    let mut sum = 0u64;
    while let Ok(1..) = reader.read_until(b'\n', &mut line) {
        if let Ok(row) = serde_json::from_slice::<Tokens>(&line) {
            if row.local_date == today {
                sum = sum.saturating_add(row.total_tokens)
            }
        }
        line.clear();
    }
    out.tokens_today = Some(sum);
    out
}

const ORIGINALS: &str = ".kitcutbar/statusline-original.json";
const CACHE: &str = ".kitcutbar/claude-usage.json";
const LIMITS: [(&str, &str); 2] = [("five_hour", "5 hours"), ("seven_day", "Week")];

fn settings(home: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = vec![];
    for e in fs::read_dir(home)? {
        let e = e?;
        let name = e.file_name();
        if name != ".claude" && !name.to_string_lossy().starts_with(".claude-") {
            continue;
        }
        if !e.path().is_dir() {
            continue;
        }
        let p = e.path().join("settings.json");
        match p.symlink_metadata() {
            Ok(_) => paths.push(p.canonicalize()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn wrapper(exe: &Path, key: &str, original: &Value) -> String {
    let app = quote(&exe.to_string_lossy());
    let cmd = quote(original["command"].as_str().unwrap_or(""));
    let path = quote(key);
    format!(
        r#"kcb_app={app}; kcb_cmd={cmd}; if [ -x "$kcb_app" ]; then exec "$kcb_app" --statusline {path} "$kcb_cmd"; fi; exec /bin/sh -c "$kcb_cmd""#
    )
}

fn ours(cmd: &str, key: &str, original: &Value) -> bool {
    let Some((app, _)) = cmd
        .strip_prefix("kcb_app='")
        .and_then(|s| s.split_once("'; kcb_cmd="))
    else {
        return false;
    };
    cmd == wrapper(Path::new(&app.replace(r"'\''", "'")), key, original)
}

fn object(path: &Path) -> io::Result<(Option<Vec<u8>>, Value)> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, json!({}))),
        Err(e) => return Err(e),
    };
    let v: Value = serde_json::from_slice(&bytes)?;
    if !v.is_object() {
        return Err(io::Error::other(format!(
            "Invalid object in {}",
            path.display()
        )));
    }
    Ok((Some(bytes), v))
}

fn private_dir(home: &Path) -> io::Result<()> {
    let p = home.join(".kitcutbar");
    match fs::DirBuilder::new().mode(0o700).create(&p) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && p.symlink_metadata()?.is_dir() => {
            fs::set_permissions(p, Permissions::from_mode(0o700))
        }
        result => result,
    }
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.set_permissions(Permissions::from_mode(mode))?;
    f.sync_all()
}

// expected = None for the replaceable cache, Some(None) for a new settings file.
fn save(
    path: &Path,
    v: &Value,
    expected: Option<&Option<Vec<u8>>>,
    backup: bool,
) -> io::Result<()> {
    let stamp = format!(
        "{}-{}",
        process::id(),
        Local::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let name = path.file_name().unwrap().to_string_lossy();
    let mut mode = 0o600;
    if let (true, Some(Some(bytes))) = (backup, expected) {
        mode = path.metadata()?.permissions().mode() & 0o7777;
        write_new(
            &path.with_file_name(format!("{name}.kitcutbar-backup-{stamp}")),
            bytes,
            mode,
        )?;
    }
    let tmp = path.with_file_name(format!(".{name}.kitcutbar-tmp-{stamp}"));
    let mut bytes = serde_json::to_vec_pretty(v)?;
    bytes.push(b'\n');
    let result = (|| {
        write_new(&tmp, &bytes, mode)?;
        if let Some(old) = expected {
            let unchanged = match old {
                Some(b) => path.symlink_metadata()?.is_file() && fs::read(path)? == *b,
                None => path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            };
            if !unchanged {
                return Err(io::Error::other(format!("{} changed", path.display())));
            }
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err()
        && !result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
    {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn edit(home: &Path, exe: Option<&Path>) -> io::Result<()> {
    let mut paths = settings(home)?;
    let base = home.join(".claude/settings.json");
    if exe.is_some() && !base.exists() {
        fs::create_dir_all(base.parent().unwrap())?;
        paths.push(base.parent().unwrap().canonicalize()?.join("settings.json"));
    }
    let file = home.join(ORIGINALS);
    let (old, mut originals) = object(&file)?;
    let mut plans = vec![];
    for p in paths {
        let key = p
            .to_str()
            .ok_or_else(|| io::Error::other("Non-UTF8 settings path"))?;
        let (bytes, mut root) = object(&p)?;
        let line = &root["statusLine"];
        let cmd = line["command"].as_str().unwrap_or("");
        let installed = originals.get(key).is_some() && ours(cmd, key, &originals[key]);
        if let Some(app) = exe {
            if !installed {
                if cmd.starts_with("kcb_app=") && cmd.contains(" --statusline ") {
                    return Err(io::Error::other("Cannot verify original status line"));
                }
                if root.get("statusLine").is_some() && !line.is_object() {
                    return Err(io::Error::other(format!("Invalid statusLine in {key}")));
                }
                originals[key] = line.clone();
            }
            let next = wrapper(app, key, &originals[key]);
            if next == cmd {
                continue;
            }
            if line.is_null() {
                root["statusLine"] = json!({"type":"command"})
            }
            root["statusLine"]["command"] = Value::String(next);
        } else if installed {
            if originals[key].is_null() {
                root.as_object_mut().unwrap().remove("statusLine");
            } else {
                root["statusLine"] = originals[key].clone();
            }
        } else {
            continue;
        }
        plans.push((p, bytes, root));
    }
    // Persist recovery information before changing any profile.
    if exe.is_some() && !plans.is_empty() {
        private_dir(home)?;
        save(&file, &originals, Some(&old), false)?;
    }
    for (p, bytes, root) in plans {
        save(&p, &root, Some(&bytes), true)?
    }
    Ok(())
}

pub fn connect_claude(home: &Path, exe: &Path) -> Result<(), String> {
    edit(home, Some(exe)).map_err(|e| e.to_string())
}

pub fn disconnect_claude(home: &Path) -> Result<(), String> {
    edit(home, None).map_err(|e| e.to_string())
}

fn connected(home: &Path, exe: &Path) -> io::Result<bool> {
    let paths = settings(home)?;
    let (_, saved) = object(&home.join(ORIGINALS))?;
    for p in &paths {
        let key = p.to_string_lossy();
        let Some(line) = saved.get(key.as_ref()) else {
            return Ok(false);
        };
        if object(p)?.1["statusLine"]["command"] != wrapper(exe, &key, line) {
            return Ok(false);
        }
    }
    Ok(!paths.is_empty())
}

// `first` for `~/.claude-first`. The folder Claude uses when none is chosen is `default`.
fn claude_name(dir: &Path) -> String {
    let folder = dir.file_name().unwrap_or_default().to_string_lossy();
    let name = folder.trim_start_matches('.');
    let name = name.strip_prefix("claude").unwrap_or(name).trim_start_matches(['-', '_']);
    if name.is_empty() { "default" } else { name }.into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    oauth_account: Login,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Login {
    account_uuid: String,
}

// Two folders can be signed in to one account, which has one set of limits.
fn claude_login(home: &Path, dir: &Path) -> Option<String> {
    let file = if dir == home.join(".claude") { home.join(".claude.json") } else { dir.join(".claude.json") };
    let profile: Profile = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    Some(profile.oauth_account.account_uuid)
}

fn claude(home: &Path, exe: &Path, now: u64) -> Usage {
    let connected = connected(home, exe).unwrap_or(false);
    let saved = object(&home.join(CACHE))
        .map(|(_, v)| v)
        .unwrap_or_default();
    let mut accounts: Vec<Account> = vec![];
    let mut logins: BTreeMap<String, usize> = BTreeMap::new();
    for (dir, v) in saved["accounts"].as_object().into_iter().flatten() {
        let path = Path::new(dir);
        if !path.is_dir() {
            continue;
        }
        let windows = LIMITS.iter().filter_map(|(key, label)| {
            let v = &v["rate_limits"][key];
            window(label.to_string(), &v["used_percentage"], &v["resets_at"], now)
        });
        let account = Account {
            name: claude_name(path),
            windows: windows.collect(),
            updated_at: v["updated_at"].as_u64(),
            ..Default::default()
        };
        let login = claude_login(home, path).unwrap_or_else(|| dir.clone());
        match logins.get(&login) {
            Some(&i) if accounts[i].updated_at < account.updated_at => accounts[i] = account,
            Some(_) => (),
            None => {
                logins.insert(login, accounts.len());
                accounts.push(account)
            }
        }
    }
    accounts.sort_by(|a, b| a.name.cmp(&b.name));
    let first = primary(&accounts).cloned().unwrap_or_default();
    let note = if !connected {
        "Not connected."
    } else if first.windows.is_empty() {
        "Waiting for the next Claude reply."
    } else {
        ""
    };
    Usage {
        agent: "claude".into(),
        connected,
        windows: first.windows,
        accounts,
        tokens_today: None,
        updated_at: first.updated_at,
        note: note.into(),
    }
}

// `dir` is the folder of the Claude profile that is reporting.
fn capture(home: &Path, dir: &str, input: &[u8], now: u64) -> io::Result<()> {
    let v: Value = serde_json::from_slice(input)?;
    let mut limits = json!({});
    for (key, _) in LIMITS {
        let w = &v["rate_limits"][key];
        if let (Some(used), Some(reset)) = (w["used_percentage"].as_f64(), w["resets_at"].as_u64())
        {
            limits[key] = json!({"used_percentage":used,"resets_at":reset});
        }
    }
    if limits == json!({}) {
        return Ok(());
    }
    private_dir(home)?;
    let file = home.join(CACHE);
    let mut accounts = object(&file).map(|(_, v)| v["accounts"].clone()).unwrap_or_default();
    if !accounts.is_object() {
        accounts = json!({})
    }
    accounts[dir] = json!({"rate_limits":limits,"updated_at":now});
    save(&file, &json!({"accounts":accounts}), None, false)
}

// Claude runs the status line with the profile's folder in CLAUDE_CONFIG_DIR, if it has one.
fn config_dir(home: &Path) -> String {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
    let dir = dir.map_or_else(|| home.join(".claude"), PathBuf::from);
    let text = dir.to_string_lossy();
    if text.len() > 1 { text.trim_end_matches('/') } else { &text }.into()
}

fn statusline(home: Option<&Path>, cmd: &str, mut input: impl Read) -> io::Result<i32> {
    let mut bytes = vec![];
    if input
        .by_ref()
        .take(1024 * 1024)
        .read_to_end(&mut bytes)
        .is_ok()
    {
        if let Some(home) = home {
            let _ = capture(home, &config_dir(home), &bytes, Local::now().timestamp() as u64);
        }
    }
    if cmd.is_empty() {
        return Ok(0);
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", cmd])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = io::copy(&mut bytes.as_slice().chain(input), &mut pipe);
    }
    let status = child.wait()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

pub fn run_statusline() {
    let home = dirs::home_dir();
    let mut args = std::env::args().skip(2);
    let key = args.next().unwrap_or_default();
    let fallback = args.next().unwrap_or_default();
    let cmd = home
        .as_ref()
        .and_then(|h| object(&h.join(ORIGINALS)).ok())
        .and_then(|(_, v)| v[&key]["command"].as_str().map(String::from))
        .unwrap_or(fallback);
    process::exit(statusline(home.as_deref(), &cmd, io::stdin().lock()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Home(PathBuf);
    impl Home {
        fn new() -> Self {
            // Tests start together, so the clock alone can give two of them one folder.
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("kitcutbar-usage-{}-{n}", process::id()));
            fs::create_dir(&p).unwrap();
            Self(p.canonicalize().unwrap())
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn split_event_and_local_tokens() {
        let tmp = Home::new();
        let home = &tmp.0;
        let dir = home.join(".codex/sessions/2026/12/29");
        fs::create_dir_all(&dir).unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 12, 29, 12, 0, 0)
            .unwrap()
            .timestamp() as u64;
        let line = json!({"timestamp":"2026-12-29T01:02:03.123Z","payload":{"rate_limits":{
            "limit_id":"codex",
            "primary":{"used_percent":14.0,"window_minutes":300,"resets_at":now+1},
            "secondary":{"used_percent":90,"window_minutes":10080,"resets_at":now-1}
        }}})
        .to_string();
        fs::write(
            dir.join("a.jsonl"),
            format!("bad\n{line}\n{}", "x".repeat(65530)),
        )
        .unwrap();
        fs::write(
            dir.join("b.jsonl"),
            line.replace("29T", "28T").replace("14.0", "23.0"),
        )
        .unwrap();
        let q = home.join(".qwen/usage");
        fs::create_dir_all(&q).unwrap();
        fs::write(
            q.join("token-usage-2026-12.jsonl"),
            r#"{"localDate":"2026-12-28","totalTokens":100}
{"localDate":"2026-12-29","totalTokens":4131}
bad
{"localDate":"2026-12-29","totalTokens":2}"#,
        )
        .unwrap();
        let v = collect(home, Path::new("/missing"), now);
        assert_eq!(
            v.iter().map(|u| u.agent.as_str()).collect::<Vec<_>>(),
            ["codex", "claude", "qwen"]
        );
        assert_eq!(
            v[0].windows,
            vec![
                Window {
                    label: "5 hours".into(),
                    used_percent: 14.,
                    resets_at: now + 1
                },
                Window {
                    label: "Week".into(),
                    used_percent: 0.,
                    resets_at: 0
                }
            ]
        );
        assert_eq!(v[2].tokens_today, Some(4133));
    }

    /// Reads this Mac's own accounts: `cargo test real_usage -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_usage() {
        let home = dirs::home_dir().unwrap();
        for u in collect(&home, Path::new("/missing"), Local::now().timestamp() as u64) {
            println!("{} {:?}", u.agent, u.note);
            for a in u.accounts {
                let left: Vec<_> = a.windows.iter().map(|w| format!("{} {}% used", w.label, w.used_percent)).collect();
                println!("  {:?} {:?} active={} {left:?}", a.name, a.plan, a.active);
            }
        }
    }

    #[test]
    fn codex_accounts_are_found_and_named() {
        let tmp = Home::new();
        let home = &tmp.0;
        let now = 1_000_000;
        let rollout = |dir: &str, file: &str, account: &str, plan: &str, used: u64| {
            let dir = home.join(dir).join("sessions/2026/12/29");
            fs::create_dir_all(&dir).unwrap();
            let meta = json!({"type":"session_meta","payload":{"creator_account_id":account,"base_instructions":"x"}});
            let limits = json!({"timestamp":"1970-01-12T00:00:00Z","payload":{"rate_limits":{"limit_id":"codex","plan_type":plan,
                "primary":{"used_percent":used,"window_minutes":300,"resets_at":now+60}}}});
            fs::write(dir.join(file), format!("{meta}\n{limits}\n")).unwrap();
        };
        let auth = |file: &str, account: &str| {
            let v = json!({"tokens":{"account_id":account,"access_token":"secret"}});
            fs::write(home.join(file), v.to_string()).unwrap()
        };
        // One folder whose login is swapped, and one folder of its own.
        rollout(".codex", "a.jsonl", "A", "team", 10);
        rollout(".codex", "b.jsonl", "B", "plus", 20);
        rollout(".codex", "c.jsonl", "X", "free", 30);
        rollout(".codex-side", "d.jsonl", "D", "pro", 40);
        let old = r#"{"timestamp":"2026-09-01T01:02:03Z","payload":{"rate_limits":{"primary":{"used_percent":50,"window_minutes":43200,"resets_at":5}}}}"#;
        fs::write(home.join(".codex/sessions/old.jsonl"), format!("{{}}\n{old}\n")).unwrap();
        assert_eq!(codex_windows(&serde_json::from_str::<Value>(old).unwrap()["payload"]["rate_limits"], 1)[0].label, "Month");
        auth(".codex/auth.json", "A");
        auth(".codex-side/auth.json", "D");
        let fallback = codex(home, now);
        assert!(fallback.accounts.iter().any(|a| a.name == "side" && a.plan == "pro"));
        assert!(fallback.accounts.iter().any(|a| a.name.is_empty() && a.plan == "free"));

        auth(".codex/auth-work.json", "A");
        auth(".codex/auth-home.json", "B");
        auth(".codex/auth-spare.json", "C");
        let u = codex(home, now);
        let seen: Vec<_> = u
            .accounts
            .iter()
            .map(|a| (a.name.as_str(), a.plan.as_str(), a.active, a.windows.first().map(|w| w.used_percent)))
            .collect();
        assert_eq!(
            seen,
            [
                ("home", "plus", false, Some(20.)),
                ("spare", "", false, None),
                ("work", "team", true, Some(10.)),
            ]
        );
        assert_eq!(u.windows, u.accounts[2].windows, "the account in use leads");
        assert!(u.connected && u.note.is_empty());

        // B runs out: Codex records an error and a time, no percentages.
        let said = Local.timestamp_opt(now as i64 - 60, 0).unwrap();
        let until = Local.timestamp_opt(now as i64 + 3600, 0).unwrap();
        let out = |message: String| {
            let premium = json!({"timestamp":said.to_rfc3339(),"payload":{"type":"token_count","rate_limits":{"limit_id":"premium","primary":null}}});
            let end = json!({"timestamp":said.to_rfc3339(),"payload":{"type":"task_complete",
                "error":{"message":message,"codex_error_info":"usage_limit_exceeded"}}});
            let meta = json!({"payload":{"creator_account_id":"B"}});
            fs::write(home.join(".codex/sessions/out.jsonl"), format!("{meta}\n{premium}\n{end}\n")).unwrap();
            codex(home, now).accounts[0].clone()
        };
        let long = out(format!("You\u{2019}ve hit your usage limit. Upgrade or try again at {}.", until.format("%b %-dth, %Y %-I:%M %p")));
        let reached = |at| vec![Window { label: "Limit reached".into(), used_percent: 100., resets_at: at }];
        let floor = (now + 3600) / 60 * 60;
        assert_eq!((long.name.as_str(), long.plan.as_str(), long.windows), ("home", "plus", reached(floor)));
        assert_eq!(out(format!("Limit hit, try again at {}.", until.format("%-I:%M %p"))).windows, reached(floor));
        assert_eq!(out("You've hit your usage limit.".into()).windows, reached(0));
        let past = Local.timestamp_opt(now as i64 - 30, 0).unwrap();
        assert_eq!(out(format!("try again at {}.", past.format("%b %-dst, %Y %-I:%M %p"))).windows[0].label, "5 hours", "over");
        // A later reply means the account works again.
        let later = json!({"timestamp":Local.timestamp_opt(now as i64 - 5, 0).unwrap().to_rfc3339(),"payload":{"rate_limits":{
            "limit_id":"codex","plan_type":"plus","primary":{"used_percent":3,"window_minutes":300,"resets_at":now+60}}}});
        let mut file = OpenOptions::new().append(true).open(home.join(".codex/sessions/out.jsonl")).unwrap();
        writeln!(file, "{later}").unwrap();
        assert_eq!(codex(home, now).accounts[0].windows[0].used_percent, 3.);

        // Folders only, one of them a link: nothing is "in use", and an old reading is kept when it is all there is.
        let tmp = Home::new();
        let home = &tmp.0;
        fs::create_dir_all(home.join(".codex/sessions")).unwrap();
        fs::write(home.join(".codex/sessions/old.jsonl"), format!("{{}}\n{old}\n")).unwrap();
        fs::create_dir(home.join(".codex-twin")).unwrap();
        symlink(home.join(".codex/sessions"), home.join(".codex-twin/sessions")).unwrap();
        assert_eq!(profile_subdirs(home, ".codex", "sessions").len(), 1);
        fs::write(home.join(".codex/auth.json"), r#"{"tokens":{"account_id":"A"}}"#).unwrap();
        let u = codex(home, now);
        assert_eq!((u.accounts.len(), u.windows.len(), u.accounts[0].active), (1, 1, false));
        fs::write(home.join(".codex-twin/auth.json"), r#"{"tokens":{"account_id":"B"}}"#).unwrap();
        let u = codex(home, now);
        assert_eq!(u.accounts.iter().map(|a| (a.name.as_str(), a.active)).collect::<Vec<_>>(), [("twin", false)]);
    }

    #[test]
    fn claude_accounts_by_folder() {
        let tmp = Home::new();
        let home = &tmp.0;
        let limits = |used: u64| json!({"rate_limits":{"seven_day":{"used_percentage":used,"resets_at":900}}}).to_string();
        let dir = |name: &str, login: &str| {
            let d = home.join(name);
            fs::create_dir(&d).unwrap();
            let file = if name == ".claude" { home.join(".claude.json") } else { d.join(".claude.json") };
            fs::write(file, json!({"oauthAccount":{"accountUuid":login}}).to_string()).unwrap();
            d.to_str().unwrap().to_string()
        };
        let (main, work, twin, gone) = (dir(".claude", "1"), dir(".claude-work", "2"), dir(".claude_twin", "2"), dir(".claude-gone", "3"));
        capture(home, &main, limits(10).as_bytes(), 100).unwrap();
        capture(home, &twin, limits(20).as_bytes(), 200).unwrap();
        capture(home, &work, limits(30).as_bytes(), 300).unwrap();
        capture(home, &gone, limits(40).as_bytes(), 400).unwrap();
        fs::remove_dir_all(gone).unwrap();
        let u = claude(home, home, 500);
        let seen: Vec<_> = u.accounts.iter().map(|a| (a.name.as_str(), a.windows[0].used_percent)).collect();
        assert_eq!(seen, [("default", 10.), ("work", 30.)], "one line per login, newest folder wins");
        assert_eq!((u.windows[0].used_percent, u.updated_at), (30., Some(300)));
        assert_eq!(claude_name(Path::new("/x/team")), "team");
    }

    #[test]
    fn profiles_restore_and_fallback() {
        let tmp = Home::new();
        let home = &tmp.0;
        let exe = home.join("Kit's app");
        let target = home.join("actual settings");
        let original = json!({"other":1,"statusLine":{"type":"command","padding":5,"command":"test 'a b' = 'a b' && exit 17"}});
        fs::write(&target, original.to_string()).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o640)).unwrap();
        for name in [".claude", ".claude-two"] {
            fs::create_dir(home.join(name)).unwrap();
            symlink(&target, home.join(name).join("settings.json")).unwrap();
        }
        let third = home.join(".claude-three/settings.json");
        fs::create_dir(third.parent().unwrap()).unwrap();
        fs::write(&third, "{}").unwrap();
        connect_claude(home, &exe).unwrap();
        connect_claude(home, &exe).unwrap();
        assert!(connected(home, &exe).unwrap());
        assert_eq!(
            object(&home.join(ORIGINALS))
                .unwrap()
                .1
                .as_object()
                .unwrap()
                .len(),
            2
        );
        assert!(home.join(".claude/settings.json").is_symlink());
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        let wrapped = object(&target).unwrap().1;
        assert_eq!(wrapped["statusLine"]["padding"], 5);
        let cmd = wrapped["statusLine"]["command"].as_str().unwrap();
        assert_eq!(
            Command::new("/bin/sh")
                .args(["-c", cmd])
                .status()
                .unwrap()
                .code(),
            Some(17)
        );
        disconnect_claude(home).unwrap();
        disconnect_claude(home).unwrap();
        assert_eq!(object(&target).unwrap().1, original);
        assert_eq!(object(&third).unwrap().1, json!({}));
        connect_claude(home, &exe).unwrap();
        let changed = json!({"statusLine":{"command":"other"}});
        fs::write(&third, changed.to_string()).unwrap();
        assert!(!connected(home, &exe).unwrap());
        disconnect_claude(home).unwrap();
        assert_eq!(object(&third).unwrap().1, changed);
    }

    #[test]
    fn private_cache_and_forwarding() {
        let tmp = Home::new();
        let home = &tmp.0;
        let input = br#"{"extra":1,"rate_limits":{"five_hour":{"used_percentage":9,"resets_at":30,"extra":1},"other":2}}"#;
        let dir = home.to_str().unwrap();
        capture(home, dir, input, 10).unwrap();
        capture(home, dir, b"{}", 12).unwrap();
        let file = home.join(CACHE);
        assert_eq!(
            object(&file).unwrap().1,
            json!({"accounts":{dir:{"updated_at":10,"rate_limits":{"five_hour":{"used_percentage":9.0,"resets_at":30}}}}})
        );
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            file.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(claude(home, home, 11).windows[0].used_percent, 9.);
        let path = home.join("output");
        let cmd = format!("cat > {}; exit 13", quote(path.to_str().unwrap()));
        assert_eq!(statusline(Some(&file), &cmd, &input[..]).unwrap(), 13);
        assert_eq!(fs::read(&path).unwrap(), input);
        let large = vec![42; 1024 * 1024 + 87];
        assert_eq!(statusline(Some(home), &cmd, &large[..]).unwrap(), 13);
        assert_eq!(fs::read(path).unwrap(), large);
    }
}
