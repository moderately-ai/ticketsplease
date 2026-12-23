//! Command handlers. Each emits human-readable text by default and a stable,
//! versioned JSON payload under `--format json`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};
use ticketsplease_cargo::{workspace_members, CargoMapper, WorkspaceMember};
use ticketsplease_core::claim as claim_core;
use ticketsplease_core::comment::{
    Comment, CommentQuery, CommentSummary, CommentThread, SourcedComment,
};
use ticketsplease_core::config::{
    Backend, CommentMode, CommentSourceMode, Config, LinkIgnore, Recipe, CONFIG_FILE,
};
use ticketsplease_core::event::Event;
use ticketsplease_core::guard;
use ticketsplease_core::migrate as migrate_core;
use ticketsplease_core::plan::{
    plan_creates, CreateRenderer, CreateSpec, MutationPlan, PendingMutation,
};
use ticketsplease_core::store::{self, CreateOutcome};
use ticketsplease_core::txn::plan_upserts;
use ticketsplease_core::views::Views;
use ticketsplease_core::{
    lint as lint_core, query, schedule, spec_hash, validate_plan, validate_ticket_links, watch,
    AckPlan, AckScope, AckSpec, Error, FiredWatch, Priority, Result, StateClass, StateRegistry,
    Store, Ticket, ValidationOptions, Watch, WatchOf, WriteFields,
};

use crate::cli::{
    AckArgs, ClaimArgs, ClaimsArgs, CloseArgs, CommentAddArgs, CommentListArgs, CreateArgs,
    DeleteArgs, EventsArgs, GraphArgs, GuardArgs, InitArgs, LanesArgs, LinkArgs, ListArgs,
    MigrateArgs, NextArgs, PathArgs, ReconcileArgs, ReleaseArgs, RenameArgs, ReopenArgs,
    RollupArgs, RunArgs, SelfUpdateArgs, SetArgs, ShowArgs, SkillInstallArgs, StatusArgs,
    TracksArgs, ViewSaveArgs, ViewShowArgs, WatchArgs, WhyArgs,
};
use crate::format::{print_json, Format, OutputOverrides};
use crate::recipe;
use crate::skill;
use crate::templates;
use crate::update;

/// Write many rows to stdout under a single lock and one buffered flush, for the
/// list-style commands. `println!` wraps a line-buffered `Stdout`, so it flushes on every
/// row — thousands of syscalls when listing a large board. A `BufWriter` over the locked
/// handle flushes once instead. `write` reports rows via `writeln!(out, …)`.
fn buffered_stdout(
    write: impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()>,
) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    write(&mut out)
        .and_then(|()| out.flush())
        .map_err(Error::Io)
}

#[derive(Copy, Clone)]
enum CommentContext {
    Detail,
    Collection,
}

#[derive(Debug)]
enum LoadedComments {
    None,
    Summary(BTreeMap<String, CommentSummary>),
    Full(BTreeMap<String, CommentThread>),
}

fn comment_policy(
    store: &Store,
    overrides: OutputOverrides,
    context: CommentContext,
    prefix: &str,
) -> (CommentMode, CommentQuery) {
    let configured = overrides
        .comments
        .map(Into::into)
        .unwrap_or(store.config.output.comments);
    let mode = match (configured, context) {
        (CommentMode::Auto, CommentContext::Detail) => CommentMode::Full,
        (CommentMode::Auto, CommentContext::Collection) => CommentMode::Summary,
        (other, _) => other,
    };
    let source = overrides
        .comment_source
        .map(Into::into)
        .unwrap_or(store.config.output.comment_source);
    let query = match source {
        CommentSourceMode::All => CommentQuery::All {
            prefix: prefix.to_string(),
        },
        CommentSourceMode::Worktree => CommentQuery::Worktree,
        CommentSourceMode::TicketBranch => CommentQuery::TicketBranch {
            prefix: prefix.to_string(),
        },
    };
    (mode, query)
}

fn load_comments(
    store: &Store,
    ids: &[String],
    mode: CommentMode,
    query: &CommentQuery,
) -> Result<LoadedComments> {
    match mode {
        CommentMode::None => Ok(LoadedComments::None),
        CommentMode::Summary => store
            .comment_summaries(ids, query)
            .map(LoadedComments::Summary),
        CommentMode::Full => store.comment_threads(ids, query).map(LoadedComments::Full),
        CommentMode::Auto => unreachable!("auto is resolved before comment loading"),
    }
}

fn comment_summary<'a>(comments: &'a LoadedComments, id: &str) -> Option<&'a CommentSummary> {
    match comments {
        LoadedComments::None => None,
        LoadedComments::Summary(map) => map.get(id),
        LoadedComments::Full(map) => map.get(id).map(|t| &t.summary),
    }
}

fn comment_thread<'a>(comments: &'a LoadedComments, id: &str) -> Option<&'a CommentThread> {
    match comments {
        LoadedComments::Full(map) => map.get(id),
        _ => None,
    }
}

fn enrich_comment_json(value: &mut Value, id: &str, comments: &LoadedComments) {
    if let Some(summary) = comment_summary(comments, id) {
        value["comment_count"] = json!(summary.count);
        value["comment_sources"] = json!(summary.sources);
    }
    if let Some(thread) = comment_thread(comments, id) {
        value["comments"] = json!(thread
            .comments
            .iter()
            .map(sourced_comment_value)
            .collect::<Vec<_>>());
    }
}

fn parse_watch_flags(add: &[String], reasons: &[String]) -> Result<Vec<Watch>> {
    if add.len() != reasons.len() {
        return Err(Error::Invalid(format!(
            "each --add-watch needs a matching --watch-reason (got {} watches, {} reasons)",
            add.len(),
            reasons.len()
        )));
    }
    add.iter()
        .zip(reasons)
        .map(|(spec, reason)| watch::watch_from_spec(spec, reason))
        .collect()
}

fn validate_watches(id: &str, watches: &[Watch], check: &watch::WatchCheck<'_>) -> Result<()> {
    if let Some(dup) = watch::duplicate_watch(watches) {
        return Err(Error::Invalid(format!(
            "ticket `{id}`: duplicate watch `on: {}` `of: {}`",
            dup.on, dup.of
        )));
    }
    for w in watches {
        watch::validate_watch(&format!("ticket `{id}`"), w, check)?;
    }
    Ok(())
}

fn watch_check<'a>(
    registry: &'a StateRegistry,
    ids: &'a BTreeSet<&'a str>,
    no_validate: bool,
) -> watch::WatchCheck<'a> {
    watch::WatchCheck {
        registry,
        refs: if no_validate {
            watch::RefCheck::Skip
        } else {
            watch::RefCheck::Known(ids)
        },
    }
}

fn fired_watch_json(fired: &FiredWatch) -> Value {
    match fired {
        FiredWatch::Event {
            on,
            of,
            ticket,
            reason,
            event,
        } => json!({
            "ticket": ticket,
            "reason": reason,
            "on": on,
            "of": of,
            "event": {
                "id": event.id,
                "ticket": event.ticket,
                "kind": event.kind,
                "by": event.by,
                "at": event.at,
                "data": event.data,
            },
        }),
        FiredWatch::SpecChanged { ticket } => json!({
            "ticket": ticket,
            "reason": watch::HASH_CHANGED_REASON,
        }),
    }
}

fn print_needs_review(fired: &[FiredWatch], ticket_id: &str, agent: Option<&str>) {
    if fired.is_empty() {
        return;
    }
    let now = now_epoch();
    println!("Needs review ({}):", fired.len());
    for f in fired {
        match f {
            FiredWatch::Event {
                on,
                ticket,
                reason,
                event,
                ..
            } => {
                let when = humanize_epoch(event.at, now);
                let who = event.by.as_deref().unwrap_or("");
                println!("  {ticket}  {on}  {when}  {who}");
                if !reason.is_empty() {
                    println!("  {reason}");
                }
            }
            FiredWatch::SpecChanged { ticket } => {
                println!("  {ticket}  (changed since last ack)");
                println!("  {}", watch::HASH_CHANGED_REASON);
            }
        }
    }
    let who = agent.unwrap_or("<you>");
    let mut shown = BTreeSet::new();
    for f in fired {
        if shown.insert(f.ticket()) {
            println!("  tkt show {}", f.ticket());
        }
    }
    println!("  tkt ack {ticket_id} --as {who}");
    println!("  tkt set {ticket_id} --body-file -");
}

fn load_fired(store: &Store, ticket: &Ticket, board: &[Ticket]) -> Result<Vec<FiredWatch>> {
    let events = store.events()?;
    let acks = store.acks(&ticket.id)?;
    Ok(watch::needs_review(watch::ReviewInput {
        ticket,
        board,
        events: &events,
        acks: &acks,
        registry: &store.config.state_registry(),
    }))
}

fn review_counts(store: &Store, tickets: &[Ticket]) -> Result<BTreeMap<String, usize>> {
    let events = store.events()?;
    let registry = store.config.state_registry();
    let mut out = BTreeMap::new();
    for t in tickets {
        let acks = store.acks(&t.id)?;
        let n = watch::needs_review(watch::ReviewInput {
            ticket: t,
            board: tickets,
            events: &events,
            acks: &acks,
            registry: &registry,
        })
        .len();
        if n > 0 {
            out.insert(t.id.clone(), n);
        }
    }
    Ok(out)
}

fn enrich_review_json(value: &mut Value, id: &str, counts: &BTreeMap<String, usize>) {
    if let Some(n) = counts.get(id) {
        value["needs_review_count"] = json!(n);
    }
}

fn review_marker(id: &str, counts: &BTreeMap<String, usize>) -> String {
    match counts.get(id) {
        Some(n) if *n > 0 => format!(" [review:{n}]"),
        _ => String::new(),
    }
}

fn comment_marker(comments: &LoadedComments, id: &str) -> String {
    comment_summary(comments, id).map_or_else(String::new, |summary| {
        if summary.count == 0 {
            String::new()
        } else {
            format!(" [comments:{}]", summary.count)
        }
    })
}

fn print_full_thread_if_any(comments: &LoadedComments, id: &str) {
    if let Some(thread) = comment_thread(comments, id) {
        if !thread.comments.is_empty() {
            println!("  comments for `{id}`:");
            print_comment_thread(&thread.comments, now_epoch(), 2);
        }
    }
}

/// `init` — scaffold the tickets directory and config.
pub fn init(repo: &Path, fmt: Format, args: &InitArgs) -> Result<()> {
    let link_ignore = args.link_ignore.map(LinkIgnore::from);
    let config_body = build_config(repo, &args.dir, link_ignore);
    let outcome = store::init_repo(repo, &args.dir, &config_body, args.force)?;
    let dir = outcome.tickets_dir.display().to_string();
    // Link the project to the canonical skill copy (a self-update refreshes it for
    // every linked project). The symlink is local, so make sure git ignores it rather
    // than commit it. `--harness` selects the directory convention (Claude Code by default).
    let skill_path = if args.no_skill {
        None
    } else {
        let target = match link_ignore {
            Some(target) => target,
            None => configured_link_ignore(repo)?,
        };
        let base = args.harness.project_base_dir();
        let link = skill::link_into(repo, base)?;
        ensure_link_ignored(repo, &format!("{base}/ticketsplease"), target)?;
        Some(link.display().to_string())
    };
    // Seed the example body templates so `create --template` has something to use and
    // the house convention is discoverable.
    let templates_path = templates::install(repo)?.display().to_string();
    // Seed the example recipes (`tkt run supersede`/`split`) so the feature is usable
    // and discoverable out of the box.
    let recipes_path = recipe::install(repo)?.display().to_string();
    let has_git = git_ref_exists(repo, "HEAD");
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "tickets_dir": dir,
            "wrote_config": outcome.wrote_config,
            "skill_installed": skill_path,
            "templates_installed": templates_path,
            "recipes_installed": recipes_path,
            "git": has_git,
        })),
        Format::Human => {
            println!("Initialized ticketsplease (tickets dir: {dir})");
            if !outcome.wrote_config {
                println!("(config already present; left unchanged)");
            }
            if let Some(path) = &skill_path {
                println!(
                    "Linked {} skill at {path} (-> canonical copy)",
                    args.harness.label()
                );
            }
            println!("Seeded body templates to {templates_path}");
            println!("Seeded example recipes to {recipes_path} (see `tkt run --list`)");
            println!("\nNext steps:");
            println!("  1. Define your [scopes] in {CONFIG_FILE} (scope name -> path globs).");
            println!("  2. Create a ticket:  tkt create --title \"...\" --scope <scope>");
            println!("  3. See the model:    tkt guide");
            if !has_git {
                println!(
                    "\nwarning: not a git repository — claim/guard/status/events/watch need \
                     `git init` and at least one commit."
                );
            }
            Ok(())
        }
    }
}

/// `skill install` — install the skill for a chosen harness (`--harness`), into this
/// project (default) or the harness's user-global dir (`--global`), as a symlink to the
/// canonical copy or, with `--copy`, a committable real copy.
pub fn skill_install(repo: &Path, fmt: Format, args: &SkillInstallArgs) -> Result<()> {
    if args.global && args.dir.is_some() {
        return Err(Error::Invalid(
            "--dir is project-scoped and cannot be combined with --global".into(),
        ));
    }
    let (target, linked) = if args.global {
        let gdir = args.harness.global_base_dir();
        if args.copy {
            (skill::copy_global(gdir)?, false)
        } else {
            (skill::link_global(gdir)?, true)
        }
    } else {
        let base = args
            .dir
            .clone()
            .unwrap_or_else(|| args.harness.project_base_dir().to_string());
        if args.copy {
            (skill::copy_into(repo, &base)?, false)
        } else {
            let target = match args.link_ignore {
                Some(target) => target.into(),
                None => configured_link_ignore(repo)?,
            };
            let link = skill::link_into(repo, &base)?;
            // The project symlink points at an absolute path, so git must ignore it.
            ensure_link_ignored(repo, &format!("{base}/ticketsplease"), target)?;
            (link, true)
        }
    };
    let path = target.display().to_string();
    let scope = if args.global {
        "user-global"
    } else {
        "project"
    };
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "installed": path,
            "linked": linked,
            "harness": args.harness.as_str(),
            "global": args.global,
        })),
        Format::Human => {
            let verb = if linked { "Linked" } else { "Copied" };
            let arrow = if linked { " (-> canonical copy)" } else { "" };
            println!(
                "{verb} {} skill ({scope}) at {path}{arrow}",
                args.harness.label()
            );
            Ok(())
        }
    }
}

/// `skill sync` — refresh the canonical skill copy from this binary (run by the
/// installer after a self-update, so every linked project sees the new version).
pub fn skill_sync(fmt: Format) -> Result<()> {
    let dir = skill::sync()?;
    let path = dir.display().to_string();
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "canonical": path,
            "version": skill::embedded_version(),
        })),
        Format::Human => {
            println!(
                "Synced canonical skill ({}) to {path}",
                skill::embedded_version()
            );
            Ok(())
        }
    }
}

/// The persisted `[skill] link_ignore` choice, or the default when the repo has no
/// config yet (`skill install` works before `init`).
fn configured_link_ignore(repo: &Path) -> Result<LinkIgnore> {
    if repo.join(CONFIG_FILE).exists() {
        Ok(Config::load(repo)?.skill.link_ignore)
    } else {
        Ok(LinkIgnore::default())
    }
}

/// Make sure git ignores the local skill symlink `entry` (a path relative to `repo`),
/// which points at an absolute per-user path and must never be committed.
///
/// When git already ignores it — through any `.gitignore`, `.git/info/exclude` or the
/// global excludes file — nothing is written, so a relink never dirties the tree.
/// Otherwise the entry goes to `target`: the repo's `.gitignore`, or the clone-local
/// `.git/info/exclude`. When git cannot answer (outside a git work tree) the entry goes
/// to `.gitignore`, the only ignore file there is. `pub(crate)` so the auto-migrate
/// advisory reuses the same relink hygiene.
pub(crate) fn ensure_link_ignored(repo: &Path, entry: &str, target: LinkIgnore) -> Result<()> {
    match (git_ignores(repo, entry), target) {
        (Some(true), _) => Ok(()),
        (Some(false), LinkIgnore::Exclude) => {
            let (exclude, prefix) = git_exclude_file(repo)?;
            append_ignore_line(&exclude, &format!("{prefix}{entry}"))
        }
        (Some(false), LinkIgnore::Gitignore) | (None, _) => {
            append_ignore_line(&repo.join(".gitignore"), entry)
        }
    }
}

/// Ask git whether `path` (relative to `repo`) matches any ignore rule. `--no-index`
/// asks about the rules alone, whatever the index holds. `None` when git cannot answer:
/// `repo` is not in a git work tree, or git is unavailable.
fn git_ignores(repo: &Path, path: &str) -> Option<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["check-ignore", "--quiet", "--no-index", "--", path])
        .output()
        .ok()?;
    match output.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// The clone's exclude file (`info/exclude` under the common git dir, so a linked
/// worktree shares its main checkout's) and `repo`'s path prefix within the work tree:
/// exclude patterns are relative to the work-tree root, not to `repo`.
fn git_exclude_file(repo: &Path) -> Result<(PathBuf, String)> {
    let path = git_lines(repo, &["rev-parse", "--git-path", "info/exclude"])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Internal("git rev-parse --git-path printed nothing".into()))?;
    let prefix = git_lines(repo, &["rev-parse", "--show-prefix"])?
        .into_iter()
        .next()
        .unwrap_or_default();
    Ok((repo.join(path), prefix))
}

/// Append `entry` as one line to the ignore file at `path` unless a line already equals
/// it, creating the file (and its directory) if needed.
fn append_ignore_line(path: &Path, entry: &str) -> Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == entry) {
        return Ok(());
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(entry);
    out.push('\n');
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(Error::Io)?;
    }
    std::fs::write(path, out).map_err(Error::Io)
}

/// `self-update` — replace the binary in place from GitHub Releases.
pub fn self_update(fmt: Format, args: &SelfUpdateArgs) -> Result<()> {
    update::run(args.version.as_deref())?;
    match fmt {
        Format::Json => print_json(&json!({ "schema_version": 1, "updated": true })),
        Format::Human => {
            println!("Updated ticketsplease via the installer");
            Ok(())
        }
    }
}

/// CLI thin wrapper around core write-time link/scope validation.
fn validate_write(
    config: &Config,
    id: &str,
    fields: &WriteFields<'_>,
    known: &BTreeMap<&str, &Ticket>,
) -> Result<()> {
    validate_ticket_links(config, id, fields, known)
}

/// `create` — write a new ticket (idempotent with an explicit `--id`).
pub fn create(repo: &Path, fmt: Format, args: &CreateArgs) -> Result<()> {
    let store = Store::open(repo)?;
    if let Some(from) = &args.from {
        if args.work.supplied() {
            return Err(Error::Invalid(
                "set kind, backlog and fields on each --from entry".into(),
            ));
        }
        return create_batch(&store, fmt, from, args.dry_run, args.no_validate);
    }
    let title = args
        .title
        .as_deref()
        .ok_or_else(|| Error::Invalid("provide --title or --from".into()))?;
    let registry = store.config.state_registry();
    if !registry.contains(&args.status) {
        return Err(Error::Invalid(format!(
            "unknown status `{}` (not a defined workflow state; see `tkt states`)",
            args.status
        )));
    }
    let priority: Priority = args.priority.parse()?;
    let depends_on = norm_list(&args.depends_on);
    let related = norm_list(&args.related);
    let scopes = norm_list(&args.scopes);
    let mut shared_scopes = norm_list(&args.shared_scopes);
    shared_scopes.extend(
        store
            .config
            .default_shared_scope_additions(&scopes, &shared_scopes),
    );
    let paths = norm_list(&args.paths);
    let tags = norm_list(&args.tags);
    let watches = if args.no_watch {
        Some(Vec::new())
    } else if !args.add_watch.is_empty() || !args.watch_reason.is_empty() {
        Some(parse_watch_flags(&args.add_watch, &args.watch_reason)?)
    } else {
        store.config.default_watch_backfill(false)
    };

    // Reject undefined scopes and dangling related/dependency ids at filing time. A
    // single new ticket cannot close a dependency cycle (nothing references its id yet),
    // so no cycle check is needed here — only the batch path checks that.
    //
    // The board is loaded only to check that related/dependency targets exist; scope
    // validation needs just the config. So a ticket that references no other ticket
    // (the common case — a fresh ticket with only scopes/tags) files in O(1), never
    // reading the board.
    let validate_id = args.id.clone().unwrap_or_else(|| store::slugify(title));
    let needs_board = !related.is_empty()
        || !depends_on.is_empty()
        || watches
            .as_ref()
            .is_some_and(|ws| ws.iter().any(|w| !w.of.is_selector()));
    let all = if needs_board && (!args.no_validate || watches.is_some()) {
        store.load_all_lenient()?.0
    } else {
        Vec::new()
    };
    let known: BTreeMap<&str, &Ticket> = all.iter().map(|t| (t.id.as_str(), t)).collect();
    if let Some(w) = &watches {
        let ids: BTreeSet<&str> = known.keys().copied().collect();
        let check = watch_check(&registry, &ids, args.no_validate);
        validate_watches(&validate_id, w, &check)?;
    }
    if !args.no_validate {
        validate_write(
            &store.config,
            &validate_id,
            &WriteFields {
                scopes: &scopes,
                shared_scopes: &shared_scopes,
                related: &related,
                dependencies: &depends_on,
            },
            &known,
        )?;
    }

    let build = |id: &str| -> Result<String> {
        let body = resolve_create_body(repo, &args.body, args.template.as_deref(), id, title)?;
        let mut t = Ticket::new(
            id,
            title,
            &args.status,
            priority,
            &depends_on,
            &related,
            &scopes,
            &shared_scopes,
            &paths,
            &tags,
            &body,
        )?;
        t.set_work(args.work.apply(&store.config, Default::default(), &[])?)?;
        store.config.graph.validate_ticket(&t)?;
        if let Some(w) = &watches {
            t.set_watch(w)?;
        }
        Ok(t.render())
    };

    if args.dry_run {
        let id = args.id.clone().unwrap_or_else(|| store::slugify(title));
        build(&id)?; // surface a build error in the preview too
        let outcome = outcome_for_preview(&store, &id);
        return emit_create_results(fmt, &store, &[(id, outcome)], true);
    }

    let (id, outcome) = if let Some(id) = &args.id {
        let contents = build(id)?;
        (id.clone(), store.create_exact(id, &contents)?)
    } else {
        // Auto-id is content-addressed-idempotent, so re-running the same create is a
        // no-op rather than spawning `<slug>-2` (matches batch create).
        store.create_unique_idempotent(&store::slugify(title), build)?
    };

    // Single and batch create share one result shape: a `results` array of
    // per-ticket {id, created, path}. A consumer reads `.results[]` either way.
    emit_create_results(fmt, &store, &[(id, outcome)], false)
}

