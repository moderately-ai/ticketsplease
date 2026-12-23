//! Durable, portable attempt receipts. The containing directory identifies the
//! ticket, so renames preserve IDs and cross-ticket parentage. A retry is a new
//! record, never a replacement for the original outcome.
use crate::{
    ids,
    store::{create_exclusive, validate_slug, write_atomic},
    Error, Result, Store,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub actor: String,
    pub assignment: String,
    pub parent: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
    Blocked,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResultData {
    pub outcome: Outcome,
    pub summary: String,
    pub decisions: Vec<String>,
    pub evidence: Vec<String>,
    pub follow_ups: Vec<String>,
    pub revisions: Vec<String>,
    pub usage: BTreeMap<String, f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub id: String,
    pub started_at: u64,
    pub lease_id: Option<String>,
    pub request: Assignment,
    pub finished_at: Option<u64>,
    pub result: Option<ResultData>,
}

impl Execution {
    fn encoded(&self) -> Result<String> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map(|s| s + "\n")
            .map_err(|e| Error::Internal(e.to_string()))
    }
    fn validate(&self) -> Result<()> {
        validate_slug(&self.id)?;
        if self.request.actor.trim().is_empty()
            || self.request.assignment.trim().is_empty()
            || self.finished_at.is_some() != self.result.is_some()
        {
            return Err(Error::Invalid(format!(
                "invalid execution {}: incomplete assignment or outcome",
                self.id
            )));
        }
        if let Some(result) = &self.result {
            if result.summary.trim().is_empty()
                || result
                    .usage
                    .iter()
                    .any(|(k, n)| k.trim().is_empty() || !n.is_finite() || *n < 0.)
                || result.revisions.iter().any(|rev| {
                    !matches!(rev.len(), 40 | 64) || !rev.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                return Err(Error::Invalid(format!(
                    "invalid execution {}: check summary, usage and revisions",
                    self.id
                )));
            }
        }
        Ok(())
    }
}

pub type History = BTreeMap<String, (String, Execution)>;
impl Store {
    pub fn execution_dir(&self, ticket: &str) -> PathBuf {
        self.tickets_dir().join(format!("{ticket}.executions"))
    }

    pub fn history(&self) -> Result<History> {
        let mut all = History::new();
        if !self.tickets_dir().exists() {
            return Ok(all);
        }
        for item in fs::read_dir(self.tickets_dir())? {
            let dir = item?;
            let name = dir.file_name();
            let Some(ticket) = name.to_str().and_then(|s| s.strip_suffix(".executions")) else {
                continue;
            };
            validate_slug(ticket)?;
            if !dir.file_type()?.is_dir() || !self.path_for(ticket).is_file() {
                return Err(Error::Invalid(format!(
                    "orphan or invalid execution directory for `{ticket}`"
                )));
            }
            for item in fs::read_dir(dir.path())? {
                let entry = item?;
                let path = entry.path();
                if path.extension().map_or(true, |ext| ext != "json") {
                    continue;
                }
                if !entry.file_type()?.is_file() {
                    return Err(Error::Invalid(format!(
                        "not a regular execution record: {}",
                        path.display()
                    )));
                }
                let run: Execution = serde_json::from_slice(&fs::read(&path)?)
                    .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
                run.validate()?;
                if path.file_stem().and_then(|s| s.to_str()) != Some(run.id.as_str())
                    || all
                        .insert(run.id.clone(), (ticket.to_string(), run))
                        .is_some()
                {
                    return Err(Error::Invalid(format!(
                        "duplicate or mismatched execution: {}",
                        path.display()
                    )));
                }
            }
        }
        // Each receipt has at most one parent. Finish each chain once, including
        // after manual edits or a merge of independently produced branches.
        let mut checked = BTreeSet::new();
        for id in all.keys() {
            let mut path = BTreeSet::new();
            let mut next = Some(id);
            while let Some(n) = next {
                if checked.contains(n) {
                    break;
                }
                if !path.insert(n) {
                    return Err(Error::Invalid(format!("execution parent cycle at `{n}`")));
                }
                let (_, run) = all
                    .get(n)
                    .ok_or_else(|| Error::Invalid(format!("missing parent execution `{n}`")))?;
                next = run.request.parent.as_ref();
            }
            checked.extend(path);
        }
        Ok(all)
    }

    pub fn start_execution(&self, ticket: &str, request: Assignment) -> Result<Execution> {
        validate_slug(ticket)?;
        let t = self.load(ticket)?;
        self.check_owner(&t)?;
        self.config.graph.validate_ticket(&t)?;
        if let Some(parent) = &request.parent {
            let history = self.history()?;
            let (_, prior) = history
                .get(parent)
                .ok_or_else(|| Error::Invalid(format!("missing parent execution `{parent}`")))?;
            if prior.result.is_some() {
                return Err(Error::Conflict(format!(
                    "parent `{parent}` already finished"
                )));
            }
        }
        let run = Execution {
            id: ids::new_id(),
            started_at: ids::now_secs(),
            lease_id: t.lease_id,
            request,
            finished_at: None,
            result: None,
        };
        let text = run.encoded()?;
        let path = self.execution_dir(ticket);
        fs::create_dir_all(&path)?;
        if !path.symlink_metadata()?.is_dir() {
            return Err(Error::Invalid("invalid execution directory".into()));
        }
        create_exclusive(&path.join(format!("{}.json", run.id)), &text)?;
        let _ = self.emit_event(
            "execution-start",
            ticket,
            Some(&run.request.actor),
            serde_json::json!({"id":run.id,"parent":run.request.parent}),
        );
        Ok(run)
    }
    pub fn finish_execution(
        &self,
        id: &str,
        mut result: ResultData,
    ) -> Result<(String, Execution)> {
        let (ticket, mut run) = self
            .history()?
            .remove(id)
            .ok_or_else(|| Error::NotFound(id.into()))?;
        for revision in &mut result.revisions {
            *revision = self.resolve_pin(revision)?;
        }
        if let Some(old) = &run.result {
            if old == &result {
                return Ok((ticket, run));
            }
            return Err(Error::Conflict(format!(
                "execution `{id}` already has a different outcome"
            )));
        }
        let current = self.load(&ticket)?;
        if result.outcome == Outcome::Succeeded {
            self.expect_lease(&current, run.lease_id.as_deref())?;
            if run.lease_id != current.lease_id {
                return Err(Error::Conflict(
                    "execution belongs to a different lease".into(),
                ));
            }
        }
        run.result = Some(result);
        run.finished_at = Some(ids::now_secs());
        write_atomic(
            &self.execution_dir(&ticket).join(format!("{id}.json")),
            &run.encoded()?,
        )?;
        let _ = self.emit_event(
            "execution-finish",
            &ticket,
            Some(&run.request.actor),
            serde_json::json!({"id":id,"outcome":run.result.as_ref().map(|r|&r.outcome)}),
        );
        Ok((ticket, run))
    }
}
