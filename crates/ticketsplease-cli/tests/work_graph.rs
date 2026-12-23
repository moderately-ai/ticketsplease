//! End-to-end contract for the opt-in work graph and shared-clone dispatch.
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

const BASE: &str = r#"schema_version=1
tickets_dir="tickets"
default_base="main"
[scopes]
board=["tickets/**"]
ui=["ui/**"]
api=["api/**"]
[defaults]
shared_scopes=["board"]
"#;
const GRAPH: &str = r#"
[backlogs.product]
dispatch=false
[backlogs.engineering]
[backlogs.research]
[kinds.feature]
backlog="product"
[kinds.task]
backlog="engineering"
[kinds.trial]
backlog="research"
[fields.risk]
type="enum"
values=["high","low"]
required_in=["in-progress"]
kinds=["task"]
[fields.cost]
type="number"
[fields.checked]
type="boolean"
[fields.proof]
type="string"
required_in=["done"]
[relations.implements]
target="ticket"
[relations.cites]
target="file"
[relations.evaluation]
target="record"
"#;
fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn commit(repo: &Path) {
    git(repo, &["add", "."]);
    git(repo, &["commit", "-qm", "fixture"]);
}
fn board(extra: &str) -> TempDir {
    let root = TempDir::new().unwrap();
    let repo = root.path();
    git(repo, &["init", "-qb", "main"]);
    fs::create_dir(repo.join("tickets")).unwrap();
    fs::write(repo.join("ticketsplease.toml"), format!("{BASE}{extra}")).unwrap();
    fs::write(repo.join("decision.md"), "# Decision\n").unwrap();
    commit(repo);
    root
}
fn result(repo: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ticketsplease"))
        .current_dir(repo)
        .args(args)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?} stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    serde_json::from_slice(bytes).unwrap()
}
fn run(repo: &Path, args: &[&str]) -> Value {
    result(repo, args, 0)
}
fn create(repo: &Path, id: &str, flags: &[&str]) {
    run(
        repo,
        &[&["create", "--title", id, "--id", id][..], flags].concat(),
    );
}

#[test]
fn sibling_claims_are_fenced_across_renewal_steal_release_and_completion() {
    let root = board("");
    let r = root.path();
    create(r, "a", &["--scope", "api"]);
    create(r, "b", &["--scope", "api"]);
    create(r, "c", &["--scope", "ui"]);
    commit(r);
    let other = r.join("worker");
    git(r, &["worktree", "add", "-qb", "tkt/a", "worker"]);
    run(r, &["claim", "a", "--as", "first"]);
    result(&other, &["claim", "a", "--as", "second"], 6);
    assert_eq!(run(&other, &["next"])["picks"][0]["id"], "c");
    assert_eq!(
        run(&other, &["claims", "--all-branches"])["claims"][0]["assignee"],
        "first"
    );
    let first = run(r, &["show", "a"])["lease_id"].clone();
    assert_eq!(run(r, &["claim", "a", "--as", "first"])["renewed"], true);
    assert_eq!(run(r, &["show", "a"])["lease_id"], first);
    assert_eq!(
        run(&other, &["claim", "a", "--as", "second", "--force"])["stolen"],
        true
    );
    result(r, &["set", "a", "--status", "done"], 6);
    result(r, &["set", "--where", "id:a", "--status", "done"], 6);
    result(r, &["release", "a", "--as", "first"], 6);
    result(r, &["close", "a"], 6);
    run(&other, &["release", "a", "--as", "second"]);
    assert_eq!(run(r, &["claims"])["claims"], json!([]));
    run(r, &["claim", "a", "--as", "first", "--ttl", "0"]);
    run(&other, &["claim", "a", "--as", "first"]);
    result(r, &["set", "a", "--status", "done"], 6);
    run(&other, &["set", "a", "--status", "done"]);
    result(r, &["claim", "a", "--as", "third"], 6);
    assert!(run(r, &["claims"])["claims"].as_array().unwrap().is_empty());
}

#[test]
fn stale_callback_cannot_close_new_assignment_in_same_checkout() {
    let root = board("");
    let r = root.path();
    create(r, "one", &[]);
    let first = run(r, &["claim", "one", "--as", "old"]);
    let second = run(r, &["claim", "one", "--as", "new", "--force"]);
    let stale = first["lease_id"].as_str().unwrap();
    let current = second["lease_id"].as_str().unwrap();
    assert_ne!(stale, current);
    result(
        r,
        &["release", "one", "--as", "new", "--if-lease", stale],
        6,
    );
    result(r, &["close", "one", "--if-lease", stale], 6);
    result(
        r,
        &["set", "one", "--status", "done", "--if-lease", stale],
        6,
    );
    run(
        r,
        &["set", "one", "--status", "done", "--if-lease", current],
    );
    run(r, &["reopen", "one"]);
    assert_eq!(run(r, &["next", "--claim", "--as", "another"])["id"], "one");
}

