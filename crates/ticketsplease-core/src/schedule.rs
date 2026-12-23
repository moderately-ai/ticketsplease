//! Scheduling: the dependency-satisfied `ready` queue, conflict-free parallel
//! `tracks`, and the scored `next` recommendation.
//!
//! The dependency graph is built and validated (dangling deps, cycles) up front.
//! All ordering is deterministic — sorted by `(priority, id)` and stable greedy
//! colouring — so identical inputs yield byte-identical output (R13).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::lint::Diagnostic;
use crate::ticket::{Priority, Ticket};

/// Validated view over a set of tickets.
struct Graph<'a> {
    by_id: BTreeMap<&'a str, &'a Ticket>,
    /// Reverse edges: id -> tickets that depend on it (sorted, deduped).
    dependents: BTreeMap<&'a str, Vec<&'a str>>,
}

impl<'a> Graph<'a> {
    fn build(tickets: &'a [Ticket]) -> Result<Self> {
        let mut by_id: BTreeMap<&str, &Ticket> = BTreeMap::new();
        for t in tickets {
            if by_id.insert(t.id.as_str(), t).is_some() {
                return Err(Error::Invalid(format!("duplicate ticket id `{}`", t.id)));
            }
        }
        for t in tickets {
            for d in &t.dependencies {
                if !by_id.contains_key(d.as_str()) {
                    return Err(Error::Invalid(format!(
                        "ticket `{}` depends on missing ticket `{d}`",
                        t.id
                    )));
                }
            }
        }
        if let Some(cycle) = find_cycle(&by_id) {
            return Err(Error::Cycle(cycle.join(" -> ")));
        }
        // Reverse edges for `next` scoring: id -> unfinished tickets that depend on it.
        // Terminal dependents (done or closed) are excluded so "downstream work this
        // unblocks" counts only work that is actually still waiting.
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for t in tickets {
            dependents.entry(t.id.as_str()).or_default();
        }
        for t in tickets {
            if t.is_terminal() {
                continue;
            }
            for d in &t.dependencies {
                dependents
                    .entry(d.as_str())
                    .or_default()
                    .push(t.id.as_str());
            }
        }
        for v in dependents.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        Ok(Self { by_id, dependents })
    }

    /// Dispatchable = open for dispatch (todo/ready) with every dependency satisfied
    /// (each prerequisite `done`). A `closed` (abandoned) dependency does *not* satisfy,
    /// so the dependent is held out of dispatch — surfaced as orphaned, never silently
    /// scheduled onto dropped work.
    fn is_dispatchable(&self, t: &Ticket) -> bool {
        t.is_dispatchable()
            && t.dependencies.iter().all(|d| {
                self.by_id
                    .get(d.as_str())
                    .is_some_and(|dep| dep.completes_dependencies())
            })
    }

    fn dispatchable(&self, tickets: &'a [Ticket]) -> Vec<&'a Ticket> {
        let mut out: Vec<&Ticket> = tickets.iter().filter(|t| self.is_dispatchable(t)).collect();
        out.sort_by(|a, b| {
            crate::rank::compare(a, b).then_with(|| (a.priority, &a.id).cmp(&(b.priority, &b.id)))
        });
        out
    }
}

/// The dependency-satisfied, priority-ordered queue (R5). Cycles are an error.
pub fn ready(tickets: &[Ticket]) -> Result<Vec<&Ticket>> {
    let graph = Graph::build(tickets)?;
    Ok(graph.dispatchable(tickets))
}

/// How a piece of already-started work entered a scheduling recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimLeaseState {
    /// An open ticket with an unexpired claim lease.
    Live,
    /// An open ticket with claim metadata but no live lease.
    Stale,
    /// A ticket supplied explicitly through `next --running`.
    Explicit,
}

impl ClaimLeaseState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Explicit => "explicit",
        }
    }
}

/// One ready candidate's overlap with a claimed or explicitly-running ticket.
pub struct ClaimOverlapDetail<'a> {
    pub claim: &'a Ticket,
    pub lease_state: ClaimLeaseState,
    pub scopes: Vec<String>,
    pub cost: i64,
    pub exceeds_budget: bool,
}

/// Advisory claim context for one ready candidate.
pub struct CandidateClaimOverlap<'a> {
    pub candidate: &'a Ticket,
    pub claims: Vec<ClaimOverlapDetail<'a>>,
    pub excluded_from_recommended_front: bool,
}

/// A ready frontier plus the claim context used to recommend it.
pub struct ClaimAwareFrontier<'a> {
    pub recommended: Vec<&'a Ticket>,
    pub claim_overlaps: Vec<CandidateClaimOverlap<'a>>,
    pub stale_claims: Vec<&'a Ticket>,
}

/// Per-pair overlap budget and cost model for `tracks`/`next`/`lanes`.
#[derive(Clone, Copy)]
pub struct Overlap<'a> {
    /// Per-pair cost cap. `0` = compatible only; `i64::MAX` = unbounded.
    pub max_overlap: i64,
    /// Exclusive-scope weights (a scope absent from the map costs 1).
    pub weights: &'a BTreeMap<String, i64>,
    /// Extra cost when two tickets list each other in `related`. `0` (default)
    /// keeps related links invisible to conflict math.
    pub related_weight: i64,
}

impl<'a> Overlap<'a> {
    /// Strict (`max_overlap = 0`) or budgeted overlap with unit related cost.
    #[must_use]
    pub fn new(max_overlap: i64, weights: &'a BTreeMap<String, i64>) -> Self {
        Self {
            max_overlap,
            weights,
            related_weight: 0,
        }
    }

    /// Opt in to a related-link coupling cost.
    #[must_use]
    pub fn with_related(self, related_weight: i64) -> Self {
        Self {
            related_weight,
            ..self
        }
    }

    /// Full co-scheduling cost for a pair under this model.
    #[must_use]
    pub fn pair_cost(self, a: &Ticket, b: &Ticket) -> i64 {
        pair_cost(a, b, self.weights, self.related_weight)
    }
}

/// Controls how active claim overlaps affect a scheduling recommendation.
pub struct ClaimFrontierOptions<'a> {
    pub overlap: Overlap<'a>,
    pub ignore_claims: bool,
}

/// Split open claim metadata into currently-live and stale sets. The caller supplies
/// `now` so tests and JSON recommendations remain reproducible for a fixed input.
#[must_use]
pub fn classify_claims(tickets: &[Ticket], now: u64) -> (Vec<&Ticket>, Vec<&Ticket>) {
    let mut live = Vec::new();
    let mut stale = Vec::new();
    for ticket in tickets {
        if !ticket.is_open() {
            continue;
        }
        if ticket.lease_live(now) {
            live.push(ticket);
        } else if ticket.assignee.is_some() || ticket.lease_expires_at.is_some() {
            stale.push(ticket);
        }
    }
    live.sort_by(|a, b| a.id.cmp(&b.id));
    stale.sort_by(|a, b| a.id.cmp(&b.id));
    (live, stale)
}

