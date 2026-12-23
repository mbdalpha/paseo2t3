mod sources;
mod t3;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sources::{Scan, Session};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Port Paseo agents (and, optionally, native Claude Code / Codex sessions) into T3 Code.
///
/// Each session becomes a T3 thread bound to the provider's native session id, so the
/// next message in T3 resumes the original conversation. T3 does not backfill the old
/// transcript into its UI; the history lives with the provider.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List what would be ported, without contacting T3.
    Scan {
        #[command(flatten)]
        sources: SourceArgs,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Create T3 projects and threads. Dry run unless --apply is given.
    Import {
        #[command(flatten)]
        sources: SourceArgs,
        #[command(flatten)]
        target: TargetArgs,
        /// Actually write to T3 (otherwise only print the plan).
        #[arg(long)]
        apply: bool,
        /// Runtime mode for imported threads.
        #[arg(long, default_value = "full-access")]
        runtime_mode: String,
        /// Don't require project roots to exist on this machine.
        #[arg(long)]
        no_path_check: bool,
        // Accepted and ignored, so commands written when the import sent link turns still run.
        #[arg(long, hide = true)]
        no_link: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
enum Source {
    Paseo,
    Claude,
    Codex,
}

#[derive(Args)]
struct SourceArgs {
    /// Stores to read, comma-separated.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "paseo")]
    source: Vec<Source>,
    #[arg(long, env = "PASEO_HOME")]
    paseo_home: Option<PathBuf>,
    #[arg(long, env = "CLAUDE_CONFIG_DIR")]
    claude_home: Option<PathBuf>,
    #[arg(long, env = "CODEX_HOME")]
    codex_home: Option<PathBuf>,
    /// Include archived agents/sessions (they are imported, then archived in T3).
    #[arg(long)]
    include_archived: bool,
    /// Only sessions active on or after this date (YYYY-MM-DD or full ISO timestamp).
    #[arg(long)]
    since: Option<String>,
    /// Only sessions whose working directory starts with this path.
    #[arg(long)]
    cwd_prefix: Option<String>,
    /// Rewrite path prefixes, e.g. --map /home/dev=/home/alice. Repeatable.
    #[arg(long = "map", value_name = "FROM=TO")]
    maps: Vec<String>,
}

#[derive(Args)]
struct TargetArgs {
    /// T3 server origin, e.g. http://127.0.0.1:3773.
    #[arg(long, conflicts_with = "t3_home")]
    t3_url: Option<String>,
    /// T3 home of a running server; its origin is read from userdata/server-runtime.json.
    #[arg(long)]
    t3_home: Option<PathBuf>,
    /// File holding a bearer token from `t3 auth session issue --token-only`. Takes
    /// precedence over T3_TOKEN.
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long, env = "T3_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Scan { sources, json } => {
            let scan = collect(&sources, false)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "sessions": scan.sessions, "skipped": scan.skipped }))?
                );
            } else {
                print_plan(&scan);
            }
            Ok(())
        }
        Command::Import { sources, target, apply, runtime_mode, no_path_check, no_link: _ } => {
            let scan = collect(&sources, !no_path_check)?;
            print_plan(&scan);
            if !apply {
                println!("\nDry run: nothing was written. Re-run with --apply to import.");
                return Ok(());
            }
            let claude_home = sources.claude_home.clone().unwrap_or_else(|| home().join(".claude"));
            import(&scan.sessions, &target, &runtime_mode, &claude_home)
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn collect(args: &SourceArgs, require_roots: bool) -> Result<Scan> {
    let mut scan = Scan::default();
    let wanted: HashSet<Source> = args.source.iter().copied().collect();
    // Paseo first: its records carry titles and workspace info, and win de-duplication.
    if wanted.contains(&Source::Paseo) {
        sources::scan_paseo(&args.paseo_home.clone().unwrap_or_else(|| home().join(".paseo")), &mut scan)?;
    }
    if wanted.contains(&Source::Claude) {
        sources::scan_claude(&args.claude_home.clone().unwrap_or_else(|| home().join(".claude")), &mut scan)?;
    }
    if wanted.contains(&Source::Codex) {
        sources::scan_codex(&args.codex_home.clone().unwrap_or_else(|| home().join(".codex")), &mut scan)?;
    }

    let maps: Vec<(String, String)> = args
        .maps
        .iter()
        .map(|m| m.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).context("--map expects FROM=TO"))
        .collect::<Result<_>>()?;
    let remap = |p: &mut String| {
        if let Some((from, to)) = maps.iter().find(|(from, _)| p.starts_with(from.as_str())) {
            *p = format!("{to}{}", &p[from.len()..]);
        }
    };

    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for mut s in std::mem::take(&mut scan.sessions) {
        if !seen.insert((s.driver.clone(), s.native_id.clone())) {
            continue;
        }
        if let Some(since) = &args.since {
            if s.updated_at.as_deref().is_none_or(|t| t < since.as_str()) {
                continue;
            }
        }
        remap(&mut s.cwd);
        for p in [&mut s.project_root, &mut s.worktree_path].into_iter().flatten() {
            remap(p);
        }
        if let Some(prefix) = &args.cwd_prefix {
            if !s.cwd.starts_with(prefix.as_str()) {
                continue;
            }
        }
        sources::resolve_project_root(&mut s);
        if require_roots && !s.project_root.as_deref().is_some_and(|r| Path::new(r).is_dir()) {
            let reason = format!("project root {} does not exist here", s.project_root.unwrap_or_default());
            scan.skipped.push(sources::Skipped { origin: s.origin, reason });
            continue;
        }
        kept.push(s);
    }
    // An archived sub-agent of a live agent that is being imported is kept (and archived in
    // T3), so the live agent's thread lists all of its sub-agents. Decided after every other
    // filter, so a parent filtered out above does not pull its archived children in.
    let live_agents: HashSet<String> = kept.iter().filter(|s| !s.archived).filter_map(|s| s.agent_id.clone()).collect();
    for s in kept {
        let live_parent = s.parent_agent_id.as_ref().is_some_and(|p| live_agents.contains(p));
        if s.archived && !args.include_archived && !live_parent {
            scan.skipped
                .push(sources::Skipped { origin: s.origin, reason: "archived (use --include-archived)".into() });
            continue;
        }
        scan.sessions.push(s);
    }
    scan.sessions.sort_by(|a, b| (&a.project_root, &b.updated_at).cmp(&(&b.project_root, &a.updated_at)));
    Ok(scan)
}

