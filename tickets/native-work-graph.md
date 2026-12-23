---
id: native-work-graph
title: Support ranked work graphs and reliable parallel dispatch
status: in-progress
priority: p2
dependencies: []
related: [guard-quoted-nonascii-paths]
scopes: [core, cli, docs, skill]
shared_scopes: []
paths: [tickets/**, Cargo.toml, Cargo.lock]
tags: []
claimed_from: todo
assignee: pi
lease_expires_at: 1798084010
---
Implement native ranked backlogs, lifecycle-validated typed fields, typed record references with revision pins and impact lookup, and hierarchical execution receipts. Fix cross-worktree ownership and missing prerequisite checks. Include parked rollup and optional coverage enforcement. Verify default behavior, isolated worktrees and CLI JSON with synthetic repositories. Keep project-specific policy out of the tracker.
Implementation: opt-in kinds and metadata, independently ranked queues, reverse links, live and pinned evidence, changed-source impact, hierarchical attempt receipts, unlinked commit reconciliation, shared-clone lease fencing, prerequisite checks, parked rollups and opt-in guard coverage. Verification includes baseline comparison on four existing boards, cross-worktree contention and a fresh clone. Separate clones remain separate authorities. See the work graph reference shipped in the CLI skill.
