//! Atomic ticket claiming.
//!
//! Two agents must never both believe they own one ticket. The atomicity comes
//! from git: `refs/ticketsplease/claim/<id>` is a short-lived **mutex**, acquired
//! with a *create-only* ref update (`git update-ref <ref> HEAD ""`, which git
//! serializes so exactly one of N racing callers wins) and held only across the
//! read-modify-write. The lease is published in the shared Git directory and
//! mirrored in ticket frontmatter. The mutex alone is insufficient: a sibling
//! worktree can hold a different snapshot, even after the first writer commits.
//!
//! The lease handles the common failure: an agent claims a ticket, then dies while
//! working. The mutex was already released after the claim, so the next claimer
//! acquires it, sees the expired lease, and takes over. The mutex lives in `.git`,
//! so this coordinates across `git worktree`s and a single checkout offline.

use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::store::Store;
use crate::watch::{self, RefCheck, WatchCheck};
use crate::Ticket;

/// Default claim lease (one hour): long enough for a coding-agent task, short
/// enough that a crashed agent stops blocking the ticket promptly.
pub const DEFAULT_TTL_SECS: u64 = 3600;

/// How long to wait for the claim mutex before giving up. A real claim holds it
/// for a single small-file read-modify-write (milliseconds); waiting this long and
/// still seeing it held means a crashed agent left a stale lock.
const MUTEX_WAIT_ATTEMPTS: u64 = 200;
const MUTEX_WAIT_STEP: Duration = Duration::from_millis(10);

/// Result of a successful claim.
#[derive(Debug, Clone, Serialize)]
pub struct ClaimOutcome {
    pub id: String,
    pub assignee: String,
    pub lease_expires_at: u64,
    pub lease_id: String,
    /// Whether this claim took over a prior claim (an expired lease, or a live one
    /// via `--force`).
    pub stolen: bool,
    /// Whether this was the current holder renewing their own claim (no ownership
    /// change). Lets the caller skip emitting a duplicate claim event.
    pub renewed: bool,
    /// Configured shared-scope defaults added by this claim. Empty on a no-op merge.
    pub default_shared_scopes_added: Vec<String>,
    /// Whether `[defaults].watch` was written because the ticket had no `watch` key.
    pub default_watch_added: bool,
}

/// Seconds since the Unix epoch. A lease is mutation state, not query output, so
/// reading the clock here does not affect output determinism.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Claim `id` for `agent` with a `ttl_secs` lease, marking it in-progress. Fails
/// with `Conflict` (exit 6) when another agent holds a live claim, or `Invalid`
/// when the ticket's status means it is not up for grabs.
pub fn claim(
    store: &Store,
    id: &str,
    agent: &str,
    ttl_secs: u64,
    force: bool,
) -> Result<ClaimOutcome> {
    validate_default_shared_scopes(store)?;
    validate_default_watches(store)?;
    crate::store::validate_slug(id)?;
    // Report ticket errors even in an uncommitted board; recheck under the mutex.
    candidate(store, id, agent)?;
    acquire_mutex(store, id)?;
    let result = claim_locked(store, id, agent, ttl_secs, force);
    release_mutex(&store.repo_root, id);
    result
}