/// Recommend from `candidates` while retaining machine-readable overlap facts. Live
/// (or explicit) work beyond the overlap budget is omitted unless `ignore_claims` is
/// set. Stale claims are advisory only and never remove a candidate.
#[must_use]
pub fn claim_aware_frontier<'a>(
    candidates: &[&'a Ticket],
    active: &[(&'a Ticket, ClaimLeaseState)],
    stale: &[&'a Ticket],
    options: ClaimFrontierOptions<'_>,
) -> ClaimAwareFrontier<'a> {
    let active_ids: BTreeSet<&str> = active.iter().map(|(t, _)| t.id.as_str()).collect();
    let stale_claims: Vec<&Ticket> = stale
        .iter()
        .copied()
        .filter(|t| !active_ids.contains(t.id.as_str()))
        .collect();
    let mut recommended = Vec::new();
    let mut claim_overlaps = Vec::new();

    for &candidate in candidates {
        let mut claims = Vec::new();
        let mut excluded = false;
        for &(claim, state) in active {
            let scopes = overlapping_scopes(candidate, claim);
            let cost = options.overlap.pair_cost(candidate, claim);
            if scopes.is_empty() && cost == 0 {
                continue;
            }
            let exceeds_budget = cost > options.overlap.max_overlap;
            excluded |= exceeds_budget && !options.ignore_claims;
            claims.push(ClaimOverlapDetail {
                claim,
                lease_state: state,
                scopes,
                cost,
                exceeds_budget,
            });
        }
        for &claim in &stale_claims {
            let scopes = overlapping_scopes(candidate, claim);
            let cost = options.overlap.pair_cost(candidate, claim);
            if scopes.is_empty() && cost == 0 {
                continue;
            }
            claims.push(ClaimOverlapDetail {
                claim,
                lease_state: ClaimLeaseState::Stale,
                scopes,
                cost,
                exceeds_budget: cost > options.overlap.max_overlap,
            });
        }
        claims.sort_by(|a, b| a.claim.id.cmp(&b.claim.id));
        if !excluded {
            recommended.push(candidate);
        }
        if !claims.is_empty() {
            claim_overlaps.push(CandidateClaimOverlap {
                candidate,
                claims,
                excluded_from_recommended_front: excluded,
            });
        }
    }

    ClaimAwareFrontier {
        recommended,
        claim_overlaps,
        stale_claims,
    }
}

/// Partition the ready set into parallel batches (R6): no two tickets in a batch
/// conflict beyond `max_overlap`. With the default `max_overlap = 0` a batch is
/// strictly conflict-free (two tickets that conflict never share a batch); a higher
/// per-pair budget lets cheaply-overlapping tickets share a batch. Dependency
/// *ordering* needs no handling here — only dispatchable tickets (every dependency
/// already done) are batched, so by construction none depend on each other; the
/// remaining hazards are exclusive-scope overlap and, when `related_weight` is
/// positive, an opt-in `related` coupling. Deterministic greedy (Welsh–Powell)
/// colouring.
pub fn tracks<'a>(tickets: &'a [Ticket], overlap: Overlap<'_>) -> Result<Vec<Vec<&'a Ticket>>> {
    let graph = Graph::build(tickets)?;
    let nodes = graph.dispatchable(tickets);
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(ConflictGraph::build(nodes, overlap).batches())
}

/// Both the parallel batches and the safe parallel width, from a *single* build of the
/// conflict graph. The `tracks` command needs both numbers, and each is an independent
/// O(n²) pass over the same dispatchable frontier; sharing the one adjacency build (and
/// the one dispatchable filter and graph validation) halves that work versus calling
/// [`tracks`] and [`parallel_width`] separately.
pub fn tracks_and_width<'a>(
    tickets: &'a [Ticket],
    overlap: Overlap<'_>,
) -> Result<(Vec<Vec<&'a Ticket>>, usize)> {
    let graph = Graph::build(tickets)?;
    let nodes = graph.dispatchable(tickets);
    if nodes.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let conflicts = ConflictGraph::build(nodes, overlap);
    let width = conflicts.max_compatible();
    let batches = conflicts.batches();
    Ok((batches, width))
}

/// Batch an already-selected candidate frontier and calculate its parallel width.
#[must_use]
pub fn tracks_and_width_among<'a>(
    candidates: &[&'a Ticket],
    overlap: Overlap<'_>,
) -> (Vec<Vec<&'a Ticket>>, usize) {
    if candidates.is_empty() {
        return (Vec::new(), 0);
    }
    let conflicts = ConflictGraph::build(candidates.to_vec(), overlap);
    let width = conflicts.max_compatible();
    let batches = conflicts.batches();
    (batches, width)
}

/// A worker-lane plan: ≤ `parallel` lanes, each an ordered queue for one worker, plus
/// the round-by-round merge order.
pub struct LanePlan<'a> {
    /// One ordered queue per worker (non-empty lanes only).
    pub lanes: Vec<Vec<&'a Ticket>>,
    /// The recommended merge order: complete an earlier round everywhere before the
    /// next round's heads start (each later round conflicts with an earlier one).
    pub merge_order: Vec<&'a Ticket>,
}

/// Plan up to `parallel` worker lanes for the ready set. Unlike `tracks` — which emits
/// conflict-free *rounds* that wait for a recompute — this assigns work to fixed
/// worker queues so conflicting tickets are *sequenced onto one lane* (later rebases
/// on earlier) instead of dropped. Built by capping each `tracks` round to `parallel`
/// concurrent tickets and transposing the rounds across lanes; `max_overlap` tolerates
/// cheap overlaps within a round just like `tracks`.
pub fn lanes<'a>(
    tickets: &'a [Ticket],
    parallel: usize,
    overlap: Overlap<'_>,
) -> Result<LanePlan<'a>> {
    let batches = tracks(tickets, overlap)?;
    Ok(lanes_from_batches(&batches, parallel))
}

/// Build lanes from an already-selected candidate frontier.
#[must_use]
pub fn lanes_among<'a>(
    candidates: &[&'a Ticket],
    parallel: usize,
    overlap: Overlap<'_>,
) -> LanePlan<'a> {
    let (batches, _) = tracks_and_width_among(candidates, overlap);
    lanes_from_batches(&batches, parallel)
}

fn lanes_from_batches<'a>(batches: &[Vec<&'a Ticket>], parallel: usize) -> LanePlan<'a> {
    let n = parallel.max(1);
    // Each conflict-free (within budget) batch, capped to n, becomes one or more rounds
    // of ≤ n concurrently-runnable tickets.
    let rounds: Vec<Vec<&Ticket>> = batches
        .iter()
        .flat_map(|b| b.chunks(n).map(<[&Ticket]>::to_vec))
        .collect();
    // Transpose rounds into lanes: lane i gets the i-th ticket of each round, so a
    // worker's queue runs sequentially while round r stays concurrent across lanes.
    let mut lanes: Vec<Vec<&Ticket>> = vec![Vec::new(); n];
    for round in &rounds {
        for (i, &t) in round.iter().enumerate() {
            lanes[i].push(t);
        }
    }
    lanes.retain(|l| !l.is_empty());
    let merge_order: Vec<&Ticket> = rounds.iter().flatten().copied().collect();
    LanePlan { lanes, merge_order }
}

/// A scored next-pick.
pub struct Pick<'a> {
    /// The recommended ticket.
    pub ticket: &'a Ticket,
    /// Total score (higher is better).
    pub score: i64,
    /// Other picks in the returned set that share a scope with this one. Empty
    /// unless `allow_overlap` let an overlapping pick through — it lets the
    /// implementor judge whether the shared-crate overlap is tolerable.
    pub conflicts_with: Vec<PickConflict>,
}

/// A scope overlap between two returned picks (surfaced when an overlap budget let an
/// overlapping pick through).
#[derive(Debug, Clone, Serialize)]
pub struct PickConflict {
    /// The other pick's ticket id.
    pub ticket: String,
    /// Conflicting scopes shared with that pick (claimed, not shared-by-both).
    pub scopes: Vec<String>,
    /// The conflict cost with that pick (scope weights plus opt-in related cost).
    pub cost: i64,
    /// Whether the pair is coupled by a `related` link (either direction).
    pub related: bool,
}

/// Recommend the next ticket(s): score by priority, downstream critical-path
/// length, and remaining-downstream unblock count. With `parallel > 1`, return that
/// many picks, highest-scored first (R7). Picks are filled in two passes: first the
/// highest-scored mutually-compatible (conflict-cost 0) picks, then — when a positive
/// `max_overlap` budget leaves slots — the lowest-cost overlaps within that per-pair
/// budget, so the caller fills its N workers least-riskily instead of idling them.
/// `max_overlap` is a per-pair cost cap (`0` = compatible only, `i64::MAX` = unbounded).
/// Each overlapping pick is annotated with the conflict so the caller can judge it.
/// `running` is the in-flight set: candidates that conflict with any of them beyond the
/// budget are dropped, so a freed worker only gets work compatible with what is live.
pub fn next<'a>(
    tickets: &'a [Ticket],
    parallel: usize,
    overlap: Overlap<'_>,
    running: &[&Ticket],
) -> Result<Vec<Pick<'a>>> {
    let graph = Graph::build(tickets)?;
    let mut nodes = graph.dispatchable(tickets);
    // Drop candidates that conflict (beyond the budget) with an already-in-flight
    // ticket, so a freed worker is offered work compatible with what's still running.
    if !running.is_empty() {
        nodes.retain(|t| {
            running
                .iter()
                .all(|r| overlap.pair_cost(t, r) <= overlap.max_overlap)
        });
    }
    next_from_nodes(&graph, nodes, parallel, overlap)
}

/// Score and choose from an already-selected candidate frontier.
pub fn next_among<'a>(
    tickets: &'a [Ticket],
    candidates: &[&'a Ticket],
    parallel: usize,
    overlap: Overlap<'_>,
) -> Result<Vec<Pick<'a>>> {
    let graph = Graph::build(tickets)?;
    next_from_nodes(&graph, candidates.to_vec(), parallel, overlap)
}

