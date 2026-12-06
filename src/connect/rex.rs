//! The Rex backend (superlogical.com/rex): a terminal whose server
//! keeps sessions of tabs of panes — "windows" of "blocks" to its CLI.
//! `rex ls` and `rex window ls` give that nesting, and a block's
//! `process` method says what runs in it. A block id only resolves
//! together with its session (`-b` alone searches the default one), so
//! a target id carries both.
//!
//! `process` reports the resolved executable: a versioned Claude Code
//! install is named "2.1.337", where `argv0` still says the `claude` it
//! was launched as. Names are read from `argv0` first for that reason.
//! It also reports only what holds the terminal and what started that,
//! so an agent whose launcher stays in front of it — npm's codex is a
//! child of `node` — is looked up in `ps`, below the process Rex named.
//!
//! The prompt goes in with `rex send`, which types raw bytes: a newline
//! stays a newline, and Claude Code keeps a multi-line prompt whole and
//! unsubmitted (verified against 2.1.337). A paste event would arrive
//! bracketed, and Claude Code collapses that to a "[Pasted text]"
//! placeholder — nothing left to edit under `submit = false`. Enter is
//! a separate key, exactly like the tmux bridge.
//!
//! Unlike tmux and cmux, Rex knows what an agent is doing: agents
//! report their state to the terminal with OSC 7501, and the block's
//! `program_status` method reads it back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

use super::{AGENT_NAMES, AgentTarget, Bridge, Place, parse_ancestry, run_cli, short_path};

/// Rex sets this in every terminal — the "you are inside Rex" marker.
pub(super) const INSIDE_ENV: &str = "REX_BLOCK";

/// The block type that runs a process; a tunnel or a viewer has none.
const TERMINAL: &str = "com.superlogical.terminal";

pub(super) fn make() -> Box<dyn Bridge> {
    Box::new(Rex {
        cli: cli_path(),
        own_block: std::env::var(INSIDE_ENV).ok(),
    })
}

/// Every Rex terminal carries the directory of the CLI bundled with its
/// server, which need not be on `PATH`; outside one, hope it is.
pub(super) fn cli_path() -> String {
    std::env::var("REX_BIN_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(&dir).join("rex").display().to_string())
        .unwrap_or_else(|| "rex".to_string())
}

struct Rex {
    cli: String,
    /// Drift's own pane (`$REX_BLOCK`), excluded from the target list.
    own_block: Option<String>,
}

impl Bridge for Rex {
    fn label(&self) -> &'static str {
        "rex"
    }

    fn targets(&self) -> Result<Vec<AgentTarget>> {
        let sessions = parse_sessions(&self.call(&["ls", "--json"])?)?;
        let panes = panes_of(&sessions, |session| {
            self.call(&["window", "ls", "-s", &session.session_id, "--json"])
        })?;
        // One process snapshot serves every pane. Without it only the
        // agents behind a launcher go unseen, so its failure is no error.
        let processes = run_cli("ps", &["-A", "-o", "pid=,ppid=,comm="]).unwrap_or_default();
        let tree = parse_ancestry(&processes);
        let probes = settle(self.probe_all(&panes, &tree))?;
        Ok(resolve_targets(&panes, probes, self.own_block.as_deref()))
    }

    fn send(&self, target_id: &str, text: &str, submit: bool) -> Result<()> {
        let (session, block) = split_id(target_id)?;
        // `--` so a prompt starting with `-` is never read as a flag.
        self.call(&["send", "-s", session, "-b", block, "--", text])?;
        if submit {
            self.call(&["send-key", "-s", session, "-b", block, "enter"])?;
        }
        Ok(())
    }
}

impl Rex {
    fn call(&self, args: &[&str]) -> Result<String> {
        run_cli(&self.cli, &call_args(args))
    }

