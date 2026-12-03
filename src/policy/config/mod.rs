//! Config loading: TOML parsing, 3-source merge, reloaded on the first
//! decision after a source changes.
//!
//! Three sources, one format (`format`):
//! - Built-in: compiled into binary via include_str!
//! - Home: ~/.claude/tmux-mcp.toml
//! - Project: `<project root>/.claude/tmux-mcp.toml`, found from the directory Claude Code runs in
//!
//! The project's source counts as the user's does, on every host.

mod format;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use super::Decision;
use super::grammar::Grammars;
use super::rules::{self, RuleSet};
pub use format::{
    ArgumentConfig, CommandConfig, ContextConfig, GrammarConfig, ParserConfig, ParserName,
    PolicyConfig, RuleConfig, parse_config,
};

// --- Types ---

/// The policy compiled from one snapshot of its sources.
pub struct CompiledPolicy {
    pub rules: RuleSet,
    pub grammars: Grammars,
    /// Unresolved: they resolve against the project root.
    pub project_dirs: Vec<String>,
    /// The directory that holds the project's `.claude/tmux-mcp.toml`, else
    /// the directory Claude Code runs in.
    pub project_root: Option<PathBuf>,
    /// Why a source did not load. While it is set, every command is denied.
    pub broken: Option<String>,
}

/// The policy of one directory Claude Code runs in: compiled from its
/// sources, and reloaded when one changes.
pub struct PolicyEngine {
    compiled: RwLock<CompiledPolicy>,
    /// The directory Claude Code runs in, which the project is found from.
    project_cwd: Option<String>,
    home_path: PathBuf,
    home_stamp: RwLock<Option<Stamp>>,
    project_stamp: RwLock<Option<Stamp>>,
}

/// The policy of each directory a Claude Code session runs in, loaded on its
/// first decision: sessions in different projects share one daemon.
#[derive(Default)]
pub struct Policies(Mutex<HashMap<Option<String>, Arc<PolicyEngine>>>);

type Compiled = (RuleSet, Grammars, Vec<String>);

/// A policy file as last loaded: the file its path resolves to, and that
/// file's mtime. A relinked symlink resolves elsewhere even when the new file
/// has the same mtime, as every Nix store path does.
type Stamp = (PathBuf, SystemTime);

const BUILTIN_TOML: &str = include_str!("../builtin_rules.toml");

// --- PolicyEngine: manages compiled rules with live reload ---

impl PolicyEngine {
    pub fn new(project_cwd: Option<&str>) -> Self {
        let compiled = compile_config(project_cwd);

        let home_path = home_config_path();
        let home_stamp = file_stamp(&home_path);
        let project_stamp = project_cwd.and_then(project_config_path).and_then(|p| file_stamp(&p));

        Self {
            compiled: RwLock::new(compiled),
            project_cwd: project_cwd.map(String::from),
            home_path,
            home_stamp: RwLock::new(home_stamp),
            project_stamp: RwLock::new(project_stamp),
        }
    }

    /// Get a read reference to the compiled policy.
    pub fn compiled(&self) -> std::sync::RwLockReadGuard<'_, CompiledPolicy> {
        self.compiled.read().unwrap()
    }

    /// Check if config files have changed and reload if needed.
    pub fn check_reload(&self) {
        let project_cwd = self.project_cwd.as_deref();
        let current_home_stamp = file_stamp(&self.home_path);
        let current_project_stamp =
            project_cwd.and_then(project_config_path).and_then(|p| file_stamp(&p));
        if current_home_stamp == *self.home_stamp.read().unwrap()
            && current_project_stamp == *self.project_stamp.read().unwrap()
        {
            return;
        }

        tracing::info!("Policy config changed, reloading...");
        *self.compiled.write().unwrap() = compile_config(project_cwd);
        *self.home_stamp.write().unwrap() = current_home_stamp;
        *self.project_stamp.write().unwrap() = current_project_stamp;
        tracing::info!("Policy config reloaded");
    }
}

