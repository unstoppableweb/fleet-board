//! The card evaluator: decides a resolved filter from an item card alone,
//! for the card-evaluable class ("Live membership"). A
//! server-only condition (favorites, mentions, relative times, staleness,
//! owner state, title text) makes the answer unknown unless another
//! condition decides it, so a client re-queries instead of guessing.
//!
//! The TypeScript evaluator (`crates/board-ui/web/src/query/evaluate.ts`)
//! must agree: both run the shared vectors in
//! `crates/board-core/tests/vectors/filter-eval.json`.

use super::ast::{FilterField, FilterOp, PredicateClass};
use super::resolve::{ResolvedCondition, ResolvedFilter, ResolvedTerm, ResolvedValues};
use crate::item::{ItemCard, ItemId};

/// No more context than the card is needed today; kept for future inputs
/// (a client's clock) without changing [`eval`]'s signature.
#[derive(Debug, Clone, Copy, Default)]
pub struct EvalContext;

/// `Some(true)` or `Some(false)` when the card decides the filter; `None`
/// when a server-only condition leaves it open.
pub fn eval(filter: &ResolvedFilter, card: &ItemCard) -> Option<bool> {
    let mut unknown = false;
    for term in &filter.all {
        let value = match term {
            ResolvedTerm::Condition(condition) => condition_holds(condition, card),
            ResolvedTerm::Any { any } => {
                let mut any_unknown = false;
                let mut hit = false;
                for condition in any {
                    match condition_holds(condition, card) {
                        Some(true) => {
                            hit = true;
                            break;
                        }
                        Some(false) => {}
                        None => any_unknown = true,
                    }
                }
                if hit {
                    Some(true)
                } else if any_unknown {
                    None
                } else {
                    Some(false)
                }
            }
        };
        match value {
            Some(false) => return Some(false),
            Some(true) => {}
            None => unknown = true,
        }
    }
    if unknown { None } else { Some(true) }
}

/// Membership in a single-valued field: `is`/`any_of` hold when the value is
/// in the set, `is_not`/`none_of` when it isn't (an absent value is in none),
/// `empty`/`not_empty` test presence.
fn single<T: PartialEq>(op: FilterOp, value: Option<&T>, set: &[T]) -> Option<bool> {
    Some(match op {
        FilterOp::Is | FilterOp::AnyOf | FilterOp::Prefix => value.is_some_and(|v| set.contains(v)),
        FilterOp::IsNot | FilterOp::NoneOf => !value.is_some_and(|v| set.contains(v)),
        FilterOp::Empty => value.is_none(),
        FilterOp::NotEmpty => value.is_some(),
        _ => return None,
    })
}

/// Membership in a set field: `is`/`any_of` hold when the card has any of the
/// values, `is_not`/`none_of` when it has none, `empty`/`not_empty` test size.
fn set<T: PartialEq>(op: FilterOp, have: &[T], want: &[T]) -> Option<bool> {
    let any = have.iter().any(|h| want.contains(h));
    Some(match op {
        FilterOp::Is | FilterOp::AnyOf => any,
        FilterOp::IsNot | FilterOp::NoneOf => !any,
        FilterOp::Empty => have.is_empty(),
        FilterOp::NotEmpty => !have.is_empty(),
        _ => return None,
    })
}

fn flag(op: FilterOp, value: bool) -> Option<bool> {
    match op {
        FilterOp::True => Some(value),
        FilterOp::False => Some(!value),
        _ => None,
    }
}

fn time(op: FilterOp, at: Option<i64>, bounds: &[i64]) -> Option<bool> {
    let bound = *bounds.first()?;
    Some(match op {
        FilterOp::Before => at.is_some_and(|t| t < bound),
        FilterOp::After => at.is_some_and(|t| t > bound),
        _ => return None,
    })
}

