//! One live lease per ticket per clone. A Git branch is a snapshot, not a lock.
//! Keep a fencing id in the ticket as well: an old checkout cannot complete or
//! release a newer assignment, including a second assignment to the same actor.
use crate::{
    error::{Error, Result},
    ids,
    store::{validate_slug, write_atomic},
    Store, Ticket,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn common(repo: &Path) -> Result<Option<PathBuf>> {
    let git = repo.join(".git");
    if git.is_dir() {
        return Ok(Some(git));
    }
    if !git.exists() {
        return Ok(None);
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--git-common-dir"])
        .output()?;
    if !out.status.success() {
        return Err(Error::Invalid("cannot locate shared git directory".into()));
    }
    let path = String::from_utf8(out.stdout)
        .map_err(|_| Error::Invalid("non-UTF8 git directory".into()))?;
    Ok(Some(repo.join(path.trim_end_matches(['\n', '\r']))))
}

/// Serialize the CLI's read-modify-publish commands, including bulk transitions,
/// across all worktrees. Never hold this while waiting for another command.
pub struct Writer {
    _file: fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}
#[cfg(not(unix))]
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn writer(repo: &Path) -> Result<Option<Writer>> {
    let Some(dir) = common(repo)? else {
        return Ok(None);
    };
    let path = dir.join("ticketsplease-write.lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).truncate(false);
    #[cfg(unix)]
    let file = {
        let file = options.create(true).open(path)?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(std::io::Error::from)?;
        file
    };
    #[cfg(not(unix))]
    let file = options.create_new(true).open(&path)?;
    Ok(Some(Writer {
        _file: file,
        #[cfg(not(unix))]
        path,
    }))
}

#[derive(Serialize, Deserialize)]
struct Lease {
    generation: String,
    holder: Option<String>,
    until: Option<u64>,
    state: String,
    scopes: Vec<String>,
    shared: Vec<String>,
}

impl Lease {
    fn read(dir: &Path, id: &str) -> Result<Option<Self>> {
        validate_slug(id)?;
        match fs::read(dir.join(id)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| Error::Invalid(format!("invalid shared lease for {id}: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }
    fn live(&self) -> bool {
        self.holder.is_some() && self.until.is_some_and(|s| s > ids::now_secs())
    }
    fn current(&self, ticket: &Ticket) -> bool {
        self.holder == ticket.assignee
            && self.until == ticket.lease_expires_at
            && ticket.lease_id.as_deref() == Some(self.generation.as_str())
    }
    fn write(&self, dir: &Path, id: &str) -> Result<()> {
        validate_slug(id)?;
        fs::create_dir_all(dir)?;
        write_atomic(
            &dir.join(id),
            &serde_json::to_string(self).map_err(|e| Error::Internal(e.to_string()))?,
        )
    }
}

impl Store {
    fn lease_dir(&self) -> Result<Option<PathBuf>> {
        Ok(common(&self.repo_root)?.map(|p| p.join("ticketsplease-leases")))
    }

    /// Load the live scheduling projection, without changing any branch's files.
    pub fn dispatch_board(&self, backlog: Option<&str>) -> Result<Vec<Ticket>> {
        self.check_backlog(backlog)?;
        let mut board = self.load_all()?;
        let registry = self.config.state_registry();
        for t in &mut board {
            self.config.graph.validate_ticket(t)?;
            t.dispatch_enabled = self.config.graph.dispatchable(t)
                && (backlog.is_none() || t.work.backlog.as_deref() == backlog)
                && !registry
                    .primary_open()
                    .is_some_and(|state| !self.config.graph.missing_fields(t, state).is_empty());
        }
        // Another checkout may hold updated metadata required by its new state.
        // Validate local frontmatter, not a hybrid of local and remote fields.
        self.overlay_leases(&mut board)?;
        Ok(board)
    }

    pub fn check_backlog(&self, backlog: Option<&str>) -> Result<()> {
        if let Some(name) = backlog {
            if !self.config.graph.backlogs.contains_key(name) {
                return Err(Error::Invalid(format!("unknown backlog `{name}`")));
            }
        }
        Ok(())
    }
    pub fn overlay_leases(&self, tickets: &mut [Ticket]) -> Result<()> {
        let Some(dir) = self.lease_dir()? else {
            return Ok(());
        };
        if !dir.is_dir() {
            return Ok(());
        }
        let registry = self.config.state_registry();
        for t in tickets {
            let Some(lease) = Lease::read(&dir, &t.id)? else {
                continue;
            };
            if lease.holder.is_none()
                && t.lease_id.is_none()
                && !registry.class(&lease.state).is_terminal()
                && !t.is_terminal()
            {
                continue;
            }
            // A remote completion is not evidence the prerequisite landed on this
            // branch. Suppress stale work without unblocking its dependents.
            if lease.holder.is_none()
                && registry.class(&lease.state).is_terminal()
                && t.status != lease.state
            {
                t.status = "awaiting-merge".into();
                t.class = crate::StateClass::UNKNOWN;
            } else {
                t.status.clone_from(&lease.state);
                t.resolve_class(&registry);
            }
            t.lease_id = lease.holder.as_ref().map(|_| lease.generation);
            if lease.holder.is_some() {
                t.scopes = lease.scopes;
                t.shared_scopes = lease.shared;
            }
            t.assignee = lease.holder;
            t.lease_expires_at = lease.until;
        }
        Ok(())
    }

    pub fn expect_lease(&self, ticket: &Ticket, expected: Option<&str>) -> Result<()> {
        self.check_owner(ticket)?;
        if let Some(id) = expected {
            if ticket.lease_id.as_deref() != Some(id) || !ticket.lease_live(ids::now_secs()) {
                return Err(Error::Conflict(format!(
                    "no matching live lease on `{}`",
                    ticket.id
                )));
            }
        }
        Ok(())
    }

    pub fn check_owner(&self, ticket: &Ticket) -> Result<()> {
        if let Some(dir) = self.lease_dir()? {
            if let Some(lease) = Lease::read(&dir, &ticket.id)? {
                let awaiting_merge = lease.holder.is_none()
                    && self
                        .config
                        .state_registry()
                        .class(&lease.state)
                        .is_terminal()
                    && ticket.status != lease.state;
                if awaiting_merge
                    || ((lease.holder.is_some() || ticket.lease_id.is_some())
                        && !lease.current(ticket))
                {
                    return Err(Error::Conflict(format!(
                        "stale checkout of `{}`: refresh the ticket before editing its assignment",
                        ticket.id
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn begin_lease(
        &self,
        ticket: &mut Ticket,
        agent: &str,
        force: bool,
    ) -> Result<bool> {
        let Some(dir) = self.lease_dir()? else {
            return Err(Error::Invalid("claim requires a Git checkout".into()));
        };
        let mut takeover = false;
        if let Some(lease) = Lease::read(&dir, &ticket.id)? {
            if lease.holder.is_none()
                && self
                    .config
                    .state_registry()
                    .class(&lease.state)
                    .is_terminal()
            {
                return Err(Error::Conflict(format!(
                    "`{}` already finished in another checkout; merge or reopen it first",
                    ticket.id
                )));
            }
            if lease.live()
                && !force
                && (!lease.current(ticket) || lease.holder.as_deref() != Some(agent))
            {
                return Err(Error::Conflict(format!(
                    "ticket `{}` is already claimed by `{}` (lease still live; use --force to steal)",
                    ticket.id, lease.holder.as_deref().unwrap_or_default()
                )));
            }
            takeover = lease.holder.is_some() && !lease.current(ticket);
            if !lease.current(ticket) {
                ticket.clear_claim(&self.config.state_registry())?;
            }
        }
        Ok(takeover)
    }

    /// A successful deletion or rename retires the old id, not the next ticket
    /// someone might deliberately create under the same name.
    pub fn forget_lease(&self, id: &str) -> Result<()> {
        validate_slug(id)?;
        if let Some(dir) = self.lease_dir()? {
            match fs::remove_file(dir.join(id)) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Publish a reservation first: an interrupted claim must never leave two
    /// workers believing they are free to start. A forced takeover can recover it.
    pub(crate) fn reserve(&self, ticket: &Ticket) -> Result<()> {
        if let (Some(dir), Some(generation)) = (self.lease_dir()?, &ticket.lease_id) {
            Lease {
                generation: generation.clone(),
                holder: ticket.assignee.clone(),
                until: ticket.lease_expires_at,
                state: ticket.status.clone(),
                scopes: ticket.scopes.clone(),
                shared: ticket.shared_scopes.clone(),
            }
            .write(&dir, &ticket.id)?;
        }
        Ok(())
    }

    /// Called only after a successful ticket write. A completed assignment fences
    /// older holders even when its branch hasn't yet been merged.
    pub fn sync_lease(&self, ticket: &Ticket) -> Result<()> {
        if ticket.lease_id.is_some() {
            return self.reserve(ticket);
        }
        if let Some(dir) = self.lease_dir()? {
            if let Some(mut lease) = Lease::read(&dir, &ticket.id)? {
                lease.holder = None;
                lease.until = None;
                lease.state.clone_from(&ticket.status);
                lease.write(&dir, &ticket.id)?;
            }
        }
        Ok(())
    }
}