fn print_plan(scan: &Scan) {
    let mut by_root: BTreeMap<&str, Vec<&Session>> = BTreeMap::new();
    for s in &scan.sessions {
        by_root.entry(s.project_root.as_deref().unwrap_or("?")).or_default().push(s);
    }
    println!("{} session(s) in {} project(s); {} skipped", scan.sessions.len(), by_root.len(), scan.skipped.len());
    for (root, sessions) in &by_root {
        println!("\n{root}");
        for s in sessions {
            let date = s.updated_at.as_deref().map(|t| &t[..t.len().min(10)]).unwrap_or("?");
            let arch = if s.archived { " [archived]" } else { "" };
            let wt = s.worktree_path.as_deref().map(|w| format!(" (worktree {w})")).unwrap_or_default();
            println!("  {date}  {:<11} {}  {}{arch}{wt}", s.driver, short(&s.native_id), title_for(s));
        }
    }
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for k in &scan.skipped {
        *reasons.entry(k.reason.split(": ").next().unwrap_or("")).or_default() += 1;
    }
    if !reasons.is_empty() {
        println!("\nSkipped:");
        for (reason, n) in reasons {
            println!("  {n:>4}  {reason}");
        }
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn title_for(s: &Session) -> String {
    let raw = s.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let line = raw.and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty())).unwrap_or("");
    if line.is_empty() {
        let tool = if s.driver == "claudeAgent" { "Claude" } else { s.driver.as_str() };
        return format!("Imported {tool} session {}", short(&s.native_id));
    }
    let mut out: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        out.push('…');
    }
    out
}

/// Deterministic UUID-shaped id, so re-running the import reuses ids and T3's
/// command receipts make each command idempotent.
fn stable_id(kind: &str, key: &str) -> String {
    let h = Sha256::digest(format!("paseo2t3\0{kind}\0{key}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&h[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let x: String = b.iter().map(|v| format!("{v:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &x[..8], &x[8..12], &x[12..16], &x[16..20], &x[20..])
}

fn norm_root(p: &str) -> String {
    let t = p.trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        t.replace('/', "\\").to_lowercase()
    } else {
        t.to_string()
    }
}

fn default_model(driver: &str) -> &'static str {
    // T3 Code 0.1.5 DEFAULT_MODEL_BY_PROVIDER.
    match driver {
        "claudeAgent" => "claude-opus-5-5",
        "opencode" => "openai/gpt-5",
        _ => "gpt-6-astra",
    }
}

