use crate::model::TerminalRef;
use std::collections::{BTreeSet, HashMap};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Run a helper, giving up after `limit`: Terminal may hang, or macOS may be asking the
/// user for permission.
fn run_for(cmd: &mut Command, limit: Duration) -> Option<Output> {
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let pid = child.id().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = rx.recv_timeout(limit);
    if out.is_err() {
        let _ = Command::new("kill").arg(pid).status();
    }
    out.ok()?.ok()
}

#[derive(Clone, Debug)]
pub struct TabInfo {
    pub app: String,
    pub window_id: String,
    pub tab_index: usize,
    pub tty: String,
    pub contents: String,
}

impl TabInfo {
    pub fn reference(&self) -> TerminalRef {
        TerminalRef {
            app: self.app.clone(),
            window_id: self.window_id.clone(),
            tab_index: self.tab_index,
            tty: self.tty.clone(),
        }
    }
}

const ENUMERATE_TERMINAL: &str = r#"
tell application "Terminal"
  set out to ""
  repeat with w in windows
    set wid to id of w
    set n to count of tabs of w
    repeat with i from 1 to n
      set c to contents of tab i of window id wid
      set tt to tty of tab i of window id wid
      set out to out & "WIN:" & (wid as text) & " TAB:" & (i as text) & " TTY:" & tt & linefeed & "---" & linefeed & c & linefeed & "===END===" & linefeed
    end repeat
  end repeat
  return out
end tell
"#;

/// Visible contents of every Terminal.app tab. Empty if Terminal is not running
/// or automation permission was denied.
pub fn enumerate() -> Vec<TabInfo> {
    let out = match run_for(Command::new("osascript").args(["-e", ENUMERATE_TERMINAL]), Duration::from_secs(10)) {
        Some(o) if o.status.success() => o.stdout,
        _ => return vec![],
    };
    let text = String::from_utf8_lossy(&out);
    let mut tabs = Vec::new();
    for block in text.split("===END===\n") {
        let block = block.trim_start_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        let mut lines = block.splitn(3, '\n');
        let header = lines.next().unwrap_or("");
        let sep = lines.next().unwrap_or("");
        let contents = lines.next().unwrap_or("");
        if sep != "---" || !header.starts_with("WIN:") {
            continue;
        }
        let mut wid = String::new();
        let mut tidx = 0usize;
        let mut tty = String::new();
        for part in header.split_whitespace() {
            if let Some(v) = part.strip_prefix("WIN:") {
                wid = v.to_string();
            } else if let Some(v) = part.strip_prefix("TAB:") {
                tidx = v.parse().unwrap_or(0);
            } else if let Some(v) = part.strip_prefix("TTY:") {
                tty = v.to_string();
            }
        }
        if wid.is_empty() || tidx == 0 {
            continue;
        }
        tabs.push(TabInfo {
            app: "Terminal".into(),
            window_id: wid,
            tab_index: tidx,
            tty,
            contents: contents.to_string(),
        });
    }
    tabs
}

#[derive(Clone, Debug)]
pub struct AgentProc {
    pub pid: u32,
    pub agent: String,
    pub tty: String,
    pub cwd: String,
}

/// Normalise to the bare `ttys001` form (`/dev/ttys001`, `ttys001`, `s001`).
pub fn norm_tty(tty: &str) -> String {
    let t = tty.trim().trim_start_matches("/dev/");
    if let Some(rest) = t.strip_prefix('s') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return format!("ttys{rest}");
        }
    }
    t.to_string()
}

const FRONT_TTY: &str = r#"tell application "Terminal" to get tty of selected tab of front window"#;

/// The tab in front, when Terminal is the app in use.
pub fn front_tty() -> Option<String> {
    let out = run_for(Command::new("osascript").args(["-e", FRONT_TTY]), Duration::from_secs(2))?;
    out.status.success().then(|| norm_tty(&String::from_utf8_lossy(&out.stdout)))
}