fn next_from_nodes<'a>(
    graph: &Graph<'a>,
    mut nodes: Vec<&'a Ticket>,
    parallel: usize,
    overlap: Overlap<'_>,
) -> Result<Vec<Pick<'a>>> {
    if nodes.is_empty() {
        return Ok(Vec::new());
    }

    let mut memo: BTreeMap<&str, i64> = BTreeMap::new();
    let downstream = downstream_counts(&graph.dependents);
    let mut scores: BTreeMap<&str, i64> = BTreeMap::new();
    for &t in &nodes {
        let id = t.id.as_str();
        let s = 1000 * priority_value(t.priority)
            + 10 * critical_path(id, &graph.dependents, &mut memo)
            + downstream.get(id).copied().unwrap_or(0);
        scores.insert(id, s);
    }

    nodes.sort_by(|a, b| {
        crate::rank::compare(a, b).then_with(|| {
            scores[b.id.as_str()]
                .cmp(&scores[a.id.as_str()])
                .then_with(|| a.id.cmp(&b.id))
        })
    });

    let want = parallel.max(1);
    let mut chosen: Vec<&Ticket> = Vec::new();
    let mut taken = vec![false; nodes.len()];
    // Pass 1: highest-scored picks that are compatible (cost 0) with the chosen set.
    for (i, &t) in nodes.iter().enumerate() {
        if chosen.len() >= want {
            break;
        }
        if chosen.iter().all(|&c| overlap.pair_cost(c, t) == 0) {
            chosen.push(t);
            taken[i] = true;
        }
    }
    // Pass 2: fill remaining slots with the lowest per-pair cost overlaps within budget.
    while chosen.len() < want && overlap.max_overlap > 0 {
        let mut best: Option<(i64, usize)> = None;
        for (i, &t) in nodes.iter().enumerate() {
            if taken[i] {
                continue;
            }
            let marginal = chosen
                .iter()
                .map(|&c| overlap.pair_cost(c, t))
                .max()
                .unwrap_or(0);
            if marginal <= overlap.max_overlap && best.map_or(true, |(bc, _)| marginal < bc) {
                best = Some((marginal, i));
            }
        }
        match best {
            Some((_, i)) => {
                chosen.push(nodes[i]);
                taken[i] = true;
            }
            None => break,
        }
    }

    // Surface, per pick, the conflicting scopes (and weighted cost) with other picks.
    let picks = chosen
        .iter()
        .map(|&t| {
            let conflicts_with = chosen
                .iter()
                .filter(|&&o| o.id != t.id)
                .filter_map(|&o| {
                    let cost = overlap.pair_cost(t, o);
                    let scopes = conflicting_scopes(t, o);
                    let related = related_linked(t, o);
                    (cost > 0).then(|| PickConflict {
                        ticket: o.id.clone(),
                        scopes,
                        cost,
                        related,
                    })
                })
                .collect();
            Pick {
                ticket: t,
                score: scores[t.id.as_str()],
                conflicts_with,
            }
        })
        .collect();
    Ok(picks)
}

/// Link-level diagnostics (dangling dependencies, cycles) for `lint`.
pub fn link_diagnostics(tickets: &[Ticket]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let by_id: BTreeMap<&str, &Ticket> = tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    for t in tickets {
        for d in &t.dependencies {
            match by_id.get(d.as_str()) {
                None => out.push(Diagnostic {
                    file: format!("{}.md", t.id),
                    id: Some(t.id.clone()),
                    code: "missing-dep",
                    message: format!("depends on missing ticket `{d}`"),
                }),
                // A live ticket whose prerequisite was `closed` (terminal but not
                // completing) is orphaned: it will never be dispatched and never
                // deadlock-visibly — surface it like a dead dependency so it is
                // re-pointed, waived, or closed rather than silently stuck.
                Some(dep)
                    if !t.is_terminal() && dep.is_terminal() && !dep.completes_dependencies() =>
                {
                    out.push(Diagnostic {
                        file: format!("{}.md", t.id),
                        id: Some(t.id.clone()),
                        code: "orphaned-by-closed-dep",
                        message: format!(
                            "depends on `{d}` which was closed without completing \
                             (re-point, waive, or close this ticket)"
                        ),
                    });
                }
                Some(_) => {}
            }
        }
        // Related links are non-blocking (no ordering), so a dangling one is a typo
        // to surface but never a cycle — only existence is checked.
        for r in &t.related {
            if !by_id.contains_key(r.as_str()) {
                out.push(Diagnostic {
                    file: format!("{}.md", t.id),
                    id: Some(t.id.clone()),
                    code: "missing-related",
                    message: format!("related to missing ticket `{r}`"),
                });
            }
        }
    }
    if let Some(cycle) = find_cycle(&by_id) {
        out.push(Diagnostic {
            file: "(dependency graph)".to_string(),
            id: None,
            code: "cycle",
            message: format!("dependency cycle: {}", cycle.join(" -> ")),
        });
    }
    out
}

/// Error with [`Error::Cycle`] if the dependency graph contains a cycle. Lets
/// `link` reject a cycle-forming edge at write time (exit 5) instead of letting the
/// corrupt graph surface later in `ready`/`tracks`/`next`. Dangling dependency
/// targets are ignored here (they are not a cycle and `lint` reports them).
pub fn ensure_acyclic(tickets: &[Ticket]) -> Result<()> {
    let by_id: BTreeMap<&str, &Ticket> = tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    match find_cycle(&by_id) {
        Some(cycle) => Err(Error::Cycle(cycle.join(" -> "))),
        None => Ok(()),
    }
}

/// Why two tickets can (or cannot) run in parallel, surfaced for explainability
/// (`tkt why`). Two tickets cannot run in parallel if they share an exclusive
/// scope, one transitively depends on the other, or — when `related_weight` is
/// positive — they are coupled by a `related` link. Note this is broader than
/// what `tracks` gates on: `tracks` only batches dispatchable tickets, among
/// which no dependency relationship can exist.
#[derive(Debug, Clone, Serialize)]
pub struct Why {
    /// First ticket id.
    pub a: String,
    /// Second ticket id.
    pub b: String,
    /// Scopes both tickets claim where at least one is exclusive — the scopes that
    /// block them from running in parallel (a shared-by-both claim is compatible and
    /// excluded). Field name kept for back-compat.
    pub shared_scopes: Vec<String>,
    /// Whether one transitively depends on the other (a hard ordering constraint).
    pub dependency_ordered: bool,
    /// Whether either ticket lists the other in `related` (undirected for cost).
    pub related: bool,
    /// Opt-in related coupling cost (`related_weight` when [`Self::related`], else 0).
    pub related_cost: i64,
    /// True if they cannot run in parallel under a zero overlap budget: exclusive
    /// scope overlap, a dependency edge, or a positive related cost.
    pub conflict: bool,
}

/// Explain the scheduling relationship between two tickets.
pub fn why(tickets: &[Ticket], a_id: &str, b_id: &str, related_weight: i64) -> Result<Why> {
    // A ticket trivially shares every scope with itself; comparing one to itself is
    // a usage mistake, not a real conflict.
    if a_id == b_id {
        return Err(Error::Invalid(format!(
            "`why` compares two different tickets (got `{a_id}` twice)"
        )));
    }
    let by_id: BTreeMap<&str, &Ticket> = tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    let a = by_id
        .get(a_id)
        .copied()
        .ok_or_else(|| Error::NotFound(a_id.to_string()))?;
    let b = by_id
        .get(b_id)
        .copied()
        .ok_or_else(|| Error::NotFound(b_id.to_string()))?;

    let conflicting = conflicting_scopes(a, b);
    // a != b is guaranteed by the early return above.
    let dependency_ordered = depends_on(&by_id, a_id, b_id) || depends_on(&by_id, b_id, a_id);
    let related = related_linked(a, b);
    let related_cost = related_edge_cost(a, b, related_weight);

    let conflict = !conflicting.is_empty() || dependency_ordered || related_cost > 0;
    Ok(Why {
        a: a_id.to_string(),
        b: b_id.to_string(),
        shared_scopes: conflicting,
        dependency_ordered,
        related,
        related_cost,
        conflict,
    })
}

/// A node in the exported dependency graph, carrying the same scoring components
/// `next` ranks by so a visualizer can size/colour nodes by impact.
#[derive(Debug, Clone, Serialize)]
pub struct GraphNode {
    /// Ticket id.
    pub id: String,
    /// Ticket title.
    pub title: String,
    /// Lifecycle status name.
    pub status: String,
    /// Priority.
    pub priority: Priority,
    /// `next` score: `1000*priority + 10*critical_path + downstream_count`.
    pub score: i64,
    /// Longest remaining downstream chain length (in nodes).
    pub critical_path: i64,
    /// Count of not-done tickets this one would unblock.
    pub downstream_count: i64,
}

/// A dependency edge: `from` depends on `to`.
#[derive(Debug, Clone, Serialize)]
pub struct GraphEdge {
    /// The dependent ticket.
    pub from: String,
    /// The prerequisite ticket.
    pub to: String,
}