impl Policies {
    /// The policy of a Claude Code session running in `project_cwd`.
    pub fn of(&self, project_cwd: Option<&str>) -> Arc<PolicyEngine> {
        let mut engines = self.0.lock().unwrap();
        let engine = engines
            .entry(project_cwd.map(String::from))
            .or_insert_with(|| Arc::new(PolicyEngine::new(project_cwd)));
        Arc::clone(engine)
    }
}

// --- Public helpers ---

/// The nearest directory, from `cwd` up to but not including `$HOME`, that
/// holds `.claude/tmux-mcp.toml`. `$HOME`'s own is the user source.
pub fn project_root(cwd: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dir = Path::new(cwd);
    loop {
        if home.as_deref() == Some(dir) {
            return None;
        }
        if dir.join(".claude").join("tmux-mcp.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// The built-in grammars, for tests that walk real lines.
#[cfg(test)]
pub(crate) fn builtin_grammars() -> Grammars {
    let config = parse_config(BUILTIN_TOML).expect("the built-in policy parses");
    Grammars::compile([&config.commands]).expect("the built-in grammars compile")
}

// --- Compiling ---

fn compile_config(project_cwd: Option<&str>) -> CompiledPolicy {
    let file_root = project_cwd.and_then(project_root);
    let project_root = file_root.clone().or_else(|| project_cwd.map(PathBuf::from));
    match load_sources(file_root.as_deref()).and_then(|sources| compile_sources(&sources)) {
        Ok((rules, grammars, project_dirs)) => {
            CompiledPolicy { rules, grammars, project_dirs, project_root, broken: None }
        }
        Err(err) => {
            tracing::error!("Policy did not load: {}", err);
            CompiledPolicy {
                rules: RuleSet { rules: Vec::new(), default: Decision::Ask },
                grammars: Grammars::default(),
                project_dirs: vec![".".into()],
                project_root,
                broken: Some(err),
            }
        }
    }
}

fn load_sources(project_root: Option<&Path>) -> Result<Vec<PolicyConfig>, String> {
    let mut sources =
        vec![parse_config(BUILTIN_TOML).map_err(|e| format!("built-in policy: {e}"))?];
    let project = project_root.map(|root| root.join(".claude").join("tmux-mcp.toml"));
    for path in [Some(home_config_path()), project].into_iter().flatten() {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        sources.push(parse_config(&content).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    Ok(sources)
}

fn compile_sources(sources: &[PolicyConfig]) -> Result<Compiled, String> {
    let grammars = Grammars::compile(sources.iter().map(|s| &s.commands))?;

    let default = sources
        .iter()
        .rev()
        .find_map(|s| s.default.as_deref())
        .map(parse_decision)
        .unwrap_or(Decision::Ask);
    let project_dirs = sources
        .iter()
        .rev()
        .find_map(|s| s.project_dirs.clone())
        .unwrap_or_else(|| vec![".".to_string()]);

    // Order decides no result; when two matching rules share an action, the
    // reply names the first, built-in before home before project.
    let rules: Vec<RuleConfig> = sources.iter().flat_map(|s| s.rules.iter().cloned()).collect();
    let rules = rules::compile(&rules, default, &grammars)?;

    Ok((rules, grammars, project_dirs))
}

fn parse_decision(s: &str) -> Decision {
    match s {
        "allow" => Decision::Allow,
        "deny" => Decision::Deny,
        _ => Decision::Ask,
    }
}

// --- Paths ---

fn home_config_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".claude").join("tmux-mcp.toml")
}

fn project_config_path(cwd: &str) -> Option<PathBuf> {
    project_root(cwd).map(|root| root.join(".claude").join("tmux-mcp.toml"))
}

fn file_stamp(path: &Path) -> Option<Stamp> {
    let resolved = std::fs::canonicalize(path).ok()?;
    let mtime = std::fs::metadata(&resolved).ok()?.modified().ok()?;
    Some((resolved, mtime))
}