/// Resolve a new ticket's body: an explicit `--body` wins; otherwise a `--template`
/// is loaded from `.ticketsplease/templates/` and `{{title}}`/`{{id}}`-substituted;
/// otherwise the body is empty. `{{id}}` resolves to the *final* id (so an auto-id
/// batch element gets the right substitution).
fn resolve_create_body(
    repo: &Path,
    body: &str,
    template: Option<&str>,
    id: &str,
    title: &str,
) -> Result<String> {
    if !body.is_empty() {
        Ok(body.to_string())
    } else if let Some(name) = template {
        templates::load(repo, name, id, title)
    } else {
        Ok(String::new())
    }
}

/// Preview outcome for `--dry-run`: a ticket that already exists would be unchanged,
/// otherwise it would be created.
fn outcome_for_preview(store: &Store, id: &str) -> CreateOutcome {
    if store.path_for(id).exists() {
        CreateOutcome::Unchanged
    } else {
        CreateOutcome::Created
    }
}

/// Emit the shared create result envelope for one or many tickets. With `dry_run`,
/// nothing was written and the verbs are conditional.
fn emit_create_results(
    fmt: Format,
    store: &Store,
    items: &[(String, CreateOutcome)],
    dry_run: bool,
) -> Result<()> {
    match fmt {
        Format::Json => {
            let results: Vec<Value> = items
                .iter()
                .map(|(id, outcome)| {
                    json!({
                        "id": id,
                        "created": *outcome == CreateOutcome::Created,
                        "path": store.path_for(id).display().to_string(),
                    })
                })
                .collect();
            print_json(&json!({ "schema_version": 1, "results": results, "dry_run": dry_run }))
        }
        Format::Human => {
            for (id, outcome) in items {
                match (outcome, dry_run) {
                    (CreateOutcome::Created, false) => println!("Created ticket `{id}`"),
                    (CreateOutcome::Created, true) => println!("Would create ticket `{id}`"),
                    (CreateOutcome::Unchanged, false) => {
                        println!("Ticket `{id}` already exists (unchanged)")
                    }
                    (CreateOutcome::Unchanged, true) => {
                        println!("Ticket `{id}` already exists (no change)")
                    }
                }
            }
            if items.len() > 1 {
                let created = items
                    .iter()
                    .filter(|(_, o)| *o == CreateOutcome::Created)
                    .count();
                let verb = if dry_run { "would create" } else { "created" };
                println!("({created} {verb}, {} unchanged)", items.len() - created);
            }
            Ok(())
        }
    }
}

/// One element of a `create --from` batch. Unknown keys are rejected so a typo like
/// `dependson` fails loudly instead of silently dropping the field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketSpec {
    title: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    backlog: Option<String>,
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    #[serde(default)]
    links: Vec<ticketsplease_core::work::Link>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default, alias = "dependencies")]
    depends_on: Vec<String>,
    #[serde(default)]
    related: Vec<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    shared_scopes: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    watch: Option<Vec<Watch>>,
}

/// The TOML manifest shape: `[[ticket]]` array-of-tables (also accepts `[[tickets]]`).
/// JSON `--from` is a bare array, so it does not use this wrapper.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default, alias = "tickets")]
    ticket: Vec<TicketSpec>,
}

/// Parse a `--from` manifest into ticket specs, accepting a JSON array or a TOML
/// `[[ticket]]` document. Format is chosen by file extension (`.toml`/`.json`); for
/// stdin or an extensionless path it sniffs — content starting with `[[` is TOML,
/// otherwise JSON (the established stdin default).
fn parse_manifest(from: &str, raw: &str) -> Result<Vec<TicketSpec>> {
    let is_toml =
        from.ends_with(".toml") || (!from.ends_with(".json") && raw.trim_start().starts_with("[["));
    if is_toml {
        toml::from_str::<Manifest>(raw)
            .map(|m| m.ticket)
            .map_err(|e| {
                Error::Invalid(format!(
                    "invalid --from TOML (expected [[ticket]] tables): {e}"
                ))
            })
    } else {
        serde_json::from_str(raw).map_err(|e| {
            Error::Invalid(format!(
                "invalid --from JSON (expected an array of ticket specs): {e}"
            ))
        })
    }
}

/// CLI renderer: resolves `--body` / `template` with `{{id}}` bound to the **final** id.
struct BatchCreateRenderer<'a> {
    repo: &'a Path,
}

impl CreateRenderer for BatchCreateRenderer<'_> {
    fn render(&mut self, spec: &CreateSpec, final_id: &str) -> Result<String> {
        let body = resolve_create_body(
            self.repo,
            &spec.body,
            spec.template.as_deref(),
            final_id,
            &spec.title,
        )?;
        Ticket::new(
            final_id,
            &spec.title,
            &spec.status,
            spec.priority,
            &spec.depends_on,
            &spec.related,
            &spec.scopes,
            &spec.shared_scopes,
            &spec.paths,
            &spec.tags,
            &body,
        )
        .and_then(|mut t| {
            t.set_work(spec.work.clone())?;
            if let Some(watch) = &spec.watch {
                t.set_watch(watch)?;
            }
            Ok(t.render())
        })
    }
}

/// Batch-create from a JSON array or TOML `[[ticket]]` manifest (file path, or `-` for
/// stdin). Pipeline: parse → plan_creates (final ids) → validate_plan → dry-run emit
/// **or** journaled `Store::commit`. All-or-nothing on failure; dry-run reports the
/// same final ids the write would use.
fn create_batch(
    store: &Store,
    fmt: Format,
    from: &str,
    dry_run: bool,
    no_validate: bool,
) -> Result<()> {
    let raw = read_text(from)?;
    let raw_specs = parse_manifest(from, &raw)?;

    // Parse every element up front so a bad status/priority aborts before any write.
    let registry = store.config.state_registry();
    let mut create_specs: Vec<CreateSpec> = Vec::with_capacity(raw_specs.len());
    for (i, s) in raw_specs.into_iter().enumerate() {
        let status = s.status.clone().unwrap_or_else(|| "todo".to_string());
        if !registry.contains(&status) {
            return Err(Error::Invalid(format!(
                "unknown status `{status}` (not a defined workflow state; see `tkt states`)"
            )));
        }
        let priority: Priority = parse_field(s.priority.as_deref().unwrap_or("p2"), i)?;
        if let Some(id) = &s.id {
            store::validate_slug(id)?;
        }
        let scopes = norm_list(&s.scopes);
        let mut shared_scopes = norm_list(&s.shared_scopes);
        shared_scopes.extend(
            store
                .config
                .default_shared_scope_additions(&scopes, &shared_scopes),
        );
        let backlog = s.backlog.or_else(|| {
            s.kind
                .as_ref()
                .and_then(|k| store.config.graph.kinds.get(k)?.backlog.clone())
        });
        create_specs.push(CreateSpec {
            work: ticketsplease_core::work::Work {
                kind: s.kind,
                rank_seed: None,
                backlog,
                fields: s.fields,
                links: s.links,
                moves: vec![],
            },
            id: s.id,
            title: s.title,
            status,
            priority,
            depends_on: norm_list(&s.depends_on),
            related: norm_list(&s.related),
            scopes,
            shared_scopes,
            paths: norm_list(&s.paths),
            tags: norm_list(&s.tags),
            body: s.body,
            template: s.template,
            watch: match s.watch {
                Some(w) => Some(w),
                None => store.config.default_watch_backfill(false),
            },
        });
    }

    // Pure plan: freeze final ids (same algorithm as create_unique_idempotent).
    let snapshot = store.snapshot_for_plan()?;
    let mut renderer = BatchCreateRenderer {
        repo: &store.repo_root,
    };
    let plan = plan_creates(&snapshot, &create_specs, &mut renderer)?;

    // Post-image validation. Cycles always run; refs respect --no-validate.
    let opts = if no_validate {
        ValidationOptions::cycles_only()
    } else {
        ValidationOptions::full()
    };
    validate_plan(&store.config, &snapshot, &plan, opts).map_err(enrich_auto_id_hint)?;
    if !no_validate {
        for pc in &plan.planned_creates {
            store.validate_references(&pc.ticket_overlay)?;
        }
    }

    if dry_run {
        return emit_create_results(fmt, store, &plan.create_results, true);
    }

    let report = store.commit(&plan)?;
    emit_create_results(fmt, store, &report.create_results, false)
}

/// When a missing dep target equals some planned create's *base* slug but that peer
/// allocated a different final id, append a hint (no silent rewrite).
fn enrich_auto_id_hint(err: Error) -> Error {
    match err {
        Error::Invalid(msg) if msg.contains("depends on missing ticket") => {
            // Best-effort hint: callers often hit this when a peer auto-id lost its base.
            Error::Invalid(format!(
                "{msg} (hint: if a batch peer auto-allocated a suffix like `name-2`, set an explicit \
                 `id` on graph members — depends_on tokens are never rewritten)"
            ))
        }
        other => other,
    }
}

/// Parse a status/priority field, tagging the error with the batch element index.
fn parse_field<T: std::str::FromStr<Err = Error>>(value: &str, index: usize) -> Result<T> {
    value
        .parse()
        .map_err(|e: Error| Error::Invalid(format!("element {index}: {}", e.message())))
}

/// `set` — surgically update a ticket's fields. With an `id`, edits one ticket;
/// with `--where`/`--view`, edits every matching ticket in one operation.
pub fn set(repo: &Path, fmt: Format, args: &SetArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let bulk = args.where_.is_some() || args.view.is_some();
    match (&args.id, bulk) {
        (Some(_), true) => Err(Error::Invalid(
            "pass either an id or --where/--view, not both".into(),
        )),
        (None, false) => Err(Error::Invalid(
            "provide a ticket id, or --where/--view for a bulk edit".into(),
        )),
        (Some(_), false) => set_single(&store, fmt, args),
        (None, true) => set_bulk(repo, &store, fmt, args),
    }
}

/// Apply the field mutations shared by single and bulk `set`, returning whether any
/// dependency was added (so the caller runs one cycle check). `--title` and body
/// edits are single-target only and are handled by [`set_single`], not here.
fn apply_set_field_mutations(
    ticket: &mut Ticket,
    args: &SetArgs,
    registry: &StateRegistry,
    config: &Config,
) -> Result<bool> {
    if args.work.supplied() || !args.remove_field.is_empty() {
        ticket.set_work(
            args.work
                .apply(config, ticket.work.clone(), &args.remove_field)?,
        )?;
    }
    if let Some(title) = &args.title {
        ticket.set_title(title)?;
    }
    if let Some(status) = &args.status {
        if !registry.contains(status) {
            return Err(Error::Invalid(format!(
                "unknown status `{status}` (not a defined workflow state; see `tkt states`)"
            )));
        }
        ticket.set_status(status, registry)?;
    }
    // Resolution metadata rides only on a *dropped* (terminal, non-satisfying) state.
    // Applied after the status mutation so `set --status closed --reason X --note Y` lands
    // in one call; rejected on anything that is not now a dropped state.
    if args.reason.is_some() || args.note.is_some() {
        if !ticket.class.is_dropped() {
            return Err(Error::Invalid(
                "--reason/--note are only valid when closing (a terminal state that does not \
                 satisfy dependents, e.g. `closed`)"
                    .into(),
            ));
        }
        if let Some(reason) = &args.reason {
            ticket.set_closed_reason(reason.parse()?)?;
        }
        if let Some(note) = &args.note {
            ticket.set_closed_note(note)?;
        }
    }
    if let Some(priority) = &args.priority {
        ticket.set_priority(priority.parse()?)?;
    }
    for scope in norm_list(&args.add_scope) {
        ticket.add_scope(&scope)?;
    }
    for scope in norm_list(&args.remove_scope) {
        ticket.remove_scope(&scope)?;
    }
    for scope in norm_list(&args.add_shared_scope) {
        ticket.add_shared_scope(&scope)?;
    }
    for scope in norm_list(&args.remove_shared_scope) {
        ticket.remove_shared_scope(&scope)?;
    }
    for tag in norm_list(&args.add_tag) {
        ticket.add_tag(&tag)?;
    }
    for tag in norm_list(&args.remove_tag) {
        ticket.remove_tag(&tag)?;
    }
    for path in norm_list(&args.add_path) {
        ticket.add_path(&path)?;
    }
    for path in norm_list(&args.remove_path) {
        ticket.remove_path(&path)?;
    }
    let mut deps_added = false;
    for dep in norm_list(&args.add_dependency) {
        if dep == ticket.id {
            return Err(Error::Invalid("a ticket cannot depend on itself".into()));
        }
        deps_added |= ticket.add_dependency(&dep)?;
    }
    for dep in norm_list(&args.remove_dependency) {
        ticket.remove_dependency(&dep)?;
    }
    for rel in norm_list(&args.add_related) {
        if rel == ticket.id {
            return Err(Error::Invalid("a ticket cannot relate to itself".into()));
        }
        ticket.add_related(&rel)?;
    }
    for rel in norm_list(&args.remove_related) {
        ticket.remove_related(&rel)?;
    }
    let added_watches = parse_watch_flags(&args.add_watch, &args.watch_reason)?;
    if let Some(dup) = watch::duplicate_watch(&added_watches) {
        return Err(Error::Invalid(format!(
            "duplicate --add-watch `on: {}` `of: {}`",
            dup.on, dup.of
        )));
    }
    for w in added_watches {
        ticket.add_watch(w)?;
    }
    for spec in &args.remove_watch {
        let (on, of) = watch::parse_on_of(spec)?;
        ticket.remove_watch(&on, &of)?;
    }
    Ok(deps_added)
}

/// The `data` payload for a `status` activity event. Carries the close reason when the
/// ticket landed in `closed`, so the log records *why* it ended, not just the transition.
fn status_event_data(ticket: &Ticket, from: &str, forced: bool) -> Value {
    let mut data = json!({ "status": ticket.status, "from": from });
    if let Some(reason) = ticket.closed_reason {
        data["reason"] = json!(reason.as_str());
    }
    if forced {
        data["forced"] = json!(true);
    }
    data
}

/// Enforce the workflow transition graph for a user-initiated status change. Returns
/// whether the change was force-overridden (recorded on the audit event). A blocked
/// transition without `--force` is a `Conflict` (exit 6); engine transitions
/// (claim/release) do not route through here and are never gated.
fn check_transition(config: &Config, from: &str, to: &str, force: bool) -> Result<bool> {
    if config.can_transition(from, to) {
        return Ok(false);
    }
    if force {
        return Ok(true); // forced override
    }
    let legal = config.legal_transitions(from);
    let targets = if legal.is_empty() {
        "(none — add a `[workflow.transitions]` edge or pass --force)".to_string()
    } else {
        legal.join(", ")
    };
    Err(Error::Conflict(format!(
        "transition `{from}` -> `{to}` is not an allowed workflow transition \
         (legal from `{from}`: {targets}); pass --force to override"
    )))
}

/// Single-ticket `set` (an explicit id). Body edits and title apply here.
fn set_single(store: &Store, fmt: Format, args: &SetArgs) -> Result<()> {
    let id = args.id.as_deref().expect("single set has an id");
    let registry = store.config.state_registry();
    let mut ticket = store.load(id)?;
    store.expect_lease(&ticket, args.if_lease.as_deref())?;
    let before = ticket.render();
    let status_before = ticket.status.clone();

    // Enforce the workflow transition graph on a user status change, before mutating.
    let forced = match &args.status {
        Some(to) => check_transition(&store.config, &status_before, to, args.force)?,
        None => false,
    };
    let deps_added = apply_set_field_mutations(&mut ticket, args, &registry, &store.config)?;
    store.config.graph.validate_ticket(&ticket)?;
    // Validate what this edit *adds* (undefined scopes, dangling related/dependency ids).
    // Only additions are checked — an unrelated edit must not fail on a ticket's
    // pre-existing dangling link; removals need no check.
    //
    // The board is loaded at most once and only when actually needed: scope validation
    // consults just the config, while dangling-link validation and the dependency-cycle
    // check both need the whole board. A scope-only or tag-only edit therefore stays O(1)
    // in ticket count, and adding a dependency loads the board once, not twice.
    let needs_board = !args.add_related.is_empty() || !args.add_dependency.is_empty();
    let board = if needs_board {
        Some(store.load_all_lenient()?.0)
    } else {
        None
    };
    let added_anything = !args.add_scope.is_empty()
        || !args.add_shared_scope.is_empty()
        || !args.add_related.is_empty()
        || !args.add_dependency.is_empty();
    if !args.no_validate && added_anything {
        let known: BTreeMap<&str, &Ticket> = board
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|t| (t.id.as_str(), t))
            .collect();
        validate_write(
            &store.config,
            &ticket.id,
            &WriteFields {
                scopes: &args.add_scope,
                shared_scopes: &args.add_shared_scope,
                related: &args.add_related,
                dependencies: &args.add_dependency,
            },
            &known,
        )?;
    }
    if !args.add_watch.is_empty() {
        let board = store.load_all_lenient()?.0;
        let ids: BTreeSet<&str> = board.iter().map(|t| t.id.as_str()).collect();
        let check = watch_check(&registry, &ids, args.no_validate);
        validate_watches(&ticket.id, &ticket.watch, &check)?;
    }
    // Reject a dependency edit that would close a cycle, exactly like `link`. Related
    // links carry no ordering, so they need no cycle check. `deps_added` implies a
    // dependency was requested, so `board` was loaded above — reuse it (splice in the
    // edited ticket, since its on-disk copy predates this edit).
    if deps_added {
        let mut all = board.expect("a dependency add always loads the board");
        if let Some(slot) = all.iter_mut().find(|t| t.id == ticket.id) {
            *slot = ticket.clone();
        }
        schedule::ensure_acyclic(&all)?;
    }
    if let Some(body) = body_input(args.body.as_deref(), args.body_file.as_deref())? {
        ticket.set_body(&body);
    }
    if let Some(text) = body_input(
        args.append_body.as_deref(),
        args.append_body_file.as_deref(),
    )? {
        ticket.append_body(&text);
    }
    // Reaching a terminal status (done or closed) implicitly ends a claim — the ticket
    // must not keep looking owned.
    if ticket.is_terminal() {
        ticket.clear_lease();
    }

    let changed = ticket.render() != before;
    // --dry-run computes `changed` but writes nothing and fires no event.
    if changed && !args.dry_run {
        store.save(&ticket)?;
        // A status transition is an activity event watchers care about.
        if ticket.status != status_before {
            let _ = store.emit_event(
                "status",
                &ticket.id,
                None,
                status_event_data(&ticket, &status_before, forced),
            );
        }
    }

    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "id": ticket.id,
            "changed": changed,
            "dry_run": args.dry_run,
        })),
        Format::Human => {
            let verb = match (changed, args.dry_run) {
                (true, false) => "Updated",
                (true, true) => "Would update",
                (false, _) => "No change to",
            };
            println!("{verb} `{}`", ticket.id);
            Ok(())
        }
    }
}

