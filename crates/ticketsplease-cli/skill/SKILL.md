---
name: ticketsplease
description: Use when coordinating work in a Ticketsplease repository, including managing Git-native tickets, ranking backlogs, tracing evidence and dependencies, recording executions, selecting parallel work, reviewing claims or guarding a branch. Look for ticketsplease.toml and the configured tickets directory even if the user does not name tkt.
allowed-tools: Bash, Read, Write, Grep, Glob
---

# ticketsplease — git-native parallel-work ticketing

ticketsplease (CLI `ticketsplease`, short alias `tkt`) manages development work as **git-versioned markdown tickets** and computes conflict-aware parallel-work recommendations from declared scope and claim context. Tickets are plain markdown + YAML frontmatter under `tickets/`; **scopes** (abstract area names like `core` or `query/planner`) are defined in `ticketsplease.toml` and map to file globs — and, for Rust repos, to crates.

## Why this exists

ticketsplease helps agents reason about the parallel-work failure mode in two places. `tracks` recommends batches from declared scopes, overlap policy, and current claim leases while retaining structured context for agent judgment. `guard` checks a branch's *actual* diff against its ticket's declared scope. For Rust repos the guard maps the diff through the cargo crate graph, so a change to a leaf crate is also checked against everything that depends on it.

## The contract — rely on this, not on prose

- Every command takes `--format json` for a stable, versioned payload. Human-readable text is the default; **pass `--format json` whenever you parse output.**
- **Exit codes are the API.** Gate on them:

  | code | meaning |
  |------|---------|
  | 0 | ok |
  | 2 | usage error (bad flags) |
  | 3 | invalid / dirty (malformed ticket, failed lint) |
  | 4 | ticket not found |
  | 5 | dependency cycle |
  | 6 | **conflict** — guard found a scope escape (under-declaration), or a declared-area overlap when overlaps are gated (`--strict` / `[guard] gate_collisions`); also a lost claim race, a held-claim release, or a `why` conflict. By default a plain overlap is a non-failing **WARN** (exit 0), not a 6. |
  | 7 | **timeout** — `tkt watch <id> --until` / `events --watch` gave up after `--timeout` seconds. |

- Output is deterministic (sorted, no timestamps) — safe to diff and cache.
- Every command accepts `--repo <path>` (default the current directory). Operations are fully offline and atomic.

## Setup

Locate the binary (`ticketsplease` or `tkt` on `PATH`; if neither is present, tell the user how they installed it or ask). Confirm the repo is initialized — there is a `ticketsplease.toml` at its root. If not:

```sh
ticketsplease init        # scaffolds tickets/ + ticketsplease.toml; links the skill into .claude/skills (a git-ignored symlink to the canonical per-user copy)
ticketsplease guide       # the conceptual model in one screen (scopes, tracks, scoring, guard, claims)
ticketsplease doctor      # verify setup: config, git repo + commit, scope globs (warns per glob matching no tracked file), base ref, skill freshness
```

After upgrading the binary, the installer refreshes the canonical skill; if `doctor` flags it as stale, run `ticketsplease skill sync` (and `ticketsplease migrate` to repair a project link). See `references/commands.md` → `skill`.

**Maintenance advisories are human-only — you will never see them.** In an interactive human session the CLI may print a stderr hint after a command (an update is available, the repo drifted → `migrate`, the board has lint findings). They are gated off for every non-interactive caller — `--format json`, no TTY, or `CI` set — so they never touch your stdout or the JSON contract, and `TICKETSPLEASE_NO_ADVISORIES=1` disables them entirely. Config + opt-in auto-repair (`[maintenance]`, `--auto-doctor`): `references/commands.md` → `maintenance advisories`.

Then edit `ticketsplease.toml`: define `[scopes]` (name → globs) for the areas of the codebase. For additive areas every worker edits, `[defaults] shared_scopes = ["project/tickets"]` makes `create` declare them and `claim` backfill older tickets; an explicit exclusive claim wins. Optional `[defaults].watch` is written the same way; `watch: []` or `create --no-watch` opts out. For a Rust repo, set `[language] backend = "rust"` and map `[scope_crates]` (scope → crate) so the guard can expand reverse-dependents. Use `[external_scopes]` (name → `{ repo, paths }`) to name a forked dependency pinned via `git = … rev = …` so the guard flags a branch that bumps its pin.

## Ranked work and evidence