    /// One `rex` call per pane, side by side: each costs about 30 ms, and
    /// a dozen panes in a row would stall the `s` key. Drift's own pane
    /// is not asked.
    fn probe_all(
        &self,
        panes: &[Pane],
        tree: &HashMap<u32, (u32, &str)>,
    ) -> Vec<Option<Result<Option<Probe>>>> {
        std::thread::scope(|scope| {
            let handles: Vec<_> = panes
                .iter()
                .map(|pane| {
                    (Some(pane.block.as_str()) != self.own_block.as_deref())
                        .then(|| scope.spawn(|| self.probe(pane, tree)))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.and_then(|handle| handle.join().ok()))
                .collect()
        })
    }

    /// The agent in a pane, if one runs there. Only an agent's status is
    /// worth a second call.
    fn probe(&self, pane: &Pane, tree: &HashMap<u32, (u32, &str)>) -> Result<Option<Probe>> {
        let method = |name| {
            self.call(&[
                "block",
                "call",
                "-s",
                &pane.session,
                "-b",
                &pane.block,
                name,
            ])
        };
        let process = method("process")?;
        let Some((agent, cwd)) = agent_in(&process).or_else(|| launched_agent_in(&process, tree))
        else {
            return Ok(None);
        };
        let status = method("program_status")
            .map(|json| status_of(&json))
            .unwrap_or_default();
        Ok(Some(Probe { agent, cwd, status }))
    }
}

/// `backend = "rex"` works from outside Rex too, and there the CLI's
/// default would start a server just because `s` was pressed.
fn call_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    std::iter::once("--autostart=false")
        .chain(args.iter().copied())
        .collect()
}

/// `rex ls --json`.
#[derive(Deserialize)]
struct Sessions {
    #[serde(default)]
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    #[serde(default)]
    label: String,
}

/// `rex window ls -s SESSION --json`: windows hold layers hold blocks.
#[derive(Deserialize)]
struct Windows {
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    window_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(default)]
    blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    block_id: String,
    #[serde(default)]
    creator_name: String,
}

/// One terminal pane, with the tab and session it sits in.
struct Pane {
    session: String,
    session_label: String,
    window: String,
    window_label: String,
    block: String,
}

/// What probing a pane found: the agent running in it.
struct Probe {
    agent: &'static str,
    cwd: PathBuf,
    status: String,
}

fn parse_sessions(json: &str) -> Result<Vec<Session>> {
    let listing: Sessions =
        serde_json::from_str(json.trim()).context("unexpected `rex ls` output")?;
    Ok(listing.sessions)
}

fn parse_panes(session: &Session, json: &str) -> Result<Vec<Pane>> {
    let listing: Windows =
        serde_json::from_str(json.trim()).context("unexpected `rex window ls` output")?;
    let mut panes = Vec::new();
    for window in &listing.windows {
        for block in window.layers.iter().flat_map(|layer| &layer.blocks) {
            if block.creator_name != TERMINAL {
                continue;
            }
            panes.push(Pane {
                session: session.session_id.clone(),
                session_label: session.label.clone(),
                window: window.window_id.clone(),
                window_label: window.label.clone(),
                block: block.block_id.clone(),
            });
        }
    }
    Ok(panes)
}

/// Every session's panes. A session can close between `rex ls` and its
/// own listing; the others still hold agents worth sending to. When no
/// session lists at all, the failure is not a race, and it is the
/// answer.
fn panes_of(
    sessions: &[Session],
    windows_of: impl Fn(&Session) -> Result<String>,
) -> Result<Vec<Pane>> {
    let mut panes = Vec::new();
    let mut listed = false;
    let mut failure = None;
    for session in sessions {
        match windows_of(session) {
            Ok(json) => {
                listed = true;
                panes.extend(parse_panes(session, &json)?);
            }
            Err(err) => failure = failure.or(Some(err)),
        }
    }
    match failure {
        Some(err) if !listed => Err(err),
        _ => Ok(panes),
    }
}

/// A block's `process` reply: what holds the terminal, and the chain
/// that started it.
#[derive(Deserialize)]
struct Processes {
    #[serde(default)]
    foreground: Option<Process>,
    #[serde(default)]
    ancestors: Vec<Process>,
}