fn import(sessions: &[Session], target: &TargetArgs, runtime_mode: &str, claude_home: &Path) -> Result<()> {
    let origin = match (&target.t3_url, &target.t3_home) {
        (Some(url), _) => url.clone(),
        (None, Some(home)) => t3::origin_from_home(home)?,
        (None, None) => bail!("name the T3 server with --t3-url or --t3-home (there is deliberately no default)"),
    };
    let token = match (&target.token_file, target.token.as_deref().filter(|t| !t.trim().is_empty())) {
        (Some(f), _) => std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?,
        (None, Some(t)) => t.to_string(),
        (None, None) => {
            bail!("pass --token-file or set T3_TOKEN (create one with `t3 auth session issue --token-only`)")
        }
    };
    let mut t3 = t3::T3::new(&origin, &token);
    println!("\nImporting into {origin}");

    let mut projects: HashMap<String, String> =
        t3.projects()?.into_iter().map(|p| (norm_root(&p.workspace_root), p.id)).collect();

    let (mut created, mut existing, mut failed) = (0usize, 0usize, 0usize);
    for s in sessions {
        let root = s.project_root.clone().unwrap_or_else(|| s.cwd.clone());
        let key = norm_root(&root);
        let project_id = match projects.get(&key) {
            Some(id) => id.clone(),
            None => {
                let title = Path::new(&root).file_name().and_then(|n| n.to_str()).unwrap_or(&root).to_string();
                let pid = stable_id("project", &key);
                match t3.create_project(&stable_id("project.create", &key), &pid, &title, &root) {
                    Ok(p) => {
                        println!("  + project {title} ({root})");
                        projects.insert(key, p.id.clone());
                        p.id
                    }
                    Err(e) => {
                        println!("  ! project {root}: {e:#}");
                        failed += 1;
                        continue;
                    }
                }
            }
        };

        let thread_key = format!("{}:{}", s.driver, s.native_id);
        let thread_id = stable_id("thread", &thread_key);
        let title = title_for(s);
        if t3.rpc("orchestration.getThreadProjection", json!({ "threadId": thread_id })).is_ok() {
            existing += 1;
            println!("  = thread {} {}  already imported", s.driver, short(&s.native_id));
            continue;
        }
        let model_selection = json!({
            "instanceId": s.driver,
            "model": s.model.clone().unwrap_or_else(|| default_model(&s.driver).to_string()),
        });
        let mut metadata = json!({ "title": title, "modelSelection": model_selection });
        if let Some(t) = &s.updated_at {
            metadata["updatedAt"] = Value::String(t.clone());
        }
        let command = json!({
            "type": "thread.create",
            "createdBy": "user",
            "creationSource": "web",
            "commandId": stable_id("thread.create", &thread_key),
            "threadId": thread_id,
            "projectId": project_id,
            "title": title,
            "modelSelection": model_selection,
            "runtimeMode": runtime_mode,
            "interactionMode": "default",
            "branch": s.branch,
            "worktreePath": s.worktree_path,
            "importedNativeThread": {
                "ref": { "driver": s.driver, "nativeId": s.native_id, "strength": "strong" },
                "metadata": metadata,
            },
        });
        if let Err(e) = t3.dispatch(command) {
            failed += 1;
            println!("  ! thread {} {}: {e:#}", s.driver, short(&s.native_id));
            continue;
        }
        created += 1;
        println!("  + thread {} {}  {title}", s.driver, short(&s.native_id));
        if s.driver == "claudeAgent" {
            let transcript = claude_transcript(claude_home, &s.cwd, &s.native_id);
            if !transcript.is_file() {
                println!("    no transcript at {}: T3 can only start a new session here", transcript.display());
            }
        }
        if s.archived {
            archive(&mut t3, &thread_id, &thread_key);
        }
    }
    println!("\nDone: {created} imported, {existing} already present, {failed} failure(s).");
    if failed > 0 {
        bail!("{failed} item(s) failed");
    }
    Ok(())
}

