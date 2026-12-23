//! Commands for project-defined work metadata and independent ranked queues.
use crate::{
    cli::LinkArgs,
    format::{print_json, Format},
};
use clap::{ArgGroup, Args};
use serde_json::json;
use std::{collections::BTreeSet, path::Path};
use ticketsplease_core::{
    config::Config,
    rank::{move_ticket, position, Placement},
    records,
    work::{Link, Target, Work},
    Error, Result, Store, Ticket,
};

#[derive(Args)]
pub struct WorkArgs {
    /// Ticket kind declared in [kinds].
    #[arg(long)]
    pub kind: Option<String>,
    /// Independent ranked queue declared in [backlogs].
    #[arg(long)]
    pub backlog: Option<String>,
    /// Project field NAME=VALUE, parsed according to [fields]. Repeatable.
    #[arg(long = "field")]
    pub fields: Vec<String>,
}
impl WorkArgs {
    pub fn apply(&self, config: &Config, mut work: Work, remove: &[String]) -> Result<Work> {
        if let Some(k) = &self.kind {
            work.kind = Some(k.clone());
            if let Some(def) = config.graph.kinds.get(k) {
                if def.backlog.is_some() {
                    work.backlog.clone_from(&def.backlog)
                }
            }
        }
        if let Some(b) = &self.backlog {
            work.backlog = Some(b.clone())
        }
        let mut seen = BTreeSet::new();
        for k in remove {
            config.graph.field(k)?;
            work.fields.remove(k);
            seen.insert(k.as_str());
        }
        for entry in &self.fields {
            let (k, v) = entry
                .split_once('=')
                .ok_or_else(|| Error::Invalid("--field expects NAME=VALUE".into()))?;
            if !seen.insert(k) {
                return Err(Error::Invalid(format!("duplicate field `{k}`")));
            }
            work.fields
                .insert(k.to_owned(), config.graph.field(k)?.parse(v)?);
        }
        Ok(work)
    }
    pub fn supplied(&self) -> bool {
        self.kind.is_some() || self.backlog.is_some() || !self.fields.is_empty()
    }
}

#[derive(Args)]
#[command(group=ArgGroup::new("placement").required(true).args(["before","after","top","bottom"]))]
pub struct RankArgs {
    pub id: String,
    #[arg(long)]
    before: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long)]
    top: bool,
    #[arg(long)]
    bottom: bool,
    #[arg(long = "as")]
    by: String,
    #[arg(long)]
    reason: String,
    #[arg(long)]
    dry_run: bool,
}
pub fn rank(repo: &Path, fmt: Format, args: &RankArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let mut t = store.load(&args.id)?;
    store.check_owner(&t)?;
    let board = store.load_all()?;
    let placement = if let Some(b) = &args.before {
        Placement::Before(b)
    } else if let Some(a) = &args.after {
        Placement::After(a)
    } else if args.top {
        Placement::Top
    } else {
        Placement::Bottom
    };
    for item in board.iter().filter(|i| i.work.backlog == t.work.backlog) {
        store.config.graph.validate_ticket(item)?;
    }
    let changed = move_ticket(&mut t, &board, placement, &args.by, &args.reason)?;
    store.config.graph.validate_ticket(&t)?;
    if changed && !args.dry_run {
        store.save(&t)?;
        let _ = store.emit_event("rank", &t.id, Some(&args.by), json!(t.work.moves.last()));
    }
    match fmt {
        Format::Json => print_json(
            &json!({"schema_version":1,"id":t.id,"backlog":t.work.backlog,"position":position(&t),"changed":changed,"dry_run":args.dry_run}),
        ),
        Format::Human => {
            println!(
                "{} {} in {}",
                if !changed {
                    "Unchanged"
                } else if args.dry_run {
                    "Would move"
                } else {
                    "Moved"
                },
                t.id,
                t.work.backlog.as_deref().unwrap_or_default()
            );
            Ok(())
        }
    }
}

