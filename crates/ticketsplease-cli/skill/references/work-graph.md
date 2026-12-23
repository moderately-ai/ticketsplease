# Ranked backlogs, records and execution history

Use these commands when the project needs independent ordering, typed fields, links to evidence or durable handoffs. Inspect `ticketsplease.toml` before choosing names. These tables are optional. Existing priority-only boards need no migration. Don't add a project schema just to answer a read-only question.

## Minimal example

```toml
[backlogs.product]
dispatch = false
[backlogs.engineering]

[kinds.feature]
backlog = "product"
[kinds.task]
backlog = "engineering"

[fields.risk]
type = "enum"
values = ["low", "high"]
kinds = ["task"]
required_in = ["in-progress"]
[fields.proof]
type = "string"
required_in = ["done"]

[relations.implements]
target = "ticket"
[relations.cites]
target = "file"
[relations.assessed-by]
target = "record"
```

```sh
tkt create --kind feature --id export --title 'Export a report' --status blocked
tkt create --kind task --id reader --title 'Read rows' --field risk=low
tkt create --kind task --id writer --title 'Write rows' --field risk=high
tkt link writer --relation implements --target export
tkt link reader --relation implements --target export
tkt rank writer --before reader --as lead --reason 'Verify the format first'
tkt list --backlog engineering --where 'kind:task AND field.risk:high'
tkt rollup --for export --relation implements --format json
tkt tracks --backlog engineering --format json
```

Use a real scope on each code change. A named link does **not** block work or confer authorization. If the example implementation must wait for a decision, park it or add a real prerequisite before dispatch. `dispatch = false` excludes a whole backlog from automatic picks and direct claims without preventing updates or review. `rollup.parked` lists parked states separately from dependency-blocked tickets. With custom states explicitly set `satisfies_dependents = false` on dropped terminal states.

## Order and fields

- `rank ID (--before ID | --after ID | --top | --bottom) --as NAME --reason TEXT [--dry-run]` moves only that ticket, including when blocked. `position` is an opaque ordering key, not a score. A move records who, why, when and where in `show --format json` → `rank_history`. Initial order is by slug. Independent moves in different files can merge; review competing moves of the same item as a Git conflict. Don't hand-edit ordering keys.
- `list`, `rollup`, `ready`, `next`, `tracks` and `lanes` take `--backlog NAME`. Use it to choose which queue to work from. Without it, named queues are grouped by name before unranked tickets. Within a queue, position takes precedence over the legacy priority score. Dependencies and active scope claims are checked across the board. The scheduler excludes tickets missing required claim fields. Check `rollup.incomplete` for their IDs and `missing_fields`.
- Declaring kinds requires one on each ticket. Use `create` or `set` with `--kind`, `--backlog`, repeated `--field NAME=VALUE` or `set --remove-field NAME`. A kind bound to a backlog selects it automatically. Supported types: `string`, `enum` (declare `values`), `number`, `integer`, `boolean` (`true` or `false`). Restrict applicability with `kinds` and require values at exact states with `required_in`. Set the evidence and status together, e.g. `tkt set writer --field 'proof=checks/42' --status done`. `--force` doesn't waive required fields. A populated field does not verify its own truth.
- Batch entries accept `kind`, `backlog`, a typed `fields` object and `links` objects with `relation`, `target` and optional `revision`. For Git pins use the full commit ID in a batch. Managed values live under `tkt:` in ticket frontmatter. Use `kind:`, `backlog:`, `field.NAME:` and `link.NAME:` in filters or saved views. `show` JSON includes `body`, with `fields`, `links`, `kind` and rank information when present. Run `lint` after hand edits.

## Links and impact

```sh
tkt link writer --relation cites --target 'docs/format.md#csv'
tkt link writer --relation cites --target 'docs/format.md#csv' --revision HEAD
tkt link writer --relation assessed-by --target run-123 --revision v2
tkt refs docs/format.md --recursive --format json
tkt impact --since main --format json
```

`ticket` and `file` links can follow live targets or pin a Git revision. The CLI resolves a pin to a commit, never silently falls back to live state. File checks verify the repository path, not the meaning or existence of a fragment. `record` is opaque: no external fetch, access check or verification of its version. `link --remove` needs the same target, relation and pin. Renaming a ticket updates inbound live ticket links, not historical pins. `graph` shows the extra edges separately from dependencies.

`refs TARGET [--relation NAME] [--revision EXACT | --live] [--recursive]` returns `references` with `from`, `depth`, `target`, `relation` and any `revision`. `rollup --for TARGET [--relation NAME] [--recursive]` counts distinct live referrers, not the target's own status. Recursive traversal follows incoming ticket edges, including `related` and `depends-on`, after filtering the first hop. `impact --since REF` finds candidates from the diff of tracked paths against the working tree, including pinned references. Check whether the change actually affects the conclusion before filing work. Never update a pin just to clear a finding.

## Attempts and missing evidence

```sh
tkt execution start writer --as builder --assignment 'Check CSV export' --format json
# Use executions[0].id as RUN. A child can be on another ticket.
tkt execution start reader --as reviewer --assignment 'Inspect row order' --parent "$RUN"
tkt execution finish "$CHILD" --outcome succeeded --summary 'Order verified' --evidence 'test:row-order'
tkt execution finish "$RUN" --outcome succeeded --summary 'Export verified' --revision HEAD --usage tokens=180
tkt execution list --tree "$RUN" --format json
tkt reconcile --since main --format json
```

- Each `start` creates an attempt; it does not launch work, claim or close a ticket. Optional `--model` and `--harness` identify the route. The parent receipt must be visible in the checkout. `list` filters include `--actor`, `--ticket`, `--tree` and `--running`. All execution commands return an `executions` array. Commit `<tickets_dir>/<ticket>.executions/*.json` with the work. Keep private transcripts and credentials out of the repository.
- `finish` outcomes: `succeeded`, `failed`, `interrupted`, `blocked`, `cancelled`. Record repeatable `--evidence`, `--decision`, `--follow-up`, `--revision` and `--usage NAME=NUMBER` as applicable. Use immutable revision IDs for retried finishes. Same result is idempotent; different result conflicts. Record a fresh attempt for retries. Finish the attempt before closing or releasing a claimed ticket. Renames move receipts. Close tickets with history instead of deleting them.
- `reconcile --since BASE` adds `unlinked-commit` findings for non-merge commits in `BASE..HEAD` touching files outside the tickets directory without a cited execution revision. A receipt is not proof of delivery. Check the actual diff and results. Local events are not a substitute for committed receipts.
- `guard --require-coverage` or `[guard] require_coverage = true` fails on unmapped paths (exit 6; JSON `uncovered` and `coverage_failure`). This is independent of collision policy, explicit `paths` and transitive filtering. Otherwise unmapped paths remain warnings.
