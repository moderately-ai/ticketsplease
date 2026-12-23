//! Repository configuration: `ticketsplease.toml` at the repository root.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::states::{StateDef, StateRegistry};
use crate::ticket::Watch;

/// Config file name, located at the repository root.
pub const CONFIG_FILE: &str = "ticketsplease.toml";

/// Default tickets directory, relative to the repository root.
pub const DEFAULT_TICKETS_DIR: &str = "tickets";

/// Parsed `ticketsplease.toml`.
///
/// Scope maps use `BTreeMap` so iteration order is deterministic (R13).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Frontmatter/config schema version.
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Directory holding ticket markdown files (relative to the repo root).
    #[serde(default = "default_tickets_dir")]
    pub tickets_dir: String,
    /// Optional pin: the ticketsplease binary version this repo expects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_version: Option<String>,
    /// Default base ref for `guard` diffs.
    #[serde(default = "default_base")]
    pub default_base: String,
    /// Language-backend configuration.
    #[serde(default)]
    pub language: Language,
    /// Abstract scope name -> path globs.
    #[serde(default)]
    pub scopes: BTreeMap<String, Vec<String>>,
    /// Scope name -> owning crate (lets the Rust backend expand reverse-deps).
    #[serde(default)]
    pub scope_crates: BTreeMap<String, String>,
    /// Scope name -> external/forked dependency descriptor. Lets the guard flag a
    /// branch that bumps a pinned `git = … rev = …` dependency (or edits an
    /// in-tree fork path) against tickets that declare the same external scope.
    #[serde(default)]
    pub external_scopes: BTreeMap<String, ExternalScope>,
    /// Scope name -> scheduling policy. Tunes how costly an *exclusive* overlap on
    /// that scope is for `tracks`/`next` (`--max-overlap`): `weight = 0` makes a scope
    /// free to co-edit (an always-shareable hub), a higher weight makes overlaps there
    /// count for more. Default weight is 1; a shared-by-both claim is always free.
    #[serde(default)]
    pub scope_policy: BTreeMap<String, ScopePolicy>,
    /// Ticket field defaults applied when tickets are created or claimed.
    #[serde(default)]
    pub defaults: Defaults,
    /// Workflow: custom lifecycle states (+ categories) and optional transition rules.
    #[serde(default)]
    pub workflow: Workflow,
    /// Guard behaviour: whether a declared-area overlap with an open sibling gates.
    #[serde(default)]
    pub guard: Guard,
    #[serde(flatten)]
    pub graph: crate::work::Schema,
    /// Scheduler behaviour: opt-in costs beyond declared scopes.
    #[serde(default)]
    pub scheduler: Scheduler,
    /// Maintenance-advisory behaviour (update-check, drift auto-migrate, cadence).
    #[serde(default)]
    pub maintenance: Maintenance,
    /// Output presentation defaults used by the CLI.
    #[serde(default)]
    pub output: Output,
    /// Project skill install behaviour (where the skill symlink is ignored).
    #[serde(default)]
    pub skill: Skill,
    /// Named recipes: typed, parameterized procedures over the tool's own subcommands,
    /// registered inline as `[recipe.<name>]` (also discoverable as
    /// `.ticketsplease/recipes/<name>.toml`). Run with `tkt run <name>`. Distinct from
    /// `[workflow]`, which is the lifecycle state machine. The TOML table is the singular
    /// `[recipe.<name>]`; the field stays plural for readable Rust.
    #[serde(default, rename = "recipe")]
    pub recipes: BTreeMap<String, Recipe>,
}

/// Per-scope scheduling policy (see [`Config::scope_policy`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopePolicy {
    /// Conflict-cost weight for an exclusive overlap on this scope. `0` = free to
    /// share; higher = riskier. Default 1.
    #[serde(default = "default_weight")]
    pub weight: i64,
}

/// Ticket field defaults (`[defaults]`). Defaults are declaration sugar: they are
/// written into ticket frontmatter so scheduling and guard audits remain explicit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Defaults {
    /// Shared/additive scopes merged into new and newly-claimed tickets.
    #[serde(default)]
    pub shared_scopes: Vec<String>,
    /// Watches written into new tickets (and claimed tickets missing a `watch` key).
    /// Explicit `watch: []` is opt-out and is not backfilled.
    #[serde(default)]
    pub watch: Vec<Watch>,
}

impl Config {
    /// The scope -> conflict-cost-weight map (scopes without a policy default to 1).
    #[must_use]
    pub fn scope_weights(&self) -> BTreeMap<String, i64> {
        self.scope_policy
            .iter()
            .map(|(k, v)| (k.clone(), v.weight))
            .collect()
    }