fn candidate(store: &Store, id: &str, agent: &str) -> Result<Ticket> {
    let ticket = store.load(id)?;
    let registry = store.config.state_registry();
    if !registry.contains(&ticket.status) || ticket.id != id || agent.trim().is_empty() {
        return Err(Error::Invalid(format!(
            "invalid claim for `{id}`: check id, status and agent"
        )));
    }
    // Claimable = a dispatchable state, or already at the claim target (a renewal). A
    // terminal/parked ticket is a state conflict, not bad input.
    let claimable =
        ticket.is_dispatchable() || registry.primary_open() == Some(ticket.status.as_str());
    if !claimable {
        return Err(Error::Conflict(format!(
            "ticket `{id}` is `{}`, not claimable (only dispatchable or in-progress tickets can be claimed)",
            ticket.status
        )));
    }

    // Don't start work whose prerequisites aren't satisfied — this mirrors `ready`/`next`,
    // which exclude such tickets from dispatch. Only `done` satisfies. A `closed`
    // (abandoned) dependency is called out distinctly: the ticket is orphaned, so the
    // operator should re-point it, waive the dep, or close it — not wait on work that will
    // never land. Never discard a missing or unparseable prerequisite.
    let mut unmet = Vec::new();
    for dep in &ticket.dependencies {
        crate::store::validate_slug(dep)?;
        let mut prerequisite = store.load(dep).map_err(|e| {
            Error::Invalid(format!("cannot claim `{id}`: prerequisite `{dep}`: {e}"))
        })?;
        if prerequisite.id != *dep {
            return Err(Error::Invalid(format!(
                "prerequisite `{dep}` has mismatched id"
            )));
        }
        store.overlay_leases(std::slice::from_mut(&mut prerequisite))?;
        store.config.graph.validate_ticket(&prerequisite)?;
        if !prerequisite.completes_dependencies() {
            unmet.push(prerequisite);
        }
    }
    let closed: Vec<String> = unmet
        .iter()
        .filter(|d| d.is_terminal())
        .map(|d| d.id.clone())
        .collect();
    if !closed.is_empty() {
        return Err(Error::Conflict(format!(
            "ticket `{id}` is orphaned: dependency {} was closed without completing \
             (re-point it, waive it with `set --remove-dependency`, or close this ticket)",
            closed.join(", ")
        )));
    }
    let pending: Vec<String> = unmet
        .iter()
        .filter(|d| !d.is_terminal())
        .map(|d| d.id.clone())
        .collect();
    if !pending.is_empty() {
        return Err(Error::Conflict(format!(
            "ticket `{id}` has unfinished dependencies: {} (finish them before claiming)",
            pending.join(", ")
        )));
    }

    if !store.config.graph.dispatchable(&ticket) {
        return Err(Error::Conflict(format!(
            "ticket `{id}` belongs to a non-dispatching backlog"
        )));
    }
    Ok(ticket)
}

fn claim_locked(
    store: &Store,
    id: &str,
    agent: &str,
    ttl_secs: u64,
    force: bool,
) -> Result<ClaimOutcome> {
    let mut ticket = candidate(store, id, agent)?;
    let takeover = store.begin_lease(&mut ticket, agent, force)?;
    let now = now_secs();
    let renewed = ticket.assignee.as_deref() == Some(agent) && ticket.lease_live(now);
    let stolen = match (ticket.assignee.as_deref(), ticket.lease_expires_at) {
        // Refreshing my own claim — always fine, extends the lease.
        (Some(holder), _) if holder == agent => false,
        // Someone else holds a live lease — they own it, unless we force-steal it.
        (Some(holder), Some(exp)) if exp > now => {
            if force {
                true
            } else {
                return Err(Error::Conflict(format!(
                    "ticket `{id}` is already claimed by `{holder}` (lease still live; \
                     use --force to steal)"
                )));
            }
        }
        // Someone else, but the lease has expired (or none was set) — take over.
        (Some(_), _) => true,
        // Unclaimed.
        (None, _) => false,
    };

    let lease = now.saturating_add(ttl_secs);
    let default_shared_scopes_added = store
        .config
        .default_shared_scope_additions(&ticket.scopes, &ticket.shared_scopes);
    for scope in &default_shared_scopes_added {
        ticket.add_shared_scope(scope)?;
    }
    let default_watch_added =
        if let Some(watches) = store.config.default_watch_backfill(ticket.has_watch_key()) {
            ticket.set_watch(&watches)?;
            true
        } else {
            false
        };
    ticket.set_claim(agent, lease, &store.config.state_registry())?;
    store.config.graph.validate_ticket(&ticket)?;
    store.reserve(&ticket)?;
    store.save(&ticket)?;
    Ok(ClaimOutcome {
        id: id.to_string(),
        assignee: agent.to_string(),
        lease_expires_at: lease,
        lease_id: ticket.lease_id.expect("set_claim allocates a generation"),
        stolen: stolen || takeover,
        renewed,
        default_shared_scopes_added,
        default_watch_added,
    })
}

fn validate_default_watches(store: &Store) -> Result<()> {
    let registry = store.config.state_registry();
    if let Some(dup) = watch::duplicate_watch(&store.config.defaults.watch) {
        return Err(Error::Invalid(format!(
            "[defaults].watch has a duplicate `on: {}` `of: {}`",
            dup.on, dup.of
        )));
    }
    let check = WatchCheck {
        registry: &registry,
        refs: RefCheck::Skip,
    };
    for w in &store.config.defaults.watch {
        watch::validate_watch("[defaults].watch", w, &check)?;
    }
    Ok(())
}