When the project config declares backlogs, kinds, fields or relations, or when recording attempts, tracing changed sources or checking for unlinked commits, read [the work graph reference](references/work-graph.md). Use `--backlog NAME` to plan and dispatch within a ranked queue. A link to a product ticket is not a scheduling prerequisite. Keep approval and evidence checks separate from graph traversal.

## The orchestration loop (dispatching parallel work)

1. **Get the recommended dispatch front and its context:**
   ```sh
   ticketsplease tracks --format json
   ```
   Start with `batches[0]`, then inspect `claim_overlaps` and `stale_claims`. In each overlap entry, `candidate` is the ready ticket being evaluated and `claims[].ticket` is the already-started work affecting it. A candidate omitted from the recommended front has `excluded_from_recommended_front: true` because a live overlap exceeded the current budget; a stale lease is advisory and does not remove it. Use `claims`, `reconcile`, branch state, or `why` when the context is ambiguous. `--ignore-claims` restores candidates that live claims filtered out while preserving the facts—use it only after making that judgment. Scope metadata is a partitioning signal, not a guarantee against semantic conflicts.

2. **Per worker, claim the ticket first** — the atomic hand-off that stops two workers grabbing the same one:
   ```sh
   ticketsplease claim <id> --as <worker-id> --format json   # exit 6 → already claimed, pick another
   ```
   Claim in the worker's checkout or commit the claim before branching from it. A scheduling view can show a sibling's lease without putting it in your ticket file. For automated callbacks pass the returned `lease_id` to `set`, `close` or `release` as `--if-lease ID`; a stale callback must stop and refresh. Shared leases cover linked worktrees of one clone, not independent clones. The claim is race-safe and lease-backed (exactly one of N racers wins; the rest get exit 6; a crashed worker's ticket becomes reclaimable), refuses a ticket whose dependencies aren't all done, and flips it to in-progress. Read `default_shared_scopes_added` to see whether repository defaults expanded the ticket's additive declarations. If `needs_review` is a non-empty array, **do not start implementing**: for each item read `reason` and `ticketsplease show <item.ticket> --format json`, then either rewrite this ticket (`set` / `close`) or record that it still holds (`ticketsplease ack <id> --as <worker-id>`). tkt never interprets `reason` and never runs an action from a watch. On a clean claim with empty `needs_review`, branch with the ticket id in the name (e.g. `tkt/<id>`) and work only inside its declared scope. `next --claim --as <worker>` collapses recommend-then-claim into one atomic call; `claims` shows who holds what; `claim --force` steals a live lease.

3. **Before merging, guard the branch:**
   ```sh
   ticketsplease guard tkt/<id> --format json   # exit 6 → do not merge
   ```
   - Exit `0` → the diff clears this **pre-merge filter**. Inspect `uncovered` for files outside the scope map unless completeness is enforced by `--require-coverage`. Read `severity`: `ok` = no overlap; `warn` = a declared-area overlap with an open ticket was reported but does **not** gate (the expected state under parallel dispatch — glance at `collisions` and coordinate only if a sibling truly rewrites the same area). This is a partitioning check, not a substitute for your normal build/test gate — disjoint branches can still conflict semantically.
   - Exit `6` → a **CONFLICT**: a scope escape (`under_declared` — scopes whose files the branch edited but that fall outside its declared area; file-authoritative), or — only when you opt in with `--strict` / `[guard] gate_collisions` — a gated `collisions` overlap (each tagged `direct` = a real overlap, `transitive` = reverse-dep-only, or `shared` = both additive and non-gating). Fix an escape with `set --add-scope <scope>` (the guard's note prints the exact command) or add the file to `paths`; coordinate on a gated overlap; then re-guard. Under `--strict`, `guard --ignore-transitive` waves a transitive-only overlap back through. See `references/parallel-workflow.md` for the resolution playbook and the `--direct-only` flag.

4. **Finish, release, or close.** `claim` already set the ticket in-progress; on completion move it forward with `ticketsplease set <id> --status review|done` (a terminal status — `done` or `closed` — clears the claim). If you're stepping away but the work still stands, `ticketsplease release <id> --as <worker-id>` drops the claim and restores the pre-claim status (keeping any progress you'd advanced to). If the work itself should *not* be done — won't-do, duplicate, obsolete, superseded — `ticketsplease close <id> --reason <r> [--note <t>]` terminates it without completing: unlike `done` it does **not** satisfy dependents (they become *orphaned*, surfaced for re-pointing rather than silently unblocked), and `ticketsplease reopen <id>` undoes it. Renew a long-running claim by re-running `claim` (it extends your lease; a renewal logs no duplicate event).

5. **Observe and coordinate in flight.** Workers advance status and leave notes on their own `tkt/<id>` branches; from `main` you watch the shared activity log without a checkout:
   ```sh
   ticketsplease events --watch --since <cursor> --format json   # wake on the next status/claim/comment/ack/release, across all tickets
   ticketsplease comment add <id> --as <worker> --body-file -     # leave a durable note (e.g. a blocked-reason)
   ```
   Events are `.git` refs, so they're visible the instant they're written — no commit needed — and `comment add` rings the same doorbell. Comments are append-only files (one per comment), conflict-free under concurrent authors. `tkt show <id>` folds in the worktree plus matching `tkt/<id>` thread by default; collection JSON carries `comment_count`, so always inspect it before dispatch/review. Use `--comment-source` or exact `--ref` when provenance matters. See `references/parallel-workflow.md` for the full observe/coordinate loop.

For a single highest-leverage pick instead of a whole batch:
```sh
ticketsplease next --format json               # one ticket
ticketsplease next --parallel 4 --format json  # recommended picks + claim context
```

## Picking and inspecting work

- `ticketsplease ready` — dependency-satisfied, dispatchable tickets in rank order for named backlogs or priority order otherwise. Check `rollup` for missing claim fields and parked work. A dependency that was `closed` (terminated without completing) rather than done does *not* satisfy — the dependent is left **orphaned** (surfaced by `rollup`/`lint`, never silently dispatched), so re-point, waive, or close it.
- `ticketsplease tracks [--max-overlap K] [--width] [--ignore-claims]` — recommended batches plus live/stale claim context; `--width` is the additional recommended capacity. Overlap tuning: see **Access intent & overlap** below.
- `ticketsplease lanes [--parallel N] [--ignore-claims]` — ordered queues from the same claim-aware front, with a merge order. Use when you want a full N-worker plan, not just the immediate front.
- `ticketsplease why <a> <b>` — explain whether two tickets can co-run, and if not, the exact reason (a shared exclusive scope, a dependency, or — when `[scheduler].related_weight` is positive — a related link). Use it when the scheduler's grouping is surprising.
- `ticketsplease next [--parallel N] [--max-overlap K] [--running ids] [--ignore-claims]` — scored recommendation(s) plus claim context; `--running` supplies explicit work, while `--ignore-claims` requests an unfiltered automatic view. `--claim --as <w>` claims one atomically. (Flag semantics: `references/commands.md`.)
- `ticketsplease list [--status <s>] [--where '<expr>']` — list/filter tickets. `--where` is a boolean expression: `field:value` joined by `AND`/`OR`/`NOT` with parens (fields: status priority tag scope assignee id dep related reason kind backlog field.NAME link.NAME), e.g. `--where 'tag:epic AND NOT status:done'` or `--where 'status:closed AND reason:duplicate'`. `ticketsplease view save <name> '<expr>'` stores one as a reusable view (then `list --view <name>`). `ticketsplease show <id>`.
- `ticketsplease rollup [--tag <t> | --where <e> | --view <v>]` — an initiative's dashboard: status & priority counts, % done (plus a `closed` count), the ready frontier, the blocked set (each with its unmet deps), and any tickets **orphaned** by a closed dependency. The one-call "where does this epic stand and what's next in it".
- `ticketsplease states` — the workflow's states and their engine **category** (dispatchable/open/parked/terminal). A repo keeps the built-in states unless it declares `[workflow.states]`; custom states are named freely but pin to a category the scheduler/guard/rollup reason about (see `references/commands.md`).
- `ticketsplease graph [--tag <t>] [--dot]` and `ticketsplease path <id>` — export the dependency DAG (JSON, or Graphviz with `--dot`) and the critical prerequisite path (longest dependency chain) to a ticket.
- `ticketsplease reconcile` — cross-check the board against git (tkt/* branches + worktrees): flags in-progress tickets with no branch (stale-busy) and live branches whose ticket is still dispatchable (stale-idle), plus orphan branches. Exit 3 on drift. Run it before a dispatch round so the board can be trusted.
- `ticketsplease run <name> [--arg k=v]` — run a **recipe**: a named, typed, parameterized procedure over these same subcommands (e.g. `run supersede --arg id=X --arg with=A,B` re-points X's dependents onto A,B and closes X). Recipes live in `[recipe.<name>]` or `.ticketsplease/recipes/*.toml` (seeded by `init`); `run --list` shows them, `--describe` prints a recipe's typed inputs, `--dry-run` previews the steps. Distinct from `[workflow]` (the state machine); invoked, never triggered. Details: `references/commands.md`.

## Access intent & overlap (tuning parallelism)

Claim a scope in one of two modes so you needn't single-thread on benign clashes: `scopes` is an **exclusive** (rewrite) claim, `shared_scopes` is a **shared/additive** (append/extend) one. Two shared claims have zero conflict cost; an exclusive claim adds cost. `--max-overlap K` on `tracks`/`next`/`lanes` sets the per-pair budget. Live claim overlaps beyond it are omitted from the recommended front but remain in `claim_overlaps`; stale claims remain advisory. `--ignore-claims` keeps every dependency-ready candidate while preserving that context.

**Batching keys on scope names, never on `paths`.** The scheduler — `tracks`, `why`, `lanes`, `next` — reasons about `scopes`/`shared_scopes`, plus an opt-in `related` cost. The `paths` field is read *only* by `guard` (as an under-declaration allowance); it looks like a file-intent declaration but does not feed the conflict math. A ticket that declares `paths` but no scopes is therefore **invisible to batching** and will be co-scheduled with work that rewrites the same files — so always give a ticket a `scope`, not just `paths`. `lint` flags the omission as `paths-without-scopes`.

`related` never gates `ready` and is never cycle-checked. With the default `[scheduler] related_weight = 0` it is also ignored by `tracks`/`next`/`lanes`/`why` (queryable and graphable only). Set `related_weight` to a positive integer to add that cost to each related pair; `--max-overlap` then treats it like a scope weight. `--related-weight N` overrides the config for one invocation.

For the full tuning playbook — scope weights (`[scope_policy]`), related coupling, the escape hatches, sequencing conflicts with `lanes`, and how the guard honours all of it — read `references/parallel-workflow.md`.

## Creating and editing tickets

```sh
ticketsplease create --title "Add vector index" --priority p1 \
  --scope query/planner --shared-scope changelog --depends-on build-index-trait --related design-doc --template default
ticketsplease create --from backlog.toml    # batch from JSON/TOML (- = stdin); transactional (no partial creates); dry-run shows final ids
ticketsplease set <id> --status in-progress --add-scope core --add-dependency other
ticketsplease set <id> --add-watch done:dependencies --watch-reason "Assumes the dep's API; rewrite if it moved"
ticketsplease ack <id> --as <worker-id>     # caught up on fired watches; do not pass event ids
# additive aliases: --scope/--scopes, --shared-scope/--shared-scopes, --tag/--tags, --related
# changing a scope's mode is explicit: add the new mode and remove the old one
ticketsplease set --where 'tag:epic' --add-tag ready-soon   # bulk-edit every match (field edits only, not title/body)
ticketsplease link <id> (--depends-on <o> | --related <o>)  # depends-on cycle → exit 5; related is non-blocking, never cycle-checked
ticketsplease rename <old> <new>            # moves the file, rewrites the id, repoints references (dependency + related edges)
ticketsplease delete <id>                   # remove a ticket (git keeps history)
ticketsplease lint        # validate schema, scope refs, links, and cycles (exit 3 / 5 on problems)
```

`dependencies` block scheduling; `related` is a soft, non-blocking "see also" (queryable via `--where related:x`, never cycle-checked, ignored by `ready`). `tracks`/`next`/`lanes` ignore it unless `[scheduler].related_weight` is positive. `--template <name>` scaffolds the body from `.ticketsplease/templates/<name>.md` (seeded by `init`). Add `--dry-run` to `create`/`set` to preview without writing. Edits are **round-trip-safe**: ticketsplease rewrites only the field it changes and leaves everything else — custom frontmatter keys, comments, key order, and the markdown body — byte-for-byte. You can also hand-edit ticket files directly; they are just markdown.

For the full frontmatter schema and per-field semantics, see `references/commands.md`. One safety rule: claiming manages `assignee`, `lease_id` and `lease_expires_at` (epoch seconds) — leave those to `claim`/`release` rather than hand-editing them.

## Deeper references

- **`references/commands.md`** — read when you need exact flag syntax, JSON key names, or a command's per-exit-code behaviour.
- **`references/parallel-workflow.md`** — read when setting up a multi-worker fan-out, tuning how much parallelism to allow (`--max-overlap`, `[scope_policy]`, `lanes`, escape hatches), authoring/organizing an initiative (batch create, tag, `rollup`, `graph`), diagnosing a guard failure, or handling cross-clone propagation.