/// Bulk `set` (`--where`/`--view`): apply field mutations to every matching ticket.
/// Field edits only — `--title` and body edits are single-target and rejected here.
/// A single cycle check runs over the whole updated set after all edits.
fn set_bulk(repo: &Path, store: &Store, fmt: Format, args: &SetArgs) -> Result<()> {
    if args.title.is_some() {
        return Err(Error::Invalid(
            "--title is single-ticket only (it would set the same title on every match)".into(),
        ));
    }
    if args.body.is_some()
        || args.body_file.is_some()
        || args.append_body.is_some()
        || args.append_body_file.is_some()
    {
        return Err(Error::Invalid(
            "body edits are single-ticket only; not allowed with --where/--view".into(),
        ));
    }
    let predicate = resolve_filter(repo, args.where_.as_deref(), args.view.as_deref())?
        .ok_or_else(|| Error::Invalid("bulk set requires --where or --view".into()))?;

    let registry = store.config.state_registry();
    let mut all = store.load_all()?;
    // Validate the added scopes/links once (identical across every match) before any
    // mutation, so a bad scope or dangling id aborts the whole bulk up front rather than
    // partway through. Self-references stay a per-ticket concern of the mutation step.
    if !args.no_validate {
        let known: BTreeMap<&str, &Ticket> = all.iter().map(|t| (t.id.as_str(), t)).collect();
        validate_write(
            &store.config,
            "",
            &WriteFields {
                scopes: &args.add_scope,
                shared_scopes: &args.add_shared_scope,
                related: &args.add_related,
                dependencies: &args.add_dependency,
            },
            &known,
        )?;
    }
    let mut any_deps_added = false;
    let mut to_save: Vec<usize> = Vec::new();
    let mut events: Vec<(String, Value)> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    for (i, ticket) in all.iter_mut().enumerate() {
        if !predicate.matches(ticket) {
            continue;
        }
        let before = ticket.render();
        let status_before = ticket.status.clone();
        // Skip (don't abort the whole batch) a matched ticket whose status change is a
        // disallowed transition — the legal matches still advance.
        let mut forced = false;
        if let Some(to) = &args.status {
            if !store.config.can_transition(&status_before, to) {
                if args.force {
                    forced = true;
                } else {
                    results.push(
                        json!({ "id": ticket.id, "changed": false, "skipped": "illegal-transition" }),
                    );
                    continue;
                }
            }
        }
        store.check_owner(ticket)?;
        any_deps_added |= apply_set_field_mutations(ticket, args, &registry, &store.config)?;
        store.config.graph.validate_ticket(ticket)?;
        if ticket.is_terminal() {
            ticket.clear_lease();
        }
        let changed = ticket.render() != before;
        results.push(json!({ "id": ticket.id, "changed": changed }));
        if changed {
            to_save.push(i);
            if ticket.status != status_before {
                events.push((
                    ticket.id.clone(),
                    status_event_data(ticket, &status_before, forced),
                ));
            }
        }
    }
    // One cycle check over the whole edited set, mirroring single `set`/`link`.
    if any_deps_added {
        schedule::ensure_acyclic(&all)?;
    }
    if !args.add_watch.is_empty() {
        let ids: BTreeSet<&str> = all.iter().map(|t| t.id.as_str()).collect();
        let check = watch_check(&registry, &ids, args.no_validate);
        for &i in &to_save {
            validate_watches(&all[i].id, &all[i].watch, &check)?;
        }
    }
    // Single journaled commit for every changed match (no sequential save loop).
    if !args.dry_run && !to_save.is_empty() {
        let upserts: Vec<(String, String)> = to_save
            .iter()
            .map(|&i| (all[i].id.clone(), all[i].render()))
            .collect();
        let plan = plan_upserts(&upserts);
        store.commit(&plan)?;
        for i in &to_save {
            store.sync_lease(&all[*i])?;
        }
        for (id, data) in &events {
            let _ = store.emit_event("status", id, None, data.clone());
        }
    }

    let matched = results.len();
    let changed_count = to_save.len();
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "matched": matched,
            "results": results,
            "dry_run": args.dry_run,
        })),
        Format::Human => {
            let verb = if args.dry_run {
                "would update"
            } else {
                "updated"
            };
            println!("{matched} matched, {changed_count} {verb}");
            Ok(())
        }
    }
}

/// Emit a single-ticket transition result (id + changed + dry_run) in both formats,
/// with caller-supplied human verbs `(did, would)`.
fn emit_transition_result(
    fmt: Format,
    id: &str,
    changed: bool,
    dry_run: bool,
    verbs: (&str, &str),
) -> Result<()> {
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "id": id,
            "changed": changed,
            "dry_run": dry_run,
        })),
        Format::Human => {
            let (did, would) = verbs;
            let msg = match (changed, dry_run) {
                (true, false) => format!("{did} `{id}`"),
                (true, true) => format!("{would} `{id}`"),
                (false, _) => format!("No change to `{id}`"),
            };
            println!("{msg}");
            Ok(())
        }
    }
}

/// `close` — terminate a ticket without completing it (won't-do, duplicate, obsolete,
/// superseded, cancelled). Terminal like `done` but does *not* satisfy dependents; drops
/// any live claim and records the optional reason + note. Convenience sugar over
/// `set --status closed --reason … --note …`.
pub fn close(repo: &Path, fmt: Format, args: &CloseArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let registry = store.config.state_registry();
    // Close moves the ticket to the workflow's primary dropped state (a terminal state
    // that does not satisfy dependents — `closed` by default).
    let dropped = registry
        .primary_dropped()
        .ok_or_else(|| {
            Error::Invalid(
                "workflow has no closable state (a terminal state that does not satisfy \
                 dependents, e.g. `closed`)"
                    .into(),
            )
        })?
        .to_string();
    let mut ticket = store.load(&args.id)?;
    store.expect_lease(&ticket, args.if_lease.as_deref())?;
    let before = ticket.render();
    let status_before = ticket.status.clone();

    let forced = check_transition(&store.config, &status_before, &dropped, args.force)?;
    ticket.set_status(&dropped, &registry)?;
    store.config.graph.validate_ticket(&ticket)?;
    if let Some(reason) = &args.reason {
        ticket.set_closed_reason(reason.parse()?)?;
    }
    if let Some(note) = &args.note {
        ticket.set_closed_note(note)?;
    }
    ticket.clear_lease(); // a closed ticket must not keep looking owned

    let changed = ticket.render() != before;
    if changed && !args.dry_run {
        store.save(&ticket)?;
        if ticket.status != status_before {
            let _ = store.emit_event(
                "status",
                &ticket.id,
                None,
                status_event_data(&ticket, &status_before, forced),
            );
        }
    }
    emit_transition_result(
        fmt,
        &ticket.id,
        changed,
        args.dry_run,
        ("Closed", "Would close"),
    )
}

/// `reopen` — return a terminal (closed or done) ticket to an active status, clearing its
/// resolution metadata in the same write (atomic, self-cleaning). The prior reason lives
/// on in the activity log / git history, never as a stale live field.
pub fn reopen(repo: &Path, fmt: Format, args: &ReopenArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let registry = store.config.state_registry();
    let mut ticket = store.load(&args.id)?;
    store.check_owner(&ticket)?;
    let status_before = ticket.status.clone();
    if !ticket.is_terminal() {
        return Err(Error::Invalid(format!(
            "ticket `{}` is `{}`, not terminal — reopen applies to a closed or done ticket",
            args.id, ticket.status
        )));
    }
    let target = &args.status;
    if !registry.contains(target) {
        return Err(Error::Invalid(format!(
            "unknown status `{target}` (not a defined workflow state; see `tkt states`)"
        )));
    }
    if registry.class(target).is_terminal() {
        return Err(Error::Invalid(format!(
            "reopen target `{target}` is itself terminal; choose an active status (e.g. todo)"
        )));
    }
    let forced = check_transition(&store.config, &status_before, target, args.force)?;
    let before = ticket.render();
    ticket.set_status(target, &registry)?; // clears closed_reason/closed_note atomically
    store.config.graph.validate_ticket(&ticket)?;
    let changed = ticket.render() != before;
    if changed && !args.dry_run {
        store.save(&ticket)?;
        let _ = store.emit_event(
            "status",
            &ticket.id,
            None,
            status_event_data(&ticket, &status_before, forced),
        );
    }
    emit_transition_result(
        fmt,
        &ticket.id,
        changed,
        args.dry_run,
        ("Reopened", "Would reopen"),
    )
}

/// `link` — add or remove a link between tickets. `--depends-on` is a hard,
/// cycle-checked dependency; `--related` is a soft, non-blocking cross-reference
/// that never cycle-checks and does not gate `ready`. `tracks`/`next`/`lanes`/`why`
/// ignore it unless `[scheduler].related_weight` is positive. The CLI arg-group
/// guarantees exactly one target is set.
pub fn link(repo: &Path, fmt: Format, args: &LinkArgs) -> Result<()> {
    if let Some(relation) = &args.relation {
        return crate::work::named_link(repo, fmt, args, relation);
    }
    let related = args.related.is_some();
    let target = args
        .depends_on
        .as_deref()
        .or(args.related.as_deref())
        .ok_or_else(|| Error::Invalid("provide --depends-on or --related".into()))?;
    let kind = if related { "related" } else { "dependency" };
    if args.id == target {
        return Err(Error::Invalid(format!(
            "a ticket cannot {kind}-link to itself"
        )));
    }
    let store = Store::open(repo)?;
    let mut ticket = store.load(&args.id)?;
    store.check_owner(&ticket)?;

    // Removal never validates the target: a dangling reference (its ticket was
    // deleted) must be cleanable without hand-editing the file.
    let changed = match (related, args.remove) {
        (false, false) => ticket.add_dependency(target)?,
        (false, true) => ticket.remove_dependency(target)?,
        (true, false) => ticket.add_related(target)?,
        (true, true) => ticket.remove_related(target)?,
    };

    // Reject a dangling target at write time (unless bypassed), mirroring `create` and
    // `set --add-dependency`/`--add-related`. `--no-validate` allows a forward reference.
    // The board (needed for both the dangling-link check and the dependency-cycle check)
    // is loaded at most once and shared between them — a removal or `--no-validate`
    // related link touches it not at all.
    let needs_board = changed && !args.remove && (!args.no_validate || !related);
    let board = if needs_board {
        Some(store.load_all_lenient()?.0)
    } else {
        None
    };
    if changed && !args.remove && !args.no_validate {
        let known: BTreeMap<&str, &Ticket> = board
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|t| (t.id.as_str(), t))
            .collect();
        let one = [target.to_string()];
        let (rel, dep): (&[String], &[String]) = if related { (&one, &[]) } else { (&[], &one) };
        validate_write(
            &store.config,
            &ticket.id,
            &WriteFields {
                scopes: &[],
                shared_scopes: &[],
                related: rel,
                dependencies: dep,
            },
            &known,
        )?;
    }

    // Adding a dependency edge that closes a cycle is rejected here (exit 5) rather
    // than left to corrupt the graph until `ready`/`tracks`/`next` trips over it.
    // Related links carry no ordering, so they are never cycle-checked. A dependency
    // link always loads the board above, so reuse it.
    if changed && !related && !args.remove {
        let mut all = board.expect("a dependency link always loads the board");
        if let Some(slot) = all.iter_mut().find(|t| t.id == ticket.id) {
            *slot = ticket.clone();
        }
        schedule::ensure_acyclic(&all)?;
    }

    if changed {
        store.save(&ticket)?;
    }

    match fmt {
        // Keep the established `depends_on` key for the dependency path; the related
        // path reports a `related` key instead (additive — no key is repurposed).
        Format::Json => {
            let key = if related { "related" } else { "depends_on" };
            print_json(&json!({
                "schema_version": 1,
                "id": ticket.id,
                key: target,
                "removed": args.remove,
                "changed": changed,
            }))
        }
        Format::Human => {
            let verb = match (args.remove, related) {
                (false, false) => "Linked",
                (true, false) => "Unlinked",
                (false, true) => "Related",
                (true, true) => "Unrelated",
            };
            let note = if changed { "" } else { " (no change)" };
            println!("{verb} `{}` -> `{target}`{note}", ticket.id);
            Ok(())
        }
    }
}

/// `show` — print a single ticket and its comments, from the working tree or a
/// git ref (`--ref`).
pub fn show(repo: &Path, fmt: Format, output: OutputOverrides, args: &ShowArgs) -> Result<()> {
    let store = Store::open(repo)?;
    if args.r#ref.is_some() && output.comment_source.is_some() {
        return Err(Error::Invalid(
            "--ref cannot be combined with --comment-source".into(),
        ));
    }
    let (mode, default_query) = comment_policy(&store, output, CommentContext::Detail, "tkt/");
    let (mut ticket, query) = match &args.r#ref {
        Some(git_ref) => (
            store.load_at_ref(&args.id, git_ref)?,
            CommentQuery::Ref {
                git_ref: git_ref.clone(),
            },
        ),
        None => (store.load(&args.id)?, default_query),
    };
    if args.r#ref.is_none() {
        store.overlay_leases(std::slice::from_mut(&mut ticket))?;
    }
    let comments = load_comments(&store, std::slice::from_ref(&args.id), mode, &query)?;
    let board = store.load_all_lenient()?.0;
    let fired = load_fired(&store, &ticket, &board)?;
    match fmt {
        Format::Json => {
            let mut v = ticket_json(&ticket);
            crate::work::annotate(&mut v, &ticket);
            if !ticket.work.moves.is_empty() {
                v["rank_history"] = json!(ticket.work.moves);
            }
            enrich_comment_json(&mut v, &ticket.id, &comments);
            v["needs_review"] = json!(fired.iter().map(fired_watch_json).collect::<Vec<_>>());
            print_json(&v)
        }
        Format::Human => {
            println!(
                "{}  {}{}",
                ticket.id,
                ticket.title,
                comment_marker(&comments, &ticket.id)
            );
            println!("  status:   {}", ticket.status);
            println!("  priority: {}", ticket.priority);
            if let Some(k) = &ticket.work.kind {
                println!("  kind: {k}");
            }
            if let Some(b) = &ticket.work.backlog {
                println!(
                    "  backlog: {b} (key {})",
                    ticketsplease_core::rank::position(&ticket)
                );
            }
            for (k, v) in &ticket.work.fields {
                println!("  {k}: {v}");
            }
            for l in &ticket.work.links {
                println!(
                    "  {}: {} ({})",
                    l.relation,
                    l.target,
                    l.revision.as_deref().unwrap_or("live")
                );
            }
            let line = |label: &str, items: &[String]| {
                if !items.is_empty() {
                    println!("  {label}: {}", items.join(", "));
                }
            };
            line("deps:    ", &ticket.dependencies);
            line("related: ", &ticket.related);
            line("scopes:  ", &ticket.scopes);
            line("shared:  ", &ticket.shared_scopes);
            line("paths:   ", &ticket.paths);
            line("tags:    ", &ticket.tags);
            if let Some(a) = &ticket.assignee {
                println!("  assignee: {a}");
            }
            if let Some(r) = ticket.closed_reason {
                println!("  closed:   {r}");
            }
            if let Some(n) = &ticket.closed_note {
                println!("  note:     {n}");
            }
            if !ticket.watch.is_empty() {
                println!("Watching:");
                for w in &ticket.watch {
                    println!("  when {} on {}", w.on, w.of);
                    println!("    {}", w.reason);
                }
            }
            if !fired.is_empty() {
                println!();
                print_needs_review(&fired, &ticket.id, None);
            }
            let body = ticket.body().trim_end();
            if !body.trim().is_empty() {
                println!("\n{body}");
            }
            if let Some(thread) = comment_thread(&comments, &ticket.id) {
                if !thread.comments.is_empty() {
                    println!("\n## Comments ({})", thread.summary.count);
                    print_comment_thread(&thread.comments, now_epoch(), 0);
                }
            }
            Ok(())
        }
    }
}

/// `comment add` — append a comment to a ticket (one conflict-free file per comment).
pub fn comment_add(repo: &Path, fmt: Format, args: &CommentAddArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let body = body_input(args.body.as_deref(), args.body_file.as_deref())?
        .ok_or_else(|| Error::Invalid("provide --body or --body-file".into()))?;
    let comment = store.add_comment(&args.id, args.as_.clone(), args.reply_to.clone(), &body)?;
    // Best-effort live doorbell for watchers: an event ref in .git, visible
    // cross-worktree without waiting for the comment file to be committed. A
    // no-git repo (the doorbell is auxiliary) just skips it.
    let _ = store.emit_event(
        "comment",
        &args.id,
        comment.by.as_deref(),
        json!({ "comment_id": comment.id, "reply_to": comment.reply_to, "body": comment.body }),
    );
    match fmt {
        Format::Json => {
            let mut v = comment_value(&comment);
            v["sources"] = json!(["worktree"]);
            v["schema_version"] = json!(1);
            v["ticket"] = json!(args.id);
            print_json(&v)
        }
        Format::Human => {
            println!("Added comment {} to `{}`", comment.id, args.id);
            Ok(())
        }
    }
}

/// `comment list` — a ticket's comments, from the working tree or a git ref.
pub fn comment_list(
    repo: &Path,
    fmt: Format,
    output: OutputOverrides,
    args: &CommentListArgs,
) -> Result<()> {
    let store = Store::open(repo)?;
    if args.r#ref.is_some() && output.comment_source.is_some() {
        return Err(Error::Invalid(
            "--ref cannot be combined with --comment-source".into(),
        ));
    }
    let (mode, default_query) = comment_policy(&store, output, CommentContext::Detail, "tkt/");
    let query = match &args.r#ref {
        Some(git_ref) => CommentQuery::Ref {
            git_ref: git_ref.clone(),
        },
        None => {
            // Working-tree read: surface a typo'd ticket id as not-found.
            store.load(&args.id)?;
            default_query
        }
    };
    let comments = load_comments(&store, std::slice::from_ref(&args.id), mode, &query)?;
    match fmt {
        Format::Json => {
            let mut value = json!({ "schema_version": 1, "ticket": args.id });
            enrich_comment_json(&mut value, &args.id, &comments);
            print_json(&value)
        }
        Format::Human => {
            if let Some(summary) = comment_summary(&comments, &args.id) {
                println!("{} comment(s)", summary.count);
            }
            if let Some(thread) = comment_thread(&comments, &args.id) {
                print_comment_thread(&thread.comments, now_epoch(), 0);
            }
            Ok(())
        }
    }
}

fn comment_value(c: &Comment) -> Value {
    json!({
        "id": c.id,
        "by": c.by,
        "at": c.at,
        "reply_to": c.reply_to,
        "body": c.body,
    })
}

fn sourced_comment_value(c: &SourcedComment) -> Value {
    let mut value = comment_value(&c.comment);
    value["sources"] = json!(c.sources);
    value
}

/// `events` — the cross-branch activity log, filterable and resumable via `--since`.
/// With `--watch`, blocks until at least one matching event appears (exit 7 on
/// timeout) — a wake-on-event the orchestrator loops, advancing `--since`.
pub fn events(repo: &Path, fmt: Format, args: &EventsArgs) -> Result<()> {
    let store = Store::open(repo)?;
    // Events live in `.git` refs; a non-git dir would otherwise return empty success
    // forever, so a tailing consumer never learns git is missing.
    ensure_git_repo(repo)?;
    // Validate filters so a typo (`--type bogs`, a ghost ticket) fails loudly rather
    // than silently masking the whole stream as empty.
    if let Some(kind) = &args.kind {
        const KNOWN: &[&str] = &[
            "comment",
            "status",
            "claim",
            "release",
            "ack",
            "rank",
            "link",
            "execution-start",
            "execution-finish",
        ];
        if !KNOWN.contains(&kind.as_str()) {
            return Err(Error::Invalid(format!(
                "unknown event type `{kind}` (expected one of: {})",
                KNOWN.join(", ")
            )));
        }
    }
    if let Some(ticket) = &args.ticket {
        store.load(ticket)?; // NotFound (exit 4) for a ghost ticket
    }
    if args.prune {
        // `--prune` requires `--before` (enforced by clap), so the cutoff is present.
        let before = args.before.as_deref().unwrap_or_default();
        let pruned = store.prune_events_before(before)?;
        return match fmt {
            Format::Json => print_json(&json!({
                "schema_version": 1,
                "pruned": pruned,
                "before": before,
            })),
            Format::Human => {
                println!("pruned {pruned} event(s) before {before}");
                Ok(())
            }
        };
    }
    if !args.watch {
        let evs = filter_events(store.events()?, args);
        return print_events(fmt, &evs);
    }
    let start = Instant::now();
    // Tail incrementally: advance a cursor to the newest event seen each poll so a busy
    // log is not re-read in full every interval — only events past the cursor are fetched.
    let mut cursor: Option<String> = args.since.clone();
    loop {
        let batch = store.events_since(cursor.as_deref())?;
        if let Some(last) = batch.last() {
            cursor = Some(last.id.clone()); // sorted by id, so last is newest
        }
        let evs = filter_events(batch, args);
        if !evs.is_empty() {
            return print_events(fmt, &evs);
        }
        if let Some(timeout) = args.timeout {
            if start.elapsed().as_secs() >= timeout {
                // Emit an empty payload so stdout always carries JSON, then signal 7.
                print_events(fmt, &[])?;
                return Err(Error::Timeout(format!(
                    "no matching event within {timeout}s"
                )));
            }
        }
        std::thread::sleep(Duration::from_secs(args.interval));
    }
}

fn filter_events(mut evs: Vec<Event>, args: &EventsArgs) -> Vec<Event> {
    if let Some(since) = &args.since {
        evs.retain(|e| &e.id > since);
    }
    if let Some(ticket) = &args.ticket {
        evs.retain(|e| &e.ticket == ticket);
    }
    if let Some(kind) = &args.kind {
        evs.retain(|e| &e.kind == kind);
    }
    evs
}

fn print_events(fmt: Format, evs: &[Event]) -> Result<()> {
    match fmt {
        Format::Json => {
            let events_json = serde_json::to_value(evs)
                .map_err(|e| Error::Internal(format!("serializing events: {e}")))?;
            print_json(&json!({ "schema_version": 1, "events": events_json }))
        }
        Format::Human => {
            let now = now_epoch();
            buffered_stdout(|out| {
                for e in evs {
                    writeln!(
                        out,
                        "{:<10} {:<8} {}  {}",
                        humanize_epoch(e.at, now),
                        e.kind,
                        e.ticket,
                        e.by.as_deref().unwrap_or("")
                    )?;
                }
                Ok(())
            })
        }
    }
}