#[test]
fn racing_sibling_worktrees_dispatch_once_even_without_a_commit() {
    let root = board("");
    let r = root.path();
    create(r, "one", &[]);
    commit(r);
    git(r, &["worktree", "add", "-qb", "tkt/one", "worker"]);
    let worker = r.join("worker");
    let barrier = std::sync::Barrier::new(2);
    let compete = |repo: &Path, actor: &str| {
        barrier.wait();
        run(repo, &["next", "--claim", "--as", actor])
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| compete(r, "a"));
        let b = scope.spawn(|| compete(&worker, "b"));
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|v| v["id"] == "one").count(), 1);
    });
    assert_eq!(run(r, &["claims"]), run(&worker, &["claims"]));
}

#[test]
fn prerequisites_must_be_readable_even_when_forcing_a_claim() {
    let root = board("");
    let r = root.path();
    create(r, "pre", &[]);
    create(r, "work", &["--depends-on", "pre"]);
    let path = r.join("tickets/pre.md");
    let before = fs::read(r.join("tickets/work.md")).unwrap();
    fs::remove_file(&path).unwrap();
    for text in [
        None,
        Some("not a ticket"),
        Some("---\nid: other\ntitle: Test\nstatus: done\n---\n"),
    ] {
        if let Some(text) = text {
            fs::write(&path, text).unwrap();
        }
        result(r, &["claim", "work", "--as", "tester", "--force"], 3);
        assert_eq!(fs::read(r.join("tickets/work.md")).unwrap(), before);
    }
    assert_eq!(run(r, &["events"])["events"], json!([]));
}

#[test]
fn ranked_queues_preserve_positions_dependencies_and_cross_queue_overlaps() {
    let root = board(GRAPH);
    let r = root.path();
    create(r, "idea", &["--kind", "feature", "--priority", "p0"]);
    create(
        r,
        "a",
        &[
            "--kind",
            "task",
            "--scope",
            "api",
            "--priority",
            "p0",
            "--field",
            "risk=low",
        ],
    );
    create(
        r,
        "z",
        &[
            "--kind",
            "task",
            "--scope",
            "api",
            "--priority",
            "p3",
            "--field",
            "risk=high",
            "--depends-on",
            "idea",
        ],
    );
    create(r, "trial", &["--kind", "trial", "--scope", "api"]);
    commit(r);
    let args = [
        "rank",
        "z",
        "--before",
        "a",
        "--as",
        "tom",
        "--reason",
        "unblocks two outcomes",
    ];
    run(r, &args);
    assert_eq!(git(r, &["diff", "--name-only"]), "tickets/z.md");
    assert_eq!(run(r, &args)["changed"], false);
    assert_eq!(
        run(r, &["list", "--backlog", "engineering"])["tickets"][0]["id"],
        "z"
    );
    assert_eq!(
        run(r, &["ready", "--backlog", "engineering"])["ready"][0]["id"],
        "a"
    );
    result(
        r,
        &[
            "rank", "a", "--after", "trial", "--as", "tom", "--reason", "bad",
        ],
        3,
    );
    result(r, &["claim", "idea", "--as", "x"], 6);
    run(
        r,
        &[
            "set",
            "idea",
            "--field",
            "proof=Accepted",
            "--status",
            "done",
        ],
    );
    assert_eq!(
        run(r, &["next", "--backlog", "engineering"])["picks"][0]["id"],
        "z"
    );
    assert_eq!(
        run(r, &["tracks", "--backlog", "engineering"])["batches"][0][0]["id"],
        "z"
    );
    assert_eq!(run(r, &["show", "z"])["rank_history"][0]["by"], "tom");
    run(r, &["claim", "trial", "--as", "researcher"]);
    assert_eq!(
        run(r, &["next", "--backlog", "engineering"])["picks"],
        json!([])
    );
    run(r, &["release", "trial", "--as", "researcher"]);
    assert_eq!(
        run(
            r,
            &["next", "--backlog", "engineering", "--claim", "--as", "x"]
        )["id"],
        "z"
    );
}