const SELECT_TAB: &str = r#"
on run argv
  set wanted to item 1 of argv
  tell application "Terminal"
    repeat with w in windows
      repeat with t in tabs of w
        if tty of t is wanted then
          set selected of t to true
          if miniaturized of w then set miniaturized of w to false
          set index of w to 1
          activate
          return "ok"
        end if
      end repeat
    end repeat
  end tell
  return "missing"
end run
"#;

/// Bring the Terminal tab with this tty to the front.
pub fn select_tab(tty: &str) -> Result<(), String> {
    if !is_real_tty(tty) {
        return Err("This agent isn't running in a terminal tab".into());
    }
    let tty = format!("/dev/{tty}");
    // Long enough to answer the permission dialog the first time.
    let out = run_for(Command::new("osascript").args(["-e", SELECT_TAB, &tty]), Duration::from_secs(60))
        .ok_or("Terminal didn't respond")?;
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("-1743") {
        return Err("Allow KitCutBar to control Terminal: System Settings → Privacy & Security → Automation.".into());
    }
    if !out.status.success() {
        return Err(format!("Terminal didn't respond: {}", err.trim()));
    }
    if String::from_utf8_lossy(&out.stdout).trim() == "ok" {
        Ok(())
    } else {
        Err("That Terminal tab is no longer open".into())
    }
}

pub fn is_real_tty(tty: &str) -> bool {
    tty.strip_prefix("ttys")
        .is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit()))
}

fn agent_basename(name: &str) -> Option<&'static str> {
    let stem = [".js", ".mjs", ".cjs"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))
        .unwrap_or(name);
    match stem {
        "codex" => Some("codex"),
        "gemini" | "gemini-cli" => Some("gemini"),
        "qwen" | "qwen-code" => Some("qwen"),
        _ => None,
    }
}

/// Recognise the agent from the executable basename, or from the script path
/// basename when launched via node/bun. Arbitrary arguments never count.
fn agent_from_command(command: &str) -> Option<&'static str> {
    let mut tokens = command.split_whitespace();
    let exe = tokens.next()?;
    let base = exe.rsplit('/').next().unwrap_or(exe);
    if let Some(agent) = agent_basename(base) {
        return Some(agent);
    }
    if base == "node" || base == "bun" {
        let script = tokens.find(|t| !t.starts_with('-'))?;
        // A bare word after a flag (e.g. `node -e codex`) is an argument, not a script.
        if !script.contains('/') {
            return None;
        }
        return agent_basename(script.rsplit('/').next().unwrap_or(script));
    }
    None
}

/// (pid, agent, normalised tty) for agent processes with a real tty.
fn parse_ps_agents(output: &str) -> Vec<(u32, &'static str, String)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let mut it = line.split_whitespace();
        let pid = match it.next().and_then(|s| s.parse::<u32>().ok()) {
            Some(p) => p,
            None => continue,
        };
        let tty = match it.next() {
            Some(t) => norm_tty(t),
            None => continue,
        };
        if !is_real_tty(&tty) {
            continue;
        }
        let command = it.collect::<Vec<_>>().join(" ");
        if let Some(agent) = agent_from_command(&command) {
            out.push((pid, agent, tty));
        }
    }
    out
}

/// pid → cwd from `lsof -a -d cwd -Fpn` output.
fn parse_lsof_cwds(output: &str) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let mut pid = None;
    for line in output.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(p), Some(n)) = (pid, line.strip_prefix('n')) {
            map.insert(p, n.to_string());
        }
    }
    map
}