/// `list` — list tickets, optionally filtered by status.
pub fn list(repo: &Path, fmt: Format, output: OutputOverrides, args: &ListArgs) -> Result<()> {
    let store = Store::open(repo)?;
    // `--status` matches a workflow state name (custom states allowed); a typo simply
    // matches nothing, like the `--where status:` term.
    let status = args.status.as_deref();
    let priority = args
        .priority
        .as_deref()
        .map(str::parse::<Priority>)
        .transpose()?;
    // `--where`/`--view` are a full boolean expression; they compose (AND) with the
    // single-axis flags, so existing scripts keep working and add power on top.
    let predicate = resolve_filter(repo, args.where_.as_deref(), args.view.as_deref())?;
    store.check_backlog(args.backlog.as_deref())?;
    let (mut all, warnings) = store.load_all_lenient()?;
    store.overlay_leases(&mut all)?;
    all.sort_by(ticketsplease_core::rank::compare);
    let reviews = review_counts(&store, &all)?;
    let tickets: Vec<Ticket> = all
        .into_iter()
        .filter(|t| args.backlog.is_none() || t.work.backlog == args.backlog)
        .filter(|t| status.map_or(true, |f| t.status.eq_ignore_ascii_case(f)))
        .filter(|t| priority.map_or(true, |p| t.priority == p))
        .filter(|t| args.scope.as_ref().map_or(true, |s| t.scopes.contains(s)))
        .filter(|t| args.tag.as_ref().map_or(true, |tg| t.tags.contains(tg)))
        .filter(|t| !args.hide_done || !t.is_terminal())
        .filter(|t| predicate.as_ref().map_or(true, |p| p.matches(t)))
        .collect();
    let ids: Vec<String> = tickets.iter().map(|t| t.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &ids, comment_mode, &query)?;

    match fmt {
        Format::Json => {
            let rows: Vec<Value> = tickets
                .iter()
                .map(|ticket| {
                    let mut value = ticket_summary(ticket);
                    enrich_comment_json(&mut value, &ticket.id, &comments);
                    enrich_review_json(&mut value, &ticket.id, &reviews);
                    value
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "tickets": rows,
                "warnings": warnings,
            }))
        }
        Format::Human => {
            if tickets.is_empty() {
                println!("(no matching tickets)");
            } else {
                let w = tickets.iter().map(|t| t.id.len()).max().unwrap_or(0);
                buffered_stdout(|out| {
                    for t in &tickets {
                        writeln!(
                            out,
                            "{:<3} {:<12} {:<w$}  {}",
                            t.priority.as_str(),
                            t.status.as_str(),
                            t.id,
                            format_args!(
                                "{}{}{}",
                                t.title,
                                comment_marker(&comments, &t.id),
                                review_marker(&t.id, &reviews)
                            )
                        )?;
                    }
                    writeln!(out, "({} ticket(s))", tickets.len())
                })?;
                for t in &tickets {
                    print_full_thread_if_any(&comments, &t.id);
                }
            }
            for warn in &warnings {
                eprintln!("warning: skipped {warn}");
            }
            Ok(())
        }
    }
}

/// Resolve the optional filter predicate from `--where` and/or `--view`. A `--view`
/// names a saved expression (`tkt view save`); when both are given they are ANDed.
/// Shared by `list`, `set --where`, and `rollup`.
fn resolve_filter(
    repo: &Path,
    where_: Option<&str>,
    view: Option<&str>,
) -> Result<Option<query::Predicate>> {
    let mut preds: Vec<query::Predicate> = Vec::new();
    if let Some(name) = view {
        let views = Views::load(repo)?;
        let v = views
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("view `{name}`")))?;
        preds.push(query::parse(&v.where_expr)?);
    }
    if let Some(expr) = where_ {
        preds.push(query::parse(expr)?);
    }
    if !preds.is_empty() {
        let config = Config::load(repo)?;
        for p in &preds {
            p.validate(&config.graph)?;
        }
    }
    Ok(preds
        .into_iter()
        .reduce(|a, b| query::Predicate::And(Box::new(a), Box::new(b))))
}

/// `view save` — store (or overwrite) a named filter expression, validating it first.
pub fn view_save(repo: &Path, fmt: Format, args: &ViewSaveArgs) -> Result<()> {
    let mut views = Views::load(repo)?;
    query::parse(&args.expr)?.validate(&Config::load(repo)?.graph)?;
    let replaced = views.insert(&args.name, &args.expr)?;
    views.save(repo)?;
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "name": args.name,
            "where": args.expr,
            "replaced": replaced,
        })),
        Format::Human => {
            let verb = if replaced { "Updated" } else { "Saved" };
            println!("{verb} view `{}`", args.name);
            Ok(())
        }
    }
}

/// `view list` — show all saved views.
pub fn view_list(repo: &Path, fmt: Format) -> Result<()> {
    let views = Views::load(repo)?;
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = views
                .all()
                .iter()
                .map(|(name, v)| json!({ "name": name, "where": v.where_expr }))
                .collect();
            print_json(&json!({ "schema_version": 1, "views": rows }))
        }
        Format::Human => {
            if views.all().is_empty() {
                println!("(no saved views)");
            }
            for (name, v) in views.all() {
                println!("{name}: {}", v.where_expr);
            }
            Ok(())
        }
    }
}

/// `view show` — print a single view's expression (NotFound if absent).
pub fn view_show(repo: &Path, fmt: Format, args: &ViewShowArgs) -> Result<()> {
    let views = Views::load(repo)?;
    let v = views
        .get(&args.name)
        .ok_or_else(|| Error::NotFound(format!("view `{}`", args.name)))?;
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "name": args.name,
            "where": v.where_expr,
        })),
        Format::Human => {
            println!("{}", v.where_expr);
            Ok(())
        }
    }
}

/// `view delete` — remove a saved view (NotFound if absent).
pub fn view_delete(repo: &Path, fmt: Format, args: &ViewShowArgs) -> Result<()> {
    let mut views = Views::load(repo)?;
    if !views.remove(&args.name) {
        return Err(Error::NotFound(format!("view `{}`", args.name)));
    }
    views.save(repo)?;
    match fmt {
        Format::Json => {
            print_json(&json!({ "schema_version": 1, "name": args.name, "deleted": true }))
        }
        Format::Human => {
            println!("Deleted view `{}`", args.name);
            Ok(())
        }
    }
}

