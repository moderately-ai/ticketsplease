//! The conflict guard (R8–R9): compute a branch's actual changed files, map them
//! to affected scopes, and reconcile against the ticket's *declared* scopes.
//!
//! Declared scopes are the seed; the computed affected set is the truth. The guard
//! fails when a branch touches scopes its ticket did not declare (under-declaration)
//! or overlaps a concurrently-open ticket (collision). The file→scope mapping is
//! pluggable via [`AffectedSetMapper`] (R10): the always-on [`PathGlobMapper`] lives
//! here; the Rust crate-graph backend lives in the `ticketsplease-cargo` crate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Serialize;

use crate::config::{Config, ExternalScope};
use crate::error::{Error, Result};
use crate::ticket::Ticket;

/// Why a scope entered the affected set.
///
/// `Direct` means the changed files themselves fall in the scope — a path-glob
/// match, or the scope's own crate owns a changed file, or an external pin was
/// touched. `Transitive` means the scope was reached only by walking the cargo
/// reverse-dependency graph: a downstream crate depends on a changed one, but the
/// changed files do not fall in it. An additive change to a leaf crate cannot
/// break a transitive dependent, so this tag lets a consumer triage exit 6
/// (`direct` = real overlap, `transitive` = graph expansion) instead of
/// hand-diffing every collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopeCause {
    /// The changed files fall directly in this scope.
    Direct,
    /// Reached only via reverse-dependency expansion.
    Transitive,
    /// A collision on a scope both tickets claim in *shared* (additive) mode — reported
    /// for visibility but non-gating, since both sides intend only to append. Only ever
    /// a collision cause, never an affected-scope cause.
    Shared,
}

impl ScopeCause {
    /// The canonical lowercase string (matches the JSON serialization).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeCause::Direct => "direct",
            ScopeCause::Transitive => "transitive",
            ScopeCause::Shared => "shared",
        }
    }

    /// `Direct` dominates `Transitive`: a scope reached directly by *any* mapper
    /// is direct, even if another mapper reached it only transitively.
    fn merge(self, other: ScopeCause) -> ScopeCause {
        match (self, other) {
            (ScopeCause::Direct, _) | (_, ScopeCause::Direct) => ScopeCause::Direct,
            _ => ScopeCause::Transitive,
        }
    }
}

/// Insert `(scope, cause)` into `out`, applying the direct-wins merge rule.
pub fn merge_cause(out: &mut BTreeMap<String, ScopeCause>, scope: String, cause: ScopeCause) {
    out.entry(scope)
        .and_modify(|c| *c = c.merge(cause))
        .or_insert(cause);
}

/// Maps a set of changed files to the abstract scopes they affect, each tagged
/// with why it was affected (see [`ScopeCause`]).
pub trait AffectedSetMapper {
    /// Return the scopes affected by `changed_files`, keyed to their cause.
    fn map(&self, changed_files: &[String]) -> Result<BTreeMap<String, ScopeCause>>;
}

/// The scope mappers split by role (R10).
pub struct Mappers<'a> {
    /// File/pin-based mappers (path globs, external pins). Authoritative for
    /// under-declaration: what the branch *physically touched*.
    pub direct: &'a [&'a dyn AffectedSetMapper],
    /// Crate-graph reverse-dependency mappers. A non-failing impact signal that
    /// feeds collisions and the affected report, but never under-declaration —
    /// touching a foundational crate is not a scope escape.
    pub impact: &'a [&'a dyn AffectedSetMapper],
}

/// The always-on, language-agnostic mapper: match files against the scope path globs.
///
/// Every scope's globs are compiled into one combined [`GlobSet`], with a parallel
/// `glob_scope` telling which scope owns each glob. Matching then takes a single pass per
/// changed file (`GlobSet::matches_into` runs one Aho-Corasick automaton over all globs
/// and returns every hit), instead of testing the file against a separate per-scope set —
/// so cost is O(files) rather than O(scopes × files) with hundreds of scopes.
pub struct PathGlobMapper {
    set: GlobSet,
    /// `glob_scope[i]` is the scope that contributed the i-th glob in `set`.
    glob_scope: Vec<String>,
    /// `glob_text[i]` is the i-th glob in `set`, as written in the config.
    glob_text: Vec<String>,
}

