//! Three-way merge of a shared folder, node by node. Pure: the service decides when to call it,
//! signs the result and writes the file.
//!
//! For every node id, with `base` the last version both sides agreed on:
//! equal on both sides, or changed on one side only, merges by itself (a deletion is a change;
//! a move or a reorder is a modification of the node). Anything else is a conflict, unless a
//! [`Choice`] was given for it.

use std::collections::{BTreeMap, BTreeSet};

use portolano_core_model::Node;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    Mine,
    Theirs,
}

/// A node both sides changed in different ways. `None` means "absent on that side".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub id: Uuid,
    pub mine: Option<Node>,
    pub theirs: Option<Node>,
    pub base: Option<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    /// The merged tree. With open conflicts it is partial and must not be published.
    pub nodes: Vec<Node>,
    /// Conflicts without a choice, sorted by id.
    pub conflicts: Vec<Conflict>,
}

type Index<'a> = BTreeMap<Uuid, &'a Node>;

fn index(nodes: &[Node]) -> Index<'_> {
    nodes.iter().map(|n| (n.id(), n)).collect()
}

/// Merges `mine` and `theirs` against their common `base`. `choices` settle conflicts by id.
pub fn merge3(
    base: &[Node],
    mine: &[Node],
    theirs: &[Node],
    choices: &BTreeMap<Uuid, Choice>,
) -> Merged {
    merge_inner(base, mine, theirs, choices, false)
}

/// [`merge3`] when the base is lost: every item that exists only in `theirs` is a conflict
/// (deleted here, or added there: it cannot be told), so nothing comes back silently.
pub fn merge3_lost_base(
    mine: &[Node],
    theirs: &[Node],
    choices: &BTreeMap<Uuid, Choice>,
) -> Merged {
    merge_inner(&[], mine, theirs, choices, true)
}

fn merge_inner(
    base: &[Node],
    mine: &[Node],
    theirs: &[Node],
    choices: &BTreeMap<Uuid, Choice>,
    lost_base: bool,
) -> Merged {
    let (b, m, t) = (index(base), index(mine), index(theirs));
    let ids: BTreeSet<Uuid> = b.keys().chain(m.keys()).chain(t.keys()).copied().collect();

    let mut merged: BTreeMap<Uuid, Node> = BTreeMap::new();
    let mut open: BTreeMap<Uuid, Conflict> = BTreeMap::new();
    for id in ids {
        let (bn, mn, tn) = (b.get(&id), m.get(&id), t.get(&id));
        let pick = if mn == tn || tn == bn {
            mn
        } else if mn == bn && !(lost_base && mn.is_none()) {
            tn
        } else if mn.zip(tn).is_some_and(|(a, c)| only_order_differs(a, c)) {
            // Both sides sorted the same item: the other side's order is as good as mine.
            tn
        } else {
            match choices.get(&id) {
                Some(Choice::Mine) => mn,
                Some(Choice::Theirs) => tn,
                None => {
                    open.insert(id, conflict(id, mn, tn, bn));
                    // Placeholder so children are not orphaned by an undecided conflict.
                    mn.or(tn)
                }
            }
        };
        if let Some(node) = pick {
            merged.insert(id, (*node).clone());
        }
    }

    settle_orphans(&b, &m, &t, choices, &mut merged, &mut open);
    cycles(&m, &t, &mut merged, &mut open);

    Merged {
        nodes: merged.into_values().collect(),
        conflicts: open.into_values().collect(),
    }
}

/// Whether two nodes differ only in their `sort_index`.
fn only_order_differs(a: &Node, b: &Node) -> bool {
    let mut a = a.clone();
    a.set_sort_index(b.sort_index());
    a == *b
}

fn conflict(id: Uuid, m: Option<&&Node>, t: Option<&&Node>, b: Option<&&Node>) -> Conflict {
    Conflict {
        id,
        mine: m.map(|n| (*n).clone()),
        theirs: t.map(|n| (*n).clone()),
        base: b.map(|n| (*n).clone()),
    }
}