fn validate_default_shared_scopes(store: &Store) -> Result<()> {
    let defined = store.config.defined_scopes();
    if defined.is_empty() {
        return Ok(());
    }
    let invalid: Vec<&str> = store
        .config
        .defaults
        .shared_scopes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !defined.contains(*s))
        .collect();
    if invalid.is_empty() {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "[defaults].shared_scopes names undefined scope(s): {}",
            invalid.join(", ")
        )))
    }
}

/// Release `id`'s claim: drop the lease, return it to `ready`. With `agent` set
/// and `force` false, only the current holder may release it. Releasing an
/// unclaimed ticket is a no-op success.
pub fn release(store: &Store, id: &str, agent: Option<&str>, force: bool) -> Result<bool> {
    let _ = store.load(id)?; // NotFound if the id is unknown
    acquire_mutex(store, id)?;
    let result = release_locked(store, id, agent, force);
    release_mutex(&store.repo_root, id);
    result
}

fn release_locked(store: &Store, id: &str, agent: Option<&str>, force: bool) -> Result<bool> {
    let mut ticket = store.load(id)?;
    store.check_owner(&ticket)?;
    let registry = store.config.state_registry();
    if ticket.assignee.is_none() && registry.primary_open() != Some(ticket.status.as_str()) {
        return Ok(false); // nothing to release
    }
    if !force {
        match (ticket.assignee.as_deref(), agent) {
            // A named release must come from the holder.
            (Some(holder), Some(who)) if holder != who => {
                return Err(Error::Conflict(format!(
                    "ticket `{id}` is held by `{holder}`, not `{who}` (use --force to override)"
                )));
            }
            // A bare release (no --as) must not silently drop someone else's claim —
            // confirm the holder or force it.
            (Some(holder), None) => {
                return Err(Error::Conflict(format!(
                    "ticket `{id}` is held by `{holder}`; pass `--as {holder}` to confirm \
                     (or --force to override)"
                )));
            }
            _ => {}
        }
    }
    ticket.clear_claim(&registry)?;
    store.config.graph.validate_ticket(&ticket)?;
    store.save(&ticket)?;
    Ok(true)
}

/// Acquire the claim mutex, waiting out the brief window another claim holds it.
fn acquire_mutex(store: &Store, id: &str) -> Result<()> {
    let repo = &store.repo_root;
    for _ in 0..MUTEX_WAIT_ATTEMPTS {
        match try_create_ref(repo, id)? {
            RefUpdate::Created => return Ok(()),
            RefUpdate::Exists | RefUpdate::Contended => sleep(MUTEX_WAIT_STEP),
        }
    }
    Err(Error::Conflict(format!(
        "could not acquire the claim lock for `{id}`: it stayed held for too long, \
         which usually means a crashed agent left a stale lock — clear it with \
         `git update-ref -d refs/ticketsplease/claim/{id}`"
    )))
}

fn claim_ref(id: &str) -> String {
    format!("refs/ticketsplease/claim/{id}")
}

/// How a create-only ref update resolved.
enum RefUpdate {
    /// The ref was created — we hold the mutex.
    Created,
    /// The ref already existed — another claim holds the mutex.
    Exists,
    /// Transient `.lock` contention from a concurrent git update; retry.
    Contended,
}

/// One atomic create-only ref update — the compare-and-swap at the heart of the
/// mutex. Empty `<oldvalue>` tells git the ref must not already exist.
fn try_create_ref(repo: &Path, id: &str) -> Result<RefUpdate> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["update-ref", &claim_ref(id), "HEAD", ""])
        .output()
        .map_err(|e| Error::Invalid(format!("failed to run git update-ref: {e}")))?;
    if out.status.success() {
        return Ok(RefUpdate::Created);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("already exists") {
        Ok(RefUpdate::Exists)
    } else if err.contains("cannot lock ref") || err.contains("unable to") {
        Ok(RefUpdate::Contended)
    } else {
        Err(Error::Invalid(format!(
            "git update-ref failed (is this a git repo with at least one commit?): {}",
            err.trim()
        )))
    }
}

/// Drop the mutex. Best-effort: a failure here at worst leaves a stale lock that
/// the wait-then-give-up path reports, so it must not mask the caller's result.
fn release_mutex(repo: &Path, id: &str) {
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["update-ref", "-d", &claim_ref(id)])
        .output();
}
