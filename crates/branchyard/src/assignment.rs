//! What a delegating parent assigned a child, given to the child in its
//! instructions every turn: the paths it owns ([`crate::scope`]) and the
//! brief the parent shares with all its children (`Activity::Brief`
//! entries on the parent's log).
//!
//! It is read afresh for each turn, so what a parent adds reaches the
//! child's next turn without a message; a running turn is sent a new brief
//! entry by steering, where its harness takes it.

use std::collections::BTreeSet;

use crate::state::{Record, Store};
use crate::Yard;

/// Collect shared brief entries across `record`'s ancestor chain (`root -> ...
/// -> parent`), oldest ancestor first, deduplicated and bounded by
/// [`crate::delegation::BRIEF_MAX`].
pub(crate) fn inherited_brief_entries(store: &Store, record: &Record) -> Vec<String> {
    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::new();
    let mut next = record.info.parent.clone();
    while let Some(ancestor) = next {
        if !visited.insert(ancestor.clone()) {
            break;
        }
        ancestors.push(ancestor.clone());
        next = branchyard_support::best_effort(
            "read ancestor record for shared brief",
            store.backend().read(&ancestor),
        )
        .flatten()
        .and_then(|r| r.info.parent);
    }
    ancestors.reverse();
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;
    for ancestor in ancestors {
        let Ok(list) = crate::delegation::brief_entries(store, &ancestor) else {
            continue;
        };
        for entry in list {
            if !seen.insert(entry.clone()) {
                continue;
            }
            if total_bytes.saturating_add(entry.len()) > crate::delegation::BRIEF_MAX {
                break;
            }
            total_bytes = total_bytes.saturating_add(entry.len());
            entries.push(entry);
        }
    }
    entries
}

/// The text `record`'s next turn is given, or `None` when its parent
/// assigned it nothing beyond its prompt. Read failures leave a part out:
/// the turn still runs, as it would without one.
pub(crate) fn for_turn(yard: &Yard, record: &Record) -> Option<String> {
    let store = yard.store();
    let mut parts: Vec<String> = Vec::new();
    if let Some(scope) = crate::scope::chain(&store, record)
        .ok()
        .and_then(|chain| crate::scope::assignment(&chain))
    {
        parts.push(scope);
    }
    let entries = inherited_brief_entries(&store, record);
    if let Some(brief) = shared_brief(&entries) {
        parts.push(brief);
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The block that carries a parent's brief `entries`; `None` without one.
pub(crate) fn shared_brief(entries: &[String]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    Some(format!(
        "## The shared brief\n\
         Your parent gives this to every child it delegates to, you included; what it adds \
         later appears here too. Follow it. The interfaces it names are fixed: if your task \
         seems to need a different one, ask your parent with `by ask` rather than change it.\n\n{}",
        entries.join("\n\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brief_block_carries_every_entry_in_order() {
        assert_eq!(shared_brief(&[]), None);
        let block = shared_brief(&["Use the Parser trait.".into(), "No new crates.".into()]);
        let block = block.unwrap();
        assert!(block.starts_with("## The shared brief\n"), "{block}");
        let (first, second) = (
            block.find("Use the Parser trait.").unwrap(),
            block.find("No new crates.").unwrap(),
        );
        assert!(first < second, "{block}");
    }

    #[test]
    fn a_brief_fixes_the_interfaces_it_names_and_says_where_to_ask() {
        let block = shared_brief(&["Use the Parser trait.".into()]).unwrap();
        assert!(
            block.contains("The interfaces it names are fixed"),
            "{block}"
        );
        assert!(block.contains("ask your parent with `by ask`"), "{block}");
        assert!(
            !block.contains("unless your task says otherwise"),
            "{block}"
        );
    }
}