impl PathGlobMapper {
    /// Build from the config's `scope -> globs` map.
    pub fn new(config: &Config) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        let mut glob_scope = Vec::new();
        let mut glob_text = Vec::new();
        for (scope, globs) in &config.scopes {
            for g in globs {
                builder.add(Glob::new(g).map_err(|e| {
                    Error::Invalid(format!("invalid glob `{g}` for scope `{scope}`: {e}"))
                })?);
                glob_scope.push(scope.clone());
                glob_text.push(g.clone());
            }
        }
        let set = builder
            .build()
            .map_err(|e| Error::Invalid(format!("building path-glob set: {e}")))?;
        Ok(Self {
            set,
            glob_scope,
            glob_text,
        })
    }

    /// Setup-time coverage of `files` (typically every tracked file, see
    /// [`tracked_files`]): how many files each glob and each scope matches, and which
    /// scopes share files. It runs the same per-file pass over the same combined set as
    /// [`AffectedSetMapper::map`], so a glob counts a file here exactly when the guard
    /// would attribute that file to the glob's scope. A glob matching no file leaves a
    /// hole in the guard's file-to-scope mapping.
    #[must_use]
    pub fn coverage(&self, files: &[String]) -> ScopeCoverageReport {
        let mut glob_hits = vec![0usize; self.glob_text.len()];
        let mut scope_hits: BTreeMap<&str, usize> = BTreeMap::new();
        let mut pair_hits: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut hits: Vec<usize> = Vec::new();
        let mut file_scopes: Vec<&str> = Vec::new();
        for f in files {
            self.set.matches_into(f.as_str(), &mut hits);
            file_scopes.clear();
            for &gi in &hits {
                glob_hits[gi] += 1;
                // A scope's globs are contiguous and the hits ascend, so one file's
                // repeat hits on a scope are adjacent and the scopes come out sorted.
                let scope = self.glob_scope[gi].as_str();
                if file_scopes.last() != Some(&scope) {
                    file_scopes.push(scope);
                }
            }
            for (i, &a) in file_scopes.iter().enumerate() {
                *scope_hits.entry(a).or_default() += 1;
                for &b in &file_scopes[i + 1..] {
                    *pair_hits.entry((a, b)).or_default() += 1;
                }
            }
        }

        let mut scopes: BTreeMap<String, ScopeCoverage> = BTreeMap::new();
        for (gi, glob) in self.glob_text.iter().enumerate() {
            let scope = &self.glob_scope[gi];
            scopes
                .entry(scope.clone())
                .or_insert_with(|| ScopeCoverage {
                    matched: scope_hits.get(scope.as_str()).copied().unwrap_or(0),
                    globs: Vec::new(),
                })
                .globs
                .push(GlobCoverage {
                    glob: glob.clone(),
                    matched: glob_hits[gi],
                });
        }
        let overlaps = pair_hits
            .into_iter()
            .map(|((a, b), n)| ScopeOverlap {
                scopes: [a.to_string(), b.to_string()],
                files: n,
            })
            .collect();
        ScopeCoverageReport {
            files: files.len(),
            scopes,
            overlaps,
        }
    }

    /// For `--explain`: which changed files matched each scope's globs (scope -> files,
    /// only scopes with at least one match). `map` collapses this to a bool; this keeps
    /// the per-file attribution so guard can show *why* a scope is affected. Crate-graph
    /// and external-pin scopes have no path-glob file and so never appear here.
    #[must_use]
    pub fn attribute(&self, changed_files: &[String]) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut hits: Vec<usize> = Vec::new();
        for f in changed_files {
            self.set.matches_into(f.as_str(), &mut hits);
            for &gi in &hits {
                let files = out.entry(self.glob_scope[gi].clone()).or_default();
                // A file can match several of a scope's globs; those hits are adjacent
                // within one file's match list, so dedup after keeps each file once.
                if files.last() != Some(f) {
                    files.push(f.clone());
                }
            }
        }
        out
    }
}

/// How many files the `[scopes]` globs match: per scope, per glob, and per pair of
/// scopes sharing files. Built by [`PathGlobMapper::coverage`].
#[derive(Debug, Clone, Serialize)]
pub struct ScopeCoverageReport {
    /// How many files were matched against the globs.
    pub files: usize,
    /// Per-scope coverage, keyed by scope name. Only scopes with at least one glob.
    pub scopes: BTreeMap<String, ScopeCoverage>,
    /// Pairs of scopes whose globs match some of the same files. Informational only:
    /// nested scopes (a sub-tree scope inside a crate scope) overlap by design.
    pub overlaps: Vec<ScopeOverlap>,
}

impl ScopeCoverageReport {
    /// Every `(scope, glob)` that matches none of the files, in scope then config order.
    pub fn unmatched_globs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.scopes.iter().flat_map(|(scope, cov)| {
            cov.globs
                .iter()
                .filter(|g| g.matched == 0)
                .map(move |g| (scope.as_str(), g.glob.as_str()))
        })
    }
}

/// One scope's coverage.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeCoverage {
    /// Distinct files matched by any of the scope's globs.
    pub matched: usize,
    /// Each glob's own match count, in config order.
    pub globs: Vec<GlobCoverage>,
}

/// One configured glob and how many files it matches.
#[derive(Debug, Clone, Serialize)]
pub struct GlobCoverage {
    /// The glob as written in the config.
    pub glob: String,
    /// How many files it matches.
    pub matched: usize,
}

/// Two scopes whose globs match some of the same files.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeOverlap {
    /// The two scope names, sorted.
    pub scopes: [String; 2],
    /// How many files both scopes match.
    pub files: usize,
}

impl AffectedSetMapper for PathGlobMapper {
    fn map(&self, changed_files: &[String]) -> Result<BTreeMap<String, ScopeCause>> {
        // A path-glob match is always a direct file overlap. One pass over the files
        // attributes every scope via the combined globset.
        let mut out = BTreeMap::new();
        let mut hits: Vec<usize> = Vec::new();
        for f in changed_files {
            self.set.matches_into(f.as_str(), &mut hits);
            for &gi in &hits {
                out.insert(self.glob_scope[gi].clone(), ScopeCause::Direct);
            }
        }
        Ok(out)
    }
}

