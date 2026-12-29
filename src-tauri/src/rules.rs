use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub path: String,
    pub command: String,
    pub created: u64,
    pub uses: u64,
}

#[derive(Clone)]
pub struct Rules {
    file: PathBuf,
    entries: Arc<Mutex<Vec<Rule>>>,
}

impl Rules {
    pub fn load(file: PathBuf) -> Self {
        let entries = fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<Rule>>(&bytes).ok())
            .filter(|rules| {
                let mut ids = std::collections::HashSet::new();
                let mut keys = std::collections::HashSet::new();
                rules.iter().all(|r| {
                    !r.id.is_empty()
                        && ids.insert(&r.id)
                        && keys.insert((&r.path, &r.command))
                        && valid(&r.path, &r.command)
                })
            })
            .unwrap_or_default();
        Self {
            file,
            entries: Arc::new(Mutex::new(entries)),
        }
    }

    pub fn list(&self) -> Vec<Rule> {
        self.entries.lock().unwrap().clone()
    }

    pub fn add(&self, path: &str, command: &str) -> Result<(), String> {
        if !valid(path, command) {
            return Err("This command or folder requires approval.".into());
        }
        let mut entries = self.entries.lock().unwrap();
        if entries
            .iter()
            .any(|r| r.path == path && r.command == command)
        {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?;
        let mut id = now.as_nanos();
        while entries.iter().any(|r| r.id == id.to_string()) {
            id += 1;
        }
        let mut next = entries.clone();
        next.push(Rule {
            id: id.to_string(),
            path: path.into(),
            command: command.into(),
            created: now.as_secs(),
            uses: 0,
        });
        self.save(&next)?;
        *entries = next;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut entries = self.entries.lock().unwrap();
        let mut next = entries.clone();
        next.retain(|r| r.id != id);
        if next.len() != entries.len() {
            self.save(&next)?;
            *entries = next;
        }
        Ok(())
    }

    pub fn allows(&self, tool: &str, input: &Value, cwd: &str) -> bool {
        let Some(command) = eligible(tool, input, cwd) else {
            return false;
        };
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let Some(index) = entries
            .iter()
            .position(|r| r.path == cwd && r.command == command)
        else {
            return false;
        };
        let mut next = entries.clone();
        next[index].uses = next[index].uses.saturating_add(1);
        if self.save(&next).is_err() {
            return false;
        }
        *entries = next;
        true
    }

    fn save(&self, entries: &[Rule]) -> Result<(), String> {
        save_atomic(&self.file, entries).map_err(|e| format!("{}: {e}", self.file.display()))
    }
}

