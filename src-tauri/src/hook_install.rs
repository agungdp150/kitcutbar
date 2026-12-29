use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(serde::Serialize)]
pub struct HookStatus {
    pub installed: bool,
    pub files: Vec<String>,
}

pub fn status(home: &Path, exe: &Path) -> HookStatus {
    status_for(home, exe, Agent::Claude)
}

pub fn qwen_status(home: &Path, exe: &Path) -> HookStatus {
    status_for(home, exe, Agent::Qwen)
}

pub fn install(home: &Path, exe: &Path) -> Result<(), String> {
    install_for(home, exe, Agent::Claude)
}

pub fn qwen_install(home: &Path, exe: &Path) -> Result<(), String> {
    install_for(home, exe, Agent::Qwen)
}

pub fn uninstall(home: &Path) -> Result<(), String> {
    uninstall_for(home, Agent::Claude)
}

pub fn qwen_uninstall(home: &Path) -> Result<(), String> {
    uninstall_for(home, Agent::Qwen)
}

#[derive(Clone, Copy, PartialEq)]
enum Agent {
    Claude,
    Qwen,
}

impl Agent {
    fn directory(self) -> &'static str {
        match self {
            Self::Claude => ".claude",
            Self::Qwen => ".qwen",
        }
    }

    fn command(self, exe: &Path) -> String {
        match self {
            Self::Claude => command_for(exe),
            Self::Qwen => format!("{} qwen", command_for(exe)),
        }
    }

    fn timeout(self) -> u64 {
        match self {
            Self::Claude => 86400,
            // Qwen interprets values >= 1000 as milliseconds.
            Self::Qwen => 120,
        }
    }
}

fn status_for(home: &Path, exe: &Path, agent: Agent) -> HookStatus {
    let cmd = agent.command(exe);
    let files = discover(home, agent);
    let installed = !files.is_empty()
        && files.iter().all(|p| {
            fs::read(p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .map_or(false, |v| has_current(&v, &cmd, agent))
        });
    HookStatus {
        installed,
        files: files.iter().map(|p| p.display().to_string()).collect(),
    }
}

fn install_for(home: &Path, exe: &Path, agent: Agent) -> Result<(), String> {
    let cmd = agent.command(exe);
    let mut plans = Vec::new();
    for path in discover(home, agent) {
        let edit = |v: &mut Value| {
            let current = has_current(v, &cmd, agent);
            strip(v, |c| !current || c != cmd);
            if !current {
                append_entry(v, &cmd, agent.timeout());
            }
        };
        if let Some(p) = plan_existing(&path, edit)? {
            plans.push(p);
        }
    }
    let settings = home.join(agent.directory()).join("settings.json");
    if home.join(agent.directory()).is_dir() && settings.symlink_metadata().is_err() {
        let mut root = Value::Object(Map::new());
        append_entry(&mut root, &cmd, agent.timeout());
        plans.push(Plan {
            path: settings,
            original: None,
            contents: render(&root),
            mode: 0o600,
        });
    }
    for p in &plans {
        apply(p)?;
    }
    Ok(())
}

fn uninstall_for(home: &Path, agent: Agent) -> Result<(), String> {
    let mut plans = Vec::new();
    for path in discover(home, agent) {
        if let Some(p) = plan_existing(&path, |v| strip(v, |_| true))? {
            plans.push(p);
        }
    }
    for p in &plans {
        apply(p)?;
    }
    Ok(())
}

fn discover(home: &Path, agent: Agent) -> Vec<PathBuf> {
    let mut candidates = vec![home.join(agent.directory()).join("settings.json")];
    if agent == Agent::Claude {
        let mut profiles: Vec<PathBuf> = fs::read_dir(home)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".claude-"))
            .map(|e| e.path().join("settings.json"))
            .collect();
        profiles.sort();
        candidates.extend(profiles);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in candidates {
        if let Ok(c) = fs::canonicalize(&p) {
            if c.is_file() && seen.insert(c.clone()) {
                out.push(c);
            }
        }
    }
    out
}

