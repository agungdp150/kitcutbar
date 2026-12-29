use chrono::{DateTime, Local, TimeZone};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub label: String,
    pub used_percent: f64,
    pub resets_at: u64,
}

#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Usage {
    pub agent: String,
    pub connected: bool,
    pub windows: Vec<Window>,
    pub tokens_today: Option<u64>,
    pub updated_at: Option<u64>,
    pub note: String,
}

pub fn collect(home: &Path, exe: &Path, now: u64) -> Vec<Usage> {
    vec![codex(home, now), claude(home, exe, now), qwen(home, now)]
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

type Event = (DateTime<chrono::FixedOffset>, Value);

#[derive(Deserialize)]
struct Rollout {
    timestamp: String,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    rate_limits: Value,
}

impl Rollout {
    fn event(self) -> Option<Event> {
        let limits = self.payload.rate_limits;
        if !limits.is_object() || limits["limit_id"].as_str().is_some_and(|s| s != "codex") {
            return None;
        }
        Some((DateTime::parse_from_rfc3339(&self.timestamp).ok()?, limits))
    }
}

// Rollouts append chronologically. Stream split lines separately so even a
// very large tool result need not be assembled in memory.
fn latest(path: &Path) -> io::Result<Option<Event>> {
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
                if line.windows(13).any(|s| s == b"\"rate_limits\"") {
                    serde_json::from_slice::<Rollout>(line).ok()
                } else {
                    None
                }
            } else {
                f.seek(SeekFrom::Start(start))?;
                serde_json::from_reader(BufReader::new((&mut f).take(end - start))).ok()
            };
            if let Some(event) = row.and_then(Rollout::event) {
                return Ok(Some(event));
            }
            end = start.saturating_sub(1);
        }
    }
    Ok(None)
}

fn codex(home: &Path, now: u64) -> Usage {
    let mut files = vec![];
    sessions(&home.join(".codex/sessions"), &mut files);
    files.sort_unstable_by(|a, b| b.cmp(a));
    let last = files
        .iter()
        .take(8)
        .filter_map(|(_, p)| latest(p).ok().flatten())
        .max_by_key(|(t, _)| *t);
    let mut out = Usage {
        agent: "codex".into(),
        connected: last.is_some(),
        windows: vec![],
        tokens_today: None,
        updated_at: None,
        note: String::new(),
    };
    if let Some((t, limits)) = last {
        out.updated_at = t.timestamp().try_into().ok();
        for key in ["primary", "secondary"] {
            let v = &limits[key];
            let label = match v["window_minutes"].as_u64() {
                Some(10080) => "Week".into(),
                Some(60) => "1 hour".into(),
                Some(n) if n % 60 == 0 => format!("{} hours", n / 60),
                Some(n) => format!("{n} min"),
                None => key.into(),
            };
            out.windows
                .extend(window(label, &v["used_percent"], &v["resets_at"], now));
        }
    }
    if out.windows.is_empty() {
        out.note = "No Codex limits recorded yet.".into()
    }
    out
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

fn profiles(home: &Path) -> usize {
    let dirs = fs::read_dir(home).into_iter().flatten().flatten();
    dirs.filter(|e| e.file_name().to_string_lossy().starts_with(".claude-") && e.path().is_dir()).count()
}

fn claude(home: &Path, exe: &Path, now: u64) -> Usage {
    let connected = connected(home, exe).unwrap_or(false);
    let saved = object(&home.join(CACHE))
        .map(|(_, v)| v)
        .unwrap_or_default();
    let windows: Vec<_> = LIMITS
        .iter()
        .filter_map(|(key, label)| {
            let v = &saved["rate_limits"][key];
            window(
                label.to_string(),
                &v["used_percentage"],
                &v["resets_at"],
                now,
            )
        })
        .collect();
    let note = if !connected {
        "Not connected."
    } else if windows.is_empty() {
        "Waiting for the next Claude reply."
    } else if profiles(home) > 1 {
        "Shows the Claude account that replied last."
    } else {
        ""
    };
    Usage {
        agent: "claude".into(),
        connected,
        windows,
        tokens_today: None,
        updated_at: saved["updated_at"].as_u64(),
        note: note.into(),
    }
}

fn capture(home: &Path, input: &[u8], now: u64) -> io::Result<()> {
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
    save(
        &home.join(CACHE),
        &json!({"rate_limits":limits,"updated_at":now}),
        None,
        false,
    )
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
            let _ = capture(home, &bytes, Local::now().timestamp() as u64);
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
        capture(home, input, 10).unwrap();
        capture(home, b"{}", 12).unwrap();
        let file = home.join(CACHE);
        assert_eq!(
            object(&file).unwrap().1,
            json!({"updated_at":10,"rate_limits":{"five_hour":{"used_percentage":9.0,"resets_at":30}}})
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