fn archive(t3: &mut t3::T3, thread_id: &str, thread_key: &str) {
    let archive = json!({
        "type": "thread.archive",
        "commandId": stable_id("thread.archive", thread_key),
        "threadId": thread_id,
    });
    if let Err(e) = t3.dispatch(archive) {
        println!("    ! archive {thread_id} failed: {e:#}");
    }
}

/// Where Claude Code keeps a session: `projects/<cwd with every non-alphanumeric character
/// replaced by '-'>/<id>.jsonl`. Claude Code replaces per UTF-16 code unit, so a character
/// outside the BMP becomes two dashes. It shortens directory names over 200 characters with
/// a hash suffix, so those are matched on the 200-character prefix.
fn claude_transcript(claude_home: &Path, cwd: &str, native_id: &str) -> PathBuf {
    let projects = claude_home.join("projects");
    let dir: String = cwd
        .encode_utf16()
        .map(|u| char::from_u32(u.into()).filter(char::is_ascii_alphanumeric).unwrap_or('-'))
        .collect();
    let file = format!("{native_id}.jsonl");
    if dir.len() <= 200 {
        return projects.join(dir).join(file);
    }
    std::fs::read_dir(&projects)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join(&file))
        .find(|p| {
            p.parent().and_then(Path::file_name).and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&dir[..200]))
                && p.is_file()
        })
        .unwrap_or_else(|| projects.join(&dir[..200]).join(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(title: Option<&str>) -> Session {
        Session {
            driver: "claudeAgent".into(),
            native_id: "0123456789abcdef".into(),
            cwd: "/w".into(),
            title: title.map(str::to_string),
            model: None,
            updated_at: None,
            archived: false,
            branch: None,
            worktree_path: None,
            project_root: None,
            origin: String::new(),
            agent_id: None,
            parent_agent_id: None,
        }
    }

    #[test]
    fn stable_ids_are_deterministic_uuids_scoped_by_kind() {
        let a = stable_id("thread", "codex:1");
        assert_eq!(a, stable_id("thread", "codex:1"));
        assert_ne!(a, stable_id("thread.create", "codex:1"));
        assert_ne!(a, stable_id("thread", "codex:2"));
        let groups: Vec<_> = a.split('-').map(str::len).collect();
        assert_eq!(groups, [8, 4, 4, 4, 12]);
        assert_eq!(&a[14..15], "5", "version nibble");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"), "RFC 4122 variant");
    }

    #[test]
    fn titles_use_the_first_line_and_are_bounded() {
        assert_eq!(title_for(&session(Some("\n  Fix it  \nmore detail"))), "Fix it");
        let t = title_for(&session(Some(&"x".repeat(100))));
        assert_eq!(t.chars().count(), 81);
        assert!(t.ends_with('…'));
        assert_eq!(title_for(&session(Some("   "))), "Imported Claude session 01234567");
        assert_eq!(title_for(&session(None)), "Imported Claude session 01234567");
    }

    #[test]
    fn roots_compare_without_trailing_separators() {
        assert_eq!(norm_root("/a/b/"), norm_root("/a/b"));
        if cfg!(windows) {
            assert_eq!(norm_root(r"C:\Repo\"), norm_root("c:/repo"));
        }
    }

    #[test]
    fn claude_transcripts_are_found_under_the_encoded_cwd() {
        let home = std::env::temp_dir().join(format!("paseo2t3-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(
            claude_transcript(&home, "/home/k/.paseo/worktrees/3avpotug/chilly-camel", "abc"),
            home.join("projects").join("-home-k--paseo-worktrees-3avpotug-chilly-camel").join("abc.jsonl")
        );
        // Over 200 characters Claude Code appends a hash, so the directory is found by prefix.
        let long = format!("/{}", "x".repeat(250));
        let dir = home.join("projects").join(format!("-{}-1a2b3c", "x".repeat(199)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc.jsonl"), "").unwrap();
        assert_eq!(claude_transcript(&home, &long, "abc"), dir.join("abc.jsonl"));
        // Claude Code replaces UTF-16 code units, so an emoji takes two dashes.
        assert_eq!(
            claude_transcript(&home, "/w/proj-\u{1F680}", "abc"),
            home.join("projects").join("-w-proj---").join("abc.jsonl")
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn unknown_models_fall_back_to_t3_defaults() {
        assert_eq!(default_model("claudeAgent"), "claude-opus-5-5");
        assert_eq!(default_model("codex"), "gpt-6-astra");
        assert_eq!(default_model("opencode"), "openai/gpt-5");
    }
}