fn command_for(exe: &Path) -> String {
    let quoted = format!("'{}'", exe.to_string_lossy().replace('\'', r"'\''"));
    format!("[ -x {quoted} ] || exit 0; exec {quoted} --permission-hook")
}

fn is_ours_cmd(cmd: &str) -> bool {
    cmd.to_ascii_lowercase().contains("kitcutbar") && cmd.contains("--permission-hook")
}

fn has_current(root: &Value, cmd: &str, agent: Agent) -> bool {
    root.get("hooks")
        .and_then(|h| h.get("PermissionRequest"))
        .and_then(Value::as_array)
        .map_or(false, |arr| {
            arr.iter()
                .filter(|e| agent == Agent::Claude || e["matcher"] == "*")
                .filter_map(|e| e.get("hooks"))
                .filter_map(Value::as_array)
                .flatten()
                .any(|h| {
                    h.get("command").and_then(Value::as_str) == Some(cmd)
                        && (agent == Agent::Claude
                            || (h["type"] == "command" && h["timeout"] == agent.timeout()))
                })
        })
}

fn bad(path: &Path, what: &str) -> String {
    format!("{}: {what}", path.display())
}

fn validate(root: &Value, path: &Path) -> Result<(), String> {
    let obj = root
        .as_object()
        .ok_or_else(|| bad(path, "settings root is not a JSON object"))?;
    let Some(hooks) = obj.get("hooks") else {
        return Ok(());
    };
    let hooks = hooks
        .as_object()
        .ok_or_else(|| bad(path, "\"hooks\" is not an object"))?;
    let Some(pr) = hooks.get("PermissionRequest") else {
        return Ok(());
    };
    let pr = pr
        .as_array()
        .ok_or_else(|| bad(path, "\"hooks.PermissionRequest\" is not an array"))?;
    for entry in pr {
        let entry = entry
            .as_object()
            .ok_or_else(|| bad(path, "PermissionRequest entry is not an object"))?;
        if let Some(hs) = entry.get("hooks") {
            let hs = hs
                .as_array()
                .ok_or_else(|| bad(path, "entry \"hooks\" is not an array"))?;
            for h in hs {
                if !h.is_object() {
                    return Err(bad(path, "hook handler is not an object"));
                }
            }
        }
    }
    Ok(())
}

// Removes our handlers whose command satisfies `remove`. An entry, the
// PermissionRequest array, or the hooks object is dropped only when it became
// empty because of a removal here — pre-existing empty structures stay.
fn strip(root: &mut Value, remove: impl Fn(&str) -> bool) {
    let mut removed_any = false;
    let mut drop_array = false;
    if let Some(arr) = root
        .get_mut("hooks")
        .and_then(|h| h.get_mut("PermissionRequest"))
        .and_then(Value::as_array_mut)
    {
        arr.retain_mut(|entry| {
            let Some(handlers) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|h| {
                let Some(cmd) = h.get("command").and_then(Value::as_str) else {
                    return true;
                };
                !(is_ours_cmd(cmd) && remove(cmd))
            });
            if handlers.len() == before {
                return true;
            }
            removed_any = true;
            !handlers.is_empty()
        });
        drop_array = removed_any && arr.is_empty();
    }
    if drop_array {
        let hooks = root.get_mut("hooks").and_then(Value::as_object_mut).unwrap();
        hooks.remove("PermissionRequest");
        if hooks.is_empty() {
            root.as_object_mut().unwrap().remove("hooks");
        }
    }
}

fn append_entry(root: &mut Value, cmd: &str, timeout: u64) {
    let entry = serde_json::json!({
        "matcher": "*",
        "hooks": [{ "type": "command", "command": cmd, "timeout": timeout }]
    });
    let obj = root.as_object_mut().unwrap();
    let hooks = obj.entry("hooks").or_insert(Value::Object(Map::new()));
    let pr = hooks
        .as_object_mut()
        .unwrap()
        .entry("PermissionRequest")
        .or_insert(Value::Array(Vec::new()));
    pr.as_array_mut().unwrap().push(entry);
}

fn render(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).expect("serialize settings");
    s.push('\n');
    s
}