#[derive(Deserialize)]
struct Process {
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    invoked_path: Option<String>,
    #[serde(default)]
    argv0: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// The agent a pane runs and where it works. The foreground process
/// first, then what started it: an agent that opened an editor has
/// handed the terminal over but still owns the pane.
fn agent_in(process_json: &str) -> Option<(&'static str, PathBuf)> {
    let reply: Processes = serde_json::from_str(process_json.trim()).ok()?;
    reply
        .foreground
        .iter()
        .chain(&reply.ancestors)
        .find_map(|process| {
            let agent = [&process.argv0, &process.invoked_path, &process.name]
                .into_iter()
                .flatten()
                .find_map(|command| agent_named(command))?;
            Some((agent, PathBuf::from(process.cwd.as_deref().unwrap_or(""))))
        })
}

/// The agent a launcher started and stays in front of, from the
/// `ps -A -o pid=,ppid=,comm=` table: whichever known name sits below
/// the foreground process, as the tmux bridge finds it. Rex gives no
/// directory for it, so it works where its launcher does.
fn launched_agent_in(
    process_json: &str,
    tree: &HashMap<u32, (u32, &str)>,
) -> Option<(&'static str, PathBuf)> {
    let reply: Processes = serde_json::from_str(process_json.trim()).ok()?;
    let launcher = reply.foreground?;
    let above = launcher.pid?;
    // The lowest pid, so two agents under one launcher always resolve
    // to the same one.
    let (_, agent) = tree
        .iter()
        .filter_map(|(&pid, &(_, name))| Some((pid, agent_named(name)?)))
        .filter(|&(pid, _)| descends_from(pid, above, tree))
        .min_by_key(|&(pid, _)| pid)?;
    Some((agent, PathBuf::from(launcher.cwd.as_deref().unwrap_or(""))))
}

/// Whether `ancestor` is somewhere above `pid`. The bound is only so a
/// malformed table cannot spin.
fn descends_from(pid: u32, ancestor: u32, tree: &HashMap<u32, (u32, &str)>) -> bool {
    let mut at = pid;
    for _ in 0..64 {
        let Some(&(parent, _)) = tree.get(&at) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        at = parent;
    }
    false
}

/// The agent a command names, if any, by its basename.
fn agent_named(command: &str) -> Option<&'static str> {
    let name = command.rsplit('/').next().unwrap_or(command);
    AGENT_NAMES.iter().copied().find(|&agent| agent == name)
}

/// A block's `program_status` reply. A record with an `id` is one of
/// the agent's subagents; the one without is the agent itself.
#[derive(Deserialize)]
struct Status {
    #[serde(default)]
    records: Vec<Record>,
}

#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    state: Option<String>,
}

/// "idle" / "working" / …, or empty for an agent that reports nothing.
fn status_of(status_json: &str) -> String {
    serde_json::from_str::<Status>(status_json.trim())
        .ok()
        .and_then(|status| {
            status
                .records
                .into_iter()
                .find(|record| record.id.is_none())
        })
        .and_then(|record| record.state)
        .unwrap_or_default()
}

/// What the probes found, pane by pane. A pane can close between the
/// listing and its probe, and is then simply no agent; but when no
/// probe was answered at all, Rex is refusing the call, and its error
/// says more than "no agent pane" would.
fn settle(outcomes: Vec<Option<Result<Option<Probe>>>>) -> Result<Vec<Option<Probe>>> {
    let answered = outcomes.iter().flatten().any(Result::is_ok);
    let mut probes = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        match outcome {
            Some(Err(err)) if !answered => return Err(err),
            Some(Ok(probe)) => probes.push(probe),
            _ => probes.push(None),
        }
    }
    Ok(probes)
}

/// `probes` is aligned with `panes`.
fn resolve_targets(
    panes: &[Pane],
    probes: Vec<Option<Probe>>,
    own_block: Option<&str>,
) -> Vec<AgentTarget> {
    // Drift's own pane tells which tab and session count as "close";
    // outside Rex there is none and every target is elsewhere.
    let own = own_block.and_then(|id| panes.iter().find(|pane| pane.block == id));

    let mut targets: Vec<AgentTarget> = panes
        .iter()
        .zip(probes)
        .filter(|(pane, _)| Some(pane.block.as_str()) != own_block)
        .filter_map(|(pane, probe)| {
            let probe = probe?;
            let place = match own {
                Some(own) if own.window == pane.window => Place::SameTab,
                Some(own) if own.session == pane.session => Place::SameWorkspace,
                _ => Place::Elsewhere,
            };
            let where_label = match place {
                Place::SameTab => "this tab".to_string(),
                _ => place_label(pane, &probe.cwd),
            };
            Some(AgentTarget {
                name: probe.agent.to_string(),
                id: format!("{}/{}", pane.session, pane.block),
                status: probe.status,
                cwd: probe.cwd,
                // Rex tracks no agent session id, so a moved agent
                // cannot be resolved — hence no board column for it.
                session: None,
                turns: Vec::new(),
                place,
                where_label,
            })
        })
        .collect();
    targets.sort_by_key(|target| target.place);
    targets
}