#[test]
fn field_contract_applies_to_bulk_dry_run_batch_and_claim() {
    let root = board(GRAPH);
    let r = root.path();
    create(
        r,
        "a",
        &[
            "--kind",
            "task",
            "--body",
            "Seven days",
            "--field",
            "checked=false",
            "--field",
            "cost=1.25",
        ],
    );
    create(r, "b", &["--kind", "task", "--field", "risk=low"]);
    result(r, &["claim", "a", "--as", "x"], 3);
    // The ineligible item must never be assigned or starve a valid item.
    assert_eq!(
        run(r, &["rollup"])["incomplete"],
        json!([{"id":"a","missing_fields":["risk"]}])
    );
    assert_eq!(run(r, &["next", "--claim", "--as", "x"])["id"], "b");
    assert_eq!(run(r, &["show", "a"])["status"], "todo");
    run(r, &["release", "b", "--as", "x"]);
    result(r, &["set", "a", "--field", "risk=unknown"], 3);
    result(
        r,
        &[
            "set",
            "a",
            "--status",
            "done",
            "--force",
            "--no-validate",
            "--dry-run",
        ],
        3,
    );
    result(
        r,
        &["set", "--where", "kind:task", "--status", "in-progress"],
        3,
    );
    assert_eq!(run(r, &["show", "b"])["status"], "todo");
    run(r, &["set", "a", "--field", "risk=high"]);
    run(r, &["claim", "a", "--as", "x"]);
    result(r, &["set", "a", "--remove-field", "risk"], 3);
    run(
        r,
        &[
            "view",
            "save",
            "review",
            "field.risk:high AND field.checked:false",
        ],
    );
    let row = &run(r, &["list", "--view", "review"])["tickets"][0];
    assert_eq!(row["fields"]["checked"], false);
    assert_eq!(row["fields"]["cost"], 1.25);
    assert_eq!(
        run(r, &["show", "a"])["body"].as_str().unwrap().trim(),
        "Seven days"
    );
    result(r, &["list", "--where", "NOT field.typo:x"], 3);
    fs::write(
        r.join("batch.json"),
        r#"[{"title":"Good","kind":"feature"},{"title":"Bad","kind":"task","status":"done"}]"#,
    )
    .unwrap();
    result(r, &["create", "--from", "batch.json", "--no-validate"], 3);
    assert!(!r.join("tickets/good.md").exists());
    fs::write(
        r.join("batch.json"),
        r#"[{"title":"Good","kind":"task","fields":{"risk":"low","checked":true}}]"#,
    )
    .unwrap();
    run(r, &["create", "--from", "batch.json"]);
    assert_eq!(run(r, &["show", "good"])["fields"]["checked"], true);
}