/// The dependency DAG with per-node scoring metrics, for `graph` export. Edges are
/// every declared dependency (regardless of status); metrics use the remaining-work
/// dependents map (done tickets excluded), matching `next`'s scoring.
#[derive(Debug, Clone, Serialize)]
pub struct GraphExport {
    /// Nodes in input (id-sorted) order.
    pub nodes: Vec<GraphNode>,
    /// Dependency edges (`from` depends on `to`).
    pub edges: Vec<GraphEdge>,
}

/// Build the dependency-graph export (validates the graph first).
pub fn graph_export(tickets: &[Ticket]) -> Result<GraphExport> {
    let graph = Graph::build(tickets)?;
    let mut memo: BTreeMap<&str, i64> = BTreeMap::new();
    let downstream = downstream_counts(&graph.dependents);
    let nodes = tickets
        .iter()
        .map(|t| {
            let id = t.id.as_str();
            let critical_path = critical_path(id, &graph.dependents, &mut memo);
            let downstream_count = downstream.get(id).copied().unwrap_or(0);
            GraphNode {
                id: t.id.clone(),
                title: t.title.clone(),
                status: t.status.clone(),
                priority: t.priority,
                score: 1000 * priority_value(t.priority) + 10 * critical_path + downstream_count,
                critical_path,
                downstream_count,
            }
        })
        .collect();
    let edges = tickets
        .iter()
        .flat_map(|t| {
            t.dependencies.iter().map(|d| GraphEdge {
                from: t.id.clone(),
                to: d.clone(),
            })
        })
        .collect();
    Ok(GraphExport { nodes, edges })
}

/// The longest chain of dependencies ending at `id` — its critical prerequisite path
/// — returned root-first (deepest prerequisite … → `id`). A ticket with no
/// dependencies yields `[id]`. Validates the graph (acyclic) first.
pub fn longest_prerequisite_path(tickets: &[Ticket], id: &str) -> Result<Vec<String>> {
    let graph = Graph::build(tickets)?;
    if !graph.by_id.contains_key(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let mut memo: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut chain = longest_dep_chain(id, &graph.by_id, &mut memo);
    chain.reverse(); // node-first (id → deepest) becomes root-first (deepest → id)
    Ok(chain.iter().map(|s| (*s).to_string()).collect())
}

/// Longest chain starting at `node` and descending dependency edges, `node` first.
/// Memoized; safe because `Graph::build` already proved the graph acyclic.
fn longest_dep_chain<'a>(
    node: &'a str,
    by_id: &BTreeMap<&'a str, &'a Ticket>,
    memo: &mut BTreeMap<&'a str, Vec<&'a str>>,
) -> Vec<&'a str> {
    if let Some(cached) = memo.get(node) {
        return cached.clone();
    }
    let mut best: Vec<&str> = Vec::new();
    if let Some(t) = by_id.get(node) {
        for d in &t.dependencies {
            let sub = longest_dep_chain(d.as_str(), by_id, memo);
            if sub.len() > best.len() {
                best = sub;
            }
        }
    }
    let mut chain = vec![node];
    chain.extend(best);
    memo.insert(node, chain.clone());
    chain
}

/// The safe parallel width: the largest set of *dispatchable* tickets that can run at
/// once with no pair exceeding `max_overlap` (an orchestrator's "how many workers can
/// I usefully spin up right now"). Validates the graph first.
pub fn parallel_width(tickets: &[Ticket], overlap: Overlap<'_>) -> Result<usize> {
    let graph = Graph::build(tickets)?;
    let nodes = graph.dispatchable(tickets);
    Ok(ConflictGraph::build(nodes, overlap).max_compatible())
}

/// The largest mutually-compatible subset of `tickets` (every pair's conflict cost
/// ≤ `max_overlap`) — a maximum independent set in the conflict graph. Exact for a
/// frontier of ≤ 22 tickets (the normal case); beyond that it falls back to a greedy
/// lower bound to stay fast.
#[must_use]
pub fn max_compatible_among(tickets: &[&Ticket], overlap: Overlap<'_>) -> usize {
    if tickets.is_empty() {
        return 0;
    }
    ConflictGraph::build(tickets.to_vec(), overlap).max_compatible()
}

/// Exact maximum independent set over `remaining` (include/exclude branch-and-bound;
/// including a vertex drops its neighbours). Fine for the small frontiers it gates.
fn max_independent_set(adj: &[BTreeSet<usize>], remaining: &[usize]) -> usize {
    match remaining.split_first() {
        None => 0,
        Some((&v, rest)) => {
            let exclude = max_independent_set(adj, rest);
            let kept: Vec<usize> = rest
                .iter()
                .copied()
                .filter(|u| !adj[v].contains(u))
                .collect();
            let include = 1 + max_independent_set(adj, &kept);
            include.max(exclude)
        }
    }
}

/// Greedy independent-set lower bound (smallest-degree-first), for large frontiers.
fn greedy_independent_set(adj: &[BTreeSet<usize>]) -> usize {
    let mut order: Vec<usize> = (0..adj.len()).collect();
    order.sort_by_key(|&i| adj[i].len());
    let mut chosen: Vec<usize> = Vec::new();
    for v in order {
        if chosen.iter().all(|&c| !adj[v].contains(&c)) {
            chosen.push(v);
        }
    }
    chosen.len()
}

// --- internal graph helpers -------------------------------------------------

fn priority_value(p: Priority) -> i64 {
    match p {
        Priority::P0 => 3,
        Priority::P1 => 2,
        Priority::P2 => 1,
        Priority::P3 => 0,
    }
}

/// Every scope a ticket claims, in either mode (exclusive `scopes` ∪ `shared_scopes`).
fn claimed_scopes(t: &Ticket) -> BTreeSet<&str> {
    t.scopes
        .iter()
        .chain(t.shared_scopes.iter())
        .map(String::as_str)
        .collect()
}

/// Scopes both tickets claim where at least one claims it *exclusively* — the scopes
/// that prevent them running in parallel. Two *shared* (additive) claims on the same
/// scope are compatible and excluded. Sorted, deduped. Exposed so a caller can build
/// the conflict matrix for its own assignment.
#[must_use]
pub fn conflicting_scopes(a: &Ticket, b: &Ticket) -> Vec<String> {
    let a_claims = claimed_scopes(a);
    let b_claims = claimed_scopes(b);
    let a_shared: BTreeSet<&str> = a.shared_scopes.iter().map(String::as_str).collect();
    let b_shared: BTreeSet<&str> = b.shared_scopes.iter().map(String::as_str).collect();
    a_claims
        .intersection(&b_claims)
        .copied()
        .filter(|s| !(a_shared.contains(*s) && b_shared.contains(*s)))
        .map(str::to_string)
        .collect()
}

/// Every declared scope both tickets mention, regardless of access intent or weight.
/// This is advisory context; [`conflicting_scopes`] remains the gating overlap set.
#[must_use]
pub fn overlapping_scopes(a: &Ticket, b: &Ticket) -> Vec<String> {
    let a_claimed: BTreeSet<&str> = a
        .scopes
        .iter()
        .chain(&a.shared_scopes)
        .map(String::as_str)
        .collect();
    let b_claimed: BTreeSet<&str> = b
        .scopes
        .iter()
        .chain(&b.shared_scopes)
        .map(String::as_str)
        .collect();
    a_claimed
        .intersection(&b_claimed)
        .map(|s| (*s).to_string())
        .collect()
}

/// The exclusive-scope cost of co-scheduling two tickets: the summed `weights` of
/// their conflicting scopes (a scope absent from `weights` costs 1; pass an empty
/// map for unit costs). `0` means scope-compatible. Related links are not included;
/// use [`pair_cost`] for the full co-scheduling cost.
///
/// This is the O(1)-per-call *reporting* path (it materializes the conflicting scope
/// names). The O(n²) matrix builds in `tracks`/`max_compatible_among` do **not** call
/// it — they use [`ScopeConflicts`], which precomputes each ticket's scopes as a bitset
/// once so a pairwise check is a few word-ops with no per-pair allocation.
#[must_use]
pub fn conflict_cost(a: &Ticket, b: &Ticket, weights: &BTreeMap<String, i64>) -> i64 {
    conflicting_scopes(a, b)
        .iter()
        .map(|s| weights.get(s).copied().unwrap_or(1))
        .sum()
}

/// Whether either ticket lists the other in `related`. Coupling is undirected for
/// cost: `a.related = [b]` is enough.
#[must_use]
pub fn related_linked(a: &Ticket, b: &Ticket) -> bool {
    a.related.iter().any(|id| id == &b.id) || b.related.iter().any(|id| id == &a.id)
}

