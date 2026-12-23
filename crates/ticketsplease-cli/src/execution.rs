//! Attempt history is separate from claims, so retries and nested work survive a clone.
use crate::format::{print_json, Format};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use ticketsplease_core::{
    execution::{Assignment, Execution, Outcome, ResultData},
    Error, Result, Store,
};

#[derive(Args)]
pub struct ExecutionArgs {
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Create a durable record for one attempt. This does not claim or run the ticket.
    Start {
        ticket: String,
        #[arg(long = "as")]
        actor: String,
        #[arg(long)]
        assignment: String,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        harness: Option<String>,
    },
    /// Seal an attempt. Retry of the same result is idempotent.
    Finish {
        id: String,
        #[arg(long,value_parser=["succeeded","failed","interrupted","cancelled","blocked"])]
        outcome: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        decision: Vec<String>,
        #[arg(long)]
        evidence: Vec<String>,
        #[arg(long)]
        follow_up: Vec<String>,
        /// Pin output commits to their full ids.
        #[arg(long)]
        revision: Vec<String>,
        /// Repeatable non-negative measurement, e.g. tokens=120 or seconds=9.
        #[arg(long)]
        usage: Vec<String>,
    },
    /// List attempts; --tree includes the root and descendants across tickets.
    List {
        #[arg(long)]
        ticket: Option<String>,
        #[arg(long)]
        tree: Option<String>,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long)]
        running: bool,
    },
}

fn value(ticket: &str, run: &Execution) -> Value {
    let mut row = json!(run);
    row["ticket"] = json!(ticket);
    row
}

pub fn run(repo: &Path, fmt: Format, args: &ExecutionArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let mut rows = Vec::new();
    match &args.action {
        Action::Start {
            ticket,
            actor,
            assignment,
            parent,
            model,
            harness,
        } => {
            let run = store.start_execution(
                ticket,
                Assignment {
                    actor: actor.clone(),
                    assignment: assignment.clone(),
                    parent: parent.clone(),
                    model: model.clone(),
                    harness: harness.clone(),
                },
            )?;
            rows.push(value(ticket, &run));
        }
        Action::Finish {
            id,
            outcome,
            summary,
            decision,
            evidence,
            follow_up,
            revision,
            usage,
        } => {
            let mut metrics = BTreeMap::new();
            for pair in usage {
                let (name, n) = pair
                    .split_once('=')
                    .ok_or_else(|| Error::Invalid("--usage expects NAME=NUMBER".into()))?;
                let n = n
                    .parse::<f64>()
                    .map_err(|_| Error::Invalid(format!("invalid usage `{pair}`")))?;
                if metrics.insert(name.to_string(), n).is_some() {
                    return Err(Error::Invalid(format!("duplicate metric `{name}`")));
                }
            }
            let outcome: Outcome = serde_json::from_value(json!(outcome))
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let (ticket, run) = store.finish_execution(
                id,
                ResultData {
                    outcome,
                    summary: summary.clone(),
                    decisions: decision.clone(),
                    evidence: evidence.clone(),
                    follow_ups: follow_up.clone(),
                    revisions: revision.clone(),
                    usage: metrics,
                },
            )?;
            rows.push(value(&ticket, &run));
        }
        Action::List {
            ticket,
            actor,
            tree,
            running,
        } => {
            let history = store.history()?;
            let mut selected = BTreeSet::new();
            if let Some(root) = tree {
                if !history.contains_key(root) {
                    return Err(Error::NotFound(root.clone()));
                }
                let mut children = BTreeMap::<&String, Vec<&String>>::new();
                for (id, (_, e)) in &history {
                    if let Some(p) = &e.request.parent {
                        children.entry(p).or_default().push(id);
                    }
                }
                let mut pending = vec![root];
                while let Some(n) = pending.pop() {
                    if selected.insert(n) {
                        pending.extend(children.remove(n).unwrap_or_default())
                    }
                }
            }
            for (id, (t, e)) in &history {
                if ticket.as_ref().is_some_and(|x| x != t)
                    || actor.as_ref().is_some_and(|x| x != &e.request.actor)
                    || (*running && e.result.is_some())
                    || (tree.is_some() && !selected.contains(id))
                {
                    continue;
                }
                rows.push(value(t, e));
            }
        }
    }
    match fmt {
        Format::Json => print_json(&json!({"schema_version":1,"executions":rows})),
        Format::Human => {
            for row in rows {
                println!(
                    "{}  {}  {}  {}  {}",
                    row["id"].as_str().unwrap_or_default(),
                    row["ticket"].as_str().unwrap_or_default(),
                    row["request"]["actor"].as_str().unwrap_or_default(),
                    row["result"]["outcome"].as_str().unwrap_or("running"),
                    row["result"]["summary"]
                        .as_str()
                        .or_else(|| row["request"]["assignment"].as_str())
                        .unwrap_or_default()
                );
            }
            Ok(())
        }
    }
}
