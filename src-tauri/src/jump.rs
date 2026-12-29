//! Finds the window an agent runs in and brings it to the front.

use crate::model::Session;
use crate::terminal::{self, AgentProc};
use std::collections::HashMap;
use std::process::Command;

struct Proc {
    parent: u32,
    tty: String,
    command: String,
}

fn processes() -> HashMap<u32, Proc> {
    let out = Command::new("ps").args(["-axo", "pid=,ppid=,tty=,command="]).output();
    match out {
        Ok(o) if o.status.success() => parse(&String::from_utf8_lossy(&o.stdout)),
        _ => HashMap::new(),
    }
}

fn parse(ps: &str) -> HashMap<u32, Proc> {
    ps.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let parent = w.next()?.parse().ok()?;
            let tty = w.next()?.to_string();
            Some((pid, Proc { parent, tty, command: w.collect::<Vec<_>>().join(" ") }))
        })
        .collect()
}

/// The app a process was started from: the nearest ancestor inside an app bundle.
fn host_app(procs: &HashMap<u32, Proc>, pid: u32) -> Option<String> {
    let mut at = procs.get(&pid)?.parent;
    for _ in 0..32 {
        let p = procs.get(&at)?;
        // Command-line tools can ship as bundles too (Claude does), hence the folders.
        // Helpers live in nested bundles; the outermost one is the app itself.
        if p.command.starts_with("/Applications/")
            || p.command.starts_with("/System/Applications/")
            || p.command.contains("/Applications/") && p.command.starts_with("/Users/")
        {
            if let Some(end) = p.command.find(".app/Contents/") {
                return Some(p.command[..end + 4].to_string());
            }
        }
        at = p.parent;
    }
    None
}

/// The one process that runs this session; None when it can't be told apart from others.
pub fn agent_pid(s: &Session, agents: &[AgentProc]) -> Option<u32> {
    if s.agent == "claude" {
        return s.pid;
    }
    let mut here = agents.iter().filter(|p| p.agent == s.agent && !s.path.is_empty() && p.cwd == s.path);
    let first = here.next()?;
    here.all(|p| p.tty == first.tty).then_some(first.pid)
}

/// Where a process shows its prompts.
pub struct Place {
    pub app: String,
    tty: String,
}

pub fn place(pid: u32) -> Option<Place> {
    let procs = processes();
    let app = host_app(&procs, pid)?;
    Some(Place { app, tty: terminal::norm_tty(&procs.get(&pid)?.tty) })
}

impl Place {
    fn is_terminal(&self) -> bool {
        self.app.ends_with("/Terminal.app")
    }

    pub fn terminal_in_front(&self) -> bool {
        self.is_terminal() && terminal::is_real_tty(&self.tty) && self.in_front()
    }

    /// Whether the user is looking at it right now.
    pub fn in_front(&self) -> bool {
        let front = objc2_app_kit::NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .and_then(|a| a.bundleURL())
            .and_then(|u| u.path())
            .map(|p| p.to_string());
        if front.is_none_or(|f| f.trim_end_matches('/') != self.app) {
            return false;
        }
        !self.is_terminal() || terminal::front_tty().is_some_and(|t| t == self.tty)
    }

    pub fn show(&self) -> Result<(), String> {
        if self.is_terminal() {
            return terminal::select_tab(&self.tty);
        }
        let ok = Command::new("open").args(["-a", &self.app]).status().is_ok_and(|s| s.success());
        if ok { Ok(()) } else { Err(format!("Couldn't open {}", self.app)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "\
    1     0 ??      /sbin/launchd
  100     1 ??      /System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal
  101   100 ttys001 login -pf me
  102   101 ttys001 -zsh
  103   102 ttys001 /Users/me/.local/share/claude/claude.app/Contents/MacOS/claude
  200     1 ??      /Applications/Some IDE.app/Contents/MacOS/Electron
  201   200 ??      /Applications/Some IDE.app/Contents/Frameworks/Helper (Plugin).app/Contents/MacOS/Helper (Plugin)
  202   201 ttys002 /bin/zsh -il
  203   202 ttys002 codex
  300     1 ??      tmux new-session
  301   300 ttys003 codex";

    #[test]
    fn finds_the_app_an_agent_runs_in() {
        let p = parse(PS);
        assert_eq!(host_app(&p, 103).unwrap(), "/System/Applications/Utilities/Terminal.app");
        assert_eq!(host_app(&p, 203).unwrap(), "/Applications/Some IDE.app");
        assert_eq!(host_app(&p, 301), None, "tmux belongs to no window");
        assert_eq!(host_app(&p, 999), None);
    }

    #[test]
    fn never_guesses_between_two_agents() {
        let proc = |pid, tty: &str| AgentProc { pid, agent: "codex".into(), tty: tty.into(), cwd: "/w".into() };
        let s = Session::new("codex", "a", "/w");
        assert_eq!(agent_pid(&s, &[proc(1, "ttys001"), proc(2, "ttys001")]), Some(1));
        assert_eq!(agent_pid(&s, &[proc(1, "ttys001"), proc(2, "ttys002")]), None);
        assert_eq!(agent_pid(&s, &[]), None);
    }
}