/// `rollup` — aggregate an initiative (a tag and/or filter): status & priority
/// counts, percent done, the ready frontier, and the blocked set. Readiness is
/// computed over the **full** board (so a dependency outside the selection is still
/// honoured) and then intersected with the selection. No selector = the whole board.
pub fn rollup(repo: &Path, fmt: Format, output: OutputOverrides, args: &RollupArgs) -> Result<()> {
    let store = Store::open(repo)?;
    // Keep the whole board for dependency and overlap calculations.
    let mut all = store.dispatch_board(args.backlog.as_deref())?;
    all.sort_by(ticketsplease_core::rank::compare);
    let predicate = resolve_filter(repo, args.where_.as_deref(), args.view.as_deref())?;
    let linked = if let Some(target) = &args.target {
        let query = ticketsplease_core::records::Lookup {
            target,
            relation: args.relation.as_deref(),
            revision: None,
            recursive: args.recursive,
            live: true,
        };
        let hits = ticketsplease_core::records::incoming(&store, &all, query)?;
        Some(
            hits.into_iter()
                .map(|r| r.from)
                .filter(|id| *id != target)
                .collect::<BTreeSet<_>>(),
        )
    } else {
        None
    };
    let selected: Vec<&Ticket> = all
        .iter()
        .filter(|t| {
            linked
                .as_ref()
                .map_or(true, |ids| ids.contains(t.id.as_str()))
        })
        .filter(|t| args.backlog.is_none() || t.work.backlog == args.backlog)
        .filter(|t| args.tag.as_ref().map_or(true, |tag| t.tags.contains(tag)))
        .filter(|t| predicate.as_ref().map_or(true, |p| p.matches(t)))
        .collect();

    let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_priority: BTreeMap<&str, usize> = BTreeMap::new();
    for t in &selected {
        *by_status.entry(t.status.as_str()).or_default() += 1;
        *by_priority.entry(t.priority.as_str()).or_default() += 1;
    }
    let total = selected.len();
    // `done` = a completed terminal state (satisfies dependents); `closed` = a dropped
    // (terminal, non-satisfying) one. Both are terminal, but only `done` counts toward %.
    let done = selected
        .iter()
        .filter(|t| t.completes_dependencies())
        .count();
    let closed = selected.iter().filter(|t| t.class.is_dropped()).count();
    let percent_done = (done * 100).checked_div(total).unwrap_or(0);

    // Ready frontier: dispatchable over the full board ∩ the selection.
    let ready_ids: BTreeSet<&str> = schedule::ready(&all)?
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    let ready: Vec<&&Ticket> = selected
        .iter()
        .filter(|t| ready_ids.contains(t.id.as_str()))
        .collect();
    // Recommended parallel width within the initiative's ready frontier, accounting
    // for live claims anywhere on the board. The raw `ready` list remains visible.
    let weights = store.config.scope_weights();
    let overlap = schedule::Overlap::new(0, &weights)
        .with_related(store.config.scheduler.related_weight.max(0));
    let ready_refs: Vec<&Ticket> = ready.iter().map(|t| **t).collect();
    let claim_context = auto_claim_frontier(&all, &ready_refs, overlap, args.ignore_claims);
    let width = schedule::max_compatible_among(&claim_context.recommended, overlap);

    // Blocked vs orphaned: a selected dispatchable-status ticket whose dependencies are
    // not all satisfied. A `closed` (abandoned) dependency can never complete, so its
    // dependent is *orphaned* — reported apart from a merely-not-yet-done (`blocked`)
    // dependency because the remedy differs: re-point / waive / cascade-close, versus just
    // wait. A ticket with any closed dependency is orphaned even if it also has pending ones.
    let class_by_id: BTreeMap<&str, StateClass> =
        all.iter().map(|t| (t.id.as_str(), t.class)).collect();
    let mut blocked: Vec<(&Ticket, Vec<&str>)> = Vec::new();
    let mut orphaned: Vec<(&Ticket, Vec<&str>)> = Vec::new();
    for t in &selected {
        if !t.is_dispatchable() {
            continue;
        }
        let mut pending: Vec<&str> = Vec::new();
        let mut closed_deps: Vec<&str> = Vec::new();
        for d in &t.dependencies {
            match class_by_id.get(d.as_str()).copied() {
                Some(c) if c.completes_dependencies() => {} // satisfied
                Some(c) if c.is_dropped() => closed_deps.push(d.as_str()),
                _ => pending.push(d.as_str()), // not-yet-done, or dangling (lint's concern)
            }
        }
        if !closed_deps.is_empty() {
            orphaned.push((*t, closed_deps));
        } else if !pending.is_empty() {
            blocked.push((*t, pending));
        }
    }

    let registry = store.config.state_registry();
    let incomplete: Vec<_> = selected
        .iter()
        .filter(|t| t.class.is_dispatchable() && store.config.graph.dispatchable(t))
        .filter_map(|t| {
            let missing = store
                .config
                .graph
                .missing_fields(t, registry.primary_open()?);
            (!missing.is_empty()).then_some((&t.id, missing))
        })
        .collect();
    let parked: Vec<_> = selected
        .iter()
        .copied()
        .filter(|t| t.class.category == ticketsplease_core::Category::Parked)
        .collect();
    let record_ids: Vec<String> = ready
        .iter()
        .map(|t| t.id.clone())
        .chain(parked.iter().map(|t| t.id.clone()))
        .chain(blocked.iter().map(|(t, _)| t.id.clone()))
        .chain(orphaned.iter().map(|(t, _)| t.id.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &record_ids, comment_mode, &query)?;

    let parked_json: Vec<_> = parked
        .iter()
        .map(|t| {
            let mut v = ticket_summary(t);
            enrich_comment_json(&mut v, &t.id, &comments);
            v
        })
        .collect();
    let ready_json: Vec<Value> = ready
        .iter()
        .map(|t| {
            let mut value = json!({
                "id": t.id, "title": t.title, "priority": t.priority.as_str(),
            });
            enrich_comment_json(&mut value, &t.id, &comments);
            value
        })
        .collect();
    let blocked_json: Vec<Value> = blocked
        .iter()
        .map(|(t, unmet)| {
            let mut value = json!({ "id": t.id, "title": t.title, "unmet": unmet });
            enrich_comment_json(&mut value, &t.id, &comments);
            value
        })
        .collect();
    let orphaned_json: Vec<Value> = orphaned
        .iter()
        .map(|(t, closed_deps)| {
            let mut value = json!({ "id": t.id, "title": t.title, "closed_deps": closed_deps });
            enrich_comment_json(&mut value, &t.id, &comments);
            value
        })
        .collect();

    match fmt {
        Format::Json => {
            let (claim_overlaps, stale_claims) = claim_context_json(&claim_context);
            print_json(&json!({
                "schema_version": 1,
                "selector": { "tag": args.tag, "where": args.where_, "view": args.view, "backlog":args.backlog, "target":args.target, "relation":args.relation, "recursive":args.recursive },
                "total": total,
                "done": done,
                "closed": closed,
                "percent_done": percent_done,
                "width": width,
                "by_status": by_status,
                "by_priority": by_priority,
                "ready": ready_json,
                "parked": parked_json,
                "incomplete":incomplete.iter().map(|(id,fields)|json!({"id":id,"missing_fields":fields})).collect::<Vec<_>>(),
                "blocked": blocked_json,
                "orphaned": orphaned_json,
                "claim_overlaps": claim_overlaps,
                "stale_claims": stale_claims,
            }))
        }
        Format::Human => {
            let scope = match (&args.tag, &args.where_, &args.view) {
                (Some(tag), _, _) => format!("tag={tag}"),
                (None, _, Some(view)) => format!("view={view}"),
                (None, Some(_), None) => "filter".to_string(),
                (None, None, None) => match (&args.target, &args.backlog) {
                    (Some(target), _) => format!("linked to {target}"),
                    (_, Some(backlog)) => format!("backlog={backlog}"),
                    _ => "(whole board)".to_string(),
                },
            };
            let closed_note = if closed > 0 {
                format!(", {closed} closed")
            } else {
                String::new()
            };
            println!(
                "initiative {scope}: {total} ticket(s), {done} done ({percent_done}%){closed_note}"
            );
            // Status counts in the workflow's lifecycle order, skipping absent buckets.
            let registry = store.config.state_registry();
            let ordered = registry.ordered_names();
            let mut statuses: Vec<String> = ordered
                .iter()
                .filter_map(|&s| by_status.get(s).map(|n| format!("{s} {n}")))
                .collect();
            // Surface any count in a state the registry doesn't define (a lint error) so
            // it is not silently dropped from the summary.
            for (&s, n) in &by_status {
                if !ordered.contains(&s) {
                    statuses.push(format!("{s} {n}"));
                }
            }
            println!("  status:   {}", join_or_none(&statuses));
            let prios: Vec<String> = ["p0", "p1", "p2", "p3"]
                .iter()
                .filter_map(|p| by_priority.get(*p).map(|n| format!("{p} {n}")))
                .collect();
            println!("  priority: {}", join_or_none(&prios));
            let ready_ids: Vec<String> = ready
                .iter()
                .map(|t| format!("{}{}", t.id, comment_marker(&comments, &t.id)))
                .collect();
            println!(
                "  ready ({}): {}",
                ready_ids.len(),
                join_or_none(&ready_ids)
            );
            println!("  recommended parallel width: {width}");
            print_claim_context(&claim_context);
            for (id, missing) in &incomplete {
                println!("  {id}: missing for claim: {}", missing.join(", "));
            }
            if !parked.is_empty() {
                println!("  parked ({}):", parked.len());
                for t in parked {
                    println!(
                        "    {}{} ({}) {}",
                        t.id,
                        comment_marker(&comments, &t.id),
                        t.status,
                        t.title
                    );
                }
            }
            if blocked.is_empty() {
                println!("  blocked (0): (none)");
            } else {
                println!("  blocked ({}):", blocked.len());
                for (t, unmet) in &blocked {
                    println!(
                        "    {}{}  (waiting on: {})",
                        t.id,
                        comment_marker(&comments, &t.id),
                        unmet.join(", ")
                    );
                }
            }
            // Orphaned is an exceptional condition (a blocker was abandoned), so it prints
            // only when non-empty rather than as a standing "(0)" bucket.
            if !orphaned.is_empty() {
                println!("  orphaned ({}):", orphaned.len());
                for (t, closed_deps) in &orphaned {
                    println!(
                        "    {}{}  (blocker closed: {} — re-point, waive, or close)",
                        t.id,
                        comment_marker(&comments, &t.id),
                        closed_deps.join(", ")
                    );
                }
            }
            for id in &record_ids {
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// `graph` — export the dependency DAG. Scoring metrics are board-global; the
/// optional tag/where/view selectors restrict the emitted subgraph (an induced
/// subgraph: an edge is kept only when both endpoints are selected). `--dot` emits
/// Graphviz (dependencies solid, related links dashed) for visualization.
pub fn graph(repo: &Path, fmt: Format, output: OutputOverrides, args: &GraphArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let all = store.dispatch_board(None)?;
    let predicate = resolve_filter(repo, args.where_.as_deref(), args.view.as_deref())?;
    let selected: BTreeSet<&str> = all
        .iter()
        .filter(|t| args.tag.as_ref().map_or(true, |tag| t.tags.contains(tag)))
        .filter(|t| predicate.as_ref().map_or(true, |p| p.matches(t)))
        .map(|t| t.id.as_str())
        .collect();

    let export = schedule::graph_export(&all)?;
    let nodes: Vec<&schedule::GraphNode> = export
        .nodes
        .iter()
        .filter(|n| selected.contains(n.id.as_str()))
        .collect();
    let dep_edges: Vec<&schedule::GraphEdge> = export
        .edges
        .iter()
        .filter(|e| selected.contains(e.from.as_str()) && selected.contains(e.to.as_str()))
        .collect();
    // Related edges are non-blocking, so they live outside the schedule export; induce
    // them on the selection here.
    let related_edges: Vec<(&str, &str)> = all
        .iter()
        .filter(|t| selected.contains(t.id.as_str()))
        .flat_map(|t| {
            t.related
                .iter()
                .filter(|r| selected.contains(r.as_str()))
                .map(move |r| (t.id.as_str(), r.as_str()))
        })
        .collect();
    let links: Vec<_> = all
        .iter()
        .filter(|t| selected.contains(t.id.as_str()))
        .flat_map(|t| t.work.links.iter().map(move |l| (&t.id, l)))
        .collect();
    let ids: Vec<String> = nodes.iter().map(|n| n.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    if args.dot && comment_mode == CommentMode::Full {
        return Err(Error::Invalid(
            "graph --dot cannot render --comments full; use summary, human, or JSON output".into(),
        ));
    }
    let comments = load_comments(&store, &ids, comment_mode, &query)?;

    if args.dot {
        println!("digraph tickets {{");
        println!("  rankdir=LR;");
        for n in &nodes {
            // `{:?}` quotes the id and renders the embedded newline as DOT's `\n`.
            println!(
                "  {:?} [label={:?}];",
                n.id,
                format!("{}\n{}{}", n.id, n.status, comment_marker(&comments, &n.id))
            );
        }
        for e in &dep_edges {
            println!("  {:?} -> {:?};", e.from, e.to);
        }
        for (from, to) in &related_edges {
            println!("  {from:?} -> {to:?} [style=dashed];");
        }
        for (from, link) in &links {
            let mut to = link.target.clone();
            if let Some(pin) = &link.revision {
                to.push('@');
                to.push_str(pin);
            }
            println!(
                "  {from:?} -> {to:?} [style=dotted,label={:?}];",
                link.relation
            );
        }
        println!("}}");
        return Ok(());
    }

    match fmt {
        Format::Json => {
            let nodes_json: Vec<Value> = nodes
                .iter()
                .map(|node| {
                    let mut value = serde_json::to_value(node)
                        .map_err(|e| Error::Internal(format!("serializing graph node: {e}")))?;
                    enrich_comment_json(&mut value, &node.id, &comments);
                    Ok(value)
                })
                .collect::<Result<_>>()?;
            let edges_json = serde_json::to_value(&dep_edges)
                .map_err(|e| Error::Internal(format!("serializing graph edges: {e}")))?;
            print_json(&json!({
                "schema_version": 1,
                "nodes": nodes_json,
                "edges": edges_json,
                "links": links.iter().map(|(from,l)| json!({"from":from,"relation":l.relation,"target":l.target,"revision":l.revision})).collect::<Vec<_>>(),
                "related_edges": related_edges
                    .iter()
                    .map(|(from, to)| json!({ "from": from, "to": to }))
                    .collect::<Vec<_>>(),
            }))
        }
        Format::Human => {
            println!(
                "{} node(s), {} dependency edge(s), {} related edge(s)",
                nodes.len(),
                dep_edges.len(),
                related_edges.len()
            );
            for e in &dep_edges {
                println!("  {} -> {}", e.from, e.to);
            }
            for (from, to) in &related_edges {
                println!("  {from} ~ {to} (related)");
            }
            for (from, l) in links {
                println!(
                    "  {from} {} {} ({})",
                    l.relation,
                    l.target,
                    l.revision.as_deref().unwrap_or("live")
                );
            }
            for id in &ids {
                if !comment_marker(&comments, id).is_empty() {
                    println!("  {id}{}", comment_marker(&comments, id));
                }
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// `path` — the critical prerequisite path to a ticket: the longest chain of
/// dependencies that must complete before it, root-first with each step's status.
pub fn path(repo: &Path, fmt: Format, output: OutputOverrides, args: &PathArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let all = store.load_all()?;
    let chain = schedule::longest_prerequisite_path(&all, &args.id)?;
    let by_id: BTreeMap<&str, &Ticket> = all.iter().map(|t| (t.id.as_str(), t)).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &chain, comment_mode, &query)?;
    match fmt {
        Format::Json => {
            let rows = chain
                .iter()
                .map(|id| {
                    let t = by_id.get(id.as_str());
                    let mut value = json!({
                        "id": id,
                        "status": t.map(|t| t.status.as_str()),
                        "title": t.map(|t| t.title.clone()),
                    });
                    enrich_comment_json(&mut value, id, &comments);
                    value
                })
                .collect::<Vec<_>>();
            print_json(&json!({
                "schema_version": 1,
                "id": args.id,
                "length": chain.len(),
                "path": rows,
            }))
        }
        Format::Human => {
            println!("critical path to `{}` ({} step(s)):", args.id, chain.len());
            for id in &chain {
                let st = by_id.get(id.as_str()).map_or("?", |t| t.status.as_str());
                println!("  {st:<12} {id}{}", comment_marker(&comments, id));
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// `status` — report ticket status. With `--all-branches`, read each ticket as
/// committed on its `<prefix>*` branch tip; otherwise from the working tree.
pub fn status(repo: &Path, fmt: Format, output: OutputOverrides, args: &StatusArgs) -> Result<()> {
    let store = Store::open(repo)?;
    if !args.all_branches {
        let (mut tickets, warnings) = store.load_all_lenient()?;
        store.overlay_leases(&mut tickets)?;
        let ids: Vec<String> = tickets.iter().map(|t| t.id.clone()).collect();
        let (comment_mode, query) =
            comment_policy(&store, output, CommentContext::Collection, &args.prefix);
        let comments = load_comments(&store, &ids, comment_mode, &query)?;
        return match fmt {
            Format::Json => {
                let rows: Vec<Value> = tickets
                    .iter()
                    .map(|t| {
                        let mut value = json!({
                            "id": t.id,
                            "status": t.status.as_str(),
                            "assignee": t.assignee,
                            "lease_expires_at": t.lease_expires_at,
                        });
                        enrich_comment_json(&mut value, &t.id, &comments);
                        value
                    })
                    .collect();
                print_json(&json!({
                    "schema_version": 1,
                    "source": "worktree",
                    "tickets": rows,
                    "warnings": warnings,
                }))
            }
            Format::Human => {
                if tickets.is_empty() {
                    println!("(no tickets)");
                }
                buffered_stdout(|out| {
                    for t in &tickets {
                        writeln!(
                            out,
                            "{:<12} {}{}",
                            t.status.as_str(),
                            t.id,
                            comment_marker(&comments, &t.id)
                        )?;
                    }
                    Ok(())
                })?;
                for id in &ids {
                    print_full_thread_if_any(&comments, id);
                }
                for warn in &warnings {
                    eprintln!("warning: skipped {warn}");
                }
                Ok(())
            }
        };
    }

    // One `cat-file --batch` over all `prefix*` branch tips, not a `git show` per branch.
    let mut rows = Vec::new();
    for (branch, ticket) in store.load_branch_tickets(&args.prefix)? {
        match ticket {
            Some(t) => rows.push(json!({
                "branch": branch,
                "id": t.id,
                "status": t.status.as_str(),
                "assignee": t.assignee,
                "lease_expires_at": t.lease_expires_at,
            })),
            // The ticket file may be absent on this branch tip — report, don't abort.
            None => {
                let id = branch
                    .strip_prefix(&args.prefix)
                    .unwrap_or(&branch)
                    .to_string();
                rows.push(json!({
                    "branch": branch,
                    "id": id,
                    "status": Value::Null,
                    "note": "ticket not found on branch tip",
                }));
            }
        }
    }
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_string))
        .collect();
    let (comment_mode, query) =
        comment_policy(&store, output, CommentContext::Collection, &args.prefix);
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    for row in &mut rows {
        if let Some(id) = row["id"].as_str().map(str::to_string) {
            enrich_comment_json(row, &id, &comments);
        }
    }
    match fmt {
        Format::Json => {
            print_json(&json!({ "schema_version": 1, "source": "branches", "tickets": rows }))
        }
        Format::Human => {
            if rows.is_empty() {
                println!("(no {}* branches)", args.prefix);
            }
            buffered_stdout(|out| {
                for r in &rows {
                    writeln!(
                        out,
                        "{:<24} {:<12} {}",
                        r["branch"].as_str().unwrap_or(""),
                        r["status"].as_str().unwrap_or("(missing)"),
                        format_args!(
                            "{}{}",
                            r["id"].as_str().unwrap_or(""),
                            comment_marker(&comments, r["id"].as_str().unwrap_or_default())
                        ),
                    )?;
                }
                Ok(())
            })?;
            for id in &ids {
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// `watch` — block until a ticket reaches `--until` (or `done`), polling the
/// working tree or a git ref. Times out (exit 7) when `--timeout` elapses.
pub fn watch(repo: &Path, fmt: Format, args: &WatchArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let registry = store.config.state_registry();
    if !registry.contains(&args.until) {
        return Err(Error::Invalid(format!(
            "unknown --until status `{}` (not a defined workflow state; see `tkt states`)",
            args.until
        )));
    }
    let target = args.until.trim().to_ascii_lowercase();
    // Resolve which ref to poll: explicit --ref, else the conventional
    // `<prefix><id>` branch if it exists, else the working tree.
    let resolved_ref: Option<String> = match &args.r#ref {
        Some(r) => Some(r.clone()),
        None => {
            let candidate = format!("{}{}", args.prefix, args.id);
            branch_exists(repo, &candidate).then_some(candidate)
        }
    };
    let start = Instant::now();
    loop {
        let ticket = match &resolved_ref {
            Some(r) => store.load_at_ref(&args.id, r)?,
            None => store.load(&args.id)?,
        };
        // A terminal status (done or closed) always ends the wait, so a ticket that skips
        // past the target still returns rather than hanging until timeout.
        if ticket.status == target || ticket.is_terminal() {
            emit_watch(fmt, args, resolved_ref.as_deref(), &ticket.status, true)?;
            return Ok(());
        }
        if let Some(timeout) = args.timeout {
            if start.elapsed().as_secs() >= timeout {
                emit_watch(fmt, args, resolved_ref.as_deref(), &ticket.status, false)?;
                return Err(Error::Timeout(format!(
                    "ticket `{}` did not reach `{}` within {timeout}s",
                    args.id, args.until
                )));
            }
        }
        std::thread::sleep(Duration::from_secs(args.interval));
    }
}

/// Emit the watch result (so stdout carries a payload even on the timeout path).
/// `reached` is the only outcome bit: a non-reached emit is always a timeout.
fn emit_watch(
    fmt: Format,
    args: &WatchArgs,
    git_ref: Option<&str>,
    status: &str,
    reached: bool,
) -> Result<()> {
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "id": args.id,
            "ref": git_ref,
            "status": status,
            "reached": reached,
            "timed_out": !reached,
        })),
        Format::Human => {
            let location = git_ref.unwrap_or("(working tree)");
            if reached {
                println!("{} reached `{status}` (at {location})", args.id);
            } else {
                println!("{} timed out at `{status}` (at {location})", args.id);
            }
            Ok(())
        }
    }
}

/// Fail with a clean message when `repo` is not inside a git work tree, instead of
/// letting a downstream `git diff`/`git show` dump its multi-line usage and bury the
/// real cause. Mirrors the precondition `claim`'s ref-mutex already relies on.
fn ensure_git_repo(repo: &Path) -> Result<()> {
    let inside = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if inside {
        Ok(())
    } else {
        Err(Error::Invalid(
            "this command requires a git repository (run `git init` and make at least one commit)"
                .to_string(),
        ))
    }
}

/// Whether a local branch exists.
fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Run `git <args>` in `repo` and return its non-empty stdout lines.
fn git_lines(repo: &Path, args: &[&str]) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| Error::Invalid(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "git {args:?} failed: {}",
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// `lint` — schema validation across all tickets. Exits non-zero on findings.
pub fn lint(repo: &Path, fmt: Format) -> Result<()> {
    let store = Store::open(repo)?;
    // One walk of the store yields both the schema diagnostics and the parseable
    // ticket set; link validation (dangling deps, cycles) runs on that same set, so a
    // malformed file still can't black out the link checks and we never re-read the board.
    let (mut diagnostics, parseable) = lint_core::lint_with_tickets(&store)?;
    diagnostics.extend(schedule::link_diagnostics(&parseable));
    let problems = diagnostics.len();

    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "ok": problems == 0,
            "diagnostics": diagnostics,
        }))?,
        Format::Human => {
            if diagnostics.is_empty() {
                println!("ok: no problems found");
            } else {
                for d in &diagnostics {
                    match &d.id {
                        Some(id) => println!("{} ({id}) [{}]: {}", d.file, d.code, d.message),
                        None => println!("{} [{}]: {}", d.file, d.code, d.message),
                    }
                }
            }
        }
    }

    if problems == 0 {
        Ok(())
    } else if diagnostics.iter().any(|d| d.code == "cycle") {
        // A cycle is exit 5, matching `ready`/`tracks` and the contract.
        Err(Error::Cycle(format!(
            "{problems} problem(s) found, including a dependency cycle"
        )))
    } else {
        Err(Error::Invalid(format!("{problems} problem(s) found")))
    }
}

/// `ready` — the dependency-satisfied, priority-ordered queue.
pub fn ready(
    repo: &Path,
    fmt: Format,
    output: OutputOverrides,
    args: &crate::cli::ReadyArgs,
) -> Result<()> {
    let store = Store::open(repo)?;
    let tickets = store.dispatch_board(args.backlog.as_deref())?;
    let ready = schedule::ready(&tickets)?;
    let ids: Vec<String> = ready.iter().map(|t| t.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    let reviews = review_counts(&store, &tickets)?; // full board, not just ready
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = ready
                .iter()
                .map(|t| {
                    let mut value = ticket_summary(t);
                    enrich_comment_json(&mut value, &t.id, &comments);
                    enrich_review_json(&mut value, &t.id, &reviews);
                    value
                })
                .collect();
            print_json(&json!({ "schema_version": 1, "ready": rows }))
        }
        Format::Human => {
            if ready.is_empty() {
                println!("(no ready tickets — none are todo/ready with all dependencies done)");
            }
            buffered_stdout(|out| {
                for t in &ready {
                    writeln!(
                        out,
                        "{:<3} {:<12} {}  {}",
                        t.priority.as_str(),
                        t.status.as_str(),
                        t.id,
                        format_args!(
                            "{}{}{}",
                            t.title,
                            comment_marker(&comments, &t.id),
                            review_marker(&t.id, &reviews)
                        )
                    )?;
                }
                Ok(())
            })?;
            for t in &ready {
                print_full_thread_if_any(&comments, &t.id);
            }
            Ok(())
        }
    }
}

/// `tracks` — parallel batches of ready tickets (conflict-free by default; `--max-overlap`
/// lets cheaply-overlapping tickets share a batch).
pub fn tracks(repo: &Path, fmt: Format, output: OutputOverrides, args: &TracksArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let tickets = apply_mode_override(
        store.dispatch_board(args.backlog.as_deref())?,
        args.assume_shared,
        args.strict,
    );
    let max_overlap = parse_overlap_budget(&args.max_overlap)?;
    let weights = store.config.scope_weights();
    let related_weight =
        resolve_related_weight(store.config.scheduler.related_weight, args.related_weight)?;
    let overlap = schedule::Overlap::new(max_overlap, &weights).with_related(related_weight);
    // The `--overlap-matrix` and `--width` paths need only the width, so they compute it
    // alone; the normal path needs both the width and the batches and gets them from a
    // single conflict-graph build (`tracks_and_width`) instead of two independent O(n²)
    // passes over the same dispatchable frontier.
    if args.overlap_matrix {
        // `--overlap-matrix` hands back the raw conflict graph for self-service assignment.
        let width = schedule::parallel_width(&tickets, overlap)?;
        return emit_overlap_matrix(fmt, &tickets, overlap, width);
    }
    if args.width {
        let candidates = schedule::ready(&tickets)?;
        let context = auto_claim_frontier(&tickets, &candidates, overlap, args.ignore_claims);
        let width = schedule::max_compatible_among(&context.recommended, overlap);
        return match fmt {
            Format::Json => {
                let (claim_overlaps, stale_claims) = claim_context_json(&context);
                print_json(&json!({
                    "schema_version": 1,
                    "width": width,
                    "claim_overlaps": claim_overlaps,
                    "stale_claims": stale_claims,
                }))
            }
            Format::Human => {
                println!("{width}");
                Ok(())
            }
        };
    }
    let candidates = schedule::ready(&tickets)?;
    let context = auto_claim_frontier(&tickets, &candidates, overlap, args.ignore_claims);
    let (mut batches, width) = schedule::tracks_and_width_among(&context.recommended, overlap);
    // --parallel caps each batch to N tickets, splitting larger ones so an orchestrator
    // with N workers gets worker-sized fronts. Chunking preserves the per-pair budget.
    if let Some(n) = args.parallel.filter(|&n| n > 0) {
        batches = batches
            .into_iter()
            .flat_map(|b| b.chunks(n).map(<[&Ticket]>::to_vec).collect::<Vec<_>>())
            .collect();
    }
    let overlap_cost = batch_overlap_cost(&batches, overlap);
    let ids: Vec<String> = batches.iter().flatten().map(|t| t.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    let reviews = review_counts(&store, &tickets)?;
    match fmt {
        Format::Json => {
            let (claim_overlaps, stale_claims) = claim_context_json(&context);
            let arr: Vec<Value> = batches
                .iter()
                .map(|b| {
                    Value::Array(
                        b.iter()
                            .map(|t| {
                                let mut value = ticket_summary(t);
                                enrich_comment_json(&mut value, &t.id, &comments);
                                enrich_review_json(&mut value, &t.id, &reviews);
                                value
                            })
                            .collect(),
                    )
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "batches": arr,
                "overlap_cost": overlap_cost,
                "width": width,
                "claim_overlaps": claim_overlaps,
                "stale_claims": stale_claims,
            }))
        }
        Format::Human => {
            if batches.is_empty() {
                println!("(no tickets in the recommended front)");
            }
            for (i, batch) in batches.iter().enumerate() {
                let ids: Vec<String> = batch
                    .iter()
                    .map(|t| {
                        format!(
                            "{}{}{}",
                            t.id,
                            comment_marker(&comments, &t.id),
                            review_marker(&t.id, &reviews)
                        )
                    })
                    .collect();
                println!("batch {}: {}", i + 1, ids.join(", "));
            }
            if overlap_cost > 0 {
                println!("(tolerated overlap cost: {overlap_cost})");
            }
            print_claim_context(&context);
            for id in &ids {
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// Sum of the residual conflict cost between tickets sharing a batch (0 for strictly
/// conflict-free batches).
fn batch_overlap_cost(batches: &[Vec<&Ticket>], overlap: schedule::Overlap<'_>) -> i64 {
    let mut total = 0;
    for batch in batches {
        for i in 0..batch.len() {
            for j in (i + 1)..batch.len() {
                total += overlap.pair_cost(batch[i], batch[j]);
            }
        }
    }
    total
}

/// `lanes` — plan worker queues that sequence conflicting work instead of dropping it.
pub fn lanes(repo: &Path, fmt: Format, output: OutputOverrides, args: &LanesArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let tickets = apply_mode_override(
        store.dispatch_board(args.backlog.as_deref())?,
        args.assume_shared,
        args.strict,
    );
    let max_overlap = parse_overlap_budget(&args.max_overlap)?;
    let weights = store.config.scope_weights();
    let related_weight =
        resolve_related_weight(store.config.scheduler.related_weight, args.related_weight)?;
    let overlap = schedule::Overlap::new(max_overlap, &weights).with_related(related_weight);
    let candidates = schedule::ready(&tickets)?;
    let context = auto_claim_frontier(&tickets, &candidates, overlap, args.ignore_claims);
    // Default the lane count to the recommended additional width.
    let n = match args.parallel {
        Some(n) => n,
        None => schedule::max_compatible_among(&context.recommended, overlap).max(1),
    };
    let plan = schedule::lanes_among(&context.recommended, n, overlap);
    let ids: Vec<String> = plan.lanes.iter().flatten().map(|t| t.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    let reviews = review_counts(&store, &tickets)?;
    match fmt {
        Format::Json => {
            let (claim_overlaps, stale_claims) = claim_context_json(&context);
            let lanes: Vec<Value> = plan
                .lanes
                .iter()
                .map(|l| {
                    Value::Array(
                        l.iter()
                            .map(|t| {
                                let mut value = ticket_summary(t);
                                enrich_comment_json(&mut value, &t.id, &comments);
                                enrich_review_json(&mut value, &t.id, &reviews);
                                value
                            })
                            .collect(),
                    )
                })
                .collect();
            let merge_order: Vec<&str> = plan.merge_order.iter().map(|t| t.id.as_str()).collect();
            print_json(&json!({
                "schema_version": 1,
                "lanes": lanes,
                "merge_order": merge_order,
                "claim_overlaps": claim_overlaps,
                "stale_claims": stale_claims,
            }))
        }
        Format::Human => {
            if plan.lanes.is_empty() {
                println!("(no ready tickets)");
            }
            for (i, lane) in plan.lanes.iter().enumerate() {
                let ids: Vec<String> = lane
                    .iter()
                    .map(|t| {
                        format!(
                            "{}{}{}",
                            t.id,
                            comment_marker(&comments, &t.id),
                            review_marker(&t.id, &reviews)
                        )
                    })
                    .collect();
                println!("lane {}: {}", i + 1, ids.join(" -> "));
            }
            if !plan.merge_order.is_empty() {
                let order: Vec<&str> = plan.merge_order.iter().map(|t| t.id.as_str()).collect();
                println!("merge order: {}", order.join(", "));
            }
            print_claim_context(&context);
            for id in &ids {
                print_full_thread_if_any(&comments, id);
            }
            Ok(())
        }
    }
}

/// Apply the `--assume-shared` / `--strict` access-mode overrides to a throwaway copy
/// of the tickets. Scheduling reads the typed scope fields, so we remap those directly;
/// the `Document` is intentionally left alone (these clones are never saved).
fn apply_mode_override(tickets: Vec<Ticket>, assume_shared: bool, strict: bool) -> Vec<Ticket> {
    if !(assume_shared || strict) {
        return tickets;
    }
    tickets
        .into_iter()
        .map(|mut t| {
            if assume_shared {
                // Everything becomes a shared (compatible) claim.
                for s in std::mem::take(&mut t.scopes) {
                    if !t.shared_scopes.contains(&s) {
                        t.shared_scopes.push(s);
                    }
                }
            } else {
                // --strict: everything becomes an exclusive claim.
                for s in std::mem::take(&mut t.shared_scopes) {
                    if !t.scopes.contains(&s) {
                        t.scopes.push(s);
                    }
                }
            }
            t
        })
        .collect()
}

/// Emit the conflict matrix for the ready set: every dispatchable pair with a real
/// conflict, its conflicting scopes, and the (weighted) cost — for self-service
/// assignment by an external orchestrator.
fn emit_overlap_matrix(
    fmt: Format,
    tickets: &[Ticket],
    overlap: schedule::Overlap<'_>,
    width: usize,
) -> Result<()> {
    let ready = schedule::ready(tickets)?;
    let mut rows: Vec<(String, String, Vec<String>, i64, bool)> = Vec::new();
    for i in 0..ready.len() {
        for j in (i + 1)..ready.len() {
            let scopes = schedule::conflicting_scopes(ready[i], ready[j]);
            let related = schedule::related_linked(ready[i], ready[j]);
            let cost = overlap.pair_cost(ready[i], ready[j]);
            if cost > 0 || !scopes.is_empty() {
                rows.push((
                    ready[i].id.clone(),
                    ready[j].id.clone(),
                    scopes,
                    cost,
                    related,
                ));
            }
        }
    }
    match fmt {
        Format::Json => {
            let edges: Vec<Value> = rows
                .iter()
                .map(|(a, b, scopes, cost, related)| {
                    json!({ "a": a, "b": b, "scopes": scopes, "cost": cost, "related": related })
                })
                .collect();
            print_json(&json!({ "schema_version": 1, "matrix": edges, "width": width }))
        }
        Format::Human => {
            if rows.is_empty() {
                println!("(no conflicts among ready tickets)");
            }
            for (a, b, scopes, cost, related) in &rows {
                let reason = if scopes.is_empty() && *related {
                    "related".to_string()
                } else if *related {
                    format!("{}; related", scopes.join(", "))
                } else {
                    scopes.join(", ")
                };
                println!("{a} ~ {b}  cost {cost}  ({reason})");
            }
            Ok(())
        }
    }
}

/// Parse a `--max-overlap` budget: a non-negative integer, or `any` (unbounded).
fn parse_overlap_budget(s: &str) -> Result<i64> {
    if s.eq_ignore_ascii_case("any") {
        return Ok(i64::MAX);
    }
    s.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| {
        Error::Invalid(format!(
            "--max-overlap expects a non-negative integer or `any`, got `{s}`"
        ))
    })
}

fn resolve_related_weight(configured: i64, cli: Option<i64>) -> Result<i64> {
    let w = cli.unwrap_or(configured);
    if w < 0 {
        return Err(Error::Invalid(
            "--related-weight expects a non-negative integer".into(),
        ));
    }
    Ok(w)
}

/// `next` — scored recommendation(s); `--parallel N` returns N disjoint picks.
pub fn next(repo: &Path, fmt: Format, output: OutputOverrides, args: &NextArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let tickets = apply_mode_override(
        store.dispatch_board(args.backlog.as_deref())?,
        args.assume_shared,
        args.strict,
    );
    // `--allow-overlap` is the unbounded alias; otherwise parse the per-pair budget.
    let max_overlap = if args.allow_overlap {
        i64::MAX
    } else {
        parse_overlap_budget(&args.max_overlap)?
    };
    let weights = store.config.scope_weights();
    let related_weight =
        resolve_related_weight(store.config.scheduler.related_weight, args.related_weight)?;
    let overlap = schedule::Overlap::new(max_overlap, &weights).with_related(related_weight);
    let candidates = schedule::ready(&tickets)?;
    let (live, stale) = schedule::classify_claims(&tickets, now_epoch());
    let active: Vec<(&Ticket, schedule::ClaimLeaseState)> = if args.running.is_empty() {
        live.into_iter()
            .map(|t| (t, schedule::ClaimLeaseState::Live))
            .collect()
    } else {
        let ids = norm_list(&args.running);
        tickets
            .iter()
            .filter(|t| ids.contains(&t.id))
            .map(|t| (t, schedule::ClaimLeaseState::Explicit))
            .collect()
    };
    let context = schedule::claim_aware_frontier(
        &candidates,
        &active,
        &stale,
        schedule::ClaimFrontierOptions {
            overlap,
            ignore_claims: args.ignore_claims,
        },
    );
    let picks = schedule::next_among(&tickets, &context.recommended, args.parallel, overlap)?;

    // Atomic dispatch: claim the first pick still free. Trying picks in order makes a
    // lost race (another worker grabbed the top pick) fall through to the next instead
    // of forcing the caller to re-run `next`.
    if args.claim {
        let agent = args
            .agent
            .as_deref()
            .ok_or_else(|| Error::Invalid("next --claim requires --as <worker>".to_string()))?;
        for p in &picks {
            match claim_core::claim(&store, &p.ticket.id, agent, args.ttl, false) {
                Ok(outcome) => {
                    let ticket = store.load(&outcome.id)?;
                    let board = store.load_all_lenient()?.0;
                    let fired = load_fired(&store, &ticket, &board)?;
                    emit_claim_event(&store, &outcome);
                    return print_claim(fmt, &outcome, &fired);
                }
                // Raced away or became unclaimable — try the next pick.
                Err(Error::Conflict(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        return match fmt {
            Format::Json => {
                let (claim_overlaps, stale_claims) = claim_context_json(&context);
                print_json(&json!({
                    "schema_version": 1,
                    "claimed": Value::Null,
                    "claim_overlaps": claim_overlaps,
                    "stale_claims": stale_claims,
                }))
            }
            Format::Human => {
                println!("(nothing available to claim)");
                Ok(())
            }
        };
    }

    let ids: Vec<String> = picks.iter().map(|p| p.ticket.id.clone()).collect();
    let (comment_mode, query) = comment_policy(&store, output, CommentContext::Collection, "tkt/");
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    let reviews = review_counts(&store, &tickets)?;

    match fmt {
        Format::Json => {
            let (claim_overlaps, stale_claims) = claim_context_json(&context);
            let rows: Vec<Value> = picks
                .iter()
                .map(|p| {
                    let mut v = ticket_summary(p.ticket);
                    enrich_comment_json(&mut v, &p.ticket.id, &comments);
                    enrich_review_json(&mut v, &p.ticket.id, &reviews);
                    v["score"] = json!(p.score);
                    v["conflicts_with"] = json!(p
                        .conflicts_with
                        .iter()
                        .map(|c| json!({
                            "ticket": c.ticket,
                            "scopes": c.scopes,
                            "cost": c.cost,
                            "related": c.related,
                        }))
                        .collect::<Vec<_>>());
                    v
                })
                .collect();
            // Each conflicting pair is counted by both picks, so halve for the set total.
            let overlap_cost: i64 = picks
                .iter()
                .flat_map(|p| &p.conflicts_with)
                .map(|c| c.cost)
                .sum::<i64>()
                / 2;
            let width = schedule::max_compatible_among(&context.recommended, overlap);
            print_json(&json!({
                "schema_version": 1,
                "picks": rows,
                "overlap_cost": overlap_cost,
                "width": width,
                "claim_overlaps": claim_overlaps,
                "stale_claims": stale_claims,
            }))
        }
        Format::Human => {
            if picks.is_empty() {
                println!("(no ready tickets to recommend)");
            }
            for p in &picks {
                println!(
                    "{}  (score {})  {}{}",
                    p.ticket.id,
                    p.score,
                    p.ticket.title,
                    format_args!(
                        "{}{}",
                        comment_marker(&comments, &p.ticket.id),
                        review_marker(&p.ticket.id, &reviews)
                    )
                );
                for c in &p.conflicts_with {
                    let reason = if c.scopes.is_empty() && c.related {
                        "related".to_string()
                    } else if c.related {
                        format!("{}; related", c.scopes.join(", "))
                    } else {
                        c.scopes.join(", ")
                    };
                    println!("    overlaps `{}` on: {reason}", c.ticket);
                }
                print_full_thread_if_any(&comments, &p.ticket.id);
            }
            print_claim_context(&context);
            Ok(())
        }
    }
}

/// `migrate` — bring ticket frontmatter up to the current schema (round-trip-safe) and
/// repair a stale project skill (an old real-dir copy or broken link) into a symlink to
/// the refreshed canonical copy.
pub fn migrate(repo: &Path, fmt: Format, args: &MigrateArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let registry = store.config.state_registry();
    // Apply --remap old=new first: move tickets stuck in a since-removed/renamed state to a
    // current one, so a config change never silently strands a ticket in an unknown state.
    let mut remaps: Vec<(String, String)> = Vec::new();
    for spec in &args.remap {
        let (old, new) = spec
            .split_once('=')
            .ok_or_else(|| Error::Invalid(format!("--remap expects `old=new`, got `{spec}`")))?;
        let new = new.trim().to_ascii_lowercase();
        if !registry.contains(&new) {
            return Err(Error::Invalid(format!(
                "--remap target `{new}` is not a defined workflow state (see `tkt states`)"
            )));
        }
        remaps.push((old.trim().to_ascii_lowercase(), new));
    }
    let dry_run = args.dry_run;
    let mut remapped: Vec<String> = Vec::new();
    // Only walk the board for the remap pass when a `--remap` was actually given; a plain
    // `tkt migrate` skips it entirely rather than loading every ticket to match nothing,
    // leaving just the one scan inside `migrate_core::migrate`.
    if !remaps.is_empty() {
        let mut upserts: Vec<(String, String)> = Vec::new();
        for mut ticket in store.load_all()? {
            if let Some((_, new)) = remaps
                .iter()
                .find(|(old, _)| ticket.status.eq_ignore_ascii_case(old))
            {
                store.check_owner(&ticket)?;
                ticket.set_status(new, &registry)?;
                store.config.graph.validate_ticket(&ticket)?;
                if ticket.is_terminal() {
                    ticket.clear_lease();
                }
                upserts.push((ticket.id.clone(), ticket.render()));
                remapped.push(ticket.id.clone());
            }
        }
        remapped.sort();
        // One journaled commit for the whole remap pass (no half-remapped board).
        if !dry_run && !upserts.is_empty() {
            let plan = plan_upserts(&upserts);
            store.commit(&plan)?;
            for id in &remapped {
                store.sync_lease(&store.load(id)?)?;
            }
        }
    }
    let report = migrate_core::migrate(&store, dry_run)?;
    // The project skill link is stale when it exists but is not a symlink to the
    // canonical copy (a real copy, or a wrong link). Repair it — unless this is a
    // dry run, in which case we only report that it would be repaired.
    let link_path = skill::project_path(repo, ".claude/skills");
    let skill_relink_needed =
        std::fs::symlink_metadata(&link_path).is_ok() && !skill::link_ok(repo, ".claude/skills");
    let skill_relinked = if skill_relink_needed && !dry_run {
        skill::link_into(repo, ".claude/skills")?;
        ensure_link_ignored(
            repo,
            ".claude/skills/ticketsplease",
            store.config.skill.link_ignore,
        )?;
        true
    } else {
        false
    };
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "dry_run": dry_run,
            "migrated": report.migrated,
            "remapped": remapped,
            "unchanged": report.unchanged,
            "skill_relinked": skill_relinked,
            "skill_relink_needed": skill_relink_needed,
        })),
        Format::Human => {
            if dry_run {
                println!("DRY RUN — no files written");
            }
            if report.migrated.is_empty() {
                println!("All {} ticket(s) already current", report.unchanged);
            } else {
                println!(
                    "{} {} ticket(s): {}",
                    if dry_run { "Would migrate" } else { "Migrated" },
                    report.migrated.len(),
                    report.migrated.join(", ")
                );
            }
            if !remapped.is_empty() {
                println!(
                    "{} {} ticket(s): {}",
                    if dry_run { "Would remap" } else { "Remapped" },
                    remapped.len(),
                    remapped.join(", ")
                );
            }
            if skill_relinked {
                println!("Repaired the project skill link to the canonical copy");
            } else if skill_relink_needed {
                println!("Would repair the project skill link to the canonical copy");
            }
            Ok(())
        }
    }
}

/// `guard` — reconcile a branch's actual diff against its ticket's declared scopes.
pub fn guard(repo: &Path, fmt: Format, args: &GuardArgs) -> Result<()> {
    let store = Store::open(repo)?;
    // A non-git dir would otherwise let the downstream `git diff` dump its full usage.
    ensure_git_repo(repo)?;
    let base = args
        .base
        .clone()
        .unwrap_or_else(|| store.config.default_base.clone());

    let mut warnings: Vec<String> = Vec::new();

    // The [scopes] contract is read from a canonical ref (default: the base), not the
    // possibly stale/empty config on the checked-out feature branch — otherwise a
    // branch that dropped the scope map gets a false all-clear. Fall back to the
    // working-tree config only when the ref carries none (e.g. a fresh, uncommitted init).
    let config_ref = args.config_ref.clone().unwrap_or_else(|| base.clone());
    let config = match store.config_at_ref(&config_ref)? {
        Some(c) => c,
        None => {
            warnings.push(format!(
                "no {CONFIG_FILE} on `{config_ref}`; using the working-tree config"
            ));
            store.config.clone()
        }
    };
    if config.scopes.is_empty() {
        warnings.push(
            "[scopes] is empty — guard cannot map changed files to scopes; \
             configure [scopes] in ticketsplease.toml"
                .to_string(),
        );
    }

    // Collision detection needs siblings' real in-flight status, which in the
    // branch-per-ticket flow lives on each ticket's own branch — overlay the tips.
    let (mut all, _) = store.load_all_cross_branch(&args.prefix)?;
    store.overlay_leases(&mut all)?;
    let target_id = resolve_ticket(args, &all)?;
    // The target's declared scopes are the agent's current declaration: read the
    // working tree (evaluate() self-skips the target in `all`, so a stale copy
    // there is harmless).
    let target = store.load(&target_id)?;

    // Resolve the merge-base of base and branch once; the name-only diff and the
    // manifest diff both take a two-dot range from it, rather than each running a
    // three-dot diff that re-walks history to the same merge-base.
    let merge_base = guard::merge_base(repo, &base, &args.branch)?;
    let diff = guard::BranchDiff::from_merge_base(repo, &base, &merge_base, &args.branch)?;

    let path_mapper = guard::PathGlobMapper::new(&config)?;
    let glob_scopes: BTreeSet<String> = config.scopes.keys().cloned().collect();
    // Config can default the reverse-dep walk off (foundational-crate workspaces);
    // --direct-only forces it off per-invocation.
    let direct_only = args.direct_only || !config.language.reverse_dep_expansion;
    let cargo_mapper = if config.language.backend == Backend::Rust {
        Some(CargoMapper::new(
            repo,
            &config.scope_crates,
            &glob_scopes,
            direct_only,
        ))
    } else {
        None
    };
    // External-scope detection is language-agnostic (it reads manifest diffs) and
    // runs even under --direct-only, since a pin bump is a direct change.
    let external_mapper = if config.external_scopes.is_empty() {
        None
    } else {
        Some(guard::ExternalScopeMapper::new(
            repo,
            &merge_base,
            &args.branch,
            &config.external_scopes,
        )?)
    };
    // direct = what the branch physically touches (path globs + external pins) —
    // authoritative for under-declaration. impact = crate-graph reverse-dep
    // expansion — a non-failing signal feeding collisions/affected only.
    let mut direct: Vec<&dyn guard::AffectedSetMapper> = vec![&path_mapper];
    if let Some(em) = &external_mapper {
        direct.push(em);
    }
    let mut impact: Vec<&dyn guard::AffectedSetMapper> = Vec::new();
    if let Some(cm) = &cargo_mapper {
        impact.push(cm);
    }

    let coverage = guard::coverage_globset(&config, &target)?;
    let mappers = guard::Mappers {
        direct: &direct,
        impact: &impact,
    };
    let report = guard::evaluate(&target, &all, diff, &mappers, &coverage)?;

    // Scope-map gaps: a changed file no [scopes] glob covers is invisible to
    // collision detection, so two tickets can both edit it and collide undetected.
    let covered = guard::config_globset(&config)?;
    let uncovered: Vec<&str> = report
        .changed_files
        .iter()
        .filter(|f| !covered.is_match(f.as_str()))
        .map(String::as_str)
        .collect();
    if !uncovered.is_empty() {
        let sample = uncovered
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "{} changed file(s) covered by no scope (e.g. {sample})",
            uncovered.len()
        ));
    }

    // Collision-gating policy: --strict / --warn-collisions override the config default
    // (`[guard] gate_collisions`, read from the base like [scopes] so a branch can't
    // silently downgrade its own guard). Under-declaration gates regardless.
    let gate_collisions = if args.strict {
        true
    } else if args.warn_collisions {
        false
    } else {
        config.guard.gate_collisions
    };
    let coverage_failure =
        (args.require_coverage || config.guard.require_coverage) && !uncovered.is_empty();
    let severity = if coverage_failure {
        guard::Severity::Conflict
    } else {
        report.severity(gate_collisions, args.ignore_transitive)
    };

    // --explain: attribute each affected scope to the changed files that hit its path
    // globs; `unattributed` are changed files no scope glob covers. Crate-graph and
    // external-pin scopes have no per-file attribution (labelled by cause in the output).
    let explanation = args.explain.then(|| {
        let scopes = path_mapper.attribute(&report.changed_files);
        let unattributed: Vec<&str> = report
            .changed_files
            .iter()
            .filter(|f| !covered.is_match(f.as_str()))
            .map(String::as_str)
            .collect();
        (scopes, unattributed)
    });

    match fmt {
        Format::Json => {
            let mut value = serde_json::to_value(&report)
                .map_err(|e| Error::Internal(format!("serializing guard report: {e}")))?;
            if let Value::Object(ref mut map) = value {
                // schema_version 2: `conflict` now means a *gating* conflict (severity ==
                // conflict) and excludes a warn-only collision — read `severity` for the tier.
                map.insert("schema_version".to_string(), json!(2));
                map.insert("severity".to_string(), json!(severity));
                map.insert(
                    "conflict".to_string(),
                    json!(severity == guard::Severity::Conflict),
                );
                map.insert("warnings".to_string(), json!(warnings));
                map.insert("uncovered".into(), json!(uncovered));
                map.insert("coverage_failure".into(), json!(coverage_failure));
                map.insert(
                    "transitive_only".to_string(),
                    json!(report.transitive_only()),
                );
                if let Some((scopes, unattributed)) = &explanation {
                    map.insert(
                        "explanation".to_string(),
                        json!({ "scopes": scopes, "unattributed": unattributed }),
                    );
                }
            }
            print_json(&value)?;
        }
        Format::Human => {
            print_guard_human(&report, severity);
            // The hint only helps when collisions actually gate — under the warn default
            // a transitive collision already passes.
            if gate_collisions && report.transitive_only() && !args.ignore_transitive {
                println!("  (every collision is transitive — `--ignore-transitive` would pass)");
            }
            if let Some((scopes, unattributed)) = &explanation {
                print_guard_explain(&report, scopes, unattributed);
            }
            for w in &warnings {
                eprintln!("warning: {w}");
            }
        }
    }

    if severity == guard::Severity::Conflict {
        // Name the actionable signal: a scope escape (the common Conflict) vs a gated
        // overlap (only under --strict / gate_collisions).
        let reason = if coverage_failure {
            "contains paths with no scope mapping".to_string()
        } else if report.under_declared.is_empty() {
            "collides with an open ticket".to_string()
        } else {
            format!("escapes ticket `{}`'s declared scopes", report.ticket)
        };
        Err(Error::Conflict(format!(
            "branch `{}` {reason}",
            report.branch
        )))
    } else {
        Ok(())
    }
}

fn resolve_ticket(args: &GuardArgs, all: &[Ticket]) -> Result<String> {
    if let Some(id) = &args.ticket {
        return Ok(id.clone());
    }
    let mut best: Option<&str> = None;
    for t in all {
        if args.branch.contains(t.id.as_str()) {
            let better = match best {
                Some(b) => t.id.len() > b.len(),
                None => true,
            };
            if better {
                best = Some(t.id.as_str());
            }
        }
    }
    best.map(str::to_string).ok_or_else(|| {
        Error::NotFound(format!(
            "no ticket inferred from branch `{}` (pass --ticket)",
            args.branch
        ))
    })
}

fn print_guard_human(report: &guard::GuardReport, severity: guard::Severity) {
    println!(
        "ticket {}  ({}...{})",
        report.ticket, report.base, report.branch
    );
    println!("  changed files:   {}", report.changed_files.len());
    println!(
        "  affected scopes: {}",
        join_or_none(&report.affected_scopes)
    );
    let transitive: Vec<&str> = report
        .affected_causes
        .iter()
        .filter(|(_, c)| **c == guard::ScopeCause::Transitive)
        .map(|(s, _)| s.as_str())
        .collect();
    if !transitive.is_empty() {
        // These are reached only via reverse-deps; an additive change can't break them.
        println!(
            "    (transitive via reverse-deps: {})",
            transitive.join(", ")
        );
    }
    println!(
        "  declared scopes: {}",
        join_or_none(&report.declared_scopes)
    );
    if !report.under_declared.is_empty() {
        println!("  UNDER-DECLARED:  {}", report.under_declared.join(", "));
    }
    for c in &report.collisions {
        println!(
            "  COLLISION ({}) with `{}`: {}",
            c.cause.as_str(),
            c.ticket,
            c.scopes.join(", ")
        );
    }
    let verdict = match severity {
        guard::Severity::Conflict => "CONFLICT",
        guard::Severity::Warn => "WARN",
        guard::Severity::Ok => "ok",
    };
    println!("  verdict: {verdict}");
    if severity != guard::Severity::Ok {
        if report.under_declared.is_empty() {
            // A gated overlap (only reachable under --strict / gate_collisions), or a
            // warn-level overlap under the default.
            println!(
                "  note: a declared-area overlap, not a proven merge conflict — coordinate \
                 with the listed ticket(s) or build+test the merged result before merging."
            );
        } else {
            // The actionable signal: tell the agent exactly how to fix it.
            println!(
                "  note: branch touched scope(s) it did not declare — add them with \
                 `tkt set {} --add-scope {}` (or narrow the change).",
                report.ticket,
                report.under_declared.join(",")
            );
        }
    }
}

/// `--explain`: show which changed files hit each affected scope (path-glob attribution),
/// so a reader can trace any under-declaration or collision back to its files. Crate-graph
/// / external-pin scopes carry no per-file attribution and are labelled by cause instead.
fn print_guard_explain(
    report: &guard::GuardReport,
    scopes: &BTreeMap<String, Vec<String>>,
    unattributed: &[&str],
) {
    println!("  explain:");
    for scope in &report.affected_scopes {
        if let Some(files) = scopes.get(scope) {
            println!("    {scope} <- {}", files.join(", "));
        } else {
            let label = match report.affected_causes.get(scope).map(|c| c.as_str()) {
                Some("transitive") => "transitive via reverse-deps",
                _ => "external pin or crate graph — no direct file",
            };
            println!("    {scope} ({label})");
        }
    }
    if !unattributed.is_empty() {
        println!(
            "    unattributed (covered by no scope): {}",
            unattributed.join(", ")
        );
    }
}

fn join_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        items.join(", ")
    }
}

/// `run` — execute a named recipe: a typed, parameterized procedure over these same
/// subcommands. Inputs are validated before any step runs; each step re-invokes this
/// binary so it inherits that command's validation/JSON/exit-code; the failing step's
/// code propagates. `--dry-run` prints the resolved plan without touching git.
pub fn run(repo: &Path, fmt: Format, args: &RunArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let recipes = store.load_recipes()?;

    if args.list {
        return emit_recipe_list(fmt, &recipes);
    }
    let name = args
        .name
        .as_deref()
        .ok_or_else(|| Error::Invalid("provide a recipe name (or --list)".into()))?;
    let recipe = recipes
        .get(name)
        .ok_or_else(|| Error::NotFound(format!("recipe `{name}` (see `tkt run --list`)")))?;
    if args.describe {
        return emit_recipe_describe(fmt, name, recipe);
    }

    // Validate every input up front — a bad input aborts with nothing mutated.
    let provided = recipe::parse_args(&args.arg)?;
    let ticket_ids: BTreeSet<String> = store
        .load_all_lenient()?
        .0
        .into_iter()
        .map(|t| t.id)
        .collect();
    let inputs = recipe::validate_inputs(&recipe.inputs, &provided, &ticket_ids)?;
    let mut ctx = recipe::RunContext::new(inputs);

    // --dry-run: resolve the plan (step references stay symbolic) and print it.
    if args.dry_run {
        let plan = recipe
            .steps
            .iter()
            .map(|s| recipe::build_argv(s, &ctx, true))
            .collect::<Result<Vec<_>>>()?;
        return emit_recipe_plan(fmt, name, &plan);
    }

    // Execute steps in order; capture the JSON of any step that declares an `id` so a
    // later step can reference `{{steps.<id>.<path>}}`.
    let mut ran: Vec<Value> = Vec::new();
    for (i, step) in recipe.steps.iter().enumerate() {
        let argv = recipe::build_argv(step, &ctx, false)?;
        let verb = argv.first().map(String::as_str).unwrap_or("?");
        let label = format!("{} (`{verb}`)", i + 1);
        if matches!(fmt, Format::Human) {
            eprintln!("-> step {label}: {}", display_argv(&argv));
        }
        let out = recipe::exec_step(repo, &argv, &label)?;
        if let Some(id) = step.get("id").and_then(toml::Value::as_str) {
            ctx.steps.insert(id.to_string(), out.clone());
        }
        ran.push(out);
    }

    // Resolve declared outputs against the final context.
    let mut outputs = serde_json::Map::new();
    for (key, tpl) in &recipe.outputs {
        outputs.insert(
            key.clone(),
            Value::String(recipe::resolve_template(tpl, &ctx, false)?),
        );
    }

    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "recipe": name,
            "steps": ran.len(),
            "outputs": outputs,
        })),
        Format::Human => {
            println!("Ran recipe `{name}` ({} step(s))", ran.len());
            for (key, value) in &outputs {
                if let Value::String(s) = value {
                    println!("  {key}: {s}");
                }
            }
            Ok(())
        }
    }
}

fn emit_recipe_list(fmt: Format, recipes: &BTreeMap<String, Recipe>) -> Result<()> {
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = recipes
                .iter()
                .map(|(name, r)| {
                    json!({
                        "name": name,
                        "description": r.description,
                        "inputs": r.inputs.keys().collect::<Vec<_>>(),
                    })
                })
                .collect();
            print_json(&json!({ "schema_version": 1, "recipes": rows }))
        }
        Format::Human => {
            if recipes.is_empty() {
                println!(
                    "(no recipes; define `[recipe.<name>]` in {CONFIG_FILE} or a file under \
                     .ticketsplease/recipes/)"
                );
            }
            for (name, r) in recipes {
                if r.description.is_empty() {
                    println!("{name}");
                } else {
                    println!("{name:<20} {}", r.description);
                }
            }
            Ok(())
        }
    }
}