/// Maps a branch's diff to external/forked-dependency scopes. A scope fires when a
/// changed manifest line references its upstream `repo` (a pinned `rev` bump) or a
/// changed file matches one of its in-tree `paths` globs. All hits are `Direct` —
/// touching a fork pin is a real change, not reverse-dep expansion. Shells out to
/// `git` for the manifest diff, like [`BranchDiff::compute`].
pub struct ExternalScopeMapper {
    repo: PathBuf,
    base: String,
    branch: String,
    scopes: Vec<ExternalMatcher>,
}

/// A compiled external scope: its name, upstream repo token, and in-tree globs.
struct ExternalMatcher {
    name: String,
    repo: String,
    paths: GlobSet,
}

impl ExternalScopeMapper {
    /// Build from the diff range and the config's `[external_scopes]` table.
    pub fn new(
        repo: &Path,
        base: &str,
        branch: &str,
        external_scopes: &BTreeMap<String, ExternalScope>,
    ) -> Result<Self> {
        let mut scopes = Vec::new();
        for (name, ext) in external_scopes {
            let mut builder = GlobSetBuilder::new();
            for g in &ext.paths {
                builder.add(Glob::new(g).map_err(|e| {
                    Error::Invalid(format!(
                        "invalid glob `{g}` for external scope `{name}`: {e}"
                    ))
                })?);
            }
            let paths = builder.build().map_err(|e| {
                Error::Invalid(format!("building globset for external scope `{name}`: {e}"))
            })?;
            scopes.push(ExternalMatcher {
                name: name.clone(),
                repo: ext.repo.clone(),
                paths,
            });
        }
        Ok(Self {
            repo: repo.to_path_buf(),
            base: base.to_string(),
            branch: branch.to_string(),
            scopes,
        })
    }

    /// The diff of just the changed manifests, or empty if none changed. A two-dot
    /// `<base> <branch>` range: `base` is the merge-base the caller already resolved
    /// (see [`ExternalScopeMapper::new`]), so this does not re-walk history to find it.
    fn manifest_diff(&self, changed_files: &[String]) -> Result<String> {
        let manifests: Vec<&String> = changed_files.iter().filter(|f| is_manifest(f)).collect();
        if manifests.is_empty() {
            return Ok(String::new());
        }
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.repo)
            .args(["diff", &self.base, &self.branch, "--"]);
        for m in &manifests {
            cmd.arg(m);
        }
        let output = cmd
            .output()
            .map_err(|e| Error::Invalid(format!("failed to run git: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Invalid(format!(
                "`git diff {} {}` (manifests) failed: {}",
                self.base,
                self.branch,
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl AffectedSetMapper for ExternalScopeMapper {
    fn map(&self, changed_files: &[String]) -> Result<BTreeMap<String, ScopeCause>> {
        if self.scopes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let diff_text = self.manifest_diff(changed_files)?;
        Ok(external_hits(&diff_text, changed_files, &self.scopes))
    }
}

/// Pure matcher: a scope is hit when a changed manifest line (`+`/`-`) contains
/// its `repo` token, or a changed file matches one of its `paths` globs.
fn external_hits(
    diff_text: &str,
    changed_files: &[String],
    scopes: &[ExternalMatcher],
) -> BTreeMap<String, ScopeCause> {
    let changed_lines: Vec<&str> = diff_text
        .lines()
        .filter(|l| {
            (l.starts_with('+') || l.starts_with('-'))
                && !l.starts_with("+++")
                && !l.starts_with("---")
        })
        .collect();
    let mut out = BTreeMap::new();
    for s in scopes {
        let manifest_hit = !s.repo.is_empty() && changed_lines.iter().any(|l| l.contains(&s.repo));
        let path_hit = changed_files.iter().any(|f| s.paths.is_match(f));
        if manifest_hit || path_hit {
            out.insert(s.name.clone(), ScopeCause::Direct);
        }
    }
    out
}

/// Whether a repo-relative path is a cargo manifest (`Cargo.toml`) or lockfile.
fn is_manifest(file: &str) -> bool {
    file == "Cargo.toml"
        || file == "Cargo.lock"
        || file.ends_with("/Cargo.toml")
        || file.ends_with("/Cargo.lock")
}

/// A branch's diff against a base: the guard's primary input.
#[derive(Debug, Clone)]
pub struct BranchDiff {
    /// Base ref diffed against.
    pub base: String,
    /// Branch (or ref) being guarded.
    pub branch: String,
    /// Changed files, sorted and deduped (repo-relative paths).
    pub changed_files: Vec<String>,
}

impl BranchDiff {
    /// Compute via a three-dot (merge-base) `git diff --name-only`. Fully offline;
    /// shells out to the system `git`. Standalone — resolves its own merge-base.
    pub fn compute(repo: &Path, base: &str, branch: &str) -> Result<Self> {
        let changed_files = diff_names(repo, &[&format!("{base}...{branch}")])?;
        Ok(Self {
            base: base.to_string(),
            branch: branch.to_string(),
            changed_files,
        })
    }

    /// Two-dot `git diff --name-only <from> <branch>` from an already-resolved `from`
    /// ref (a [`merge_base`] shared with the manifest diff), labelled with the human
    /// `base` name for reporting. Equivalent to [`compute`](Self::compute) when
    /// `from == merge_base(base, branch)`, but without re-walking history to that
    /// merge-base — so a guard resolves the merge-base once, not once per diff.
    pub fn from_merge_base(repo: &Path, base: &str, from: &str, branch: &str) -> Result<Self> {
        let changed_files = diff_names(repo, &[from, branch])?;
        Ok(Self {
            base: base.to_string(),
            branch: branch.to_string(),
            changed_files,
        })
    }
}

/// The merge-base commit of `base` and `branch` (`git merge-base`). Resolved once so the
/// name-only diff and the manifest diff can both take a two-dot range from it, instead of
/// each running a three-dot diff that re-walks history to the same merge-base (the
/// dominant git cost on a deep, many-commit history).
pub fn merge_base(repo: &Path, base: &str, branch: &str) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", base, branch])
        .output()
        .map_err(|e| Error::Invalid(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "`git merge-base {base} {branch}` failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run `git diff --name-only <range...>` and return the sorted, deduped changed paths.
pub(crate) fn diff_names(repo: &Path, range: &[&str]) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["diff", "--name-only", "-z"])
        .args(range)
        .output()
        .map_err(|e| Error::Invalid(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "`git diff --name-only {}` failed: {}",
            range.join(" "),
            stderr.trim()
        )));
    }
    let mut changed_files: Vec<String> = std::str::from_utf8(&output.stdout)
        .map_err(|_| Error::Invalid("guard cannot attribute a non-UTF-8 path".into()))?
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    changed_files.sort();
    changed_files.dedup();
    Ok(changed_files)
}

/// Every file tracked in `repo`'s work tree (`git ls-files`), as paths relative to the
/// work-tree root: the form `git diff --name-only` gives the guard, so the scope globs
/// read both the same way. `-z` keeps unusual file names unquoted.
pub fn tracked_files(repo: &Path) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "-z", "--full-name", "--", ":/"])
        .output()
        .map_err(|e| Error::Invalid(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "`git ls-files` failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect())
}

/// A collision with another concurrently-open ticket.
#[derive(Debug, Clone, Serialize)]
pub struct Collision {
    /// The other ticket's id.
    pub ticket: String,
    /// Scopes shared between this branch's affected set and the other's declared set.
    pub scopes: Vec<String>,
    /// Why the collision fired: `direct` if any shared scope is a real file/crate
    /// overlap, else `transitive` (reverse-dependency expansion only — likely safe
    /// for an additive change). Lets a consumer auto-triage exit 6.
    pub cause: ScopeCause,
}

/// The guard verdict, ordered by loudness. Separating the two signals stops the
/// common, expected case (a declared-area overlap with an open sibling) from
/// wearing the same CONFLICT badge as the rare, actionable one (a scope escape),
/// which trains agents to skim past the badge entirely.
///
/// - `Ok` — nothing to report (or only a purely-shared, co-editable overlap).
/// - `Warn` — a declared-area overlap with an open sibling: reported, exit 0. Not a
///   proven merge conflict; the parallel-dispatch model expects these.
/// - `Conflict` — a scope escape (under-declaration), or a sibling overlap when
///   collision-gating is on (`--strict` / `[guard] gate_collisions`). Exit 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// No gating issue.
    Ok,
    /// A non-gating declared-area overlap.
    Warn,
    /// A gating conflict (exit 6).
    Conflict,
}

