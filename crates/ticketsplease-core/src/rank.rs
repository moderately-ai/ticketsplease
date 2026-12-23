//! Relative ordering with sparse, variable-length hexadecimal keys. A move only
//! rewrites its own ticket. An untouched item has an implicit key derived from
//! its stable slug; a fresh move gets a unique suffix for concurrent insertions.
use crate::{ids, work::Move, Error, Result, Ticket};
use std::cmp::Ordering;

pub enum Placement<'a> {
    Before(&'a str),
    After(&'a str),
    Top,
    Bottom,
}

pub fn position(t: &Ticket) -> String {
    t.work.position().map_or_else(
        || {
            let mut key = String::from("8");
            for b in t.work.rank_seed.as_ref().unwrap_or(&t.id).as_bytes() {
                use std::fmt::Write;
                write!(key, "{b:02x}").unwrap();
            }
            key.push('1');
            key
        },
        str::to_owned,
    )
}

/// No semantic ordering between backlogs: group named queues by name. Only
/// unranked tickets use the caller's legacy tie-break (priority or score).
pub fn compare(a: &Ticket, b: &Ticket) -> Ordering {
    match (&a.work.backlog, &b.work.backlog) {
        (Some(x), Some(y)) => x
            .cmp(y)
            .then_with(|| position(a).cmp(&position(b)))
            .then_with(|| a.id.cmp(&b.id)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

fn between(left: &str, right: &str) -> Result<String> {
    if !right.is_empty() && left >= right {
        return Err(Error::Invalid(
            "rank keys collide; move one of the tied items first".into(),
        ));
    }
    let mut prefix = String::new();
    let mut open = right.is_empty();
    for i in 0..=left.len().max(right.len()) {
        let digit = |s: &str, otherwise| {
            s.as_bytes()
                .get(i)
                .and_then(|c| (*c as char).to_digit(16))
                .unwrap_or(otherwise)
        };
        let low = digit(left, 0);
        let high = if open { 16 } else { digit(right, 16) };
        if high > low + 1 {
            prefix.push(char::from_digit((low + high) / 2, 16).unwrap());
            prefix.push_str(&ids::new_id().replace('-', ""));
            prefix.push('1');
            return Ok(prefix);
        }
        prefix.push(char::from_digit(low, 16).unwrap());
        open |= low < high;
    }
    Err(Error::Invalid("invalid rank boundary".into()))
}

pub fn move_ticket(
    ticket: &mut Ticket,
    board: &[Ticket],
    placement: Placement<'_>,
    by: &str,
    reason: &str,
) -> Result<bool> {
    let backlog = ticket
        .work
        .backlog
        .clone()
        .ok_or_else(|| Error::Invalid("rank requires a ticket with a backlog".into()))?;
    if by.trim().is_empty() || reason.trim().is_empty() {
        return Err(Error::Invalid(
            "rank requires a nonempty actor and reason".into(),
        ));
    }
    let mut queue = board
        .iter()
        .filter(|t| t.work.backlog == ticket.work.backlog)
        .collect::<Vec<_>>();
    queue.sort_by(|a, b| compare(a, b));
    let index = |q: &[&Ticket], target: &str| {
        q.iter().position(|t| t.id == target).ok_or_else(|| {
            Error::Invalid(format!(
                "`{target}` must be a different ticket in backlog `{backlog}`"
            ))
        })
    };
    let previous = index(&queue, &ticket.id)?;
    queue.remove(previous);
    let i = match placement {
        Placement::Before(id) => index(&queue, id)?,
        Placement::After(id) => index(&queue, id)? + 1,
        Placement::Top => 0,
        Placement::Bottom => queue.len(),
    };
    if previous == i {
        return Ok(false);
    }
    let left = queue[..i].last().map(|t| position(t)).unwrap_or_default();
    let right = queue.get(i).map(|t| position(t)).unwrap_or_default();
    let mut work = ticket.work.clone();
    work.moves.push(Move {
        position: between(&left, &right)?,
        by: by.to_string(),
        reason: reason.to_string(),
        at: ids::now_secs(),
        backlog,
    });
    ticket.set_work(work)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn densely_inserted_ranks_remain_strictly_between_neighbors() {
        for (a, b) in [("", "001"), ("a", "a001"), ("eff", "f"), ("ff", "")] {
            let mut right = b.to_owned();
            for _ in 0..150 {
                let key = between(a, &right).unwrap();
                assert!(a < key.as_str() && (right.is_empty() || key < right));
                right = key;
            }
        }
    }
}