fn related_edge_cost(a: &Ticket, b: &Ticket, related_weight: i64) -> i64 {
    if related_weight > 0 && related_linked(a, b) {
        related_weight
    } else {
        0
    }
}

/// Full co-scheduling cost: exclusive-scope weights plus the opt-in related term.
/// `related_weight == 0` (the default) is identical to [`conflict_cost`].
#[must_use]
pub fn pair_cost(
    a: &Ticket,
    b: &Ticket,
    weights: &BTreeMap<String, i64>,
    related_weight: i64,
) -> i64 {
    conflict_cost(a, b, weights).saturating_add(related_edge_cost(a, b, related_weight))
}

/// Per-ticket scope bitsets over the local scope vocabulary, precomputed once so the
/// pairwise conflict matrix is a bitwise kernel instead of rebuilding four `BTreeSet`s
/// and a `Vec<String>` per pair.
///
/// A scope `s` conflicts between tickets `i` and `j` when both claim it and at least one
/// claims it *exclusively* — equivalently `(claims_i & claims_j) & (excl_i | excl_j)`,
/// since a claimed scope that is not exclusive is shared, and two shared claims are
/// compatible. The weighted cost sums `weight(s)` over the set conflict bits.
struct ScopeConflicts {
    /// `u64` words per ticket bitset (≥ 1).
    words: usize,
    /// `n * words` flattened: scopes each ticket claims (exclusive ∪ shared).
    claims: Vec<u64>,
    /// `n * words` flattened: scopes each ticket claims *exclusively*.
    excl: Vec<u64>,
    /// Weight per scope index (defaults to 1).
    weight: Vec<i64>,
    /// All weights are 1 — take the popcount fast path instead of walking bits.
    unit: bool,
}

impl ScopeConflicts {
    fn new(nodes: &[&Ticket], weights: &BTreeMap<String, i64>) -> Self {
        // Intern the scopes actually claimed by these nodes into dense indices.
        let mut index: BTreeMap<&str, usize> = BTreeMap::new();
        for t in nodes {
            for s in t.scopes.iter().chain(&t.shared_scopes) {
                let next = index.len();
                index.entry(s.as_str()).or_insert(next);
            }
        }
        let words = index.len().div_ceil(64).max(1);
        let mut claims = vec![0u64; nodes.len() * words];
        let mut excl = vec![0u64; nodes.len() * words];
        let set = |bits: &mut [u64], base: usize, idx: usize| {
            bits[base + idx / 64] |= 1u64 << (idx % 64);
        };
        for (i, t) in nodes.iter().enumerate() {
            let base = i * words;
            for s in &t.scopes {
                let idx = index[s.as_str()];
                set(&mut claims, base, idx);
                set(&mut excl, base, idx);
            }
            for s in &t.shared_scopes {
                set(&mut claims, base, index[s.as_str()]);
            }
        }
        let mut weight = vec![1i64; index.len()];
        let mut unit = true;
        for (name, &idx) in &index {
            if let Some(&w) = weights.get(*name) {
                weight[idx] = w;
                unit &= w == 1;
            }
        }
        Self {
            words,
            claims,
            excl,
            weight,
            unit,
        }
    }

    /// The conflict cost between nodes `i` and `j` — same value as
    /// [`conflict_cost`], computed from the precomputed bitsets.
    fn cost(&self, i: usize, j: usize) -> i64 {
        let (bi, bj) = (i * self.words, j * self.words);
        let mut total = 0i64;
        for w in 0..self.words {
            let both = self.claims[bi + w] & self.claims[bj + w];
            if both == 0 {
                continue;
            }
            let mut conflict = both & (self.excl[bi + w] | self.excl[bj + w]);
            if conflict == 0 {
                continue;
            }
            if self.unit {
                total += i64::from(conflict.count_ones());
            } else {
                while conflict != 0 {
                    let bit = conflict.trailing_zeros() as usize;
                    total += self.weight[w * 64 + bit];
                    conflict &= conflict - 1;
                }
            }
        }
        total
    }
}

/// The "must not co-schedule" graph over a dispatchable frontier: the nodes plus an
/// adjacency where an edge means the pair's conflict cost exceeds the tolerated budget.
///
/// Built once from the [`ScopeConflicts`] bitsets, then consumed by both the maximum
/// mutually-compatible set ([`max_compatible`](Self::max_compatible), the parallel
/// *width*) and the greedy colouring ([`batches`](Self::batches), the parallel *tracks*).
/// A command that needs both — the `tracks` command reports the width alongside the
/// batches — shares this one O(n²) build instead of paying for it twice.
struct ConflictGraph<'a> {
    nodes: Vec<&'a Ticket>,
    /// `adj[i]` = indices that must not share a batch with `i` (symmetric).
    adj: Vec<BTreeSet<usize>>,
}

impl<'a> ConflictGraph<'a> {
    fn build(nodes: Vec<&'a Ticket>, overlap: Overlap<'_>) -> Self {
        let n = nodes.len();
        let conflicts = ScopeConflicts::new(&nodes, overlap.weights);
        let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
        for i in 0..n {
            for j in (i + 1)..n {
                // An edge (must-separate) only when the pair's conflict cost exceeds the
                // tolerated budget; pairs within budget may share a batch.
                let cost = conflicts.cost(i, j).saturating_add(related_edge_cost(
                    nodes[i],
                    nodes[j],
                    overlap.related_weight,
                ));
                if cost > overlap.max_overlap {
                    adj[i].insert(j);
                    adj[j].insert(i);
                }
            }
        }
        Self { nodes, adj }
    }

    /// Deterministic Welsh–Powell colouring → conflict-free (within budget) batches,
    /// each sorted by `(priority, id)`. Identical inputs yield identical batches (R13).
    fn batches(&self) -> Vec<Vec<&'a Ticket>> {
        let n = self.nodes.len();
        // Colour by descending degree, tie-break (priority, id).
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&x, &y| {
            crate::rank::compare(self.nodes[x], self.nodes[y])
                .then_with(|| self.adj[y].len().cmp(&self.adj[x].len()))
                .then_with(|| {
                    (self.nodes[x].priority, &self.nodes[x].id)
                        .cmp(&(self.nodes[y].priority, &self.nodes[y].id))
                })
        });
        let mut colour = vec![usize::MAX; n];
        for &i in &order {
            let used: BTreeSet<usize> = self.adj[i]
                .iter()
                .filter_map(|&j| (colour[j] != usize::MAX).then_some(colour[j]))
                .collect();
            let mut c = 0;
            while used.contains(&c) {
                c += 1;
            }
            colour[i] = c;
        }
        let batch_count = colour.iter().copied().max().map_or(0, |m| m + 1);
        let mut batches: Vec<Vec<&Ticket>> = vec![Vec::new(); batch_count];
        for (i, &c) in colour.iter().enumerate() {
            batches[c].push(self.nodes[i]);
        }
        for batch in &mut batches {
            batch.sort_by(|a, b| {
                crate::rank::compare(a, b)
                    .then_with(|| (a.priority, &a.id).cmp(&(b.priority, &b.id)))
            });
        }
        batches
    }

    /// The largest mutually-compatible subset (maximum independent set in the conflict
    /// graph): exact for a frontier of ≤ 22, a greedy lower bound above.
    fn max_compatible(&self) -> usize {
        let n = self.adj.len();
        if n == 0 {
            return 0;
        }
        if n > 22 {
            return greedy_independent_set(&self.adj);
        }
        let all: Vec<usize> = (0..n).collect();
        max_independent_set(&self.adj, &all)
    }
}

/// Whether `from` transitively depends on `to` (directed reachability over dep
/// edges). The `seen` set also keeps it terminating on a (lint-flagged) cycle.
fn depends_on(by_id: &BTreeMap<&str, &Ticket>, from: &str, to: &str) -> bool {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut stack: Vec<&str> = vec![from];
    while let Some(n) = stack.pop() {
        let Some(t) = by_id.get(n) else { continue };
        for d in &t.dependencies {
            if d == to {
                return true;
            }
            if seen.insert(d.as_str()) {
                stack.push(d.as_str());
            }
        }
    }
    false
}

/// Longest downstream chain length (in nodes) starting at `node`.
fn critical_path<'a>(
    node: &'a str,
    dependents: &BTreeMap<&'a str, Vec<&'a str>>,
    memo: &mut BTreeMap<&'a str, i64>,
) -> i64 {
    if let Some(&v) = memo.get(node) {
        return v;
    }
    let mut best = 1;
    if let Some(deps) = dependents.get(node) {
        for &d in deps {
            best = best.max(1 + critical_path(d, dependents, memo));
        }
    }
    memo.insert(node, best);
    best
}