fn condition_holds(condition: &ResolvedCondition, card: &ItemCard) -> Option<bool> {
    if condition.class == PredicateClass::Server {
        return None;
    }
    let op = condition.op;
    let none: &[String] = &[];
    match (&condition.field, &condition.values) {
        (FilterField::Status, ResolvedValues::Statuses(ids)) => {
            single(op, Some(&card.status_id), ids)
        }
        (FilterField::StatusCategory, ResolvedValues::Categories(cats)) => {
            single(op, card.status_category.as_ref(), cats)
        }
        (FilterField::Owner, ResolvedValues::Agents(ids)) => {
            single(op, card.owner.as_ref().map(|o| &o.id), ids)
        }
        (FilterField::Owner, ResolvedValues::None) => {
            single(op, card.owner.as_ref().map(|o| &o.id), &[])
        }
        (FilterField::Creator, ResolvedValues::Agents(ids)) => {
            single(op, Some(&card.created_by.id), ids)
        }
        (FilterField::Subscriber, ResolvedValues::Agents(ids)) => {
            set(op, &card.subscriber_ids, ids)
        }
        (FilterField::Subscriber, ResolvedValues::None) => set(op, &card.subscriber_ids, &[]),
        (FilterField::WaitingOn, ResolvedValues::Agents(ids)) => {
            let have = wait_agent_ids(card);
            set(op, &have, ids)
        }
        (FilterField::WaitingOn, ResolvedValues::None) => {
            let have = wait_agent_ids(card);
            set(op, &have, &[])
        }
        (FilterField::Project, values) => {
            let project = card.project_id.map(ItemId::from);
            let ids = if let ResolvedValues::Items(ids) = values {
                ids.as_slice()
            } else {
                &[]
            };
            single(op, project.as_ref(), ids)
        }
        (FilterField::Parent, values) => {
            let parent = card.parent_id.map(ItemId::from);
            let ids = if let ResolvedValues::Items(ids) = values {
                ids.as_slice()
            } else {
                &[]
            };
            single(op, parent.as_ref(), ids)
        }
        (FilterField::Board, ResolvedValues::Boards(ids)) => single(op, Some(&card.board_id), ids),
        (FilterField::Priority, ResolvedValues::Priorities(levels)) => {
            let bound = levels.first()?;
            match op {
                FilterOp::AtLeast => Some(card.priority >= *bound),
                FilterOp::AtMost => Some(card.priority <= *bound),
                _ => single(op, Some(&card.priority), levels),
            }
        }
        // An item with no due date matches no value and no comparison;
        // `overdue` and `soon` skip completed items.
        (FilterField::Due, values) => {
            let set = if let ResolvedValues::Dues(set) = values {
                set.as_slice()
            } else {
                &[]
            };
            let completed = card.completed_at.is_some();
            let any = set.iter().any(|v| v.matches(card.due, completed));
            let bound = set.first().and_then(|v| v.day());
            match op {
                FilterOp::Is | FilterOp::AnyOf => Some(any),
                FilterOp::IsNot | FilterOp::NoneOf => Some(!any),
                FilterOp::Empty => Some(card.due.is_none()),
                FilterOp::NotEmpty => Some(card.due.is_some()),
                FilterOp::AtLeast => Some(card.due.zip(bound).is_some_and(|(d, b)| d >= b)),
                FilterOp::AtMost => Some(card.due.zip(bound).is_some_and(|(d, b)| d <= b)),
                _ => None,
            }
        }
        // An item with no estimate matches no comparison.
        (FilterField::Estimate, values) => {
            let points = card.estimate.map(crate::Estimate::points);
            let set = if let ResolvedValues::Estimates(set) = values {
                set.as_slice()
            } else {
                &[]
            };
            match op {
                FilterOp::AtLeast => Some(points.zip(set.first()).is_some_and(|(p, b)| p >= *b)),
                FilterOp::AtMost => Some(points.zip(set.first()).is_some_and(|(p, b)| p <= *b)),
                _ => single(op, points.as_ref(), set),
            }
        }
        (FilterField::Label, values) => {
            let slots = if let ResolvedValues::Labels(slots) = values {
                slots.as_slice()
            } else {
                &[]
            };
            let hits =
                |slot: &Vec<crate::id::LabelId>| slot.iter().any(|id| card.labels.contains(id));
            Some(match op {
                FilterOp::IncludesAny => slots.iter().any(hits),
                FilterOp::IncludesAll => slots.iter().all(hits),
                FilterOp::IncludesNone => !slots.iter().any(hits),
                FilterOp::Empty => card.labels.is_empty(),
                FilterOp::NotEmpty => !card.labels.is_empty(),
                _ => return None,
            })
        }
        (FilterField::Blocked, _) => flag(op, card.open_deps.unwrap_or(0) > 0),
        (FilterField::HasPr, _) => flag(op, !card.pull_requests.is_empty()),
        (FilterField::HasAttachments, _) => flag(op, card.attachment_count > 0),
        (FilterField::HasSubtasks, _) => flag(op, card.child_count.unwrap_or(0) > 0),
        (FilterField::Pr, ResolvedValues::PullRequests(want)) => {
            let have: Vec<String> = card.pull_requests.iter().map(ToString::to_string).collect();
            set(op, &have, want)
        }
        (FilterField::Repo, ResolvedValues::Repos(want)) => {
            let have: Vec<String> = card
                .pull_requests
                .iter()
                .map(|pr| format!("{}/{}", pr.owner(), pr.repo()))
                .collect();
            set(op, &have, want)
        }
        (FilterField::Field, values) => {
            let key = condition.key.as_deref()?;
            let have = card
                .fields
                .iter()
                .find(|(k, _)| k.as_str() == key)
                .map(|(_, v)| v.as_str().to_owned());
            let want = if let ResolvedValues::FieldValues(want) = values {
                want.as_slice()
            } else {
                none
            };
            single(op, have.as_ref(), want)
        }
        (FilterField::Created, ResolvedValues::Times(t)) => time(op, Some(card.created_at.0), t),
        (FilterField::Updated, ResolvedValues::Times(t)) => time(op, Some(card.updated_at.0), t),
        (FilterField::StatusChanged, ResolvedValues::Times(t)) => {
            time(op, Some(card.status_changed_at.0), t)
        }
        (FilterField::Completed, ResolvedValues::Times(t)) => {
            time(op, card.completed_at.map(|c| c.0), t)
        }
        (FilterField::Completed, ResolvedValues::None) => {
            single(op, card.completed_at.as_ref(), &[])
        }
        _ => None,
    }
}

fn wait_agent_ids(card: &ItemCard) -> Vec<crate::id::AgentId> {
    if card.waits.is_empty() {
        return card.waiting_on.as_ref().map(|w| w.id).into_iter().collect();
    }
    let mut ids = Vec::with_capacity(card.waits.len());
    for wait in &card.waits {
        if !ids.contains(&wait.agent.id) {
            ids.push(wait.agent.id);
        }
    }
    ids
}