struct Plan {
    path: PathBuf,
    original: Option<Vec<u8>>,
    contents: String,
    mode: u32,
}

fn plan_existing(path: &Path, edit: impl FnOnce(&mut Value)) -> Result<Option<Plan>, String> {
    let bytes = fs::read(path).map_err(|e| bad(path, &format!("read failed: {e}")))?;
    let root: Value =
        serde_json::from_slice(&bytes).map_err(|e| bad(path, &format!("invalid JSON: {e}")))?;
    validate(&root, path)?;
    let mut next = root.clone();
    edit(&mut next);
    if next == root {
        return Ok(None);
    }
    let mode = fs::metadata(path)
        .map_err(|e| bad(path, &format!("stat failed: {e}")))?
        .permissions()
        .mode()
        & 0o7777;
    Ok(Some(Plan {
        path: path.to_owned(),
        original: Some(bytes),
        contents: render(&next),
        mode,
    }))
}

fn write_all_new(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| bad(path, &format!("create failed: {e}")))?;
    f.set_permissions(Permissions::from_mode(mode))
        .map_err(|e| bad(path, &format!("chmod failed: {e}")))?;
    (&f).write_all(bytes)
        .map_err(|e| bad(path, &format!("write failed: {e}")))?;
    f.sync_all()
        .map_err(|e| bad(path, &format!("fsync failed: {e}")))?;
    Ok(())
}