/// The result of guarding a branch.
#[derive(Debug, Clone, Serialize)]
pub struct GuardReport {
    /// The ticket the branch belongs to.
    pub ticket: String,
    /// Base ref diffed against.
    pub base: String,
    /// Branch (or ref) guarded.
    pub branch: String,
    /// Changed files (sorted).
    pub changed_files: Vec<String>,
    /// Computed affected scopes (sorted).
    pub affected_scopes: Vec<String>,
    /// Per-scope cause for every affected scope (`direct` vs `transitive`). Lets a
    /// consumer triage under-declarations and collisions without re-diffing.
    pub affected_causes: BTreeMap<String, ScopeCause>,
    /// Scopes the ticket declared.
    pub declared_scopes: Vec<String>,
    /// Affected scopes the ticket failed to declare (under-declaration).
    pub under_declared: Vec<String>,
    /// Overlaps with other open tickets.
    pub collisions: Vec<Collision>,
}

impl GuardReport {
    /// Whether the report contains a *gating* conflict: an under-declaration (always
    /// file-authoritative) or a collision with a `direct` (real file/crate) overlap.
    /// Purely-`transitive` collisions are excluded — they are reverse-dependency
    /// expansion, safe for an additive change.
    #[must_use]
    pub fn has_direct_conflict(&self) -> bool {
        !self.under_declared.is_empty()
            || self
                .collisions
                .iter()
                .any(|c| c.cause == ScopeCause::Direct)
    }

    /// Whether there is at least one *gating* collision and every gating collision is
    /// transitive (no under-declaration, no direct collision). Structural — independent
    /// of the gating policy — so it stays a stable triage hint whether or not collisions
    /// gate. Under `--strict`, `--ignore-transitive` waves exactly these through.
    #[must_use]
    pub fn transitive_only(&self) -> bool {
        self.under_declared.is_empty()
            && self
                .collisions
                .iter()
                .any(|c| c.cause != ScopeCause::Shared)
            && !self
                .collisions
                .iter()
                .any(|c| c.cause == ScopeCause::Direct)
    }