    /// Every scope name the config defines: a scope is "defined" if it has a glob
    /// mapping, an owning crate, or an external descriptor. This is the vocabulary a
    /// ticket's declared scopes are validated against (an undeclared scope is a typo).
    /// Empty means the repo is not using the scope system, so callers must not enforce.
    #[must_use]
    pub fn defined_scopes(&self) -> BTreeSet<&str> {
        self.scopes
            .keys()
            .chain(self.scope_crates.keys())
            .chain(self.external_scopes.keys())
            .map(String::as_str)
            .collect()
    }

    /// Configured shared-scope defaults that are not already present and are not
    /// explicitly claimed exclusively. Explicit exclusive intent is stronger and wins.
    #[must_use]
    pub fn default_shared_scope_additions(
        &self,
        exclusive: &[String],
        shared: &[String],
    ) -> Vec<String> {
        let mut seen: BTreeSet<&str> = exclusive.iter().chain(shared).map(String::as_str).collect();
        let mut additions = Vec::new();
        for raw in &self.defaults.shared_scopes {
            let scope = raw.trim();
            if !scope.is_empty() && seen.insert(scope) {
                additions.push(scope.to_string());
            }
        }
        additions
    }

    /// Default watches to write when the ticket has no `watch` key. `None` if the
    /// key is already present (including `watch: []`) or no defaults are configured.
    #[must_use]
    pub fn default_watch_backfill(&self, has_watch_key: bool) -> Option<Vec<Watch>> {
        if has_watch_key || self.defaults.watch.is_empty() {
            None
        } else {
            Some(self.defaults.watch.clone())
        }
    }

    /// The effective workflow state registry: the built-in default states when the repo
    /// declares no `[workflow.states]`, else the configured set.
    #[must_use]
    pub fn state_registry(&self) -> StateRegistry {
        if self.workflow.states.is_empty() {
            StateRegistry::builtin()
        } else {
            StateRegistry::from_defs(&self.workflow.states)
        }
    }

    /// Whether a user-initiated `from -> to` status transition is permitted. Always `true`
    /// when `[workflow] enforce_transitions` is off (the default, any-to-any) or the change
    /// is a no-op; otherwise `true` only for an explicit `[workflow.transitions]` edge or a
    /// `"*"` wildcard source. Case-insensitive. Engine-driven transitions (claim/release)
    /// do not route through here and are never gated.
    #[must_use]
    pub fn can_transition(&self, from: &str, to: &str) -> bool {
        if !self.workflow.enforce_transitions || from.eq_ignore_ascii_case(to) {
            return true;
        }
        let permits = |src: &str| {
            self.workflow
                .transitions
                .get(src)
                .is_some_and(|targets| targets.iter().any(|t| t.eq_ignore_ascii_case(to)))
        };
        permits(&from.trim().to_ascii_lowercase()) || permits("*")
    }

    /// The legal target states from `from` under `[workflow.transitions]` (explicit edges
    /// plus any `"*"` wildcard), for error messages. Sorted and deduped.
    #[must_use]
    pub fn legal_transitions(&self, from: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .workflow
            .transitions
            .get(&from.trim().to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        if let Some(wild) = self.workflow.transitions.get("*") {
            out.extend(wild.iter().cloned());
        }
        out.sort();
        out.dedup();
        out
    }
}

/// Guard configuration (`[guard]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Guard {
    /// Whether a declared-area overlap with an open sibling ticket gates the guard
    /// (exit 6). Default `false`: an overlap is a non-failing `WARN`, since under a
    /// parallel-dispatch workflow it is the expected state, not a proven merge conflict.
    /// Under-declaration (a scope escape) always gates regardless of this. Set `true`
    /// (or pass `--strict` per-invocation) to restore hard-fail-on-overlap.
    #[serde(default)]
    pub gate_collisions: bool,
    /// Reject changed paths unmatched by any scope, independently of collisions.
    #[serde(default)]
    pub require_coverage: bool,
}

/// Scheduler configuration (`[scheduler]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scheduler {
    /// Extra per-pair conflict cost when two tickets list each other in `related`
    /// (either direction). Default `0` keeps related links invisible to
    /// `tracks`/`next`/`lanes`/`why` — they stay queryable and graphable, and they
    /// never gate `ready` or cycle detection. A positive value is an opt-in coupling
    /// cost, gated by `--max-overlap` like a scope weight.
    #[serde(default)]
    pub related_weight: i64,
}