/// A node whose parent is gone (deleted on one side while the other side added or moved
/// children into it) is a conflict on the parent. Restoring the parent keeps the children;
/// confirming the deletion removes the whole orphaned subtree.
fn settle_orphans(
    b: &Index,
    m: &Index,
    t: &Index,
    choices: &BTreeMap<Uuid, Choice>,
    merged: &mut BTreeMap<Uuid, Node>,
    open: &mut BTreeMap<Uuid, Conflict>,
) {
    loop {
        let orphans: Vec<(Uuid, Uuid)> = merged
            .values()
            .filter_map(|n| n.parent_id().map(|p| (n.id(), p)))
            .filter(|(_, p)| !merged.contains_key(p))
            .collect();
        if orphans.is_empty() {
            return;
        }
        let mut changed = false;
        for (child, parent) in orphans {
            if !merged.contains_key(&child) {
                continue;
            }
            let (mn, tn, bn) = (m.get(&parent), t.get(&parent), b.get(&parent));
            match choices.get(&parent) {
                Some(Choice::Mine) if mn.is_some() => {
                    if let Some(node) = mn {
                        merged.insert(parent, (*node).clone());
                    }
                    changed = true;
                }
                Some(Choice::Theirs) if tn.is_some() => {
                    if let Some(node) = tn {
                        merged.insert(parent, (*node).clone());
                    }
                    changed = true;
                }
                Some(_) => {
                    // The deletion stands; the child goes with it only if nobody touched it.
                    save_or_drop(child, parent, (b, m, t), merged);
                    changed = true;
                }
                None => {
                    open.entry(parent)
                        .or_insert_with(|| conflict(parent, mn, tn, bn));
                    // Keep the child until the user decides; the merge is not publishable.
                    // Re-adding the parent from whichever side still has it keeps the tree whole.
                    if let Some(node) = mn.or(tn) {
                        merged.insert(parent, (*node).clone());
                        changed = true;
                    } else {
                        save_or_drop(child, parent, (b, m, t), merged);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return;
        }
    }
}

/// The parent of `child` is deleted. A child that is as it was in the base goes with it; one
/// that was added or changed stays, under the nearest ancestor that survives.
// shortcut: with no surviving ancestor (the root itself is gone) the child is dropped, because a
// share has one root; upgrade if root deletion ever becomes possible.
fn save_or_drop(
    child: Uuid,
    parent: Uuid,
    (b, m, t): (&Index, &Index, &Index),
    merged: &mut BTreeMap<Uuid, Node>,
) {
    let Some(node) = merged.get(&child) else {
        return;
    };
    let touched = b.get(&child).is_none_or(|n| **n != *node);
    let mut cur = parent;
    let mut ancestor = None;
    for _ in 0..b.len() + m.len() + t.len() {
        let Some(next) = m
            .get(&cur)
            .or_else(|| t.get(&cur))
            .or_else(|| b.get(&cur))
            .and_then(|n| n.parent_id())
        else {
            break;
        };
        if merged.contains_key(&next) {
            ancestor = Some(next);
            break;
        }
        cur = next;
    }
    match ancestor {
        Some(up) if touched => {
            if let Some(node) = merged.get_mut(&child) {
                node.set_parent_id(Some(up));
            }
        }
        _ => {
            merged.remove(&child);
        }
    }
}

/// Two sides can each move a folder into the other. Nodes on a cycle that differ between the
/// sides become conflicts (a choice for them is honoured by the caller re-checking the result).
fn cycles(
    m: &Index,
    t: &Index,
    merged: &mut BTreeMap<Uuid, Node>,
    open: &mut BTreeMap<Uuid, Conflict>,
) {
    let on_cycle: Vec<Uuid> = merged
        .keys()
        .copied()
        .filter(|start| {
            let mut seen = BTreeSet::new();
            let mut cur = *start;
            while let Some(p) = merged.get(&cur).and_then(|n| n.parent_id()) {
                if p == *start {
                    return true;
                }
                if !seen.insert(p) {
                    return false;
                }
                cur = p;
            }
            false
        })
        .collect();
    for id in on_cycle {
        let (mn, tn) = (m.get(&id), t.get(&id));
        if mn != tn {
            open.entry(id).or_insert_with(|| conflict(id, mn, tn, None));
        }
    }
}

/// True when the merged tree still has a parent loop (a choice can leave one).
pub fn has_cycle(nodes: &[Node]) -> bool {
    let idx = index(nodes);
    idx.keys().any(|start| {
        let mut seen = BTreeSet::new();
        let mut cur = *start;
        while let Some(p) = idx.get(&cur).and_then(|n| n.parent_id()) {
            if !seen.insert(p) {
                return true;
            }
            cur = p;
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use portolano_core_model::{CredentialRef, Folder};

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn folder(n: u128, parent: Option<u128>, name: &str) -> Node {
        Node::Folder(Folder {
            id: id(n),
            parent_id: parent.map(id),
            name: name.into(),
            credential: CredentialRef::Inherit,
            sort_index: None,
            icon: None,
            color: None,
        })
    }

    fn none() -> BTreeMap<Uuid, Choice> {
        BTreeMap::new()
    }

    fn sorted(mut v: Vec<Node>) -> Vec<Node> {
        v.sort_by_key(|n| n.id());
        v
    }

    fn base() -> Vec<Node> {
        vec![
            folder(1, None, "root"),
            folder(2, Some(1), "a"),
            folder(3, Some(1), "b"),
        ]
    }

    #[test]
    fn change_on_one_side_wins() {
        let mut mine = base();
        mine[1] = folder(2, Some(1), "a-mine");
        let r = merge3(&base(), &mine, &base(), &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(sorted(r.nodes.clone()), sorted(mine.clone()));
        let r = merge3(&base(), &base(), &mine, &none());
        assert_eq!(sorted(r.nodes), sorted(mine));
    }

    #[test]
    fn same_change_on_both_sides_is_fine() {
        let mut both = base();
        both[1] = folder(2, Some(1), "same");
        let r = merge3(&base(), &both, &both, &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(sorted(r.nodes), sorted(both));
    }

    #[test]
    fn different_nodes_changed_merge() {
        let mut mine = base();
        mine[1] = folder(2, Some(1), "a-mine");
        let mut theirs = base();
        theirs[2] = folder(3, Some(1), "b-theirs");
        let r = merge3(&base(), &mine, &theirs, &none());
        assert!(r.conflicts.is_empty());
        let names: Vec<&str> = r.nodes.iter().map(|n| n.name()).collect();
        assert_eq!(names, vec!["root", "a-mine", "b-theirs"]);
    }

    #[test]
    fn additions_on_either_side_are_kept() {
        let mut mine = base();
        mine.push(folder(4, Some(1), "mine-new"));
        let mut theirs = base();
        theirs.push(folder(5, Some(1), "theirs-new"));
        let r = merge3(&base(), &mine, &theirs, &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 5);
    }

    #[test]
    fn deletion_of_an_untouched_node_stands() {
        let mine: Vec<Node> = base().into_iter().filter(|n| n.id() != id(3)).collect();
        let r = merge3(&base(), &mine, &base(), &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 2);
        let r = merge3(&base(), &base(), &mine, &none());
        assert_eq!(r.nodes.len(), 2);
    }

    #[test]
    fn both_deleting_is_fine() {
        let gone: Vec<Node> = base().into_iter().filter(|n| n.id() != id(3)).collect();
        let r = merge3(&base(), &gone, &gone, &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 2);
    }

    #[test]
    fn different_edits_of_one_node_conflict_and_choices_settle_it() {
        let mut mine = base();
        mine[1] = folder(2, Some(1), "mine");
        let mut theirs = base();
        theirs[1] = folder(2, Some(1), "theirs");
        let r = merge3(&base(), &mine, &theirs, &none());
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].id, id(2));
        assert_eq!(r.conflicts[0].base.as_ref().map(Node::name), Some("a"));

        let pick = |c| BTreeMap::from([(id(2), c)]);
        let r = merge3(&base(), &mine, &theirs, &pick(Choice::Mine));
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes[1].name(), "mine");
        let r = merge3(&base(), &mine, &theirs, &pick(Choice::Theirs));
        assert_eq!(r.nodes[1].name(), "theirs");
    }

    #[test]
    fn deleted_on_one_side_and_modified_on_the_other_conflicts() {
        let mine: Vec<Node> = base().into_iter().filter(|n| n.id() != id(3)).collect();
        let mut theirs = base();
        theirs[2] = folder(3, Some(1), "edited");
        let r = merge3(&base(), &mine, &theirs, &none());
        assert_eq!(r.conflicts.len(), 1);
        assert!(r.conflicts[0].mine.is_none() && r.conflicts[0].theirs.is_some());

        let r = merge3(
            &base(),
            &mine,
            &theirs,
            &BTreeMap::from([(id(3), Choice::Mine)]),
        );
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 2);
    }

    #[test]
    fn a_move_is_a_modification() {
        let mut mine = base();
        mine[2] = folder(3, Some(2), "b"); // moved under a
        let mut theirs = base();
        theirs[2] = folder(3, Some(1), "b-renamed");
        let r = merge3(&base(), &mine, &theirs, &none());
        assert_eq!(r.conflicts.len(), 1);

        // A move against an untouched node merges.
        let r = merge3(&base(), &mine, &base(), &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes[2].parent_id(), Some(id(2)));
    }

    #[test]
    fn children_added_under_a_deleted_parent_conflict_on_the_parent() {
        let mine: Vec<Node> = base().into_iter().filter(|n| n.id() != id(3)).collect();
        let mut theirs = base();
        theirs.push(folder(4, Some(3), "child"));
        let r = merge3(&base(), &mine, &theirs, &none());
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].id, id(3));

        // Keeping the parent keeps the child; confirming the deletion moves it up.
        let r = merge3(
            &base(),
            &mine,
            &theirs,
            &BTreeMap::from([(id(3), Choice::Theirs)]),
        );
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 4);
        let r = merge3(
            &base(),
            &mine,
            &theirs,
            &BTreeMap::from([(id(3), Choice::Mine)]),
        );
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes.len(), 3);
        let child = r.nodes.iter().find(|n| n.id() == id(4)).expect("child");
        assert_eq!(child.parent_id(), Some(id(1)));
    }

    #[test]
    fn crossed_moves_make_a_cycle_conflict() {
        let mut mine = base();
        mine[1] = folder(2, Some(3), "a"); // a under b
        let mut theirs = base();
        theirs[2] = folder(3, Some(2), "b"); // b under a
        let r = merge3(&base(), &mine, &theirs, &none());
        assert!(!r.conflicts.is_empty());
        assert!(has_cycle(&r.nodes));
    }

    #[test]
    fn conflicts_are_sorted_by_id() {
        let mut mine = base();
        mine[1] = folder(2, Some(1), "m2");
        mine[2] = folder(3, Some(1), "m3");
        let mut theirs = base();
        theirs[1] = folder(2, Some(1), "t2");
        theirs[2] = folder(3, Some(1), "t3");
        let r = merge3(&base(), &mine, &theirs, &none());
        let ids: Vec<Uuid> = r.conflicts.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![id(2), id(3)]);
    }

    #[test]
    fn an_empty_base_turns_every_difference_into_a_conflict() {
        let mine = vec![folder(1, None, "root-mine")];
        let theirs = vec![folder(1, None, "root-theirs")];
        let r = merge3(&[], &mine, &theirs, &none());
        assert_eq!(r.conflicts.len(), 1);
        let r = merge3(&[], &mine, &mine, &none());
        assert!(r.conflicts.is_empty());
    }

    #[test]
    fn a_child_added_under_a_deleted_parent_is_kept_under_the_nearest_ancestor() {
        // Mine deletes "a"; theirs adds "a-new" under it. Choosing mine must not lose "a-new".
        let mine: Vec<Node> = base().into_iter().filter(|n| n.id() != id(2)).collect();
        let mut theirs = base();
        theirs[1] = folder(2, Some(1), "a-renamed");
        theirs.push(folder(4, Some(2), "a-new"));
        let choices = BTreeMap::from([(id(2), Choice::Mine)]);
        let r = merge3(&base(), &mine, &theirs, &choices);
        let kept = r.nodes.iter().find(|n| n.id() == id(4)).expect("kept");
        assert_eq!(kept.parent_id(), Some(id(1)));
        assert!(r.nodes.iter().all(|n| n.id() != id(2)));
        // An untouched child goes with the deleted parent.
        let mut with_child = base();
        with_child.push(folder(5, Some(2), "old child"));
        let mine: Vec<Node> = with_child
            .iter()
            .filter(|n| n.id() != id(2) && n.id() != id(5))
            .cloned()
            .collect();
        let mut theirs = with_child.clone();
        theirs[1] = folder(2, Some(1), "a-renamed");
        let r = merge3(&with_child, &mine, &theirs, &choices);
        assert!(r.nodes.iter().all(|n| n.id() != id(5)));
    }

    #[test]
    fn sorting_the_same_item_on_both_sides_is_not_a_conflict() {
        let sorted_as = |n: u32| {
            let mut v = base();
            v[1].set_sort_index(Some(n));
            v
        };
        let r = merge3(&base(), &sorted_as(1), &sorted_as(2), &none());
        assert!(r.conflicts.is_empty());
        assert_eq!(r.nodes[1].sort_index(), Some(2));
    }

    #[test]
    fn a_lost_base_turns_items_only_in_theirs_into_conflicts() {
        let mine: Vec<Node> = base().into_iter().filter(|n| n.id() != id(3)).collect();
        let r = merge3_lost_base(&mine, &base(), &none());
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].id, id(3));
        assert!(r.conflicts[0].mine.is_none() && r.conflicts[0].theirs.is_some());
    }
}