    /// The verdict. Two signals, deliberately different loudness:
    ///
    /// - An under-declaration (scope escape) is always [`Severity::Conflict`] — it is
    ///   file-authoritative and the one signal agents must act on.
    /// - A declared-area overlap with an open sibling is [`Severity::Warn`] by default
    ///   (reported, exit 0). It gates (becomes `Conflict`) only when `gate_collisions`
    ///   is on — a real `direct` overlap always, a `transitive`-only overlap unless
    ///   `ignore_transitive` waves it through.
    /// - A purely-`shared` (additive) overlap never raises the verdict.
    #[must_use]
    pub fn severity(&self, gate_collisions: bool, ignore_transitive: bool) -> Severity {
        if !self.under_declared.is_empty() {
            return Severity::Conflict;
        }
        let gating = self
            .collisions
            .iter()
            .any(|c| c.cause != ScopeCause::Shared);
        if !gating {
            return Severity::Ok;
        }
        if !gate_collisions {
            return Severity::Warn;
        }
        if self
            .collisions
            .iter()
            .any(|c| c.cause == ScopeCause::Direct)
        {
            Severity::Conflict
        } else if ignore_transitive {
            Severity::Warn
        } else {
            Severity::Conflict
        }
    }
}

/// The ticket's declared file area: the globs of its declared scopes plus its
/// explicit `paths`. A changed file matching this set is "covered" — it cannot be
/// an under-declaration, regardless of which other scope's glob also matches it
/// (so an explicit `paths` entry suppresses an overlapping scope).
pub fn coverage_globset(config: &Config, ticket: &Ticket) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    // Both exclusive and shared claims are "declared" areas — a shared (additive)
    // claim still covers its files, so editing them is not an under-declaration.
    for scope in ticket.scopes.iter().chain(&ticket.shared_scopes) {
        if let Some(globs) = config.scopes.get(scope) {
            for g in globs {
                builder.add(Glob::new(g).map_err(|e| {
                    Error::Invalid(format!("invalid glob `{g}` for scope `{scope}`: {e}"))
                })?);
            }
        }
    }
    for p in &ticket.paths {
        builder.add(Glob::new(p).map_err(|e| {
            Error::Invalid(format!(
                "invalid path glob `{p}` on ticket `{}`: {e}",
                ticket.id
            ))
        })?);
    }
    builder
        .build()
        .map_err(|e| Error::Invalid(format!("building coverage globset: {e}")))
}

/// The union of every `[scopes]` glob in the config. A changed file matching none
/// of these is covered by no scope — invisible to collision detection — so the guard
/// can warn about scope-map gaps. (External-scope `paths` are intentionally excluded:
/// they cover only their own fork tree, not the general workspace.)
pub fn config_globset(config: &Config) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for (scope, globs) in &config.scopes {
        for g in globs {
            builder.add(Glob::new(g).map_err(|e| {
                Error::Invalid(format!("invalid glob `{g}` for scope `{scope}`: {e}"))
            })?);
        }
    }
    builder
        .build()
        .map_err(|e| Error::Invalid(format!("building config globset: {e}")))
}