/// Running agent CLIs with a controlling terminal: one ps, then one lsof.
pub fn agent_procs() -> Vec<AgentProc> {
    let ps = match Command::new("ps").args(["-axo", "pid=,tty=,command="]).output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => return vec![],
    };
    let candidates = parse_ps_agents(&String::from_utf8_lossy(&ps));
    if candidates.is_empty() {
        return vec![];
    }
    let pids = candidates.iter().map(|(p, ..)| p.to_string()).collect::<Vec<_>>().join(",");
    // lsof exits non-zero if a listed pid vanished; its stdout is still usable.
    let lsof = match Command::new("lsof").args(["-a", "-d", "cwd", "-Fpn", "-p", &pids]).output() {
        Ok(o) => o.stdout,
        Err(_) => return vec![],
    };
    let cwds = parse_lsof_cwds(&String::from_utf8_lossy(&lsof));
    let mut procs: Vec<AgentProc> = Vec::new();
    for (pid, agent, tty) in candidates {
        if let Some(cwd) = cwds.get(&pid) {
            // Parent/child of the same agent on one tty collapse to one entry.
            if !procs.iter().any(|p| p.agent == agent && p.tty == tty && &p.cwd == cwd) {
                procs.push(AgentProc { pid, agent: agent.into(), tty, cwd: cwd.clone() });
            }
        }
    }
    procs
}

/// The tab for an agent session, only when exactly one distinct process tty
/// matches the exact cwd and exactly one tab owns that tty. Ambiguity → None.
pub fn find_agent_tab<'a>(tabs: &'a [TabInfo], procs: &[AgentProc], agent: &str, path: &str) -> Option<&'a TabInfo> {
    if path.is_empty() {
        return None;
    }
    let ttys: BTreeSet<String> = procs
        .iter()
        .filter(|p| p.agent == agent && p.cwd == path)
        .map(|p| norm_tty(&p.tty))
        .collect();
    if ttys.len() != 1 {
        return None;
    }
    let tty = ttys.iter().next()?;
    let mut matches = tabs.iter().filter(|t| norm_tty(&t.tty) == *tty);
    let tab = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(tab)
}

/// Text of the highlighted menu option, if the line carries a ❯/›/●/> marker
/// after box-drawing characters and spaces, with optional numbering.
fn highlighted_option(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c));
    let mut chars = rest.chars();
    if !matches!(chars.next()?, '❯' | '›' | '●' | '>') {
        return None;
    }
    let rest = chars.as_str().trim_start();
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    Some(rest[digits..].trim_start_matches(['.', ')']).trim_start())
}

/// Only wordings known to approve once. Anything else, such as the first half of a wrapped
/// "Yes, and don't ask again", is left to the terminal.
fn affirmative_once(option: &str) -> bool {
    let o = option.trim_end_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c));
    let o = o.strip_suffix("(y)").unwrap_or(o).trim_end().to_lowercase();
    matches!(
        o.as_str(),
        "yes" | "yes, proceed" | "yes, allow once" | "yes, just this once" | "allow once" | "approve" | "approve once"
    )
}

/// Where a prompt can begin: its box, or its question.
fn is_prompt_start(line: &str) -> bool {
    let l = line.trim_start_matches(|c: char| c.is_whitespace() || c == '│' || c == '┃');
    let q = l.to_lowercase();
    l.starts_with(['╭', '┌'])
        || ["allow ", "do you want", "would you like", "apply "].iter().any(|p| q.starts_with(p))
}

/// Marks a prompt whose beginning isn't on screen.
const CUT: &str = "… the beginning is not visible here\n";

/// Whether the whole prompt was captured, so that it can be answered from the panel.
pub fn complete(block: &str) -> bool {
    !block.starts_with(CUT)
}

/// Index of the line where the last `n` non-blank lines begin.
fn last_lines(lines: &[&str], n: usize) -> usize {
    let filled = lines.iter().enumerate().rev().filter(|(_, l)| !l.trim().is_empty());
    filled.take(n).last().map_or(0, |(i, _)| i)
}