/// Maintenance-advisory configuration (`[maintenance]`): the interactive, stderr-only
/// hints emitted after a command (an update is available, the repo drifted → `migrate`,
/// the board has lint findings). These knobs only tune *what* is offered to an
/// interactive human; the strict gating elsewhere means agents / CI / JSON never see
/// an advisory or auto-write regardless of these values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Maintenance {
    /// Check for a newer release and passively notify. Default true. The probe is
    /// cached (`check_interval_hours`) and only ever runs in an interactive session.
    #[serde(default = "default_true")]
    pub update_check: bool,
    /// Auto-apply a detected drift repair (`migrate`) in an interactive session
    /// instead of only nudging. Default false. Never auto-writes in JSON / CI /
    /// non-TTY / parallel contexts, whatever this is set to.
    #[serde(default)]
    pub auto_migrate: bool,
    /// Minimum hours between update-check network probes. Default 24.
    #[serde(default = "default_check_interval")]
    pub check_interval_hours: u64,
}

/// CLI output defaults. They live in the repository config so a project can make
/// comment visibility a shared policy while command-line flags still override it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Output {
    /// Comment verbosity: auto | full | summary | none.
    #[serde(default)]
    pub comments: CommentMode,
    /// Where comments are discovered: all | worktree | ticket-branch.
    #[serde(default)]
    pub comment_source: CommentSourceMode,
}

/// Project skill configuration (`[skill]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Skill {
    /// Where `init`, `skill install`, `migrate` and the auto-migrate advisory record the
    /// project skill symlink as ignored when git does not already ignore it (through any
    /// `.gitignore`, `.git/info/exclude` or the global excludes file). Default
    /// `gitignore`.
    #[serde(default)]
    pub link_ignore: LinkIgnore,
}

/// Where a new ignore entry for the project skill symlink is written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkIgnore {
    /// The repository's `.gitignore`: tracked, so every clone shares the entry.
    #[default]
    Gitignore,
    /// `.git/info/exclude`: clone-local and never committed, so the working tree stays
    /// clean (e.g. a fork whose `.gitignore` belongs to an upstream it rebases onto).
    Exclude,
}

/// How much comment content a command should emit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommentMode {
    /// Full on detail commands, summary on collection commands, none elsewhere.
    #[default]
    Auto,
    /// Emit complete comment threads.
    Full,
    /// Emit counts and provenance, but not bodies.
    Summary,
    /// Omit comment data and avoid comment reads.
    None,
}

/// The default source set used to discover comments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommentSourceMode {
    /// Union the current worktree with the matching ticket branch.
    #[default]
    All,
    /// Read only the current worktree.
    Worktree,
    /// Read only the matching ticket branch.
    TicketBranch,
}

impl Default for Maintenance {
    fn default() -> Self {
        Self {
            update_check: true,
            auto_migrate: false,
            check_interval_hours: 24,
        }
    }
}

/// A recipe: a named, typed, parameterized procedure over the tool's own subcommands
/// (`[recipe.<name>]`, or a discovered `.ticketsplease/recipes/<name>.toml`). Run with
/// `tkt run <name>`. Distinct from `[workflow]` (the lifecycle state machine).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Recipe {
    /// One-line description, shown by `tkt run --list` / `--describe`.
    #[serde(default)]
    pub description: String,
    /// Declared, typed inputs (`--arg <name>=<value>`), validated before any step runs.
    #[serde(default)]
    pub inputs: BTreeMap<String, RecipeInput>,
    /// Ordered steps. Each is a raw table: a `command` (the subcommand), an optional
    /// `args` list (positionals), an optional `id` (so a later step can read its output),
    /// and any other key as a `--flag`. Kept untyped here and interpreted — and
    /// clap-validated — at run time, so a recipe can use any current subcommand.
    #[serde(default)]
    pub steps: Vec<toml::Table>,
    /// Declared outputs: `name -> template`, resolved and projected into the JSON result.
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
}

/// A recipe's typed input parameter.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecipeInput {
    /// Value type, validated before any step runs.
    #[serde(default, rename = "type")]
    pub input_type: InputType,
    /// Whether the input must be supplied (unless it has a `default`).
    #[serde(default)]
    pub required: bool,
    /// Default value (as a string; coerced to `input_type`) used when not supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Allowed values for `type = "enum"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Accept a comma-separated list (e.g. several ticket ids).
    #[serde(default)]
    pub multiple: bool,
    /// One-line description, for `--describe`.
    #[serde(default)]
    pub description: String,
}

/// A recipe input's value type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputType {
    /// Any string (the default).
    #[default]
    String,
    /// An integer.
    Int,
    /// A boolean (`true`/`false`).
    Bool,
    /// One of the declared `options`.
    Enum,
    /// An existing ticket id — validated to resolve, else exit 4.
    Ticket,
}