fn save_atomic(path: &Path, entries: &[Rule]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = dir.join(format!(".rules-{}-{stamp}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.set_permissions(Permissions::from_mode(0o600))?;
        serde_json::to_writer_pretty(&mut file, entries)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// The command that an "Always allow" rule would cover, or None if it must always be asked.
pub fn eligible(tool: &str, input: &Value, cwd: &str) -> Option<String> {
    if !matches!(tool, "Bash" | "run_shell_command") {
        return None;
    }
    for (key, value) in input.as_object()? {
        match key.as_str() {
            "command" | "description" if value.is_string() => {}
            "timeout" if value.is_u64() => {}
            // "risk" is Qwen's own note about the command.
            "is_background" | "run_in_background" | "risk" if value == false => {}
            "directory" | "cwd" if value.as_str() == Some(cwd) => {}
            _ => return None,
        }
    }
    let command = input.get("command")?.as_str()?;
    valid(cwd, command).then(|| command.to_owned())
}

fn valid(cwd: &str, command: &str) -> bool {
    if !Path::new(cwd).is_absolute()
        || cwd.chars().any(char::is_control)
        || cwd.split('/').any(|part| matches!(part, "." | ".."))
        || !command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _./:=@,+-".contains(&b))
    {
        return false;
    }
    // Split only for inspection. The original string, including spacing, is the key.
    let words: Vec<_> = command.split_ascii_whitespace().collect();
    let go = matches!(words.first(), Some(&"go"));
    if words.iter().any(|w| {
        // Go's recursive package selector is a single three-dot component.
        let path = if go {
            w.strip_suffix("/...").unwrap_or(w)
        } else {
            w
        };
        w.starts_with('/') || w.contains("=/") || w.contains(":/") || path.contains("..")
    }) {
        return false;
    }

    // Options are tool-specific. In particular -p selects a Cargo package but
    // loads a plugin in pytest. Never stop inspecting arguments at "--".
    match words.as_slice() {
        ["cargo", "test" | "check" | "clippy" | "build", args @ ..] => args.iter().all(|a| {
            operand(a)
                || matches!(
                    *a,
                    "-q" | "--quiet"
                        | "-v"
                        | "--verbose"
                        | "--release"
                        | "--workspace"
                        | "--all"
                        | "--all-targets"
                        | "--all-features"
                        | "--no-default-features"
                        | "--features"
                        | "-p"
                        | "--package"
                        | "--lib"
                        | "--bins"
                        | "--bin"
                        | "--tests"
                        | "--test"
                        | "--doc"
                        | "--locked"
                        | "--offline"
                        | "--frozen"
                        | "--no-run"
                        | "--no-fail-fast"
                        | "--"
                        | "--nocapture"
                        | "--exact"
                        | "--ignored"
                        | "-D"
                        | "-Dwarnings"
                )
                || a.strip_prefix("--test-threads=").is_some_and(number)
        }),
        ["npm" | "pnpm" | "yarn" | "bun", "test", args @ ..] => js_args(args),
        ["npm" | "pnpm" | "yarn" | "bun", "run", script, args @ ..] => {
            script_name(script) && js_args(args)
        }
        ["pytest", args @ ..] | ["python", "-m", "pytest", args @ ..] => args.iter().all(|a| {
            operand(a)
                || matches!(
                    *a,
                    "-q" | "-v"
                        | "-vv"
                        | "-x"
                        | "-s"
                        | "-k"
                        | "-m"
                        | "--quiet"
                        | "--verbose"
                        | "--disable-warnings"
                        | "--tb=short"
                        | "--collect-only"
                        | "--maxfail=1"
                )
        }),
        ["go", "test" | "vet" | "build", args @ ..] => args.iter().all(|a| {
            operand(a)
                || matches!(
                    *a,
                    "-v" | "-race"
                        | "-short"
                        | "-cover"
                        | "-count=1"
                        | "-run"
                        | "-failfast"
                        | "-mod=readonly"
                )
        }),
        ["bundle", "exec", "rspec", args @ ..] | ["rspec", args @ ..] => args
            .iter()
            .all(|a| operand(a) || matches!(*a, "--fail-fast" | "--dry-run" | "--color")),
        ["bundle", "exec", "rubocop", args @ ..] | ["rubocop", args @ ..] => args
            .iter()
            .all(|a| operand(a) || matches!(*a, "--parallel" | "--display-cop-names")),
        ["vitest" | "jest", args @ ..] => js_args(args),
        ["tsc", args @ ..] => args.iter().all(|a| {
            operand(a) || matches!(*a, "--noEmit" | "--strict" | "--pretty" | "--skipLibCheck")
        }),
        ["eslint", args @ ..] => args
            .iter()
            .all(|a| operand(a) || matches!(*a, "--quiet" | "--max-warnings" | "--max-warnings=0")),
        ["make", "test"] => true,
        ["git", "status" | "diff" | "log", args @ ..] => args.iter().all(|a| {
            operand(a)
                || matches!(
                    *a,
                    "--" | "--short"
                        | "-s"
                        | "--branch"
                        | "-b"
                        | "--porcelain"
                        | "--porcelain=v1"
                        | "--porcelain=v2"
                        | "--stat"
                        | "--cached"
                        | "--staged"
                        | "--name-only"
                        | "--name-status"
                        | "--check"
                        | "--oneline"
                        | "--graph"
                        | "--decorate"
                        | "--all"
                        | "-n"
                        | "-p"
                        | "--no-ext-diff"
                        | "--no-textconv"
                )
                || a.strip_prefix("--max-count=")
                    .or_else(|| a.strip_prefix("-n"))
                    .or_else(|| a.strip_prefix('-'))
                    .is_some_and(number)
        }),
        _ => false,
    }
}

fn number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn operand(s: &str) -> bool {
    !s.starts_with(['-', '@', ':', '+'])
        && !s.contains('=')
        && !matches!(
            s,
            "rm" | "sudo" | "curl" | "install" | "publish" | "deploy" | "push"
        )
}

fn script_name(script: &str) -> bool {
    let mut parts = script.split(':');
    matches!(parts.next(), Some("test" | "lint" | "typecheck" | "build"))
        && parts.all(|s| {
            !s.is_empty()
                && operand(s)
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
}

fn js_args(args: &[&str]) -> bool {
    args.iter().all(|a| {
        matches!(
            *a,
            "--" | "--run"
                | "--runInBand"
                | "--watch=false"
                | "--silent"
                | "--verbose"
                | "--noEmit"
                | "--ci"
                | "--bail"
        ) || (operand(a) && !matches!(*a, "init" | "update" | "add" | "exec" | "x"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("kcb-rules-{}-{n}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("rules.json")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn supported_commands_keep_their_exact_spelling() {
        for cmd in [
            "cargo test -p app --lib -- --nocapture",
            "cargo check --workspace",
            "cargo clippy --all-targets -- -D warnings",
            "cargo build --release",
            "npm test -- --runInBand",
            "pnpm run test:unit",
            "yarn run lint",
            "bun run build",
            "npm run typecheck",
            "bun test",
            "yarn test",
            "pnpm test",
            "pytest -q tests/test_api.py::test_get",
            "python -m pytest -k parser",
            "go test -race ./...",
            "go vet ./...",
            "go build ./cmd/app",
            "bundle exec rspec spec",
            "bundle exec rubocop",
            "rspec spec/api_spec.rb:20",
            "rubocop lib",
            "vitest run",
            "jest --runInBand",
            "tsc --noEmit",
            "eslint .",
            "make test",
            "git status --short",
            "git diff --cached -- src/main.rs",
            "git log --oneline -10",
            "git log --max-count=5",
            "cargo  test",
            "git log -n10",
            "cargo test -- --test-threads=1",
        ] {
            for tool in ["Bash", "run_shell_command"] {
                let input = json!({"command":cmd, "description":"check", "timeout":120,
                    "directory":"/my repo", "is_background":false, "run_in_background":false});
                assert_eq!(
                    eligible(tool, &input, "/my repo").as_deref(),
                    Some(cmd),
                    "{cmd}"
                );
            }
        }
    }

    #[test]
    fn rejects_shell_syntax_and_unsafe_subcommands() {
        for cmd in [
            "",
            " ",
            "rm -rf .",
            "sudo cargo test",
            "curl host",
            "git push",
            "git reset",
            "git -C src status",
            "git status;rm",
            "cargo test && curl host",
            "pytest | sh",
            "cargo test\nrm",
            "cargo\ttest",
            "pytest $(id)",
            "pytest `id`",
            "pytest $HOME",
            "pytest >x",
            "pytest <x",
            "pytest 'a'",
            "pytest \"x\"",
            "pytest *.py",
            "pytest ~",
            "pytest a\\b",
            "pytest é",
            "pytest /tmp/x",
            "pytest ../x",
            "pytest a/../b",
            "pytest @args",
            "go test ../...",
            "git diff HEAD:/.env",
            "VAR=x cargo test",
            " /bin/pytest",
            "cargo install",
            "cargo publish",
            "cargo testx",
            "cargo run",
            "npm install",
            "npm publish",
            "npm run test:deploy",
            "npm run test:",
            "npm run testing",
            "yarn run deploy",
            "bun run test:install",
            "make test deploy",
            "make test SHELL=evil",
            "python script.py",
            "bundle exec sh",
        ] {
            assert!(!valid("/repo", cmd), "{cmd}");
        }
    }

    #[test]
    fn rejects_unsafe_options_even_attached_or_forwarded() {
        for cmd in [
            "cargo test --manifest-path=other",
            "cargo check --config foo",
            "cargo build -Cfoo",
            "cargo clippy --fix",
            "cargo test --target-dir out",
            "cargo test -- -oout",
            "npm test --script-shell=sh",
            "yarn run lint -- --fix",
            "bun test --preload evil",
            "pnpm test --dir other",
            "pytest -p plugin",
            "pytest -pplugin",
            "pytest -qpfoo",
            "python -m pytest -c config",
            "pytest --basetemp=dir",
            "pytest --junitxml=out",
            "go test -exec evil",
            "go test -exec=evil",
            "go vet -vettool=evil",
            "go build -toolexec evil",
            "go build -o out",
            "go test -C other",
            "bundle exec rubocop -A",
            "rubocop -a",
            "rubocop --autocorrect",
            "rspec -r evil",
            "bundle exec rspec --format evil",
            "vitest --config=x",
            "jest -u",
            "jest --setupFiles evil",
            "tsc @args",
            "tsc --outDir dir",
            "eslint --fix",
            "eslint --plugin evil",
            "eslint -oout",
            "make test -fother",
            "git diff --ext-diff",
            "git diff --output=out",
            "git log --output out",
            "git log -n10--output=out",
            "git log --max-count=",
            "cargo test -- --test-threads=1,evil",
            "git log --exec=evil",
            "git status -C other",
            "git diff --textconv",
        ] {
            assert!(!valid("/repo", cmd), "{cmd}");
        }
    }

    #[test]
    fn checks_every_input_field_and_folder() {
        let input = json!({"command":"cargo test"});
        for cwd in ["", ".", "relative", "/repo/../other", "/repo/.", "/repo\n"] {
            assert!(eligible("Bash", &input, cwd).is_none());
        }
        for tool in ["bash", "Shell", "Edit", "Bash "] {
            assert!(eligible(tool, &input, "/repo").is_none());
        }
        for bad in [Value::Null, json!([]), json!({}), json!({"command":123})] {
            assert!(eligible("Bash", &bad, "/repo").is_none());
        }
        for (key, value) in [
            ("description", json!({})),
            ("timeout", json!("1")),
            ("directory", json!("/repo/")),
            ("cwd", json!("/other")),
            ("is_background", json!(true)),
            ("run_in_background", json!("false")),
            ("dangerouslyDisableSandbox", json!(false)),
            ("env", json!({})),
            ("unknown", Value::Null),
        ] {
            let mut bad = input.clone();
            bad[key] = value;
            assert!(
                eligible("run_shell_command", &bad, "/repo").is_none(),
                "{key}"
            );
        }
    }

    #[test]
    fn exact_matches_survive_reload_and_revocation() {
        let temp = Temp::new();
        let rules = Rules::load(temp.file());
        assert!(rules.list().is_empty());
        assert!(rules.add("repo", "cargo test").is_err());
        assert!(rules.add("/repo", "cargo test --config evil").is_err());
        assert!(!temp.file().exists());
        rules.add("/repo", "cargo test").unwrap();
        let input = json!({"command":"cargo test"});
        for cwd in ["/Repo", "/repo/", "/repo/sub", "/repo2"] {
            assert!(!rules.allows("Bash", &input, cwd));
        }
        for cmd in [
            "cargo test --lib",
            "cargo  test",
            "git log -n10",
            "cargo test -- --test-threads=1",
            "cargo test ",
            "cargo check",
        ] {
            assert!(!rules.allows("Bash", &json!({"command":cmd}), "/repo"));
        }
        assert!(!rules.allows("Edit", &input, "/repo"));
        assert!(!rules.allows("Bash", &json!({"command":"cargo test","env":{}}), "/repo"));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let rules = rules.clone();
                let input = input.clone();
                std::thread::spawn(move || {
                    rules.add("/repo", "cargo test").unwrap();
                    assert!(rules.allows("run_shell_command", &input, "/repo"));
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(rules.list().len(), 1);
        assert_eq!(rules.list()[0].uses, 4);
        assert_eq!(
            fs::metadata(temp.file()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let loaded = Rules::load(temp.file());
        assert_eq!(loaded.list(), rules.list());
        loaded.add("/other", "cargo test").unwrap();
        loaded.remove(&rules.list()[0].id).unwrap();
        let loaded = Rules::load(temp.file());
        assert!(!loaded.allows("Bash", &input, "/repo"));
        assert!(loaded.allows("Bash", &input, "/other"));
    }

    #[test]
    fn corrupt_files_and_failed_writes_fail_closed() {
        let temp = Temp::new();
        for data in [
            "{",
            "{}",
            "[{}]",
            r#"[{"id":"1","path":"/repo","command":"rm","created":0,"uses":0}]"#,
        ] {
            fs::write(temp.file(), data).unwrap();
            assert!(Rules::load(temp.file()).list().is_empty());
        }
        let rules = Rules::load(temp.file());
        rules.add("/repo", "pytest").unwrap();
        let before = rules.list();
        fs::remove_file(temp.file()).unwrap();
        fs::create_dir(temp.file()).unwrap();
        assert!(rules.add("/repo", "cargo test").is_err());
        assert!(rules.remove(&before[0].id).is_err());
        assert!(!rules.allows("Bash", &json!({"command":"pytest"}), "/repo"));
        assert_eq!(rules.list(), before);
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn qwen_adds_a_risk_note() {
        let ask = |risk: bool| eligible("run_shell_command", &serde_json::json!({ "command": "git status", "risk": risk }), "/w");
        assert_eq!(ask(false).as_deref(), Some("git status"));
        assert_eq!(ask(true), None);
    }
}