/// The number of distinct transitive dependents each node would unblock, for *every*
/// node, in one shared pass rather than an independent BFS per node.
///
/// Callers (`next` scoring, `graph` export) previously ran `downstream_count` once per
/// node — O(V·(V+E)) with the overlapping descendant work redone every time. This walks
/// the dependents DAG in reverse-topological order (descendants before ancestors) and
/// unions each node's descendant *bitset* from its already-computed children, so the
/// shared sub-DAGs are visited once: O(V·W + E·W) time with `W = ⌈V/64⌉` bitset words.
///
/// Transitive-descendant counts on a general DAG cannot be summed from child counts
/// (descendant sets overlap), so a set representation is required; the bitset keeps the
/// union and the final popcount cheap. `dependents` already excludes terminal dependents,
/// so this counts only still-waiting work — the same semantics as before.
fn downstream_counts<'a>(dependents: &BTreeMap<&'a str, Vec<&'a str>>) -> BTreeMap<&'a str, i64> {
    let ids: Vec<&str> = dependents.keys().copied().collect();
    let n = ids.len();
    if n == 0 {
        return BTreeMap::new();
    }
    let index: BTreeMap<&str, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let words = n.div_ceil(64);

    // Reverse-topological order (each node after all its descendants) via iterative
    // post-order DFS over the dependents edges. The graph is already proven acyclic.
    let mut visited = vec![false; n];
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for start in 0..n {
        if visited[start] {
            continue;
        }
        stack.push((start, false));
        while let Some((u, emit)) = stack.pop() {
            if emit {
                order.push(u);
                continue;
            }
            if visited[u] {
                continue;
            }
            visited[u] = true;
            stack.push((u, true));
            for &d in &dependents[ids[u]] {
                let di = index[d];
                if !visited[di] {
                    stack.push((di, false));
                }
            }
        }
    }

    // desc[u] = bitset of every node reachable from u over dependents edges.
    let mut desc = vec![0u64; n * words];
    for &u in &order {
        let base = u * words;
        for &d in &dependents[ids[u]] {
            let di = index[d];
            desc[base + di / 64] |= 1u64 << (di % 64); // d itself
            let dbase = di * words;
            for w in 0..words {
                desc[base + w] |= desc[dbase + w]; // and everything below d
            }
        }
    }
    ids.iter()
        .enumerate()
        .map(|(i, &id)| {
            let base = i * words;
            let count: u32 = (0..words).map(|w| desc[base + w].count_ones()).sum();
            (id, i64::from(count))
        })
        .collect()
}

fn find_cycle<'a>(by_id: &BTreeMap<&'a str, &'a Ticket>) -> Option<Vec<String>> {
    let mut ids: Vec<&str> = by_id.keys().copied().collect();
    ids.sort_unstable();
    let mut state: BTreeMap<&str, u8> = ids.iter().map(|&k| (k, 0u8)).collect();
    let mut path: Vec<&str> = Vec::new();
    for &start in &ids {
        if state[start] == 0 {
            if let Some(cycle) = dfs_cycle(start, by_id, &mut state, &mut path) {
                return Some(cycle);
            }
        }
    }
    None
}