/// Workflow configuration (`[workflow]`): custom lifecycle states and optional
/// transition enforcement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workflow {
    /// Custom state definitions (`[workflow.states.<name>]`). Empty → the built-in states.
    #[serde(default)]
    pub states: BTreeMap<String, StateDef>,
    /// Whether to enforce the `transitions` adjacency graph. Default off (any-to-any).
    /// Consumed by the transition-enforcement feature.
    #[serde(default)]
    pub enforce_transitions: bool,
    /// Allowed `state -> [states]` transitions. Only consulted when `enforce_transitions`.
    #[serde(default)]
    pub transitions: BTreeMap<String, Vec<String>>,
}

/// An external/forked dependency that lives outside this repo (pinned via
/// `git = "…" rev = "…"`), expressed as a named scope tickets can declare.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalScope {
    /// Upstream repo identifier, matched as a substring against changed manifest
    /// (`Cargo.toml`/`Cargo.lock`) lines — e.g. `"tomsanbear/sqlparser"`.
    pub repo: String,
    /// Optional in-tree globs for a vendored / path-dependency fork. Empty means
    /// the scope fires only on a manifest pin change keyed by `repo`.
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Language-backend selection for the conflict guard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Language {
    /// Which diff -> scope backend to use.
    #[serde(default)]
    pub backend: Backend,
    /// When false, the guard skips the cargo reverse-dependency expansion by
    /// default (as if every `guard` ran with `--direct-only`) — useful in a
    /// workspace with a foundational crate that most others depend on, where the
    /// transitive impact is noise more often than signal. Default true.
    #[serde(default = "default_true")]
    pub reverse_dep_expansion: bool,
}

impl Default for Language {
    fn default() -> Self {
        Self {
            backend: Backend::default(),
            reverse_dep_expansion: true,
        }
    }
}

/// Supported language backends for diff -> scope mapping (R10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Path-glob mapping only (language-agnostic).
    #[default]
    None,
    /// Rust/cargo crate-graph expansion (requires `cargo` at runtime).
    Rust,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: default_schema_version(),
            tickets_dir: default_tickets_dir(),
            required_version: None,
            default_base: default_base(),
            language: Language::default(),
            scopes: BTreeMap::new(),
            scope_crates: BTreeMap::new(),
            external_scopes: BTreeMap::new(),
            scope_policy: BTreeMap::new(),
            defaults: Defaults::default(),
            workflow: Workflow::default(),
            guard: Guard::default(),
            graph: Default::default(),
            scheduler: Scheduler::default(),
            maintenance: Maintenance::default(),
            output: Output::default(),
            skill: Skill::default(),
            recipes: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Load and parse `<repo_root>/ticketsplease.toml`.
    pub fn load(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Invalid(format!(
                    "not initialized: no {CONFIG_FILE} in {} (run `tkt init`)",
                    repo_root.display()
                ))
            } else {
                Error::Invalid(format!("cannot read {}: {e}", path.display()))
            }
        })?;
        Self::parse(&text)
    }

    /// Parse config from raw TOML text (e.g. the blob committed on a git ref).
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(text)
            .map_err(|e| Error::Invalid(format!("invalid {CONFIG_FILE}: {e}")))?;
        cfg.graph.validate(&cfg)?;
        Ok(cfg)
    }

    /// Absolute path to the tickets directory.
    #[must_use]
    pub fn tickets_path(&self, repo_root: &Path) -> PathBuf {
        repo_root.join(&self.tickets_dir)
    }
}

fn default_schema_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_weight() -> i64 {
    1
}

fn default_check_interval() -> u64 {
    24
}

fn default_tickets_dir() -> String {
    DEFAULT_TICKETS_DIR.to_string()
}