#[test]
fn linked_records_survive_rename_and_keep_the_original_revision() {
    let root = board(GRAPH);
    let r = root.path();
    create(r, "feature", &["--kind", "feature"]);
    create(r, "work", &["--kind", "task"]);
    commit(r);
    let rev = git(r, &["rev-parse", "HEAD"]);
    for target in ["feature", "decision.md#decision"] {
        let mut args = vec![
            "link",
            if target == "feature" {
                "work"
            } else {
                "feature"
            },
            "--relation",
            if target == "feature" {
                "implements"
            } else {
                "cites"
            },
            "--target",
            target,
        ];
        run(r, &args);
        args.extend(["--revision", "HEAD"]);
        run(r, &args);
    }
    run(r, &["rename", "feature", "new"]);
    assert_eq!(run(r, &["refs", "new"])["references"][0]["from"], "work");
    let pinned = run(r, &["refs", "feature", "--revision", &rev]);
    assert_eq!(pinned["references"].as_array().unwrap().len(), 1);
    let rows = run(r, &["refs", "decision.md", "--recursive"]);
    assert!(rows["references"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["from"] == "work" && r["depth"] == 2));
    assert_eq!(
        run(r, &["list", "--where", "link.implements:new"])["tickets"][0]["id"],
        "work"
    );
    assert_eq!(run(r, &["lint"])["ok"], true);
    assert_eq!(
        run(r, &["rollup", "--for", "new", "--relation", "implements"])["total"],
        1
    );
    assert_eq!(
        run(
            r,
            &["rollup", "--for", "feature", "--relation", "implements"]
        )["total"],
        0
    );
    assert_eq!(
        run(r, &["refs", "decision.md", "--live"])["references"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    commit(r);
    fs::remove_file(r.join("decision.md")).unwrap();
    let impact = run(r, &["impact", "--since", "HEAD"]);
    assert_eq!(impact["references"].as_array().unwrap().len(), 3);
    assert_eq!(impact["references"][2]["from"], "work");
    result(r, &["lint"], 3);
    run(
        r,
        &[
            "link",
            "new",
            "--relation",
            "cites",
            "--target",
            "decision.md#decision",
            "--remove",
        ],
    );
    assert_eq!(run(r, &["lint"])["ok"], true);
}

#[test]
fn receipts_are_portable_and_find_unrecorded_commits() {
    let root = board("");
    let r = root.path();
    create(r, "a", &[]);
    create(r, "b", &[]);
    commit(r);
    let base = git(r, &["rev-parse", "HEAD"]);
    let parent = run(
        r,
        &[
            "execution",
            "start",
            "a",
            "--as",
            "lead",
            "--assignment",
            "Investigate",
        ],
    );
    let id = parent["executions"][0]["id"].as_str().unwrap();
    let child = run(
        r,
        &[
            "execution",
            "start",
            "b",
            "--as",
            "helper",
            "--assignment",
            "Check",
            "--parent",
            id,
        ],
    );
    let sub = child["executions"][0]["id"].as_str().unwrap();
    run(
        r,
        &[
            "execution",
            "finish",
            sub,
            "--outcome",
            "interrupted",
            "--summary",
            "stopped",
        ],
    );
    run(r, &["rename", "b", "check"]);
    commit(r);
    assert_eq!(run(r, &["reconcile", "--since", &base])["ok"], true);
    fs::write(r.join("feature.rs"), "// result").unwrap();
    commit(r);
    assert_eq!(
        result(r, &["reconcile", "--since", &base], 3)["findings"][0]["issue"],
        "unlinked-commit"
    );
    let args = [
        "execution",
        "finish",
        id,
        "--outcome",
        "succeeded",
        "--summary",
        "Done",
        "--revision",
        "HEAD",
        "--usage",
        "tokens=7",
        "--evidence",
        "test passed",
    ];
    let done = run(r, &args);
    assert_eq!(done, run(r, &args));
    result(
        r,
        &[
            "execution",
            "finish",
            id,
            "--outcome",
            "failed",
            "--summary",
            "rewrite",
        ],
        6,
    );
    result(r, &["delete", "check"], 6);
    commit(r);
    let clone = TempDir::new().unwrap();
    git(
        r,
        &[
            "clone",
            "-q",
            "--no-local",
            ".",
            clone.path().to_str().unwrap(),
        ],
    );
    let history = run(clone.path(), &["execution", "list", "--tree", id]);
    let entries = history["executions"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["ticket"], "check");
    assert_eq!(entries[1]["result"]["outcome"], "interrupted");
    assert_eq!(
        run(clone.path(), &["reconcile", "--since", &base])["ok"],
        true
    );
}

#[test]
fn coverage_policy_comes_from_base_and_cannot_be_relaxed_by_a_worker() {
    let root = board("[guard]\nrequire_coverage=true\n");
    let r = root.path();
    create(r, "work", &[]);
    commit(r);
    git(r, &["switch", "-qc", "tkt/work"]);
    fs::write(r.join("ticketsplease.toml"), BASE).unwrap();
    commit(r);
    let v = result(r, &["guard", "tkt/work", "--warn-collisions"], 6);
    assert_eq!(v["coverage_failure"], true);
    assert_eq!(v["uncovered"], json!(["ticketsplease.toml"]));
}

#[test]
fn parked_is_distinct_and_coverage_is_opt_in() {
    let root = board("");
    let r = root.path();
    create(r, "wait", &["--status", "blocked", "--tag", "feature"]);
    create(r, "work", &["--scope", "api", "--depends-on", "wait"]);
    let rollup = run(r, &["rollup"]);
    assert_eq!(rollup["parked"][0]["id"], "wait");
    assert_eq!(rollup["blocked"][0]["id"], "work");
    commit(r);
    git(r, &["switch", "-qc", "tkt/work"]);
    fs::write(r.join("unmapped"), "test").unwrap();
    commit(r);
    assert_eq!(
        run(r, &["guard", "HEAD", "--ticket", "work"])["conflict"],
        false
    );
    assert_eq!(
        result(
            r,
            &["guard", "HEAD", "--ticket", "work", "--require-coverage"],
            6
        )["uncovered"],
        json!(["unmapped"])
    );
    fs::create_dir(r.join("ui")).unwrap();
    fs::write(r.join("ui/café.md"), "test").unwrap();
    commit(r);
    assert_eq!(
        result(r, &["guard", "HEAD", "--ticket", "work"], 6)["under_declared"],
        json!(["ui"])
    );
}