/// Evaluate the guard. Two distinct judgements, deliberately decoupled:
///
/// - **Under-declaration** (a scope *escape*) is file-authoritative: a changed
///   file outside the ticket's declared area (`declared_coverage`) is the only
///   thing that counts, and the scopes reported are those the `direct` (file/pin)
///   mappers attribute to those uncovered files. The crate-graph reverse-dependency
///   expansion (the `impact` mappers) NEVER drives this — touching a foundational
///   crate that everything depends on is not "the branch left its lane".
/// - **Collisions** with other open tickets use the full affected set (direct +
///   transitive impact), tagged by [`ScopeCause`] so a consumer can triage.
pub fn evaluate(
    target: &Ticket,
    all: &[Ticket],
    diff: BranchDiff,
    mappers: &Mappers,
    declared_coverage: &GlobSet,
) -> Result<GuardReport> {
    // Affected = what the branch physically touches (direct) plus its transitive
    // crate-graph impact (impact). Drives collisions and the informational report.
    let mut affected: BTreeMap<String, ScopeCause> = BTreeMap::new();
    for mapper in mappers.direct.iter().chain(mappers.impact.iter()) {
        for (scope, cause) in mapper.map(&diff.changed_files)? {
            merge_cause(&mut affected, scope, cause);
        }
    }

    // A ticket's declared area is everything it claims, in either mode.
    let declared: BTreeSet<String> = target
        .scopes
        .iter()
        .chain(&target.shared_scopes)
        .cloned()
        .collect();
    let target_shared: BTreeSet<&str> = target.shared_scopes.iter().map(String::as_str).collect();

    // Under-declaration: only files outside the declared area, mapped to scopes by
    // the file/pin (direct) mappers. Impact scopes are excluded by construction.
    let uncovered: Vec<String> = diff
        .changed_files
        .iter()
        .filter(|f| !declared_coverage.is_match(f.as_str()))
        .cloned()
        .collect();
    let mut touched_uncovered: BTreeSet<String> = BTreeSet::new();
    for mapper in mappers.direct {
        for scope in mapper.map(&uncovered)?.into_keys() {
            touched_uncovered.insert(scope);
        }
    }
    let under_declared: Vec<String> = touched_uncovered
        .into_iter()
        .filter(|s| !declared.contains(s))
        .collect();

    let mut collisions = Vec::new();
    for other in all {
        if other.id == target.id || !other.is_open() {
            continue;
        }
        // The other ticket claims a scope in either mode; both count for overlap.
        let other_claims: BTreeSet<&str> = other
            .scopes
            .iter()
            .chain(&other.shared_scopes)
            .map(String::as_str)
            .collect();
        let other_shared: BTreeSet<&str> = other.shared_scopes.iter().map(String::as_str).collect();
        let shared: Vec<String> = affected
            .keys()
            .filter(|s| other_claims.contains(s.as_str()))
            .cloned()
            .collect();
        if !shared.is_empty() {
            // A scope both sides claim *shared* (additive) is safe to co-edit; the
            // collision only bites on scopes where at least one side is exclusive.
            let hazardous: Vec<&String> = shared
                .iter()
                .filter(|s| {
                    !(target_shared.contains(s.as_str()) && other_shared.contains(s.as_str()))
                })
                .collect();
            let cause = if hazardous.is_empty() {
                // Both intend only to append: reported for visibility, but non-gating.
                ScopeCause::Shared
            } else if hazardous.iter().any(|s| affected[*s] == ScopeCause::Direct) {
                ScopeCause::Direct
            } else {
                ScopeCause::Transitive
            };
            collisions.push(Collision {
                ticket: other.id.clone(),
                scopes: shared,
                cause,
            });
        }
    }

    // The gating decision is policy (does a collision gate?), so it is deferred to
    // `GuardReport::severity` at the call site rather than baked in here. `evaluate`
    // reports only the raw signals: which scopes were escaped, and which siblings
    // overlap (tagged by cause). A purely-shared collision is still reported but its
    // `Shared` cause keeps it non-gating in every policy.
    Ok(GuardReport {
        ticket: target.id.clone(),
        base: diff.base,
        branch: diff.branch,
        changed_files: diff.changed_files,
        affected_scopes: affected.keys().cloned().collect(),
        affected_causes: affected,
        declared_scopes: declared.into_iter().collect(),
        under_declared,
        collisions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(id: &str, status: &str, scopes: &[&str]) -> Ticket {
        ticket_modes(id, status, scopes, &[])
    }

    fn ticket_modes(id: &str, status: &str, scopes: &[&str], shared: &[&str]) -> Ticket {
        let sc: Vec<String> = scopes.iter().map(|s| (*s).to_string()).collect();
        let sh: Vec<String> = shared.iter().map(|s| (*s).to_string()).collect();
        Ticket::new(
            id,
            id,
            status,
            "p2".parse().unwrap(),
            &[],
            &[],
            &sc,
            &sh,
            &[],
            &[],
            "",
        )
        .unwrap()
    }

    fn config_with_scopes(pairs: &[(&str, &str)]) -> Config {
        let mut cfg = Config::default();
        for (scope, glob) in pairs {
            cfg.scopes
                .insert((*scope).to_string(), vec![(*glob).to_string()]);
        }
        cfg
    }

    fn diff(files: &[&str]) -> BranchDiff {
        BranchDiff {
            base: "main".to_string(),
            branch: "feat".to_string(),
            changed_files: files.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn cover(cfg: &Config, target: &Ticket) -> GlobSet {
        coverage_globset(cfg, target).unwrap()
    }

    #[test]
    fn path_glob_mapper_maps_files() {
        let cfg = config_with_scopes(&[("core", "core/**"), ("io", "io/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let affected = mapper
            .map(&["core/src/lib.rs".to_string(), "docs/readme.md".to_string()])
            .unwrap();
        assert_eq!(affected.get("core"), Some(&ScopeCause::Direct));
        assert!(!affected.contains_key("io"));
    }

    fn files(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn coverage_counts_files_per_glob_and_distinct_files_per_scope() {
        let mut cfg = Config::default();
        cfg.scopes.insert(
            "core".to_string(),
            vec![
                "core/**".to_string(),
                "core/*.rs".to_string(),
                "cor/**".to_string(),
            ],
        );
        cfg.scopes
            .insert("io".to_string(), vec!["io/**".to_string()]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let report = mapper.coverage(&files(&["core/a.rs", "core/b.md", "docs/x.md"]));

        assert_eq!(report.files, 3);
        let core = &report.scopes["core"];
        // `core/a.rs` matches two of core's globs but counts once for the scope.
        assert_eq!(core.matched, 2);
        let counts: Vec<(&str, usize)> = core
            .globs
            .iter()
            .map(|g| (g.glob.as_str(), g.matched))
            .collect();
        assert_eq!(
            counts,
            vec![("core/**", 2), ("core/*.rs", 1), ("cor/**", 0)]
        );
        assert_eq!(report.scopes["io"].matched, 0);
        let unmatched: Vec<(&str, &str)> = report.unmatched_globs().collect();
        assert_eq!(unmatched, vec![("core", "cor/**"), ("io", "io/**")]);
        assert!(report.overlaps.is_empty());
    }

    #[test]
    fn coverage_reports_nested_scopes_as_overlaps() {
        let cfg = config_with_scopes(&[("cli", "cli/**"), ("skill", "cli/skill/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let report = mapper.coverage(&files(&["cli/main.rs", "cli/skill/SKILL.md"]));
        assert_eq!(report.scopes["cli"].matched, 2);
        assert_eq!(report.scopes["skill"].matched, 1);
        assert_eq!(report.unmatched_globs().count(), 0);
        assert_eq!(report.overlaps.len(), 1);
        assert_eq!(report.overlaps[0].scopes, ["cli", "skill"]);
        assert_eq!(report.overlaps[0].files, 1);
    }

    #[test]
    fn under_declaration_is_a_conflict() {
        let cfg = config_with_scopes(&[("core", "core/**"), ("io", "io/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let target = ticket("t", "in-progress", &["core"]);
        let all = vec![target.clone()];
        let cov = cover(&cfg, &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs", "io/b.rs"]),
            &Mappers {
                direct: &[&mapper],
                impact: &[],
            },
            &cov,
        )
        .unwrap();
        // A scope escape is Conflict under every policy — the knob only affects collisions.
        assert_eq!(report.severity(false, false), Severity::Conflict);
        assert_eq!(report.severity(true, false), Severity::Conflict);
        assert_eq!(report.under_declared, vec!["io"]);
    }

    #[test]
    fn collision_with_open_ticket() {
        let cfg = config_with_scopes(&[("core", "core/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let target = ticket("t", "in-progress", &["core"]);
        let other = ticket("u", "in-progress", &["core"]);
        let all = vec![target.clone(), other];
        let cov = cover(&cfg, &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[&mapper],
                impact: &[],
            },
            &cov,
        )
        .unwrap();
        // A direct overlap with an open sibling: WARN by default (exit 0), CONFLICT under
        // --strict / gate_collisions.
        assert_eq!(report.severity(false, false), Severity::Warn);
        assert_eq!(report.severity(true, false), Severity::Conflict);
        assert_eq!(report.collisions.len(), 1);
        assert_eq!(report.collisions[0].ticket, "u");
    }

    #[test]
    fn shared_scope_collision_is_reported_but_non_gating() {
        let cfg = config_with_scopes(&[("core", "core/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        // Both claim `core` in shared (additive) mode — safe to co-edit.
        let target = ticket_modes("t", "in-progress", &[], &["core"]);
        let other = ticket_modes("u", "in-progress", &[], &["core"]);
        let all = vec![target.clone(), other];
        let cov = cover(&cfg, &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[&mapper],
                impact: &[],
            },
            &cov,
        )
        .unwrap();
        // The collision is reported (visibility) but tagged shared and does not gate;
        // editing a shared-claimed scope is not an under-declaration.
        assert_eq!(report.collisions.len(), 1);
        assert_eq!(report.collisions[0].cause, ScopeCause::Shared);
        assert!(report.under_declared.is_empty());
        // A purely-shared overlap never gates — not even under --strict.
        assert_eq!(
            report.severity(false, false),
            Severity::Ok,
            "shared x shared co-edit is non-gating"
        );
        assert_eq!(report.severity(true, false), Severity::Ok);

        // But an exclusive rewrite of the same scope still conflicts with the appender.
        let rewriter = ticket("t", "in-progress", &["core"]);
        let all2 = vec![
            rewriter.clone(),
            ticket_modes("u", "in-progress", &[], &["core"]),
        ];
        let cov2 = cover(&cfg, &rewriter);
        let r2 = evaluate(
            &rewriter,
            &all2,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[&mapper],
                impact: &[],
            },
            &cov2,
        )
        .unwrap();
        // An exclusive rewrite vs a shared appender is a real (direct) overlap: WARN by
        // default, and gates under --strict.
        assert_eq!(r2.severity(false, false), Severity::Warn);
        assert_eq!(
            r2.severity(true, false),
            Severity::Conflict,
            "exclusive rewrite vs shared appender gates under --strict"
        );
    }

    #[test]
    fn clean_branch_is_ok() {
        let cfg = config_with_scopes(&[("core", "core/**")]);
        let mapper = PathGlobMapper::new(&cfg).unwrap();
        let target = ticket("t", "in-progress", &["core"]);
        let all = vec![target.clone()];
        let cov = cover(&cfg, &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[&mapper],
                impact: &[],
            },
            &cov,
        )
        .unwrap();
        assert_eq!(report.severity(false, false), Severity::Ok);
    }

    #[test]
    fn severity_gates_transitive_collision_only_under_strict() {
        // A transitive-only collision: `u` owns `dep`, reached from the change only via
        // reverse-deps. No under-declaration, no direct overlap.
        let target = ticket("t", "in-progress", &["core"]);
        let other = ticket("u", "in-progress", &["dep"]);
        let all = vec![target.clone(), other];
        let mapper = stub(&[
            ("core", ScopeCause::Direct),
            ("dep", ScopeCause::Transitive),
        ]);
        let cov = cover(&Config::default(), &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[],
                impact: &[&mapper],
            },
            &cov,
        )
        .unwrap();
        assert!(report.transitive_only());
        assert_eq!(report.collisions[0].cause, ScopeCause::Transitive);
        // Default: warns (exit 0). --strict gates it. --strict + --ignore-transitive passes.
        assert_eq!(report.severity(false, false), Severity::Warn);
        assert_eq!(report.severity(true, false), Severity::Conflict);
        assert_eq!(report.severity(true, true), Severity::Warn);
    }

    /// A mapper with a fixed, cause-tagged output — exercises the cause logic in
    /// `evaluate` without a real cargo graph.
    struct StubMapper(BTreeMap<String, ScopeCause>);

    impl AffectedSetMapper for StubMapper {
        fn map(&self, _changed_files: &[String]) -> Result<BTreeMap<String, ScopeCause>> {
            Ok(self.0.clone())
        }
    }

    fn stub(pairs: &[(&str, ScopeCause)]) -> StubMapper {
        StubMapper(pairs.iter().map(|(s, c)| ((*s).to_string(), *c)).collect())
    }

    #[test]
    fn collision_cause_is_transitive_when_only_transitive_shared() {
        let target = ticket("t", "in-progress", &["core"]);
        let other = ticket("u", "in-progress", &["dep"]);
        let all = vec![target.clone(), other];
        let mapper = stub(&[
            ("core", ScopeCause::Direct),
            ("dep", ScopeCause::Transitive),
        ]);
        let cov = cover(&Config::default(), &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[],
                impact: &[&mapper],
            },
            &cov,
        )
        .unwrap();
        let c = &report.collisions[0];
        assert_eq!(c.ticket, "u");
        assert_eq!(c.scopes, vec!["dep"]);
        assert_eq!(c.cause, ScopeCause::Transitive);
        assert_eq!(
            report.affected_causes.get("dep"),
            Some(&ScopeCause::Transitive)
        );
        assert_eq!(
            report.affected_causes.get("core"),
            Some(&ScopeCause::Direct)
        );
    }

    #[test]
    fn collision_cause_is_direct_when_a_direct_scope_is_shared() {
        let target = ticket("t", "in-progress", &["core"]);
        // The other ticket shares both a direct and a transitive scope: direct wins.
        let other = ticket("u", "in-progress", &["core", "dep"]);
        let all = vec![target.clone(), other];
        let mapper = stub(&[
            ("core", ScopeCause::Direct),
            ("dep", ScopeCause::Transitive),
        ]);
        let cov = cover(&Config::default(), &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["core/a.rs"]),
            &Mappers {
                direct: &[],
                impact: &[&mapper],
            },
            &cov,
        )
        .unwrap();
        assert_eq!(report.collisions[0].cause, ScopeCause::Direct);
    }

    #[test]
    fn direct_cause_wins_across_mappers() {
        let target = ticket("t", "in-progress", &["other-scope"]);
        let all = vec![target.clone()];
        let m1 = stub(&[("x", ScopeCause::Transitive)]);
        let m2 = stub(&[("x", ScopeCause::Direct)]);
        let cov = cover(&Config::default(), &target);
        let report = evaluate(
            &target,
            &all,
            diff(&["a"]),
            &Mappers {
                direct: &[],
                impact: &[&m1, &m2],
            },
            &cov,
        )
        .unwrap();
        assert_eq!(report.affected_causes.get("x"), Some(&ScopeCause::Direct));
    }

    fn ext_matcher(name: &str, repo: &str, globs: &[&str]) -> ExternalMatcher {
        let mut b = GlobSetBuilder::new();
        for g in globs {
            b.add(Glob::new(g).unwrap());
        }
        ExternalMatcher {
            name: name.to_string(),
            repo: repo.to_string(),
            paths: b.build().unwrap(),
        }
    }

    #[test]
    fn external_hits_flags_a_manifest_rev_bump() {
        let scopes = vec![ext_matcher("sqlparser-fork", "tomsanbear/sqlparser", &[])];
        let diff = "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n\
                    -sqlparser = { git = \"https://github.com/tomsanbear/sqlparser\", rev = \"aaa\" }\n\
                    +sqlparser = { git = \"https://github.com/tomsanbear/sqlparser\", rev = \"bbb\" }\n";
        let hits = external_hits(diff, &["Cargo.toml".to_string()], &scopes);
        assert_eq!(hits.get("sqlparser-fork"), Some(&ScopeCause::Direct));
    }

    #[test]
    fn external_hits_flags_an_in_tree_path() {
        let scopes = vec![ext_matcher("vendored", "", &["vendor/sqlparser/**"])];
        let hits = external_hits("", &["vendor/sqlparser/src/lib.rs".to_string()], &scopes);
        assert_eq!(hits.get("vendored"), Some(&ScopeCause::Direct));
    }

    #[test]
    fn external_hits_ignores_context_lines_and_unrelated_paths() {
        let scopes = vec![ext_matcher(
            "sqlparser-fork",
            "tomsanbear/sqlparser",
            &["vendor/**"],
        )];
        // A context line (leading space) mentioning the repo must not fire.
        let diff = " sqlparser = { git = \"https://github.com/tomsanbear/sqlparser\" }\n";
        let hits = external_hits(diff, &["src/main.rs".to_string()], &scopes);
        assert!(hits.is_empty());
    }
}