/// The approval prompt at the bottom of the screen, only when the highlighted menu option
/// is an affirmative one-time choice — or, for gemini, a literal [y/n] prompt on the last
/// non-blank line. If the start of the prompt can't be found, the text is marked as cut.
pub fn approval_block(contents: &str, agent: &str) -> Option<String> {
    if !matches!(agent, "codex" | "gemini" | "qwen") {
        return None;
    }
    let lines: Vec<&str> = contents.lines().collect();
    let end = lines.iter().rposition(|l| !l.trim().is_empty())? + 1;
    let lines = &lines[..end];
    let tail = &lines[last_lines(lines, 20)..];
    let highlighted: Vec<&str> = tail.iter().filter_map(|l| highlighted_option(l)).collect();
    let ok = if !highlighted.is_empty() {
        highlighted.len() == 1 && affirmative_once(highlighted[0])
    } else {
        agent == "gemini" && tail.last().is_some_and(|l| l.to_lowercase().contains("[y/n]"))
    };
    if !ok {
        return None;
    }
    // The earliest candidate: a command may itself contain a line that looks like a start.
    let wide = &lines[last_lines(lines, 80)..];
    let whole = wide.iter().position(|l| is_prompt_start(l)).map(|i| wide[i..].join("\n").trim().to_string());
    let block = whole
        .filter(|b| b.chars().count() <= 4000)
        .unwrap_or_else(|| format!("{CUT}{}", tail.join("\n").trim()));
    (block.chars().count() <= 4000).then_some(block)
}

fn response_mode(agent: &str, approve: bool, block: &str) -> &'static str {
    if agent == "gemini" && block.to_lowercase().contains("[y/n]") {
        if approve { "y" } else { "n" }
    } else if approve {
        "return"
    } else {
        "escape"
    }
}

const SEND_SCRIPT: &str = r#"
on run argv
  set wid to (item 1 of argv) as integer
  set ti to (item 2 of argv) as integer
  set mode to item 3 of argv
  set expectedTTY to item 4 of argv
  set expectedPrompt to item 5 of argv
  tell application "System Events" to set frontApp to name of first application process whose frontmost is true
  try
    tell application "Terminal"
      set selected of tab ti of window id wid to true
      set index of window id wid to 1
      activate
    end tell
    delay 0.3
    tell application "System Events"
      if name of first application process whose frontmost is true is not "Terminal" then error "Terminal is not frontmost"
    end tell
    tell application "Terminal" to set frontTTY to tty of selected tab of window 1
    if frontTTY is not expectedTTY then error "Front terminal tab does not match"
    tell application "Terminal" to set nowShown to contents of selected tab of window 1
    if nowShown does not contain expectedPrompt then error "The prompt changed"
    tell application "System Events"
      if mode is "return" then
        key code 36
      else if mode is "escape" then
        key code 53
      else if mode is "y" then
        keystroke "y"
        delay 0.1
        key code 36
      else if mode is "n" then
        keystroke "n"
        delay 0.1
        key code 36
      end if
    end tell
  on error errMsg number errNum
    tell application frontApp to activate
    error errMsg number errNum
  end try
  delay 0.2
  tell application frontApp to activate
end run
"#;

