//! Named non-scheduling relationships. Pins name immutable Git objects, not
//! mutable branches. Opaque record versions are resolved by their owning system.
use crate::{
    work::{Link, Target},
    Error, Result, Store, Ticket,
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    process::Command,
};

impl Store {
    pub fn resolve_pin(&self, revision: &str) -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args([
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ])
            .output()?;
        if !out.status.success() {
            return Err(Error::Invalid(format!(
                "cannot resolve revision `{revision}`"
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().into())
    }
    pub fn validate_references(&self, t: &Ticket) -> Result<()> {
        for link in &t.work.links {
            let Some(rel) = self.config.graph.relations.get(&link.relation) else {
                return Err(Error::Invalid(format!(
                    "unknown relation `{}`",
                    link.relation
                )));
            };
            let path = match rel.target {
                Target::Ticket if link.revision.is_none() => continue,
                Target::Ticket => format!("{}/{}.md", self.config.tickets_dir, link.target),
                Target::File => link.target.split('#').next().unwrap_or_default().to_owned(),
                Target::Record => continue,
            };
            let exists = if let Some(rev) = &link.revision {
                if !matches!(rev.len(), 40 | 64)
                    || !rev.bytes().all(|b| b.is_ascii_hexdigit())
                    || self.resolve_pin(rev)? != *rev
                {
                    return Err(Error::Invalid(format!(
                        "expected full commit id for `{path}`"
                    )));
                }
                let out = Command::new("git")
                    .arg("-C")
                    .arg(&self.repo_root)
                    .args(["cat-file", "-t", &format!("{rev}:{path}")])
                    .output()?;
                out.status.success() && out.stdout == b"blob\n"
            } else {
                let root = self.repo_root.canonicalize()?;
                root.join(&path)
                    .canonicalize()
                    .is_ok_and(|p| p.starts_with(&root) && p.is_file())
            };
            if !exists {
                return Err(Error::Invalid(format!(
                    "{}: missing {} target `{}`",
                    t.id, link.relation, link.target
                )));
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Reference<'a> {
    pub from: &'a str,
    #[serde(flatten)]
    pub link: Link,
    pub depth: usize,
}

pub struct Lookup<'a> {
    pub target: &'a str,
    pub relation: Option<&'a str>,
    pub revision: Option<&'a str>,
    pub recursive: bool,
    pub live: bool,
}

/// Trace candidate impacts from tracked file changes, including removed names.
/// A reference is evidence to review, not evidence of a semantic regression.
pub fn impact<'a>(store: &Store, board: &'a [Ticket], base: &str) -> Result<Vec<Reference<'a>>> {
    let rev = store.resolve_pin(base)?;
    let files = crate::guard::diff_names(&store.repo_root, &["--no-renames", &rev, "--"])?;
    let mut roots = Vec::new();
    for file in &files {
        roots.push((file.as_str(), Some(Target::File)));
        if let Some(id) = file
            .strip_prefix(&format!("{}/", store.config.tickets_dir))
            .and_then(|f| f.strip_suffix(".md"))
            .filter(|id| !id.contains('/'))
        {
            roots.push((id, Some(Target::Ticket)));
        }
    }
    Ok(traverse(
        store,
        board,
        roots,
        Lookup {
            target: "",
            relation: None,
            revision: None,
            recursive: true,
            live: false,
        },
    ))
}

/// Walk reverse links once, including dependencies and related edges. Filtering
/// applies at the root; subsequent steps follow only links targeting tickets.
pub fn incoming<'a>(
    store: &Store,
    board: &'a [Ticket],
    q: Lookup<'_>,
) -> Result<Vec<Reference<'a>>> {
    if q.relation.is_some_and(|r| {
        !matches!(r, "depends-on" | "related") && !store.config.graph.relations.contains_key(r)
    }) {
        return Err(Error::Invalid("unknown relation".into()));
    }
    Ok(traverse(store, board, vec![(q.target, None)], q))
}

fn traverse<'a>(
    store: &Store,
    board: &'a [Ticket],
    roots: Vec<(&str, Option<Target>)>,
    q: Lookup<'_>,
) -> Vec<Reference<'a>> {
    let mut index = BTreeMap::<String, Vec<_>>::new();
    for t in board {
        let builtin = |name: &str, ids: &[String]| {
            ids.iter()
                .map(|id| Link {
                    relation: name.into(),
                    target: id.clone(),
                    revision: None,
                })
                .collect::<Vec<_>>()
        };
        for link in t
            .work
            .links
            .iter()
            .cloned()
            .chain(builtin("depends-on", &t.dependencies))
            .chain(builtin("related", &t.related))
        {
            let ty = store
                .config
                .graph
                .relations
                .get(&link.relation)
                .map_or(Target::Ticket, |r| r.target);
            let key = if ty == Target::File && !q.target.contains('#') {
                link.target.split('#').next().unwrap_or_default()
            } else {
                &link.target
            };
            index
                .entry(key.into())
                .or_default()
                .push((t.id.as_str(), link, ty));
        }
    }
    let mut pending: VecDeque<_> = roots
        .into_iter()
        .map(|(key, ty)| (key, ty, 1usize))
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut emitted = BTreeSet::new();
    while let Some((name, target_type, depth)) = pending.pop_front() {
        if !seen.insert((name, target_type)) {
            continue;
        }
        for &(from, ref link, ty) in index.get(name).into_iter().flatten() {
            if target_type.is_some_and(|kind| kind != ty) || (q.live && link.revision.is_some()) {
                continue;
            }
            if depth == 1
                && (q.relation.is_some_and(|r| r != link.relation)
                    || q.revision
                        .is_some_and(|r| Some(r) != link.revision.as_deref()))
            {
                continue;
            }
            if !emitted.insert((from, link)) {
                continue;
            }
            out.push(Reference {
                from,
                link: link.clone(),
                depth,
            });
            if q.recursive {
                pending.push_back((from, Some(Target::Ticket), depth + 1));
            }
        }
    }
    out
}