fn emit_recipe_describe(fmt: Format, name: &str, recipe: &Recipe) -> Result<()> {
    match fmt {
        Format::Json => {
            let inputs: Vec<Value> = recipe
                .inputs
                .iter()
                .map(|(n, i)| {
                    json!({
                        "name": n,
                        "type": i.input_type,
                        "required": i.required,
                        "default": i.default,
                        "options": i.options,
                        "multiple": i.multiple,
                        "description": i.description,
                    })
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "recipe": name,
                "description": recipe.description,
                "inputs": inputs,
                "outputs": recipe.outputs.keys().collect::<Vec<_>>(),
                "steps": recipe.steps.len(),
            }))
        }
        Format::Human => {
            println!("recipe {name}");
            if !recipe.description.is_empty() {
                println!("  {}", recipe.description);
            }
            println!("  inputs:");
            for (n, i) in &recipe.inputs {
                let ty = format!("{:?}", i.input_type).to_lowercase();
                let opts = if i.options.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", i.options.join(","))
                };
                let req = if i.required { "required" } else { "optional" };
                let def = i
                    .default
                    .as_ref()
                    .map_or_else(String::new, |d| format!(", default {d}"));
                let mult = if i.multiple { ", list" } else { "" };
                println!("    {n}: {ty} {opts}({req}{def}{mult})");
            }
            if !recipe.outputs.is_empty() {
                let keys: Vec<&str> = recipe.outputs.keys().map(String::as_str).collect();
                println!("  outputs: {}", keys.join(", "));
            }
            println!("  steps: {}", recipe.steps.len());
            Ok(())
        }
    }
}