fn dfs_cycle<'a>(
    node: &'a str,
    by_id: &BTreeMap<&'a str, &'a Ticket>,
    state: &mut BTreeMap<&'a str, u8>,
    path: &mut Vec<&'a str>,
) -> Option<Vec<String>> {
    state.insert(node, 1);
    path.push(node);
    if let Some(t) = by_id.get(node) {
        let mut deps: Vec<&str> = t.dependencies.iter().map(String::as_str).collect();
        deps.sort_unstable();
        for d in deps {
            match state.get(d).copied().unwrap_or(2) {
                0 => {
                    if let Some(cycle) = dfs_cycle(d, by_id, state, path) {
                        return Some(cycle);
                    }
                }
                1 => {
                    let pos = path.iter().position(|&x| x == d).unwrap_or(0);
                    let mut cycle: Vec<String> =
                        path[pos..].iter().map(|s| (*s).to_string()).collect();
                    cycle.push(d.to_string());
                    return Some(cycle);
                }
                _ => {}
            }
        }
    }
    path.pop();
    state.insert(node, 2);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, status: &str, priority: &str, deps: &[&str], scopes: &[&str]) -> Ticket {
        let d: Vec<String> = deps.iter().map(|s| (*s).to_string()).collect();
        let sc: Vec<String> = scopes.iter().map(|s| (*s).to_string()).collect();
        Ticket::new(
            id,
            id,
            status,
            priority.parse().unwrap(),
            &d,
            &[],
            &sc,
            &[],
            &[],
            &[],
            "",
        )
        .unwrap()
    }

    /// Build a ticket with explicit related links (for the non-blocking tests).
    fn t_rel(id: &str, status: &str, deps: &[&str], related: &[&str]) -> Ticket {
        let d: Vec<String> = deps.iter().map(|s| (*s).to_string()).collect();
        let r: Vec<String> = related.iter().map(|s| (*s).to_string()).collect();
        Ticket::new(
            id,
            id,
            status,
            "p2".parse().unwrap(),
            &d,
            &r,
            &[],
            &[],
            &[],
            &[],
            "",
        )
        .unwrap()
    }

    /// Build a ticket with explicit exclusive + shared scope claims.
    fn t_scoped(id: &str, exclusive: &[&str], shared: &[&str]) -> Ticket {
        let e: Vec<String> = exclusive.iter().map(|s| (*s).to_string()).collect();
        let sh: Vec<String> = shared.iter().map(|s| (*s).to_string()).collect();
        Ticket::new(
            id,
            id,
            "todo",
            "p2".parse().unwrap(),
            &[],
            &[],
            &e,
            &sh,
            &[],
            &[],
            "",
        )
        .unwrap()
    }

    #[test]
    fn shared_scope_claims_are_compatible() {
        let a = t_scoped("a", &[], &["core"]); // additive core
        let b = t_scoped("b", &[], &["core"]); // additive core
        let c = t_scoped("c", &["core"], &[]); // rewrites core
        let d = t_scoped("d", &["core"], &[]); // rewrites core
        let w = BTreeMap::new();
        assert_eq!(
            conflict_cost(&a, &b, &w),
            0,
            "shared x shared is compatible"
        );
        assert!(
            conflict_cost(&a, &c, &w) > 0,
            "shared x exclusive conflicts"
        );
        assert!(
            conflict_cost(&c, &d, &w) > 0,
            "exclusive x exclusive conflicts"
        );
        // The two additive tickets share one tracks batch.
        let additive = [t_scoped("a", &[], &["core"]), t_scoped("b", &[], &["core"])];
        let batches = tracks(&additive, Overlap::new(0, &BTreeMap::new())).unwrap();
        assert_eq!(batches.len(), 1, "additive co-scheduling: {batches:?}");
        // why agrees: no conflict between two additive claims.
        let pair = vec![t_scoped("a", &[], &["core"]), t_scoped("b", &[], &["core"])];
        assert!(!why(&pair, "a", "b", 0).unwrap().conflict);
    }

    #[test]
    fn conflict_kernel_is_correct_past_the_first_bitset_word() {
        // The bitset kernel packs the frontier's scope vocabulary 64 to a `u64` word.
        // Scope indices are assigned in dispatchable (id-sorted) order, so 64 filler
        // tickets with early ids (`f00`..`f63`), each claiming a distinct scope, consume
        // word 0; the conflict/compat scopes then land in word 1 — exercising the
        // multi-word path, not just the first word.
        let mut set: Vec<Ticket> = Vec::new();
        for i in 0..64 {
            let scope = format!("sc{i:02}");
            set.push(t_scoped(&format!("f{i:02}"), &[scope.as_str()], &[]));
        }
        // x1/x2 both claim the same exclusive scope (a conflict); y1/y2 share it additively.
        set.push(t_scoped("x1", &["word1_excl"], &[]));
        set.push(t_scoped("x2", &["word1_excl"], &[]));
        set.push(t_scoped("y1", &[], &["word1_add"]));
        set.push(t_scoped("y2", &[], &["word1_add"]));

        let batches = tracks(&set, Overlap::new(0, &BTreeMap::new())).unwrap();
        let batch_of = |id: &str| {
            batches
                .iter()
                .position(|b| b.iter().any(|t| t.id == id))
                .unwrap()
        };
        assert_ne!(
            batch_of("x1"),
            batch_of("x2"),
            "an exclusive scope in the second bitset word still conflicts"
        );
        assert_eq!(
            batch_of("y1"),
            batch_of("y2"),
            "an additive scope in the second bitset word still co-schedules"
        );
    }

    #[test]
    fn downstream_counts_dedup_shared_descendants() {
        // Diamond: `d` depends on `b` and `c`, which each depend on `a`. From `a` the
        // reachable dependents are {b, c, d} = 3 — `d` must be counted once, not twice
        // (the property a naive additive roll-up of child counts would get wrong).
        let tickets = [
            t("a", "todo", "p2", &[], &[]),
            t("b", "todo", "p2", &["a"], &[]),
            t("c", "todo", "p2", &["a"], &[]),
            t("d", "todo", "p2", &["b", "c"], &[]),
        ];
        let graph = Graph::build(&tickets).unwrap();
        let counts = downstream_counts(&graph.dependents);
        assert_eq!(counts["a"], 3, "a unblocks b, c, and d (d counted once)");
        assert_eq!(counts["b"], 1, "b unblocks d");
        assert_eq!(counts["c"], 1, "c unblocks d");
        assert_eq!(counts["d"], 0, "d unblocks nothing");
    }

    #[test]
    fn parallel_width_is_the_max_compatible_set() {
        let w = BTreeMap::new();
        let exclusive = vec![
            t_scoped("a", &["core"], &[]),
            t_scoped("b", &["core"], &[]),
            t_scoped("c", &["core"], &[]),
        ];
        assert_eq!(
            parallel_width(&exclusive, Overlap::new(0, &w)).unwrap(),
            1,
            "all conflict"
        );
        assert_eq!(
            parallel_width(&exclusive, Overlap::new(1, &w)).unwrap(),
            3,
            "budget frees them"
        );
        let disjoint = vec![
            t_scoped("a", &["x"], &[]),
            t_scoped("b", &["y"], &[]),
            t_scoped("c", &["z"], &[]),
        ];
        assert_eq!(
            parallel_width(&disjoint, Overlap::new(0, &w)).unwrap(),
            3,
            "disjoint"
        );
    }

    #[test]
    fn lanes_sequence_conflicts_onto_one_worker() {
        let w = BTreeMap::new();
        // a,b conflict on core; c is disjoint (io).
        let tickets = vec![
            t_scoped("a", &["core"], &[]),
            t_scoped("b", &["core"], &[]),
            t_scoped("c", &["io"], &[]),
        ];
        let plan = lanes(&tickets, 2, Overlap::new(0, &w)).unwrap();
        // a and b cannot run together, so they are sequenced onto one lane (not dropped).
        assert!(
            plan.lanes.iter().any(|l| {
                let ids: Vec<&str> = l.iter().map(|t| t.id.as_str()).collect();
                ids.contains(&"a") && ids.contains(&"b")
            }),
            "a and b share a lane"
        );
        // c runs concurrently on its own lane; every ready ticket is planned once.
        assert_eq!(plan.lanes.len(), 2);
        assert_eq!(plan.merge_order.len(), 3);
    }

    #[test]
    fn max_overlap_dial_fills_workers_least_cost_first() {
        // Three tickets all rewrite `core`: the disjoint width is 1.
        let tickets = vec![
            t_scoped("a", &["core"], &[]),
            t_scoped("b", &["core"], &[]),
            t_scoped("c", &["core"], &[]),
        ];
        let w = BTreeMap::new();
        // Strict (budget 0): only one fits.
        assert_eq!(
            next(&tickets, 3, Overlap::new(0, &w), &[]).unwrap().len(),
            1
        );
        assert_eq!(tracks(&tickets, Overlap::new(0, &w)).unwrap().len(), 3);
        // Budget 1: every pair costs 1, so all three fill / share one batch.
        let picks = next(&tickets, 3, Overlap::new(1, &w), &[]).unwrap();
        assert_eq!(picks.len(), 3);
        assert!(picks.iter().any(|p| !p.conflicts_with.is_empty()));
        assert!(picks
            .iter()
            .flat_map(|p| &p.conflicts_with)
            .all(|c| c.cost == 1));
        assert_eq!(tracks(&tickets, Overlap::new(1, &w)).unwrap().len(), 1);
    }

    #[test]
    fn ready_filters_and_orders() {
        let tickets = vec![
            t("a", "todo", "p2", &[], &[]),
            t("b", "todo", "p0", &[], &[]),
            t("c", "todo", "p1", &["d"], &[]), // blocked: d not done
            t("d", "in-progress", "p1", &[], &[]), // not dispatchable
        ];
        let r = ready(&tickets).unwrap();
        let ids: Vec<&str> = r.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]); // p0 before p2; c blocked, d in-progress
    }

    #[test]
    fn cycle_is_an_error() {
        let tickets = vec![
            t("a", "todo", "p2", &["b"], &[]),
            t("b", "todo", "p2", &["a"], &[]),
        ];
        assert!(matches!(ready(&tickets), Err(Error::Cycle(_))));
    }

    #[test]
    fn dangling_dependency_is_an_error() {
        let tickets = vec![t("a", "todo", "p2", &["ghost"], &[])];
        assert!(ready(&tickets).is_err());
    }

    #[test]
    fn related_links_do_not_block_or_cycle() {
        // `a` relates to `b` (not done) and they relate to each other (a cycle in the
        // related graph). Neither blocks readiness, and no cycle is reported.
        let tickets = vec![
            t_rel("a", "todo", &[], &["b"]),
            t_rel("b", "in-progress", &[], &["a"]),
        ];
        let ids: Vec<&str> = ready(&tickets)
            .unwrap()
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["a"],
            "a is ready despite relating to a non-done ticket"
        );
        assert!(
            !link_diagnostics(&tickets).iter().any(|d| d.code == "cycle"),
            "a related cycle is not a dependency cycle"
        );
    }

    #[test]
    fn link_diagnostics_flags_missing_related() {
        let tickets = vec![t_rel("a", "todo", &[], &["ghost"])];
        let diags = link_diagnostics(&tickets);
        assert!(diags
            .iter()
            .any(|d| d.code == "missing-related" && d.message.contains("ghost")));
    }

    #[test]
    fn link_diagnostics_flags_orphaned_by_closed_dependency() {
        // `a` (live) depends on `base`, which was closed without completing: a is orphaned.
        let orphan = vec![
            t("base", "closed", "p1", &[], &[]),
            t("a", "todo", "p1", &["base"], &[]),
        ];
        assert!(link_diagnostics(&orphan)
            .iter()
            .any(|d| d.code == "orphaned-by-closed-dep" && d.id.as_deref() == Some("a")));
        // A done dependency is satisfied, not an orphan; a terminal dependent is moot.
        let ok = vec![
            t("base", "done", "p1", &[], &[]),
            t("a", "todo", "p1", &["base"], &[]),
            t("b", "closed", "p1", &["base2"], &[]),
            t("base2", "closed", "p1", &[], &[]),
        ];
        assert!(!link_diagnostics(&ok)
            .iter()
            .any(|d| d.code == "orphaned-by-closed-dep"));
    }

    #[test]
    fn graph_export_carries_edges_and_scoring_metrics() {
        let tickets = vec![
            t("base", "todo", "p0", &[], &[]),
            t("mid", "todo", "p2", &["base"], &[]),
            t("leaf", "todo", "p2", &["mid"], &[]),
        ];
        let g = graph_export(&tickets).unwrap();
        assert_eq!(g.nodes.len(), 3);
        assert_eq!(g.edges.len(), 2);
        let base = g.nodes.iter().find(|n| n.id == "base").unwrap();
        assert_eq!(base.downstream_count, 2, "base unblocks mid + leaf");
        assert_eq!(base.critical_path, 3, "base -> mid -> leaf");
        assert!(g.edges.iter().any(|e| e.from == "mid" && e.to == "base"));
    }

    #[test]
    fn longest_prerequisite_path_is_root_first() {
        let tickets = vec![
            t("base", "todo", "p2", &[], &[]),
            t("mid", "todo", "p2", &["base"], &[]),
            t("leaf", "todo", "p2", &["mid", "base"], &[]),
        ];
        assert_eq!(
            longest_prerequisite_path(&tickets, "leaf").unwrap(),
            vec!["base", "mid", "leaf"]
        );
        assert_eq!(
            longest_prerequisite_path(&tickets, "base").unwrap(),
            vec!["base"]
        );
        assert!(longest_prerequisite_path(&tickets, "ghost").is_err());
    }

    #[test]
    fn tracks_separates_shared_scope() {
        let tickets = vec![
            t("a", "todo", "p1", &[], &["core"]),
            t("b", "todo", "p1", &[], &["core"]), // shares scope with a
            t("c", "todo", "p1", &[], &["io"]),   // disjoint
        ];
        let batches = tracks(&tickets, Overlap::new(0, &BTreeMap::new())).unwrap();
        // a and b must be in different batches; no batch has both.
        for batch in &batches {
            let ids: BTreeSet<&str> = batch.iter().map(|t| t.id.as_str()).collect();
            assert!(!(ids.contains("a") && ids.contains("b")));
        }
        // every dispatchable ticket appears exactly once.
        let total: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(total, 3);
    }

    #[test]
    fn next_prefers_priority() {
        let tickets = vec![
            t("a", "todo", "p2", &[], &["x"]),
            t("b", "todo", "p0", &[], &["y"]),
        ];
        let picks = next(&tickets, 1, Overlap::new(0, &BTreeMap::new()), &[]).unwrap();
        assert_eq!(picks[0].ticket.id, "b");
    }

    #[test]
    fn why_explains_shared_scope_and_disjoint() {
        let tickets = vec![
            t("a", "todo", "p1", &[], &["core"]),
            t("b", "todo", "p1", &[], &["core"]),
            t("c", "todo", "p1", &[], &["io"]),
        ];
        let shared = why(&tickets, "a", "b", 0).unwrap();
        assert!(shared.conflict);
        assert_eq!(shared.shared_scopes, vec!["core"]);
        assert!(!why(&tickets, "a", "c", 0).unwrap().conflict);
        assert!(why(&tickets, "a", "ghost", 0).is_err());
    }

    #[test]
    fn why_explains_dependency_component() {
        let tickets = vec![
            t("a", "todo", "p1", &["b"], &["x"]),
            t("b", "todo", "p1", &[], &["y"]),
        ];
        let w = why(&tickets, "a", "b", 0).unwrap();
        assert!(w.conflict);
        assert!(w.dependency_ordered);
        assert!(w.shared_scopes.is_empty());
    }

    #[test]
    fn why_siblings_of_a_shared_dependency_can_run_in_parallel() {
        // a and b both depend on base but not on each other, with disjoint scopes:
        // no ordering between them, so no conflict (the old weak-component said yes).
        let tickets = vec![
            t("base", "todo", "p1", &[], &["base"]),
            t("a", "todo", "p1", &["base"], &["x"]),
            t("b", "todo", "p1", &["base"], &["y"]),
        ];
        let w = why(&tickets, "a", "b", 0).unwrap();
        assert!(!w.dependency_ordered);
        assert!(!w.conflict);
    }

    #[test]
    fn done_dependency_does_not_serialize_independent_dependents() {
        // base is DONE; a and b depend only on it and have disjoint scopes, so once
        // base is merged they are independent and should run in parallel (one batch).
        let tickets = vec![
            t("base", "done", "p1", &[], &["base-scope"]),
            t("a", "todo", "p1", &["base"], &["x"]),
            t("b", "todo", "p1", &["base"], &["y"]),
        ];
        let batches = tracks(&tickets, Overlap::new(0, &BTreeMap::new())).unwrap();
        assert_eq!(
            batches.len(),
            1,
            "a and b should share one batch; got {batches:?}"
        );
        // And `why` should not order them: neither depends on the other.
        assert!(!why(&tickets, "a", "b", 0).unwrap().dependency_ordered);
    }

    #[test]
    fn closed_dependency_does_not_satisfy_dependents() {
        // base is CLOSED (abandoned), not done: `a` must NOT become ready — a closed
        // prerequisite must never silently unblock work built on top of it.
        let orphaned = vec![
            t("base", "closed", "p1", &[], &[]),
            t("a", "todo", "p1", &["base"], &[]),
        ];
        let ids: Vec<&str> = ready(&orphaned)
            .unwrap()
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert!(
            ids.is_empty(),
            "a is orphaned by a closed dep, not ready: {ids:?}"
        );
        // Contrast: a done prerequisite does satisfy it.
        let done = vec![
            t("base", "done", "p1", &[], &[]),
            t("a", "todo", "p1", &["base"], &[]),
        ];
        let ids: Vec<&str> = ready(&done)
            .unwrap()
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a"]);
    }

    #[test]
    fn next_parallel_picks_are_disjoint() {
        let tickets = vec![
            t("a", "todo", "p0", &[], &["core"]),
            t("b", "todo", "p0", &[], &["core"]), // conflicts with a
            t("c", "todo", "p1", &[], &["io"]),
        ];
        let picks = next(&tickets, 2, Overlap::new(0, &BTreeMap::new()), &[]).unwrap();
        let ids: BTreeSet<&str> = picks.iter().map(|p| p.ticket.id.as_str()).collect();
        // Cannot pick both a and b together (they share scope `core`).
        assert!(!(ids.contains("a") && ids.contains("b")));
        assert_eq!(picks.len(), 2);
        // Disjoint picks report no conflicts.
        assert!(picks.iter().all(|p| p.conflicts_with.is_empty()));
    }

    #[test]
    fn next_allow_overlap_returns_overlapping_picks_annotated() {
        let tickets = vec![
            t("a", "todo", "p0", &[], &["core"]),
            t("b", "todo", "p0", &[], &["core"]), // shares `core` with a
        ];
        let picks = next(&tickets, 2, Overlap::new(i64::MAX, &BTreeMap::new()), &[]).unwrap();
        let ids: BTreeSet<&str> = picks.iter().map(|p| p.ticket.id.as_str()).collect();
        // With --allow-overlap both top-scored picks come back, despite the overlap.
        assert!(ids.contains("a") && ids.contains("b"));
        // ...and each is annotated with the shared scope so the caller can judge it.
        let a = picks.iter().find(|p| p.ticket.id == "a").unwrap();
        assert_eq!(a.conflicts_with.len(), 1);
        assert_eq!(a.conflicts_with[0].ticket, "b");
        assert_eq!(a.conflicts_with[0].scopes, vec!["core"]);
        assert!(!a.conflicts_with[0].related);
    }

    #[test]
    fn related_weight_zero_is_invisible_to_cost_and_tracks() {
        let tickets = vec![
            t_rel("a", "todo", &[], &["b"]),
            t_rel("b", "todo", &[], &[]),
        ];
        let w = BTreeMap::new();
        assert_eq!(pair_cost(&tickets[0], &tickets[1], &w, 0), 0);
        assert_eq!(tracks(&tickets, Overlap::new(0, &w)).unwrap().len(), 1);
        let explain = why(&tickets, "a", "b", 0).unwrap();
        assert!(explain.related);
        assert_eq!(explain.related_cost, 0);
        assert!(!explain.conflict);
    }

    #[test]
    fn related_weight_positive_adds_cost_and_splits_tracks() {
        let tickets = vec![
            t_rel("a", "todo", &[], &["b"]),
            t_rel("b", "todo", &[], &[]),
        ];
        let w = BTreeMap::new();
        assert_eq!(pair_cost(&tickets[0], &tickets[1], &w, 4), 4);
        assert_eq!(
            tracks(&tickets, Overlap::new(0, &w).with_related(4))
                .unwrap()
                .len(),
            2,
            "related cost above budget must split batches"
        );
        assert_eq!(
            tracks(&tickets, Overlap::new(4, &w).with_related(4))
                .unwrap()
                .len(),
            1,
            "related cost within budget may share a batch"
        );
        let explain = why(&tickets, "a", "b", 4).unwrap();
        assert!(explain.related);
        assert_eq!(explain.related_cost, 4);
        assert!(explain.conflict);
        // Coupling is undirected: b does not list a.
        assert!(related_linked(&tickets[0], &tickets[1]));
    }

    #[test]
    fn related_weight_does_not_block_ready_or_cycles() {
        let tickets = vec![
            t_rel("a", "todo", &[], &["b"]),
            t_rel("b", "in-progress", &[], &["a"]),
        ];
        let ids: Vec<&str> = ready(&tickets)
            .unwrap()
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a"]);
        assert_eq!(pair_cost(&tickets[0], &tickets[1], &BTreeMap::new(), 3), 3);
        assert!(!link_diagnostics(&tickets).iter().any(|d| d.code == "cycle"));
    }

    #[test]
    fn next_annotates_related_only_overlap() {
        let tickets = vec![
            t_rel("a", "todo", &[], &["b"]),
            t_rel("b", "todo", &[], &[]),
        ];
        let picks = next(
            &tickets,
            2,
            Overlap::new(i64::MAX, &BTreeMap::new()).with_related(5),
            &[],
        )
        .unwrap();
        assert_eq!(picks.len(), 2);
        let a = picks.iter().find(|p| p.ticket.id == "a").unwrap();
        assert_eq!(a.conflicts_with.len(), 1);
        assert!(a.conflicts_with[0].related);
        assert_eq!(a.conflicts_with[0].cost, 5);
        assert!(a.conflicts_with[0].scopes.is_empty());
    }
}