/// Where a pane in another tab is. Rex names a new tab "Window 45c684e6",
/// which tells nobody anything, so the directory the agent works in
/// stands in for the tab's name.
fn place_label(pane: &Pane, cwd: &Path) -> String {
    let cwd = cwd.to_string_lossy();
    match (
        cwd.is_empty(),
        pane.session_label.is_empty(),
        pane.window_label.is_empty(),
    ) {
        (false, false, _) => format!("{}:{}", pane.session_label, short_path(&cwd)),
        (false, true, _) => short_path(&cwd),
        (true, false, false) => format!("{}:{}", pane.session_label, pane.window_label),
        _ => pane.block.clone(),
    }
}

/// A target id is `<session id>/<block id>`.
fn split_id(target_id: &str) -> Result<(&str, &str)> {
    target_id
        .split_once('/')
        .ok_or_else(|| anyhow!("rex target '{target_id}' names no session"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSIONS: &str = r#"{"sessions":[
        {"session_id":"session:s1","label":"drift"},
        {"session_id":"session:s2","label":"api"}
    ]}"#;

    /// Drift's session: drift beside a claude split in one tab; codex and
    /// a tunnel block in a second.
    const WINDOWS_S1: &str = r#"{"session_id":"session:s1","label":"drift","windows":[
        {"window_id":"window:w1","label":"Window 1","layers":[{"kind":"tiled","blocks":[
            {"block_id":"block:drift","creator_name":"com.superlogical.terminal"},
            {"block_id":"block:claude","creator_name":"com.superlogical.terminal"}
        ]}]},
        {"window_id":"window:w2","label":"tests","layers":[{"kind":"tiled","blocks":[
            {"block_id":"block:codex","creator_name":"com.superlogical.terminal"},
            {"block_id":"block:tunnel","creator_name":"com.superlogical.tunnel"}
        ]}]}
    ]}"#;

    const WINDOWS_S2: &str = r#"{"session_id":"session:s2","label":"api","windows":[
        {"window_id":"window:w3","label":"server","layers":[{"kind":"tiled","blocks":[
            {"block_id":"block:aider","creator_name":"com.superlogical.terminal"}
        ]}]}
    ]}"#;

    /// A versioned Claude Code install: `name` is the version it resolved
    /// to, `argv0` still says how it was launched.
    const CLAUDE: &str = r#"{"last_exit":null,
        "foreground":{"pid":201,"name":"2.1.337","invoked_path":"/Users/me/.local/bin/claude","argv0":"claude","cwd":"/repo"},
        "ancestors":[{"pid":200,"name":"fish","argv0":"-fish","cwd":"/repo"},{"pid":199,"name":"login"}]}"#;

    const VIM: &str = r#"{"foreground":{"pid":301,"name":"vim","invoked_path":null,"argv0":"vim","cwd":"/repo"},
        "ancestors":[{"pid":300,"name":"zsh","argv0":"-zsh","cwd":"/repo"}]}"#;

    /// codex opened an editor: the editor has the terminal, codex is above it.
    const CODEX_EDITING: &str = r#"{"foreground":{"pid":402,"name":"nvim","argv0":"nvim","cwd":"/tmp"},
        "ancestors":[{"pid":401,"name":"codex","argv0":"codex","cwd":"/work"},{"pid":400,"name":"zsh","argv0":"-zsh"}]}"#;

    /// npm's codex: `node` holds the terminal and the agent is its
    /// child, so Rex names only the launcher.
    const LAUNCHER: &str = r#"{"foreground":{"pid":501,"name":"node","argv0":"node","cwd":"/work"},
        "ancestors":[{"pid":500,"name":"zsh","argv0":"-zsh","cwd":"/work"}]}"#;

    /// `ps` beside that reply: the agent two forks under the launcher,
    /// and another pane's launcher with an agent of its own.
    const LAUNCHED: &str = "\
  500     1 -zsh
  501   500 node
  502   501 /bin/sh
  503   502 /usr/local/lib/node_modules/@openai/codex/vendor/codex
  600     1 -zsh
  601   600 node
  602   601 /usr/local/bin/aider";

    fn sessions() -> Vec<Session> {
        parse_sessions(SESSIONS).unwrap()
    }

    fn panes() -> Vec<Pane> {
        panes_of(&sessions(), |session| {
            Ok(match session.session_id.as_str() {
                "session:s1" => WINDOWS_S1,
                _ => WINDOWS_S2,
            }
            .to_string())
        })
        .unwrap()
    }

    fn probe(agent: &'static str, cwd: &str, status: &str) -> Option<Probe> {
        Some(Probe {
            agent,
            cwd: PathBuf::from(cwd),
            status: status.to_string(),
        })
    }

    /// Aligned with `panes()`: drift, claude, codex, aider.
    fn probes() -> Vec<Option<Probe>> {
        vec![
            None,
            probe("claude", "/repo", "working"),
            probe("codex", "/repo", "idle"),
            probe("aider", "/api", ""),
        ]
    }

    #[test]
    fn only_terminal_blocks_are_panes() {
        let blocks: Vec<String> = panes().into_iter().map(|pane| pane.block).collect();
        assert_eq!(
            blocks,
            ["block:drift", "block:claude", "block:codex", "block:aider"],
            "a tunnel block runs no process"
        );
        assert!(parse_sessions("not json").is_err());
        assert!(parse_panes(&sessions()[0], "not json").is_err());
    }

    #[test]
    fn a_session_that_vanished_is_skipped() {
        let panes = panes_of(&sessions(), |session| match session.session_id.as_str() {
            "session:s1" => Ok(WINDOWS_S1.to_string()),
            _ => Err(anyhow::anyhow!("session not found")),
        })
        .unwrap();
        assert!(panes.iter().all(|pane| pane.session == "session:s1"));
        assert_eq!(panes.len(), 3);
    }

    /// One session closing is a race; every listing failing is Rex
    /// refusing the call, and "no agent pane" would hide why.
    #[test]
    fn a_listing_that_fails_for_every_session_is_an_error() {
        let failed = panes_of(&sessions(), |_| {
            Err(anyhow::anyhow!("rex: no such command"))
        });
        assert_eq!(failed.err().unwrap().to_string(), "rex: no such command");
        let none = panes_of(&[], |_| Err(anyhow::anyhow!("never asked")));
        assert!(none.unwrap().is_empty());
    }

    #[test]
    fn probes_that_all_failed_say_why() {
        let failed = || Some(Err(anyhow::anyhow!("rex: no such method")));
        // Drift's own pane is never probed: it answers for nothing.
        let settled = settle(vec![None, failed(), failed()]);
        assert_eq!(settled.err().unwrap().to_string(), "rex: no such method");
    }

    #[test]
    fn a_pane_that_closed_mid_probe_is_just_no_agent() {
        let closed = Some(Err(anyhow::anyhow!("block not found")));
        let settled = settle(vec![
            None,
            closed,
            Some(Ok(probe("claude", "/repo", "idle"))),
            Some(Ok(None)),
        ])
        .unwrap();
        let agents: Vec<Option<&str>> = settled
            .iter()
            .map(|probe| probe.as_ref().map(|probe| probe.agent))
            .collect();
        assert_eq!(agents, [None, None, Some("claude"), None]);
        assert_eq!(settle(vec![None]).unwrap().len(), 1);
    }

    #[test]
    fn agents_are_named_by_how_they_were_launched() {
        assert_eq!(agent_in(CLAUDE), Some(("claude", PathBuf::from("/repo"))));
        assert_eq!(agent_in(VIM), None);
        assert_eq!(agent_in(r#"{"foreground":null,"ancestors":[]}"#), None);
        assert_eq!(agent_in("not json"), None);
    }

    /// `argv0` can be a whole path, or say nothing useful: the path a
    /// process was invoked by and its executable's name still count.
    #[test]
    fn any_of_a_process_names_can_name_the_agent() {
        let named = |process: &str| {
            let json = format!(r#"{{"foreground":{process},"ancestors":[]}}"#);
            agent_in(&json).map(|(agent, _)| agent)
        };
        assert_eq!(
            named(r#"{"argv0":"/opt/homebrew/bin/codex","name":"codex-aarch64"}"#),
            Some("codex")
        );
        assert_eq!(
            named(r#"{"argv0":"node","invoked_path":"/usr/local/bin/gemini","name":"node"}"#),
            Some("gemini")
        );
        assert_eq!(
            named(r#"{"argv0":null,"invoked_path":null,"name":"aider"}"#),
            Some("aider")
        );
    }

    #[test]
    fn an_agent_that_opened_an_editor_still_owns_its_pane() {
        assert_eq!(
            agent_in(CODEX_EDITING),
            Some(("codex", PathBuf::from("/work")))
        );
    }

    #[test]
    fn an_agent_behind_a_launcher_is_found_below_it() {
        assert_eq!(agent_in(LAUNCHER), None, "Rex names only the launcher");
        assert_eq!(
            launched_agent_in(LAUNCHER, &parse_ancestry(LAUNCHED)),
            Some(("codex", PathBuf::from("/work")))
        );
    }

    #[test]
    fn a_launcher_claims_only_what_it_started() {
        // Another pane's agent is in the table; this launcher's is not.
        let others = "  501   500 node\n  601   600 node\n  602   601 aider";
        assert_eq!(launched_agent_in(LAUNCHER, &parse_ancestry(others)), None);
        // An agent parented to itself must not spin the walk.
        let cyclic = "  501   500 node\n  700   701 codex\n  701   700 sh";
        assert_eq!(launched_agent_in(LAUNCHER, &parse_ancestry(cyclic)), None);
        // No process table at all: nothing below anything.
        assert_eq!(launched_agent_in(LAUNCHER, &HashMap::new()), None);
        assert_eq!(
            launched_agent_in("not json", &parse_ancestry(LAUNCHED)),
            None
        );
    }

    #[test]
    fn status_is_the_agents_own_record_not_a_subagents() {
        let json =
            r#"{"records":[{"id":"a1","state":"working"},{"state":"idle","app":"claude-code"}]}"#;
        assert_eq!(status_of(json), "idle");
        assert_eq!(
            status_of(r#"{"records":[{"id":null,"state":"done"}]}"#),
            "done"
        );
        assert_eq!(status_of(r#"{"records":[]}"#), "");
        assert_eq!(status_of("not json"), "");
    }

    #[test]
    fn placement_ranks_tab_then_session_and_labels_say_where() {
        let targets = resolve_targets(&panes(), probes(), Some("block:drift"));
        let places: Vec<Place> = targets.iter().map(|t| t.place).collect();
        assert_eq!(
            places,
            [Place::SameTab, Place::SameWorkspace, Place::Elsewhere]
        );
        assert_eq!(targets[0].label(), "claude · this tab · working");
        assert_eq!(targets[1].label(), "codex · drift:/repo · idle");
        // No status segment: aider reports none to Rex.
        assert_eq!(targets[2].label(), "aider · api:/api");
        assert_eq!(targets[0].cwd, PathBuf::from("/repo"));
    }

    #[test]
    fn drift_drops_out_of_its_own_targets() {
        let mut probes = probes();
        probes[0] = probe("claude", "/repo", "idle");
        let targets = resolve_targets(&panes(), probes, Some("block:drift"));
        assert!(targets.iter().all(|t| !t.id.ends_with("block:drift")));
        assert_eq!(targets.len(), 3);
    }

    #[test]
    fn outside_rex_everything_is_elsewhere() {
        let targets = resolve_targets(&panes(), probes(), None);
        assert_eq!(targets.len(), 3);
        assert!(targets.iter().all(|t| t.place == Place::Elsewhere));
        assert_eq!(targets[0].label(), "claude · drift:/repo · working");
    }

    #[test]
    fn a_pane_with_no_cwd_falls_back_to_the_tab_name() {
        let mut probes = probes();
        probes[2] = probe("codex", "", "");
        let targets = resolve_targets(&panes(), probes, Some("block:drift"));
        assert_eq!(targets[1].label(), "codex · drift:tests");
    }

    #[test]
    fn an_unlabelled_session_falls_back_to_the_directory_then_the_block() {
        let panes: Vec<Pane> = panes()
            .into_iter()
            .map(|pane| Pane {
                session_label: String::new(),
                ..pane
            })
            .collect();
        let mut probes = probes();
        probes[3] = probe("aider", "", "");
        let targets = resolve_targets(&panes, probes, Some("block:drift"));
        assert_eq!(targets[1].label(), "codex · /repo · idle");
        assert_eq!(targets[2].label(), "aider · block:aider");
    }

    #[test]
    fn a_target_id_carries_its_session() {
        let targets = resolve_targets(&panes(), probes(), Some("block:drift"));
        assert_eq!(targets[0].id, "session:s1/block:claude");
        assert_eq!(
            split_id(&targets[0].id).unwrap(),
            ("session:s1", "block:claude")
        );
        assert!(split_id("block:claude").is_err());
    }

    #[test]
    fn every_call_refuses_to_start_a_server() {
        assert_eq!(
            call_args(&["ls", "--json"]),
            ["--autostart=false", "ls", "--json"]
        );
    }
}