pub fn named_link(repo: &Path, fmt: Format, args: &LinkArgs, relation: &str) -> Result<()> {
    let store = Store::open(repo)?;
    let mut ticket = store.load(&args.id)?;
    store.check_owner(&ticket)?;
    let target = args
        .target
        .as_ref()
        .ok_or_else(|| Error::Invalid("missing target".into()))?;
    let rel = store
        .config
        .graph
        .relations
        .get(relation)
        .ok_or_else(|| Error::Invalid(format!("unknown relation `{relation}`")))?;
    let mut link = Link {
        relation: relation.into(),
        target: target.clone(),
        revision: args.revision.clone(),
    };
    if let Some(rev) = &link.revision {
        if rel.target != Target::Record
            && !(args.remove
                && matches!(rev.len(), 40 | 64)
                && rev.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            link.revision = Some(store.resolve_pin(rev)?);
        }
    }
    let mut work = ticket.work.clone();
    if args.remove {
        work.links.retain(|l| l != &link);
    } else if !work.links.contains(&link) {
        work.links.push(link.clone());
        work.links.sort();
    }
    let changed = ticket.work != work;
    ticket.set_work(work)?;
    store.config.graph.validate_ticket(&ticket)?;
    if !args.remove && !args.no_validate {
        if rel.target == Target::Ticket && link.revision.is_none() {
            store
                .load(target)
                .map_err(|e| Error::Invalid(format!("missing link target: {e}")))?;
        }
        store.validate_references(&ticket)?;
    }
    if changed {
        store.save(&ticket)?;
        let _ = store.emit_event(
            "link",
            &ticket.id,
            None,
            json!({"link":link,"removed":args.remove}),
        );
    }
    match fmt {
        Format::Json => print_json(
            &json!({"schema_version":1,"id":ticket.id,"link":link,"changed":changed,"removed":args.remove}),
        ),
        Format::Human => {
            println!(
                "{}: {} {relation} {target}",
                if !changed {
                    "Unchanged"
                } else if args.remove {
                    "Removed"
                } else {
                    "Added"
                },
                ticket.id
            );
            Ok(())
        }
    }
}

#[derive(Args)]
pub struct RefsArgs {
    target: String,
    #[arg(long)]
    relation: Option<String>,
    #[arg(long)]
    revision: Option<String>,
    #[arg(long)]
    recursive: bool,
    /// Ignore pinned edges during traversal.
    #[arg(long, conflicts_with = "revision")]
    live: bool,
}
pub fn refs(repo: &Path, fmt: Format, args: &RefsArgs) -> Result<()> {
    let store = Store::open(repo)?;

    let board = store.load_all()?;
    let links = records::incoming(
        &store,
        &board,
        records::Lookup {
            target: &args.target,
            relation: args.relation.as_deref(),
            revision: args.revision.as_deref(),
            recursive: args.recursive,
            live: args.live,
        },
    )?;
    display_refs(fmt, links)
}

pub fn impact(repo: &Path, fmt: Format, since: &str) -> Result<()> {
    let store = Store::open(repo)?;
    let board = store.load_all()?;
    display_refs(fmt, records::impact(&store, &board, since)?)
}
fn display_refs(fmt: Format, links: Vec<records::Reference<'_>>) -> Result<()> {
    match fmt {
        Format::Json => print_json(&json!({"schema_version":1,"references":links})),
        Format::Human => {
            for r in links {
                println!(
                    "{} {} {} {}",
                    r.from,
                    r.link.relation,
                    r.link.target,
                    r.link.revision.as_deref().unwrap_or("live")
                );
            }
            Ok(())
        }
    }
}

pub fn annotate(v: &mut serde_json::Value, t: &Ticket) {
    if let Some(kind) = &t.work.kind {
        v["kind"] = json!(kind);
    }
    if let Some(backlog) = &t.work.backlog {
        v["backlog"] = json!(backlog);
        v["position"] = json!(position(t));
    }
    if !t.work.fields.is_empty() {
        v["fields"] = json!(t.work.fields);
    }
    if !t.work.links.is_empty() {
        v["links"] = json!(t.work.links);
    }
}