fn apply(plan: &Plan) -> Result<(), String> {
    let path = &plan.path;
    let dir = path.parent().ok_or_else(|| bad(path, "no parent directory"))?;
    let name = path.file_name().unwrap().to_string_lossy();
    if let Some(orig) = &plan.original {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let mut backup = dir.join(format!("{name}.kitcutbar-backup-{stamp}"));
        let mut n = 0;
        while backup.symlink_metadata().is_ok() {
            n += 1;
            backup = dir.join(format!("{name}.kitcutbar-backup-{stamp}-{n}"));
        }
        write_all_new(&backup, orig, plan.mode)?;
    }
    let tmp = dir.join(format!(".{name}.kitcutbar-tmp-{}", std::process::id()));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| bad(path, &format!("temp create failed: {e}")))?;
    let tmp_ref = &tmp;
    let result = (move || -> Result<(), String> {
        // set_permissions bypasses umask so the original mode is kept exactly.
        f.set_permissions(Permissions::from_mode(plan.mode))
            .map_err(|e| bad(path, &format!("temp chmod failed: {e}")))?;
        (&f).write_all(plan.contents.as_bytes())
            .map_err(|e| bad(path, &format!("temp write failed: {e}")))?;
        f.sync_all()
            .map_err(|e| bad(path, &format!("temp fsync failed: {e}")))?;
        drop(f);
        match &plan.original {
            Some(orig) => {
                let now =
                    fs::read(path).map_err(|e| bad(path, &format!("re-read failed: {e}")))?;
                if &now != orig {
                    return Err(bad(path, "file changed since it was read; not writing"));
                }
            }
            None => {
                if path.symlink_metadata().is_ok() {
                    return Err(bad(path, "file appeared since it was planned; not writing"));
                }
            }
        }
        fs::rename(tmp_ref, path).map_err(|e| bad(path, &format!("rename failed: {e}")))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "kitcutbar-hook-{}-{}-{}",
                tag,
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Home(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn settings(&self) -> PathBuf {
            self.0.join(".claude/settings.json")
        }
        fn write_settings(&self, rel: &str, v: &Value) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, render(v)).unwrap();
            p
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn exe(home: &Path) -> PathBuf {
        home.join("bin/kitcutbar")
    }

    fn read_json(p: &Path) -> Value {
        serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
    }

    fn our_cmds(v: &Value) -> Vec<String> {
        v.get("hooks")
            .and_then(|h| h.get("PermissionRequest"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.get("hooks"))
                    .filter_map(Value::as_array)
                    .flatten()
                    .filter_map(|h| h.get("command").and_then(Value::as_str))
                    .filter(|c| is_ours_cmd(c))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn backup_count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".kitcutbar-backup-"))
            .count()
    }

    fn mode_of(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn creates_only_when_claude_dir_exists() {
        let h = Home::new("create");
        install(h.path(), &exe(h.path())).unwrap();
        assert_eq!(fs::read_dir(h.path()).unwrap().count(), 0);
        let s = status(h.path(), &exe(h.path()));
        assert!(!s.installed && s.files.is_empty());

        fs::create_dir(h.path().join(".claude")).unwrap();
        install(h.path(), &exe(h.path())).unwrap();
        assert!(h.settings().is_file());
        assert_eq!(mode_of(&h.settings()), 0o600);
        let s = status(h.path(), &exe(h.path()));
        assert!(s.installed);
        assert_eq!(s.files.len(), 1);
    }

    #[test]
    fn symlinked_profiles_dedupe_and_target_written() {
        let h = Home::new("symlink");
        let real = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        std::os::unix::fs::symlink(h.path().join(".claude"), h.path().join(".claude-work"))
            .unwrap();
        fs::create_dir(h.path().join(".claude-alt")).unwrap();
        std::os::unix::fs::symlink(&real, h.path().join(".claude-alt/settings.json")).unwrap();

        install(h.path(), &exe(h.path())).unwrap();
        let s = status(h.path(), &exe(h.path()));
        assert!(s.installed);
        assert_eq!(s.files.len(), 1);
        assert!(h
            .path()
            .join(".claude-work")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(h
            .path()
            .join(".claude-alt/settings.json")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(our_cmds(&read_json(&real)).len(), 1);
        assert_eq!(backup_count(&h.path().join(".claude")), 1);
        assert_eq!(backup_count(&h.path().join(".claude-alt")), 0);
    }

    #[test]
    fn other_hooks_and_key_order_preserved() {
        let h = Home::new("order");
        let orig = serde_json::json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo hi" }] }],
                "PermissionRequest": [{ "matcher": "Edit", "hooks": [{ "type": "command", "command": "other-tool" }] }]
            },
            "theme": "dark"
        });
        let p = h.write_settings(".claude/settings.json", &orig);
        install(h.path(), &exe(h.path())).unwrap();
        let v = read_json(&p);
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "hooks", "theme"]);
        let hk: Vec<&String> = v["hooks"].as_object().unwrap().keys().collect();
        assert_eq!(hk, ["PreToolUse", "PermissionRequest"]);
        assert_eq!(v["hooks"]["PreToolUse"], orig["hooks"]["PreToolUse"]);
        let pr = v["hooks"]["PermissionRequest"].as_array().unwrap();
        assert_eq!(pr.len(), 2);
        assert_eq!(pr[0], orig["hooks"]["PermissionRequest"][0]);
        assert_eq!(pr[1]["matcher"], "*");
        assert_eq!(pr[1]["hooks"][0]["command"], command_for(&exe(h.path())));
        assert_eq!(pr[1]["hooks"][0]["timeout"], 86400);
    }

    #[test]
    fn idempotent_install_does_not_rewrite() {
        let h = Home::new("idem");
        let p = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        install(h.path(), &exe(h.path())).unwrap();
        let bytes = fs::read(&p).unwrap();
        let mtime = fs::metadata(&p).unwrap().modified().unwrap();
        install(h.path(), &exe(h.path())).unwrap();
        assert_eq!(fs::read(&p).unwrap(), bytes);
        assert_eq!(fs::metadata(&p).unwrap().modified().unwrap(), mtime);
        assert_eq!(backup_count(&h.path().join(".claude")), 1);
    }

    #[test]
    fn stale_exe_replaced_and_neighbors_kept() {
        let h = Home::new("stale");
        let old = command_for(Path::new("/old/kitcutbar"));
        let orig = serde_json::json!({
            "hooks": { "PermissionRequest": [{ "matcher": "*", "hooks": [
                { "type": "command", "command": "neighbor" },
                { "type": "command", "command": old, "timeout": 86400 }
            ]}] }
        });
        let p = h.write_settings(".claude/settings.json", &orig);
        install(h.path(), &exe(h.path())).unwrap();
        let v = read_json(&p);
        assert_eq!(our_cmds(&v), [command_for(&exe(h.path()))]);
        let pr = v["hooks"]["PermissionRequest"].as_array().unwrap();
        assert_eq!(pr.len(), 2);
        assert_eq!(pr[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(pr[0]["hooks"][0]["command"], "neighbor");
    }

    #[test]
    fn uninstall_round_trips() {
        let h = Home::new("roundtrip");
        let orig = serde_json::json!({ "model": "opus", "hooks": { "Stop": [] } });
        let p = h.write_settings(".claude/settings.json", &orig);
        let before = fs::read(&p).unwrap();
        install(h.path(), &exe(h.path())).unwrap();
        uninstall(h.path()).unwrap();
        assert_eq!(fs::read(&p).unwrap(), before);
        assert_eq!(backup_count(&h.path().join(".claude")), 2);

        // When ours was the only hook, the empty ancestors we created go away.
        let p2 = h.write_settings(".claude-solo/settings.json", &serde_json::json!({ "x": 1 }));
        install(h.path(), &exe(h.path())).unwrap();
        assert!(read_json(&p2).get("hooks").is_some());
        uninstall(h.path()).unwrap();
        assert_eq!(read_json(&p2), serde_json::json!({ "x": 1 }));
    }

    #[test]
    fn uninstall_keeps_preexisting_empty_structures() {
        let h = Home::new("empty");
        let orig = serde_json::json!({
            "hooks": { "PermissionRequest": [{ "matcher": "x", "hooks": [] }], "Other": [] }
        });
        let p = h.write_settings(".claude/settings.json", &orig);
        install(h.path(), &exe(h.path())).unwrap();
        uninstall(h.path()).unwrap();
        assert_eq!(read_json(&p), orig);
    }

    #[test]
    fn invalid_json_changes_nothing() {
        let h = Home::new("invalid");
        let good = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        let bad_dir = h.path().join(".claude-bad");
        fs::create_dir(&bad_dir).unwrap();
        fs::write(bad_dir.join("settings.json"), "{oops").unwrap();
        let before = fs::read(&good).unwrap();

        let err = install(h.path(), &exe(h.path())).unwrap_err();
        assert!(err.contains(".claude-bad"), "{err}");
        let err = uninstall(h.path()).unwrap_err();
        assert!(err.contains(".claude-bad"), "{err}");
        assert_eq!(fs::read(&good).unwrap(), before);
        assert_eq!(backup_count(&h.path().join(".claude")), 0);
        assert_eq!(backup_count(&bad_dir), 0);
    }

    #[test]
    fn wrong_types_rejected_without_changes() {
        let cases = [
            serde_json::json!([]),
            serde_json::json!({ "hooks": [] }),
            serde_json::json!({ "hooks": { "PermissionRequest": "x" } }),
            serde_json::json!({ "hooks": { "PermissionRequest": ["x"] } }),
            serde_json::json!({ "hooks": { "PermissionRequest": [{ "hooks": "x" }] } }),
            serde_json::json!({ "hooks": { "PermissionRequest": [{ "hooks": ["x"] }] } }),
        ];
        for (i, v) in cases.iter().enumerate() {
            let h = Home::new(&format!("types{i}"));
            let p = h.write_settings(".claude/settings.json", v);
            let before = fs::read(&p).unwrap();
            let err = install(h.path(), &exe(h.path())).unwrap_err();
            assert!(err.contains("settings.json"), "{err}");
            assert!(uninstall(h.path()).unwrap_err().contains("settings.json"));
            assert_eq!(fs::read(&p).unwrap(), before);
            assert_eq!(backup_count(&h.path().join(".claude")), 0);
        }
    }

    #[test]
    fn original_mode_kept_on_file_and_backup() {
        let h = Home::new("mode");
        let p = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        fs::set_permissions(&p, Permissions::from_mode(0o600)).unwrap();
        install(h.path(), &exe(h.path())).unwrap();
        assert_eq!(mode_of(&p), 0o600);
        let dir = h.path().join(".claude");
        for e in fs::read_dir(&dir).unwrap().flatten() {
            if e.file_name().to_string_lossy().contains(".kitcutbar-backup-") {
                assert_eq!(mode_of(&e.path()), 0o600);
            }
        }
        fs::set_permissions(&p, Permissions::from_mode(0o644)).unwrap();
        uninstall(h.path()).unwrap();
        assert_eq!(mode_of(&p), 0o644);
    }

    #[test]
    fn exe_with_quote_and_space_escaped() {
        let h = Home::new("quote");
        let exe = h.path().join("it's a dir/kitcutbar");
        let p = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        install(h.path(), &exe).unwrap();
        let raw = exe.to_string_lossy().replace('\'', "'\\''");
        let expected = format!("[ -x '{raw}' ] || exit 0; exec '{raw}' --permission-hook");
        assert_eq!(our_cmds(&read_json(&p)), [expected]);
        assert!(status(h.path(), &exe).installed);
    }

    #[test]
    fn status_requires_every_file_current() {
        let h = Home::new("allfiles");
        h.write_settings(".claude/settings.json", &serde_json::json!({}));
        let p2 = h.write_settings(".claude-two/settings.json", &serde_json::json!({}));
        install(h.path(), &exe(h.path())).unwrap();
        assert!(status(h.path(), &exe(h.path())).installed);
        fs::write(&p2, render(&serde_json::json!({}))).unwrap();
        let s = status(h.path(), &exe(h.path()));
        assert!(!s.installed);
        assert_eq!(s.files.len(), 2);
    }

    #[test]
    fn qwen_only_edits_its_own_settings() {
        let h = Home::new("qwen");
        let home = h.path();
        let exe = home.join("it's here/kitcutbar");
        let claude = h.write_settings(".claude/settings.json", &serde_json::json!({}));
        let other = h.write_settings(".qwen-work/settings.json", &serde_json::json!({}));
        qwen_install(home, &exe).unwrap();
        assert!(!home.join(".qwen").exists());
        assert!(qwen_status(home, &exe).files.is_empty());

        let dir = home.join(".qwen");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("settings.json");
        qwen_install(home, &exe).unwrap();
        assert_eq!(mode_of(&path), 0o600);
        let status = qwen_status(home, &exe);
        assert!(status.installed);
        assert_eq!(status.files.len(), 1);
        let mut settings = read_json(&path);
        let entry = &mut settings["hooks"]["PermissionRequest"][0];
        assert_eq!(entry["matcher"], "*");
        assert_eq!(entry["hooks"][0]["command"], format!("{} qwen", command_for(&exe)));
        assert_eq!(entry["hooks"][0]["timeout"], 120);
        qwen_install(home, &exe).unwrap();
        assert_eq!(backup_count(&dir), 0);

        entry["hooks"][0]["timeout"] = 86400.into();
        settings["model"] = "keep".into();
        fs::write(&path, render(&settings)).unwrap();
        assert!(!qwen_status(home, &exe).installed);
        qwen_install(home, &exe).unwrap();
        assert!(qwen_status(home, &exe).installed);
        assert_eq!(our_cmds(&read_json(&path)).len(), 1);
        qwen_uninstall(home).unwrap();
        assert_eq!(read_json(&path), serde_json::json!({"model":"keep"}));
        for p in [claude, other] {
            assert_eq!(read_json(&p), serde_json::json!({}));
            assert_eq!(backup_count(p.parent().unwrap()), 0);
        }
    }

    #[test]
    fn qwen_comments_are_never_lost() {
        let h = Home::new("jsonc");
        let p = h.write_settings(".qwen/settings.json", &serde_json::json!({}));
        let original = "{ // keep this comment\n}";
        fs::write(&p, original).unwrap();
        assert!(!qwen_status(h.path(), &exe(h.path())).installed);
        assert!(qwen_install(h.path(), &exe(h.path())).is_err());
        assert!(qwen_uninstall(h.path()).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), original);
        assert_eq!(backup_count(p.parent().unwrap()), 0);
    }
}