/// Re-verify the exact prompt the user saw on the same tty, then send the
/// approval/denial keystroke and restore focus. Requires Accessibility
/// permission for KitCutBar.
pub fn send_response(tab: &TabInfo, agent: &str, approve: bool, expected: &str) -> Result<(), String> {
    if !matches!(agent, "codex" | "gemini" | "qwen") {
        return Err(format!("Unsupported agent: {agent}"));
    }
    let changed = || "The prompt changed — check the terminal.".to_string();
    let tty = norm_tty(&tab.tty);
    if !is_real_tty(&tty) {
        return Err(changed());
    }
    let tabs = enumerate();
    let mut matches = tabs.iter().filter(|t| norm_tty(&t.tty) == tty);
    let fresh = matches.next().ok_or_else(changed)?;
    if matches.next().is_some() {
        return Err(changed());
    }
    let block = approval_block(&fresh.contents, agent).ok_or_else(changed)?;
    // Exact, because spaces can matter in a command.
    if !complete(&block) || block != expected {
        return Err(changed());
    }
    let mode = response_mode(agent, approve, &block);
    let wid: String = fresh.window_id.chars().filter(|c| c.is_ascii_digit()).collect();
    if wid.is_empty() || fresh.tab_index == 0 {
        return Err("Invalid terminal tab reference".into());
    }
    let out = Command::new("osascript")
        .arg("-e")
        .arg(SEND_SCRIPT)
        .arg(&wid)
        .arg(fresh.tab_index.to_string())
        .arg(mode)
        .arg(&fresh.tty)
        .arg(&block)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("-1743")
        || err.contains("not allowed assistive")
        || err.contains("1002")
        || err.contains("not allowed to send keystrokes")
    {
        Err("Accessibility permission needed: System Settings → Privacy & Security → Accessibility → enable KitCutBar, then try again.".into())
    } else if err.contains("The prompt changed") {
        Err(changed())
    } else {
        Err(format!("Terminal automation failed: {}", err.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(tty: &str, contents: &str) -> TabInfo {
        TabInfo {
            app: "Terminal".into(),
            window_id: "1".into(),
            tab_index: 1,
            tty: tty.into(),
            contents: contents.into(),
        }
    }

    fn proc_(agent: &str, tty: &str, cwd: &str) -> AgentProc {
        AgentProc { pid: 1, agent: agent.into(), tty: tty.into(), cwd: cwd.into() }
    }

    #[test]
    fn tty_normalisation() {
        assert_eq!(norm_tty("/dev/ttys001"), "ttys001");
        assert_eq!(norm_tty("ttys001"), "ttys001");
        assert_eq!(norm_tty("s001"), "ttys001");
        assert_eq!(norm_tty("??"), "??");
        assert!(!is_real_tty("??"));
        assert!(is_real_tty("ttys012"));
    }

    #[test]
    fn agent_from_executable_or_script_path() {
        assert_eq!(agent_from_command("codex --model gpt-5"), Some("codex"));
        assert_eq!(agent_from_command("/usr/local/bin/gemini"), Some("gemini"));
        assert_eq!(agent_from_command("node /opt/homebrew/bin/qwen"), Some("qwen"));
        assert_eq!(agent_from_command("bun /Users/x/.bun/bin/gemini-cli"), Some("gemini"));
        assert_eq!(agent_from_command("node /opt/homebrew/lib/node_modules/@qwen-code/qwen-code/dist/cli.js"), None);
        assert_eq!(agent_from_command("node /usr/local/bin/qwen-code"), Some("qwen"));
        assert_eq!(agent_from_command("/bin/zsh -l"), None);
    }

    #[test]
    fn agent_not_matched_from_arguments() {
        assert_eq!(agent_from_command("vim codex.md"), None);
        assert_eq!(agent_from_command("grep -r codex ."), None);
        assert_eq!(agent_from_command("tail -f /var/log/qwen.log"), None);
        assert_eq!(agent_from_command("node -e codex"), None);
        assert_eq!(agent_from_command("claude"), None);
    }

    #[test]
    fn ps_parsing_skips_headless_and_unrelated() {
        let ps = "  501 ttys001 /usr/local/bin/codex --model gpt-5\n\
                  502 ttys001 node /opt/homebrew/bin/codex\n\
                  503 ?? /usr/sbin/syslogd\n\
                  504 s002 bun /Users/x/.bun/bin/gemini-cli\n\
                  505 s003 vim codex.md\n\
                  506 s004 node -e codex\n";
        let got = parse_ps_agents(ps);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], (501, "codex", "ttys001".to_string()));
        assert_eq!(got[1], (502, "codex", "ttys001".to_string()));
        assert_eq!(got[2], (504, "gemini", "ttys002".to_string()));
    }

    #[test]
    fn lsof_parsing() {
        let out = "p501\nn/Users/x/p\np502\nn/Users/x/p\np504\nn/Users/x/g\n";
        let map = parse_lsof_cwds(out);
        assert_eq!(map.get(&501).map(String::as_str), Some("/Users/x/p"));
        assert_eq!(map.get(&504).map(String::as_str), Some("/Users/x/g"));
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn finds_unique_tty_with_exact_cwd() {
        let tabs = vec![tab("/dev/ttys001", "codex tui"), tab("/dev/ttys002", "shell")];
        // parent + child of the same agent on one tty, tty spelled differently
        let procs = vec![proc_("codex", "ttys001", "/p"), proc_("codex", "s001", "/p")];
        let t = find_agent_tab(&tabs, &procs, "codex", "/p").expect("tab");
        assert_eq!(t.tty, "/dev/ttys001");
    }

    #[test]
    fn ambiguous_tty_is_none() {
        let tabs = vec![tab("/dev/ttys001", "a"), tab("/dev/ttys002", "b")];
        let procs = vec![proc_("codex", "ttys001", "/p"), proc_("codex", "ttys002", "/p")];
        assert!(find_agent_tab(&tabs, &procs, "codex", "/p").is_none());
    }

    #[test]
    fn duplicate_tab_tty_is_none() {
        let tabs = vec![tab("/dev/ttys001", "a"), tab("ttys001", "b")];
        let procs = vec![proc_("codex", "ttys001", "/p")];
        assert!(find_agent_tab(&tabs, &procs, "codex", "/p").is_none());
    }

    #[test]
    fn cwd_must_match_exactly() {
        let tabs = vec![tab("/dev/ttys001", "a")];
        let procs = vec![proc_("codex", "ttys001", "/p/sub")];
        assert!(find_agent_tab(&tabs, &procs, "codex", "/p").is_none());
        assert!(find_agent_tab(&tabs, &procs, "codex", "").is_none());
        assert!(find_agent_tab(&tabs, &procs, "qwen", "/p/sub").is_none());
    }

    #[test]
    fn detects_codex_menu_approval() {
        let c = "╭─────────────────────────────────────────────╮\n\
                 │ Allow command?                              │\n\
                 │   $ rm -rf build                            │\n\
                 │ ❯ Yes, proceed                              │\n\
                 │   Yes, and don't ask again this session     │\n\
                 │   No, and tell Codex what to do differently │\n\
                 ╰─────────────────────────────────────────────╯\n";
        let block = approval_block(c, "codex").expect("block");
        assert!(block.contains("Allow command?"));
        assert!(block.contains("Yes, proceed"));
    }

    #[test]
    fn detects_qwen_menu_approval() {
        let c = "Do you want to allow this tool call?\n❯ 1. Yes\n  2. Yes, and don't ask again this session\n  3. No, escalate\n";
        let block = approval_block(c, "qwen").expect("block");
        assert!(block.contains("1. Yes"));
    }

    #[test]
    fn persistent_options_are_rejected() {
        for opt in [
            "❯ 2. Yes, and don't ask again",
            "❯ 2. Yes, and don’t ask again",
            "❯ Yes, allow always",
            "❯ 2. Yes, for this session",
            "❯ 3. Approve for this session",
        ] {
            let c = format!("Allow command?\n{opt}\n  3. No\n");
            assert!(approval_block(&c, "codex").is_none(), "{opt}");
        }
    }

    #[test]
    fn question_menu_is_rejected() {
        let c = "Which file should I edit?\n❯ 1. src/main.rs\n  2. src/lib.rs\n";
        assert!(approval_block(c, "qwen").is_none());
    }

    #[test]
    fn multiple_highlights_are_rejected() {
        let c = "Allow command?\n❯ Yes, proceed\n❯ No\n";
        assert!(approval_block(c, "codex").is_none());
    }

    #[test]
    fn detects_gemini_yn_prompt() {
        let c = "Gemini CLI\nAllow execution of: 'pip install pandas'?\n[y/N] ";
        assert!(approval_block(c, "gemini").is_some());
    }

    #[test]
    fn detects_gemini_menu_approval() {
        let c = "╭───────────────────────────────────────────╮\n\
                 │ Allow execution of: 'pip install pandas'? │\n\
                 │ ● 1. Yes, allow once                      │\n\
                 │   2. Yes, allow always                    │\n\
                 │   3. No, suggest changes (esc)            │\n\
                 ╰───────────────────────────────────────────╯\n";
        assert!(approval_block(c, "gemini").is_some());
    }

    #[test]
    fn gemini_yn_must_be_last_line() {
        let c = "Allow execution?\n[y/N]\nDone.\nMore output\n";
        assert!(approval_block(c, "gemini").is_none());
    }

    #[test]
    fn yn_alone_is_not_a_codex_prompt() {
        let c = "Allow command?\n[y/n]\n";
        assert!(approval_block(c, "codex").is_none());
    }

    #[test]
    fn no_false_positive_on_normal_output() {
        let c = "Editing src/main.rs\n✓ tests passed\nDone in 4m\n";
        assert!(approval_block(c, "qwen").is_none());
        assert!(approval_block(c, "codex").is_none());
        assert!(approval_block(c, "gemini").is_none());
    }

    #[test]
    fn no_false_positive_on_transcript_mention() {
        let mut c = String::from("Do you want to proceed?\n❯ 1. Yes\n");
        for i in 0..30 {
            c.push_str(&format!("line {i} of normal output\n"));
        }
        assert!(approval_block(&c, "qwen").is_none());
    }

    #[test]
    fn trailing_blank_lines_are_ignored() {
        let c = "Allow command?\n❯ Yes, proceed\n  No\n\n\n   \n";
        assert!(approval_block(c, "codex").is_some());
    }

    #[test]
    fn oversized_block_is_none_not_truncated() {
        let c = format!("{}\n❯ Yes, proceed\n", "x".repeat(4100));
        assert!(approval_block(&c, "codex").is_none());
    }

    #[test]
    fn claude_is_unsupported() {
        let c = "Do you want to proceed?\n❯ 1. Yes\n";
        assert!(approval_block(c, "claude").is_none());
        assert!(send_response(&tab("/dev/ttys001", c), "claude", true, "").is_err());
    }

    #[test]
    fn response_modes() {
        assert_eq!(response_mode("gemini", true, "Allow?\n[y/N]"), "y");
        assert_eq!(response_mode("gemini", false, "Allow?\n[y/N]"), "n");
        assert_eq!(response_mode("gemini", true, "● Yes, allow once"), "return");
        assert_eq!(response_mode("gemini", false, "● Yes, allow once"), "escape");
        assert_eq!(response_mode("codex", true, "❯ Yes, proceed"), "return");
        assert_eq!(response_mode("qwen", false, "❯ 1. Yes"), "escape");
    }

    #[test]
    fn a_wrapped_option_is_not_a_plain_yes() {
        for opt in ["❯ 2. Yes,", "❯ 2. Yes, and", "❯ Yes, proceed without asking"] {
            let c = format!("Allow command?\n{opt}\n  don't ask again this session\n  3. No\n");
            assert!(approval_block(&c, "codex").is_none(), "{opt}");
        }
        assert!(approval_block("Would you like to run this?\n› 1. Yes, proceed (y)\n  2. No\n", "codex").is_some());
    }

    #[test]
    fn a_long_command_is_shown_whole_or_marked_as_cut() {
        let long = |n: usize| (0..n).map(|i| format!("echo {i}\n")).collect::<String>();
        let menu = "❯ 1. Yes\n  2. No\n";
        let b = approval_block(&format!("Allow command?\n{}{menu}", long(40)), "codex").unwrap();
        assert!(complete(&b) && b.contains("echo 0\n"));
        let b = approval_block(&format!("Allow command?\n{}{menu}", long(100)), "codex").unwrap();
        assert!(!complete(&b));
        let b = approval_block(&format!("Allow command?\necho first\nAllow this too?\n{menu}"), "codex").unwrap();
        assert!(b.contains("echo first"), "a fake start can't hide lines");
    }

    #[test]
    fn a_silent_helper_is_stopped() {
        let t = std::time::Instant::now();
        assert!(run_for(Command::new("sleep").arg("5"), Duration::from_millis(200)).is_none());
        assert!(t.elapsed() < Duration::from_secs(2));
        let out = run_for(Command::new("printf").arg("hi"), Duration::from_secs(2)).unwrap();
        assert_eq!(out.stdout, b"hi");
        // More than a pipe holds.
        let big = run_for(Command::new("sh").args(["-c", "yes | head -c 300000"]), Duration::from_secs(5)).unwrap();
        assert_eq!(big.stdout.len(), 300_000);
    }
}