fn emit_recipe_plan(fmt: Format, name: &str, plan: &[Vec<String>]) -> Result<()> {
    match fmt {
        Format::Json => {
            let steps: Vec<Value> = plan.iter().map(|argv| json!(argv)).collect();
            print_json(
                &json!({ "schema_version": 1, "recipe": name, "dry_run": true, "steps": steps }),
            )
        }
        Format::Human => {
            println!("recipe `{name}` would run {} step(s):", plan.len());
            for (i, argv) in plan.iter().enumerate() {
                println!("  {}. tkt {}", i + 1, display_argv(argv));
            }
            Ok(())
        }
    }
}

/// Render a step's argv for display, single-quoting any element containing a space so a
/// multi-word value reads as one argument (it is passed as one — steps are not shelled).
fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.contains(' ') {
                format!("'{a}'")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the config body for `init`: a Rust-seeded config when a cargo workspace
/// is detected, otherwise the default path-glob template. A cargo-metadata failure
/// falls back to the default rather than failing init. Either way it ends with the
/// `[skill]` table, carrying `--link-ignore` when given.
fn build_config(repo: &Path, tickets_dir: &str, link_ignore: Option<LinkIgnore>) -> String {
    let members = if repo.join("Cargo.toml").exists() {
        workspace_members(repo).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut config = if members.is_empty() {
        store::default_config_template(tickets_dir)
    } else {
        build_rust_config(tickets_dir, &members)
    };
    config.push_str(&skill_config_section(link_ignore));
    config
}

/// The `[skill]` table of a generated config: an explicit `--link-ignore` choice is
/// written live so `skill install`, `migrate` and the advisory follow it; otherwise the
/// default is shown commented out.
fn skill_config_section(link_ignore: Option<LinkIgnore>) -> String {
    let key = match link_ignore {
        None => "# link_ignore = \"gitignore\"",
        Some(LinkIgnore::Gitignore) => "link_ignore = \"gitignore\"",
        Some(LinkIgnore::Exclude) => "link_ignore = \"exclude\"",
    };
    format!(
        "\n# Where the local skill symlink is recorded as ignored when git does not already\n\
         # ignore it: \"gitignore\" (this repo's .gitignore) or \"exclude\" (.git/info/exclude,\n\
         # clone-local and never committed, e.g. in a fork whose .gitignore is upstream's).\n\
         [skill]\n{key}\n"
    )
}

fn build_rust_config(tickets_dir: &str, members: &[WorkspaceMember]) -> String {
    let mut s = format!(
        "schema_version = 1\ntickets_dir = \"{tickets_dir}\"\ndefault_base = \"main\"\n\n\
         # Defaults are written into ticket frontmatter; explicit exclusive scopes win.\n\
         [defaults]\n# shared_scopes = [\"project/tickets\"]\n\n\
         [output]\ncomments = \"auto\"\ncomment_source = \"all\"\n\n\
         [language]\n# Auto-detected a cargo workspace; the guard expands a changed crate\n\
         # through the cargo reverse-dependency graph.\nbackend = \"rust\"\n\
         # reverse_dep_expansion = false  # default true; off = path/crate-only,\n\
         # handy when a foundational crate makes transitive collisions noisy.\n\n[scopes]\n"
    );
    for m in members {
        let glob = if m.rel_dir.is_empty() {
            "src/**".to_string()
        } else {
            format!("{}/**", m.rel_dir)
        };
        s.push_str(&format!("\"{}\" = [\"{glob}\"]\n", m.name));
    }
    s.push_str("\n[scope_crates]\n");
    for m in members {
        s.push_str(&format!("\"{}\" = \"{}\"\n", m.name, m.name));
    }
    s.push_str(
        "\n# Name a forked/external dependency (pinned via `git = … rev = …`) as a scope.\n\
         # The guard flags a branch that bumps the pin (matched by `repo`) or edits an\n\
         # in-tree fork `paths` glob, against tickets declaring the same scope.\n\
         [external_scopes]\n\
         # \"sqlparser-fork\" = { repo = \"tomsanbear/sqlparser\", paths = [] }\n\
         \n\
         # Opt-in coupling cost for a `related` link. Default 0 = related stays\n\
         # invisible to tracks/next/lanes/why. A positive value is gated by --max-overlap.\n\
         [scheduler]\n\
         # related_weight = 0\n",
    );
    s
}

/// Resolve a body value from either an inline arg or a file (`-` reads stdin).
/// The CLI `body_op` arg-group guarantees at most one of these is set.
fn body_input(text: Option<&str>, file: Option<&str>) -> Result<Option<String>> {
    if let Some(t) = text {
        Ok(Some(t.to_string()))
    } else if let Some(path) = file {
        Ok(Some(read_text(path)?))
    } else {
        Ok(None)
    }
}

/// Normalize a comma-split arg list: trim each token, drop empties and duplicates.
/// (clap's `value_delimiter` splits on commas but keeps surrounding whitespace.)
fn norm_list(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let t = item.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn read_text(path: &str) -> Result<String> {
    if path == "-" {
        use std::io::Read;
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(Error::Io)?;
        Ok(s)
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Error::Invalid(format!("cannot read {path}: {e}")))
    }
}

/// `why` — explain whether two tickets can run in parallel, and if not, why.
pub fn why(repo: &Path, fmt: Format, args: &WhyArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let tickets = store.load_all()?;
    let related_weight =
        resolve_related_weight(store.config.scheduler.related_weight, args.related_weight)?;
    let w = schedule::why(&tickets, &args.a, &args.b, related_weight)?;
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "a": w.a,
            "b": w.b,
            "conflict": w.conflict,
            "shared_scopes": w.shared_scopes,
            "dependency_ordered": w.dependency_ordered,
            "related": w.related,
            "related_cost": w.related_cost,
        }))?,
        Format::Human => {
            if w.conflict {
                let mut reasons = Vec::new();
                if !w.shared_scopes.is_empty() {
                    reasons.push(format!("shared scope(s): {}", w.shared_scopes.join(", ")));
                }
                if w.dependency_ordered {
                    reasons.push("one depends on the other".to_string());
                }
                if w.related_cost > 0 {
                    reasons.push(format!("related (cost {})", w.related_cost));
                }
                println!(
                    "`{}` and `{}` cannot share a batch — {}.",
                    w.a,
                    w.b,
                    reasons.join("; ")
                );
            } else {
                println!(
                    "`{}` and `{}` do not conflict — they can run in parallel.",
                    w.a, w.b
                );
            }
        }
    }
    // Exit 6 on conflict so `why a b && ...` gates without parsing (output already printed).
    if w.conflict {
        Err(Error::Conflict(format!(
            "`{}` and `{}` cannot run in parallel",
            w.a, w.b
        )))
    } else {
        Ok(())
    }
}

/// `claim` — atomically take ownership of a ticket via the git-ref lock + lease.
pub fn claim(repo: &Path, fmt: Format, args: &ClaimArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let outcome = claim_core::claim(&store, &args.id, &args.agent, args.ttl, args.force)?;
    let ticket = store.load(&outcome.id)?;
    let board = store.load_all_lenient()?.0;
    let fired = load_fired(&store, &ticket, &board)?;
    emit_claim_event(&store, &outcome);
    print_claim(fmt, &outcome, &fired)
}

/// `ack` — record that fired watches have been reviewed.
pub fn ack(repo: &Path, fmt: Format, args: &AckArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let ticket = store.load(&args.id)?;
    let board = store.load_all_lenient()?.0;
    let fired = load_fired(&store, &ticket, &board)?;
    let receipts = store.acks(&args.id)?;
    let scope = match &args.ticket {
        Some(id) => AckScope::Subject(id.clone()),
        None => AckScope::All,
    };
    let plan = AckPlan::new(&fired, &receipts, &scope, &spec_hash(&ticket));
    if plan.caught_up {
        return emit_ack(fmt, args, false, &plan);
    }
    let receipt = watch::Ack::new(AckSpec {
        by: args.agent.clone(),
        against: plan.against.clone(),
        hash: plan.stored_hash.clone(),
        scope,
        note: args.note.clone().unwrap_or_default(),
    });
    store.add_ack(&args.id, &receipt)?;
    let _ = store.emit_event(
        "ack",
        &args.id,
        Some(&args.agent),
        json!({ "against": plan.against, "tickets": plan.tickets, "hash": plan.current_hash }),
    );
    emit_ack(fmt, args, true, &plan)
}

fn emit_ack(fmt: Format, args: &AckArgs, acked: bool, plan: &AckPlan) -> Result<()> {
    match fmt {
        Format::Json => {
            let tickets = if acked {
                plan.tickets.clone()
            } else {
                Vec::new()
            };
            print_json(&json!({
                "schema_version": 1,
                "id": args.id,
                "acked": acked,
                "by": args.agent,
                "against": plan.against,
                "hash": plan.current_hash,
                "tickets": tickets,
            }))
        }
        Format::Human => {
            let state = if acked {
                "caught up"
            } else {
                "already caught up"
            };
            println!("Acked `{}` ({state})", args.id);
            Ok(())
        }
    }
}

/// Emit the `claim` doorbell event, unless this was the holder renewing their own
/// claim — a renewal changes no ownership, so logging it only adds reclaim noise.
fn emit_claim_event(store: &Store, outcome: &claim_core::ClaimOutcome) {
    if outcome.renewed {
        return;
    }
    let _ = store.emit_event(
        "claim",
        &outcome.id,
        Some(&outcome.assignee),
        json!({ "stolen": outcome.stolen, "lease_expires_at": outcome.lease_expires_at }),
    );
}

/// Render a claim outcome (shared by `claim` and `next --claim`).
fn print_claim(
    fmt: Format,
    outcome: &claim_core::ClaimOutcome,
    fired: &[FiredWatch],
) -> Result<()> {
    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "id": outcome.id,
            "assignee": outcome.assignee,
            "lease_expires_at": outcome.lease_expires_at,
            "lease_id":outcome.lease_id,
            "stolen": outcome.stolen,
            "renewed": outcome.renewed,
            "default_shared_scopes_added": outcome.default_shared_scopes_added,
            "default_watch_added": outcome.default_watch_added,
            "needs_review": fired.iter().map(fired_watch_json).collect::<Vec<_>>(),
        })),
        Format::Human => {
            let note = if outcome.stolen {
                " (took over a prior claim)"
            } else if outcome.renewed {
                " (renewed)"
            } else {
                ""
            };
            println!("Claimed `{}` for `{}`{note}", outcome.id, outcome.assignee);
            if !outcome.default_shared_scopes_added.is_empty() {
                println!(
                    "  applied default shared scopes: {}",
                    outcome.default_shared_scopes_added.join(", ")
                );
            }
            if outcome.default_watch_added {
                println!("  applied default watches");
            }
            if !fired.is_empty() {
                println!();
                print_needs_review(fired, &outcome.id, Some(&outcome.assignee));
            }
            Ok(())
        }
    }
}

/// `release` — drop a claim and return the ticket to the ready pool.
pub fn release(repo: &Path, fmt: Format, args: &ReleaseArgs) -> Result<()> {
    let store = Store::open(repo)?;
    if let Some(id) = &args.if_lease {
        store.expect_lease(&store.load(&args.id)?, Some(id))?;
    }
    let released = claim_core::release(&store, &args.id, args.agent.as_deref(), args.force)?;
    if released {
        let _ = store.emit_event("release", &args.id, args.agent.as_deref(), Value::Null);
    }
    match fmt {
        Format::Json => {
            print_json(&json!({ "schema_version": 1, "id": args.id, "released": released }))
        }
        Format::Human => {
            if released {
                println!("Released `{}`", args.id);
            } else {
                println!("Ticket `{}` was not claimed (nothing to release)", args.id);
            }
            Ok(())
        }
    }
}

/// `claims` — who holds what: assignee, lease expiry, and live/expired state. With
/// `--all-branches`, also surfaces claims recorded on `<prefix>*` branch tips.
pub fn claims(repo: &Path, fmt: Format, output: OutputOverrides, args: &ClaimsArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let (mut tickets, warnings) = if args.all_branches {
        store.load_all_cross_branch(&args.prefix)?
    } else {
        store.load_all_lenient()?
    };
    let now = now_epoch();
    store.overlay_leases(&mut tickets)?;
    let claimed: Vec<&Ticket> = tickets.iter().filter(|t| t.assignee.is_some()).collect();
    let ids: Vec<String> = claimed.iter().map(|t| t.id.clone()).collect();
    let (comment_mode, query) =
        comment_policy(&store, output, CommentContext::Collection, &args.prefix);
    let comments = load_comments(&store, &ids, comment_mode, &query)?;
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = claimed
                .iter()
                .map(|t| {
                    let mut value = json!({
                        "id": t.id,
                        "assignee": t.assignee,
                        "lease_expires_at": t.lease_expires_at,
                        "live": t.lease_live(now),
                        "status": t.status.as_str(),
                    });
                    enrich_comment_json(&mut value, &t.id, &comments);
                    value
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "claims": rows,
                "warnings": warnings,
            }))
        }
        Format::Human => {
            if claimed.is_empty() {
                println!("(no active claims)");
            }
            buffered_stdout(|out| {
                for t in &claimed {
                    let lease = t.lease_expires_at.map_or_else(
                        || "no lease".to_string(),
                        |exp| {
                            let rel = humanize_epoch(exp, now);
                            if t.lease_live(now) {
                                format!("live, expires {rel}")
                            } else {
                                format!("expired {rel}")
                            }
                        },
                    );
                    writeln!(
                        out,
                        "{:<16} {:<28} {}",
                        t.assignee.as_deref().unwrap_or("?"),
                        lease,
                        format_args!("{}{}", t.id, comment_marker(&comments, &t.id))
                    )?;
                }
                Ok(())
            })?;
            for id in &ids {
                print_full_thread_if_any(&comments, id);
            }
            for w in &warnings {
                eprintln!("warning: skipped {w}");
            }
            Ok(())
        }
    }
}

/// `reconcile` — cross-check the board against git reality. Ticket status lives in
/// markdown with no link to whether the `<prefix><id>` work branch (or its worktree)
/// exists, so the board drifts both ways. This reports the drift so an orchestrator
/// can trust (or repair) the board before dispatching.
pub fn reconcile(repo: &Path, fmt: Format, args: &ReconcileArgs) -> Result<()> {
    let store = Store::open(repo)?;
    ensure_git_repo(repo)?;
    let (mut tickets, _warnings) = store.load_all_lenient()?;
    store.overlay_leases(&mut tickets)?;
    let ticket_ids: BTreeSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();

    let pattern = format!("refs/heads/{}*", args.prefix);
    let branch_ids: BTreeSet<String> = git_lines(
        repo,
        &["for-each-ref", "--format=%(refname:short)", &pattern],
    )?
    .iter()
    .map(|b| b.strip_prefix(&args.prefix).unwrap_or(b).to_string())
    .collect();
    let worktrees = worktree_branches(repo)?;
    let has_worktree = |id: &str| worktrees.contains(&format!("{}{id}", args.prefix));

    // A ticket is flipped to an open state (in-progress) at claim time, *before* its
    // agent creates the work branch — so an open-but-branchless ticket holding a live
    // claim lease is legitimately mid-dispatch, not drift. Suppress it while the lease
    // is live; once the lease expires (default 1h TTL) a genuinely abandoned dispatch
    // surfaces on the next reconcile. A manual `set --status in-progress` writes no
    // lease, so that (non-race-safe) path is still flagged.
    let now = now_epoch();
    let mut findings: Vec<Value> = Vec::new();
    for t in &tickets {
        let has_branch = branch_ids.contains(&t.id);
        if t.is_open() && !has_branch && !t.lease_live(now) {
            // Marked busy (an open state), but nothing is running and no live claim
            // explains it.
            findings.push(json!({
                "id": t.id,
                "issue": "in-progress-no-branch",
                "status": t.status,
                "branch": false,
                "worktree": false,
                "detail": "in an open state but no work branch and no live claim lease (abandoned dispatch, or a manual status set)",
            }));
        } else if t.is_dispatchable() && has_branch {
            // Live branch, but the board says the work hasn't started.
            findings.push(json!({
                "id": t.id,
                "issue": "branch-without-active-ticket",
                "status": t.status,
                "branch": true,
                "worktree": has_worktree(&t.id),
                "detail": "a work branch exists but the ticket is not in an open state (untracked in-flight work)",
            }));
        }
    }
    for id in &branch_ids {
        if !ticket_ids.contains(id.as_str()) {
            findings.push(json!({
                "id": id,
                "issue": "orphan-branch",
                "status": Value::Null,
                "branch": true,
                "worktree": has_worktree(id),
                "detail": "a work branch with no matching ticket",
            }));
        }
    }
    if let Some(since) = &args.since {
        let base = store.resolve_pin(since)?;
        let history = store.history()?;
        let recorded: BTreeSet<_> = history
            .values()
            .filter_map(|(_, run)| run.result.as_ref())
            .flat_map(|result| result.revisions.iter())
            .collect();
        let exclude = format!(":(exclude,literal){}", store.config.tickets_dir);
        for revision in git_lines(
            repo,
            &[
                "log",
                "--no-merges",
                "--format=%H",
                &format!("{base}..HEAD"),
                "--",
                ".",
                &exclude,
            ],
        )? {
            if !recorded.contains(&revision) {
                findings.push(json!({"id":revision,"issue":"unlinked-commit","revision":revision,"detail":"no execution receipt cites this non-ticket commit"}));
            }
        }
    }
    findings.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let ok = findings.is_empty();

    match fmt {
        Format::Json => {
            print_json(&json!({ "schema_version": 1, "ok": ok, "findings": findings }))?;
        }
        Format::Human => {
            if ok {
                println!("ok: board matches git ({}* branches)", args.prefix);
            } else {
                for f in &findings {
                    let wt = if f["worktree"] == json!(true) {
                        " [worktree]"
                    } else {
                        ""
                    };
                    println!(
                        "{} {}{wt}: {}",
                        f["issue"].as_str().unwrap_or(""),
                        f["id"].as_str().unwrap_or(""),
                        f["detail"].as_str().unwrap_or(""),
                    );
                }
            }
        }
    }
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{} reconcile finding(s) — the board does not match git",
            findings.len()
        )))
    }
}

