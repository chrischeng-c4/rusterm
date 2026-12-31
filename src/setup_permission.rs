//! `rusterm setup permission`: writes one shared permission policy for Claude
//! Code, `agy`, and Codex on explicit user confirmation (#546).
//!
//! See `docs/setup-permission.md`.

use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub const KNOWN_LIMITS: &[&str] = &[
    "An allowed command of Codex runs outside of its sandbox.",
    "agy and Codex compare the start of a command, so `git push origin x --force` is not caught.",
    "`rusterm tty` and `rusterm tab open --cmd` can start any program, so an allowed `rusterm` goes around the list. They stay allowed in the first version.",
    "The rules guard against mistakes. They are not a security boundary.",
    "Tabs of agy and Codex have to be started again.",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub tokens: &'static [&'static str],
    pub decision: Decision,
    pub claude_extra: &'static [&'static str],
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Agent {
    Claude,
    Agy,
    Codex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Apply,
    Check,
    Undo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub agent: Option<Agent>,
    pub mode: Mode,
    pub dry_run: bool,
    pub json: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub terminal: bool,
    pub claude_env: bool,
    pub agy_env: bool,
    pub codex_env: bool,
    pub parents: Vec<String>,
    pub tab_program: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Env {
    pub home: PathBuf,
    pub codex_home: PathBuf,
    pub path: OsString,
    pub caller: Caller,
    pub channel: String,
    pub now_secs: u64,
}

pub fn usage() -> &'static str {
    concat!(
        "Usage:\n",
        "  ", crate::names::cli!(), " setup permission [--agent claude|agy|codex] [--dry-run] [--json]\n",
        "  ", crate::names::cli!(), " setup permission --check [--agent claude|agy|codex] [--json]\n",
        "  ", crate::names::cli!(), " setup permission --undo [--agent claude|agy|codex] [--dry-run] [--json]\n\n",
        "Writes the shared permission policy for Claude Code, agy, and Codex.\n",
        "Only a person at a terminal may run write modes; there is no --yes flag\n",
        "and no MCP tool. Read-only --check and --dry-run write nothing.\n",
    )
}

pub fn policy_rules() -> &'static [Rule] {
    &[]
}

pub fn claude_allow_rules() -> Vec<String> {
    Vec::new()
}

pub fn claude_ask_rules() -> Vec<String> {
    Vec::new()
}

pub fn agy_allow_rules() -> Vec<String> {
    Vec::new()
}

pub fn agy_ask_rules() -> Vec<String> {
    Vec::new()
}

pub fn codex_rules_text() -> String {
    String::new()
}

pub fn caller_from_env(
    _vars: &[(String, String)],
    _terminal: bool,
    _parents: Vec<String>,
    _tab_program: Option<String>,
) -> Caller {
    Caller::default()
}

pub fn refusal_reason(_caller: &Caller) -> Option<&'static str> {
    None
}

pub fn parse(_args: &[String]) -> Result<Options, String> {
    Err("not implemented".to_owned())
}

pub fn run<R: BufRead, W: Write, E: Write>(
    _options: &Options,
    _env: &Env,
    _input: &mut R,
    _stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let _ = writeln!(stderr, "setup permission is not implemented");
    1
}

pub(crate) fn run_cli<W: Write, E: Write>(
    _options: &Options,
    _stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let _ = writeln!(stderr, "setup permission is not implemented");
    1
}