fn default_base() -> String {
    "main".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_policy_weights_parse() {
        let c: Config =
            toml::from_str("[scope_policy]\ncore = { weight = 0 }\n\"q/p\" = { weight = 3 }\n")
                .unwrap();
        let w = c.scope_weights();
        assert_eq!(w.get("core"), Some(&0));
        assert_eq!(w.get("q/p"), Some(&3));
        // An entry that omits `weight` defaults to 1.
        let c2: Config = toml::from_str("[scope_policy]\ncore = {}\n").unwrap();
        assert_eq!(c2.scope_weights().get("core"), Some(&1));
    }

    #[test]
    fn defaults_table_parses_and_explicit_exclusive_scope_wins() {
        let omitted: Config = toml::from_str("").unwrap();
        assert!(omitted.defaults.shared_scopes.is_empty());

        let c: Config =
            toml::from_str("[defaults]\nshared_scopes = [\"tickets\", \" docs \", \"tickets\"]\n")
                .unwrap();
        let additions = c.default_shared_scope_additions(&["tickets".into()], &["existing".into()]);
        assert_eq!(additions, vec!["docs"]);
    }

    #[test]
    fn maintenance_table_defaults_and_parses() {
        // Guards the manual `Default` impl: a derived one would give false/false/0.
        let d = Config::default().maintenance;
        assert!(d.update_check);
        assert!(!d.auto_migrate);
        assert_eq!(d.check_interval_hours, 24);
        // An absent table (empty config) still yields the defaults.
        let omitted: Config = toml::from_str("").unwrap();
        assert!(omitted.maintenance.update_check);
        assert_eq!(omitted.maintenance.check_interval_hours, 24);
        // Explicit overrides parse.
        let c: Config = toml::from_str(
            "[maintenance]\nupdate_check = false\nauto_migrate = true\ncheck_interval_hours = 6\n",
        )
        .unwrap();
        assert!(!c.maintenance.update_check);
        assert!(c.maintenance.auto_migrate);
        assert_eq!(c.maintenance.check_interval_hours, 6);
    }

    #[test]
    fn scheduler_related_weight_defaults_to_zero() {
        let omitted: Config = toml::from_str("").unwrap();
        assert_eq!(omitted.scheduler.related_weight, 0);
        assert_eq!(Config::default().scheduler.related_weight, 0);
        let c: Config = toml::from_str("[scheduler]\nrelated_weight = 4\n").unwrap();
        assert_eq!(c.scheduler.related_weight, 4);
        let empty_table: Config = toml::from_str("[scheduler]\n").unwrap();
        assert_eq!(empty_table.scheduler.related_weight, 0);
    }

    #[test]
    fn output_table_defaults_and_parses() {
        let d = Config::default().output;
        assert_eq!(d.comments, CommentMode::Auto);
        assert_eq!(d.comment_source, CommentSourceMode::All);

        let c: Config = toml::from_str(
            "[output]\ncomments = \"summary\"\ncomment_source = \"ticket-branch\"\n",
        )
        .unwrap();
        assert_eq!(c.output.comments, CommentMode::Summary);
        assert_eq!(c.output.comment_source, CommentSourceMode::TicketBranch);
    }

    #[test]
    fn skill_link_ignore_defaults_to_gitignore_and_parses() {
        assert_eq!(Config::default().skill.link_ignore, LinkIgnore::Gitignore);
        let omitted: Config = toml::from_str("").unwrap();
        assert_eq!(omitted.skill.link_ignore, LinkIgnore::Gitignore);
        let empty_table: Config = toml::from_str("[skill]\n").unwrap();
        assert_eq!(empty_table.skill.link_ignore, LinkIgnore::Gitignore);
        let exclude: Config = toml::from_str("[skill]\nlink_ignore = \"exclude\"\n").unwrap();
        assert_eq!(exclude.skill.link_ignore, LinkIgnore::Exclude);
        assert!(toml::from_str::<Config>("[skill]\nlink_ignore = \"info\"\n").is_err());
    }

    #[test]
    fn reverse_dep_expansion_defaults_on() {
        // Guards the manual `Default` impl: a derived one would give `false`.
        assert!(Config::default().language.reverse_dep_expansion);
        let omitted: Config = toml::from_str("[language]\nbackend = \"rust\"\n").unwrap();
        assert!(omitted.language.reverse_dep_expansion, "omitted -> true");
        let off: Config = toml::from_str("[language]\nreverse_dep_expansion = false\n").unwrap();
        assert!(!off.language.reverse_dep_expansion);
    }

    #[test]
    fn transitions_enforced_only_when_enabled() {
        // Enforcement off (the default): any transition is allowed.
        let off = Config::default();
        assert!(off.can_transition("todo", "done"));

        let on: Config = toml::from_str(
            "[workflow]\nenforce_transitions = true\n\
             [workflow.transitions]\ntodo = [\"in-progress\"]\n\"*\" = [\"closed\"]\n",
        )
        .unwrap();
        assert!(on.can_transition("todo", "in-progress")); // explicit edge
        assert!(on.can_transition("review", "closed")); // "*" wildcard
        assert!(on.can_transition("todo", "todo")); // no-op is always allowed
        assert!(on.can_transition("TODO", "In-Progress")); // case-insensitive
        assert!(!on.can_transition("todo", "review")); // not permitted
        assert_eq!(on.legal_transitions("todo"), vec!["closed", "in-progress"]);
    }
}