/// `delete` — remove a ticket file (and its comments). git history preserves it.
pub fn delete(repo: &Path, fmt: Format, args: &DeleteArgs) -> Result<()> {
    let store = Store::open(repo)?;
    let path = store.path_for(&args.id);
    if !path.exists() {
        return Err(Error::NotFound(args.id.clone()));
    }
    let ticket = store.load(&args.id)?;
    store.check_owner(&ticket)?;
    if ticket.assignee.is_some() {
        return Err(Error::Conflict("release the claim before deleting".into()));
    }
    if store.execution_dir(&args.id).exists() {
        return Err(Error::Conflict(
            "ticket has execution history; close instead of deleting".into(),
        ));
    }
    // One journaled plan: ticket file + comments dir together (no half-delete).
    // Inbound deps/related are left dangling by design (lint reports them).
    let mut plan = MutationPlan::default();
    plan.mutations.push(PendingMutation::DeleteTicket {
        id: args.id.clone(),
    });
    let comments = store.comments_dir(&args.id);
    if comments.exists() {
        plan.mutations
            .push(PendingMutation::DeletePath { path: comments });
    }
    let acks = store.acks_dir(&args.id);
    if acks.exists() {
        plan.mutations
            .push(PendingMutation::DeletePath { path: acks });
    }
    store.commit(&plan)?;
    store.forget_lease(&args.id)?;
    match fmt {
        Format::Json => print_json(&json!({ "schema_version": 1, "id": args.id, "deleted": true })),
        Format::Human => {
            println!("Deleted `{}`", args.id);
            Ok(())
        }
    }
}

/// `rename` — change a ticket's id: create new + repoint edges + move comments +
/// delete old as one journaled MutationPlan (no dual-id residual on failure).
pub fn rename(repo: &Path, fmt: Format, args: &RenameArgs) -> Result<()> {
    let store = Store::open(repo)?;
    store::validate_slug(&args.new)?;
    if args.old == args.new {
        return Err(Error::Invalid("old and new ids are the same".into()));
    }
    let mut ticket = store.load(&args.old)?; // NotFound if missing
    store.check_owner(&ticket)?;
    if ticket.assignee.is_some() {
        return Err(Error::Conflict("release the claim before renaming".into()));
    }
    if store.path_for(&args.new).exists() {
        return Err(Error::Conflict(format!(
            "ticket `{}` already exists",
            args.new
        )));
    }
    if ticket.work.backlog.is_some() && ticket.work.rank_seed.is_none() {
        let mut work = ticket.work.clone();
        work.rank_seed = Some(ticket.id.clone());
        ticket.set_work(work)?;
    }
    ticket.set_id(&args.new)?;
    store.check_owner(&ticket)?;
    store.config.graph.validate_ticket(&ticket)?;
    let self_watch = ticket.watch.clone();
    for w in &self_watch {
        if w.of.as_ticket() == Some(args.old.as_str()) {
            ticket.remove_watch(&w.on, &w.of)?;
            ticket.add_watch(Watch::new(&w.on, WatchOf::parse(&args.new), &w.reason))?;
        }
    }
    let new_contents = ticket.render();

    // Repoint every ticket that referenced the old id — dependency *and* related
    // edges. Collect full post-image renders; commit applies them with backups.
    let mut repointed = Vec::new();
    let mut upserts: Vec<(String, String)> = Vec::new();
    for mut t in store.load_all()? {
        if t.id == args.old || t.id == args.new {
            continue;
        }
        let mut changed = false;
        if t.dependencies.iter().any(|d| d == &args.old) {
            t.remove_dependency(&args.old)?;
            t.add_dependency(&args.new)?;
            changed = true;
        }
        if t.related.iter().any(|r| r == &args.old) {
            t.remove_related(&args.old)?;
            t.add_related(&args.new)?;
            changed = true;
        }
        let mut work = t.work.clone();
        for l in &mut work.links {
            if l.target == args.old
                && l.revision.is_none()
                && store
                    .config
                    .graph
                    .relations
                    .get(&l.relation)
                    .is_some_and(|r| r.target == ticketsplease_core::work::Target::Ticket)
            {
                l.target.clone_from(&args.new);
                changed = true;
            }
        }
        t.set_work(work)?;
        let old_watch = t.watch.clone();
        for w in &old_watch {
            if w.of.as_ticket() == Some(args.old.as_str()) {
                t.remove_watch(&w.on, &w.of)?;
                t.add_watch(Watch::new(&w.on, WatchOf::parse(&args.new), &w.reason))?;
                changed = true;
            }
        }
        if changed {
            store.check_owner(&t)?;
            store.config.graph.validate_ticket(&t)?;
            upserts.push((t.id.clone(), t.render()));
            repointed.push(t.id.clone());
        }
    }

    let mut plan = MutationPlan::default();
    // 1. Create the new ticket file (O_EXCL).
    plan.mutations.push(PendingMutation::Create {
        id: args.new.clone(),
        contents: new_contents,
        outcome: CreateOutcome::Created,
    });
    plan.create_results
        .push((args.new.clone(), CreateOutcome::Created));
    // 2. Upsert repointed referrers.
    for (id, contents) in upserts {
        plan.mutations.push(PendingMutation::Upsert {
            id,
            contents,
            path: None,
        });
    }
    // 3. Move comments directory if present.
    let old_comments = store.comments_dir(&args.old);
    if old_comments.exists() {
        plan.mutations.push(PendingMutation::RenameDir {
            from: old_comments,
            to: store.comments_dir(&args.new),
        });
    }
    let runs = store.execution_dir(&args.old);
    if runs.exists() {
        plan.mutations.push(PendingMutation::RenameDir {
            from: runs,
            to: store.execution_dir(&args.new),
        });
    }
    let old_acks = store.acks_dir(&args.old);
    if old_acks.exists() {
        plan.mutations.push(PendingMutation::RenameDir {
            from: old_acks,
            to: store.acks_dir(&args.new),
        });
    }
    // 4. Delete the old ticket file last.
    plan.mutations.push(PendingMutation::DeleteTicket {
        id: args.old.clone(),
    });

    store.commit(&plan)?;
    store.forget_lease(&args.old)?;

    match fmt {
        Format::Json => print_json(&json!({
            "schema_version": 1,
            "old": args.old,
            "new": args.new,
            "repointed": repointed,
        })),
        Format::Human => {
            println!("Renamed `{}` -> `{}`", args.old, args.new);
            if !repointed.is_empty() {
                // "references", not "dependents": a ticket repointed only on its
                // `related` edge is not a dependent.
                println!("  repointed references: {}", repointed.join(", "));
            }
            Ok(())
        }
    }
}

/// Whether a failed `doctor` check fails the run. A failed advisory check only warns:
/// a stale global skill copy has no per-repo fix, and a scope glob that matches no
/// tracked file may name files that do not exist yet.
fn doctor_check_gates(name: &str) -> bool {
    !(name.starts_with("skill_") || name == "scope_coverage")
}

/// `doctor` — validate repository setup: config present, git repo with a commit,
/// scope globs compile, and the base ref resolves. Exits non-zero on any failure of a
/// gating check; advisory checks (see [`doctor_check_gates`]) only warn.
pub fn doctor(repo: &Path, fmt: Format) -> Result<()> {
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        checks.push((name.to_string(), ok, detail));
    };
    let mut coverage: Option<guard::ScopeCoverageReport> = None;

    // Config + scope globs depend on a loadable config.
    let config = Config::load(repo);
    match &config {
        Ok(cfg) => {
            check("config", true, format!("{CONFIG_FILE} loaded"));
            match guard::PathGlobMapper::new(cfg) {
                Ok(mapper) => {
                    check(
                        "scope_globs",
                        true,
                        format!("{} scope(s) compile", cfg.scopes.len()),
                    );
                    // A glob that compiles but matches no tracked file leaves a hole in
                    // guard's file-to-scope mapping. Outside a git repo there are no
                    // tracked files to match, so the check is skipped.
                    if ensure_git_repo(repo).is_ok() {
                        match guard::tracked_files(repo) {
                            Ok(files) => {
                                let report = mapper.coverage(&files);
                                for (scope, glob) in report.unmatched_globs() {
                                    check(
                                        "scope_coverage",
                                        false,
                                        format!(
                                            "scope `{scope}` glob `{glob}` matches no tracked file"
                                        ),
                                    );
                                }
                                coverage = Some(report);
                            }
                            Err(e) => check("scope_coverage", false, e.message()),
                        }
                    }
                }
                Err(e) => check("scope_globs", false, e.message()),
            }
            let base = &cfg.default_base;
            let base_ok = git_ref_exists(repo, base);
            check(
                "base_ref",
                base_ok,
                if base_ok {
                    format!("`{base}` resolves")
                } else {
                    format!("base ref `{base}` does not resolve")
                },
            );
        }
        Err(e) => {
            check("config", false, e.message());
            check("scope_globs", false, "skipped (no config)".to_string());
            check("base_ref", false, "skipped (no config)".to_string());
        }
    }

    let in_git = git_ref_exists(repo, "HEAD");
    check(
        "git_repo",
        in_git,
        if in_git {
            "git repo with at least one commit".to_string()
        } else {
            "not a git repo, or no commit yet (run `git init` + commit)".to_string()
        },
    );

    // Skill: the canonical copy should match this binary, and the project should link
    // to it (a real-dir/old copy or wrong link is stale — repair with `migrate`).
    let skill_current = skill::is_current();
    check(
        "skill_canonical",
        skill_current,
        if skill_current {
            format!("canonical skill is current ({})", skill::embedded_version())
        } else {
            format!(
                "canonical skill is {} (binary is {}); run `tkt skill sync`",
                skill::installed_version().unwrap_or_else(|| "absent".into()),
                skill::embedded_version()
            )
        },
    );
    let link_path = skill::project_path(repo, ".claude/skills");
    if link_path.exists() || std::fs::symlink_metadata(&link_path).is_ok() {
        let link_ok = skill::link_ok(repo, ".claude/skills");
        check(
            "skill_link",
            link_ok,
            if link_ok {
                "project skill links to the canonical copy".to_string()
            } else {
                "project skill is a stale copy / broken link; run `tkt migrate` or \
                 `tkt skill install`"
                    .to_string()
            },
        );
    }

    // Stranded multi-file transaction dirs (crash mid-commit). Recovery runs on the next
    // Store::open; surface them so operators know to re-run any command that opens the store.
    let txn_root = repo.join(ticketsplease_core::txn::TXN_ROOT);
    let stranded: Vec<String> = if txn_root.is_dir() {
        std::fs::read_dir(&txn_root)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().is_dir())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if stranded.is_empty() {
        check(
            "txn_clean",
            true,
            "no stranded multi-file transactions".to_string(),
        );
    } else {
        check(
            "txn_clean",
            false,
            format!(
                "stranded txn dir(s) under {}: {} (re-run any tkt command to recover, or inspect journal.json)",
                ticketsplease_core::txn::TXN_ROOT,
                stranded.join(", ")
            ),
        );
    }

    let ok = checks
        .iter()
        .filter(|(name, _, _)| doctor_check_gates(name))
        .all(|(_, c, _)| *c);
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = checks
                .iter()
                .map(|(name, c, detail)| {
                    json!({
                        "check": name,
                        "ok": c,
                        "gating": doctor_check_gates(name),
                        "detail": detail,
                    })
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "ok": ok,
                "checks": rows,
                "scope_coverage": coverage,
            }))?;
        }
        Format::Human => {
            for (name, c, detail) in &checks {
                let mark = match (*c, doctor_check_gates(name)) {
                    (true, _) => "✓",
                    (false, true) => "✗",
                    (false, false) => "!",
                };
                println!("{mark} {name}: {detail}");
            }
        }
    }
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid("setup checks failed".into()))
    }
}

/// Render comments as a nested thread: replies indented under their parent. An
/// orphan reply (its parent absent on this ref) renders at the top level.
fn print_comment_thread(comments: &[SourcedComment], now: u64, base_depth: usize) {
    let ids: BTreeSet<&str> = comments.iter().map(|c| c.comment.id.as_str()).collect();
    let mut children: BTreeMap<&str, Vec<&SourcedComment>> = BTreeMap::new();
    let mut roots: Vec<&SourcedComment> = Vec::new();
    for c in comments {
        match c.comment.reply_to.as_deref() {
            Some(parent) if ids.contains(parent) => {
                children.entry(parent).or_default().push(c);
            }
            _ => roots.push(c),
        }
    }
    for r in &roots {
        print_comment_node(r, base_depth, &children, now);
    }
}

fn print_comment_node(
    c: &SourcedComment,
    depth: usize,
    children: &BTreeMap<&str, Vec<&SourcedComment>>,
    now: u64,
) {
    let indent = "  ".repeat(depth);
    let when = c
        .comment
        .at
        .map(|a| format!(" · {}", humanize_epoch(a, now)))
        .unwrap_or_default();
    let origins = format!(" [{}]", c.sources.join(", "));
    println!(
        "{indent}— {}{when}{origins}:",
        c.comment.by.as_deref().unwrap_or("?")
    );
    for line in c.comment.body.lines() {
        println!("{indent}  {line}");
    }
    if let Some(kids) = children.get(c.comment.id.as_str()) {
        for k in kids {
            print_comment_node(k, depth + 1, children, now);
        }
    }
}

/// Current time in epoch seconds (for relative-time rendering).
fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A compact relative time for human output: `just now`, `5m ago`, `in 2h`, `3d ago`.
/// Both arguments are epoch seconds.
fn humanize_epoch(at: u64, now: u64) -> String {
    let future = at > now;
    let delta = if future { at - now } else { now - at };
    let mag = if delta < 60 {
        "<1m".to_string()
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3600)
    } else {
        format!("{}d", delta / 86_400)
    };
    if future {
        format!("in {mag}")
    } else if delta < 60 {
        "just now".to_string()
    } else {
        format!("{mag} ago")
    }
}

/// The conceptual model, for humans who haven't read the bundled skill.
const GUIDE: &str = "\
ticketsplease — conceptual guide

Tickets are markdown files with YAML frontmatter under your tickets dir. Each has an
id, status (todo/ready/in-progress/blocked/review/done), priority (p0..p3),
dependencies, and scopes.

Scopes are abstract names you map to path globs in ticketsplease.toml ([scopes]).
A ticket declares exclusive or shared access intent; scheduling turns that metadata,
overlap policy, and claim leases into a recommendation for the agent to judge.

ready    — tickets whose dependencies are all done (the dispatchable queue).
tracks   — recommends parallel batches and reports live/stale claim overlaps in JSON.
           `--ignore-claims` requests the unfiltered view without hiding context.
next     — the highest-impact ready pick(s), scored by
           1000 x priority + 10 x critical-path length + count of tickets it unblocks.
           `--parallel N` returns N scope-disjoint picks; `--claim --as <w>` claims one.
why a b  — explains whether two tickets can run in parallel.

guard <branch> — diffs the branch against a base, maps changed files to scopes, and
           fails (exit 6) if the branch touches undeclared scopes. Declared-area
           overlaps are reported as non-failing warnings unless explicitly gated.

claim/release/claims — a shared lease coordinates worktrees of one clone, not
           separate clones. Use --if-lease on completion to reject stale callbacks.
rank     — move a ticket within a named backlog; pass --backlog on dispatch.
refs / impact — trace incoming references or changed sources, not approvals.
execution — start, finish and list portable attempts independently of ticket status.

watches + ack — a ticket may declare frontmatter `watch` entries (`on`/`of`/`reason`).
           When a matching event fires, `claim`/`show` list it under needs review
           (exit 0). Drain it with `show` + `set`/`close`/`ack --as` before coding.
           Unrelated to `tkt watch <id> --until` (poll until a status).

Exit codes: 0 ok · 3 invalid · 4 not-found · 5 cycle · 6 conflict · 7 timeout.
JSON: every command supports --format json (schema_version 1; guard uses 2).

The bundled Claude skill (installed by `tkt init`) has the full workflow guide.";

/// `states` — list the effective workflow state registry (names + categories + roles).
pub fn states(repo: &Path, fmt: Format) -> Result<()> {
    let store = Store::open(repo)?;
    let registry = store.config.state_registry();
    match fmt {
        Format::Json => {
            let rows: Vec<Value> = registry
                .iter_ordered()
                .map(|(name, c)| {
                    json!({
                        "name": name,
                        "category": c.category.as_str(),
                        "terminal": c.is_terminal(),
                        "satisfies_dependents": c.completes_dependencies(),
                    })
                })
                .collect();
            print_json(&json!({
                "schema_version": 1,
                "states": rows,
                "default": registry.default_state(),
                "primary_open": registry.primary_open(),
                "primary_dropped": registry.primary_dropped(),
                "custom": !store.config.workflow.states.is_empty(),
            }))
        }
        Format::Human => {
            let source = if store.config.workflow.states.is_empty() {
                "built-in defaults"
            } else {
                "ticketsplease.toml [workflow.states]"
            };
            println!("workflow states ({source}):");
            for (name, c) in registry.iter_ordered() {
                let note = if c.is_terminal() {
                    if c.completes_dependencies() {
                        "  (satisfies dependents)"
                    } else {
                        "  (does NOT satisfy dependents)"
                    }
                } else {
                    ""
                };
                println!("  {:<14} {}{note}", name, c.category.as_str());
            }
            Ok(())
        }
    }
}

/// `guide` — print the conceptual model (scopes, tracks, scoring, guard, claims).
pub fn guide(fmt: Format) -> Result<()> {
    match fmt {
        Format::Json => print_json(&json!({ "schema_version": 1, "guide": GUIDE })),
        Format::Human => {
            println!("{GUIDE}");
            Ok(())
        }
    }
}

/// Branch short-names that currently have a git worktree checked out.
fn worktree_branches(repo: &Path) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for line in git_lines(repo, &["worktree", "list", "--porcelain"])? {
        if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            out.insert(branch.to_string());
        }
    }
    Ok(out)
}

/// Whether a git ref (or `HEAD`) resolves in `repo`.
fn git_ref_exists(repo: &Path, git_ref: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", git_ref])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ticket_summary(ticket: &Ticket) -> Value {
    let mut row = json!({
        "id": ticket.id,
        "title": ticket.title,
        "status": ticket.status.as_str(),
        "priority": ticket.priority.as_str(),
        "scopes": ticket.scopes,
        "shared_scopes": ticket.shared_scopes,
        "paths": ticket.paths,
        "dependencies": ticket.dependencies,
        "related": ticket.related,
        "tags": ticket.tags,
        "watch": ticket.watch.iter().map(|w| json!({
            "on": w.on, "of": w.of, "reason": w.reason,
        })).collect::<Vec<_>>(),
    });
    crate::work::annotate(&mut row, ticket);
    row
}

fn auto_claim_frontier<'t>(
    tickets: &'t [Ticket],
    candidates: &[&'t Ticket],
    overlap: schedule::Overlap<'_>,
    ignore_claims: bool,
) -> schedule::ClaimAwareFrontier<'t> {
    let (live, stale) = schedule::classify_claims(tickets, now_epoch());
    let active: Vec<(&Ticket, schedule::ClaimLeaseState)> = live
        .into_iter()
        .map(|t| (t, schedule::ClaimLeaseState::Live))
        .collect();
    schedule::claim_aware_frontier(
        candidates,
        &active,
        &stale,
        schedule::ClaimFrontierOptions {
            overlap,
            ignore_claims,
        },
    )
}

fn claim_context_json(context: &schedule::ClaimAwareFrontier<'_>) -> (Vec<Value>, Vec<Value>) {
    let overlaps = context
        .claim_overlaps
        .iter()
        .map(|entry| {
            let claims: Vec<Value> = entry
                .claims
                .iter()
                .map(|claim| {
                    json!({
                        "ticket": claim.claim.id,
                        "assignee": claim.claim.assignee,
                        "lease_expires_at": claim.claim.lease_expires_at,
                        "lease_state": claim.lease_state.as_str(),
                        "scopes": claim.scopes,
                        "cost": claim.cost,
                        "exceeds_budget": claim.exceeds_budget,
                    })
                })
                .collect();
            json!({
                "candidate": ticket_summary(entry.candidate),
                "claims": claims,
                "excluded_from_recommended_front": entry.excluded_from_recommended_front,
            })
        })
        .collect();
    let stale = context
        .stale_claims
        .iter()
        .map(|ticket| {
            let mut value = ticket_summary(ticket);
            value["assignee"] = json!(ticket.assignee);
            value["lease_expires_at"] = json!(ticket.lease_expires_at);
            value
        })
        .collect();
    (overlaps, stale)
}

fn print_claim_context(context: &schedule::ClaimAwareFrontier<'_>) {
    if !context.claim_overlaps.is_empty() {
        println!("claim overlaps (review before dispatch):");
        for entry in &context.claim_overlaps {
            for claim in &entry.claims {
                let disposition = if entry.excluded_from_recommended_front {
                    "not in recommended front"
                } else {
                    "retained in recommended front"
                };
                let on = if claim.scopes.is_empty() {
                    "related".to_string()
                } else {
                    claim.scopes.join(", ")
                };
                println!(
                    "  {} ~ {}  {} lease, cost {} on {on} ({disposition})",
                    entry.candidate.id,
                    claim.claim.id,
                    claim.lease_state.as_str(),
                    claim.cost,
                );
            }
        }
    }
    if !context.stale_claims.is_empty() {
        let ids: Vec<&str> = context.stale_claims.iter().map(|t| t.id.as_str()).collect();
        println!("stale claims to review: {}", ids.join(", "));
    }
}

fn ticket_json(ticket: &Ticket) -> Value {
    json!({
        "schema_version": 1,
        "id": ticket.id,
        "title": ticket.title,
        "status": ticket.status.as_str(),
        "priority": ticket.priority.as_str(),
        "dependencies": ticket.dependencies,
        "related": ticket.related,
        "scopes": ticket.scopes,
        "shared_scopes": ticket.shared_scopes,
        "paths": ticket.paths,
        "tags": ticket.tags,
        "assignee": ticket.assignee,
        "lease_expires_at": ticket.lease_expires_at,
        "lease_id": ticket.lease_id,
        "body": ticket.body(),
        "closed_reason": ticket.closed_reason.map(|r| r.as_str()),
        "closed_note": ticket.closed_note,
        "watch": ticket.watch.iter().map(|w| json!({
            "on": w.on, "of": w.of, "reason": w.reason,
        })).collect::<Vec<_>>(),
    })
}
