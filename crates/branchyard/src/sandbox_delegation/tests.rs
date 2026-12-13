use super::*;

fn binding(hub: &Arc<Hub>, branch: &str, turn: u64, parent: Option<Active>) -> Binding {
    Binding {
        hub: hub.clone(),
        fence: Fence {
            branch: branch.into(),
            incarnation: 1,
            generation: turn,
            turn,
        },
        parent,
        delegates: true,
    }
}

fn grant(id: &str) -> Grant {
    Grant {
        id: id.into(),
        generation: 1,
        expires_ms: branchyard_support::time::now_ms() + 60_000,
        issuer: "scheduler".into(),
    }
}

#[test]
fn retiring_a_turn_fences_an_in_flight_child_and_cannot_evict_its_successor() {
    let hub = Arc::new(Hub::default());
    let old = binding(&hub, "parent", 1, None);
    let root = grant("root");
    old.activated(&root).unwrap();
    old.activated(&root).unwrap();
    let parent = lock(&hub.sandbox_parents).get("parent").cloned();
    let child = binding(&hub, "child", 1, parent);
    let work = Grant {
        id: "child".into(),
        ..root.clone()
    };
    let newer = binding(&hub, "parent", 2, None);
    let next = grant("next");
    assert!(newer.activated(&next).is_err());
    old.retire();
    assert!(child.activated(&work).is_err());
    newer.activated(&next).unwrap();
    drop(old);
    assert!(child.activated(&work).is_err());
    assert_eq!(lock(&hub.sandbox_parents)["parent"].grant.id, "next");
    drop(newer);
    assert!(lock(&hub.sandbox_parents).is_empty());
}

#[test]
fn child_cannot_change_issuer_reuse_the_parent_or_outlive_it() {
    let hub = Arc::new(Hub::default());
    let parent = binding(&hub, "parent", 1, None);
    let root = grant("root");
    parent.activated(&root).unwrap();
    let active = lock(&hub.sandbox_parents).get("parent").cloned();
    let child = binding(&hub, "child", 1, active);
    let work = Grant {
        id: "child".into(),
        ..root.clone()
    };
    assert!(child.activated(&root).is_err());
    for invalid in [
        Grant {
            issuer: "other".into(),
            ..work.clone()
        },
        Grant {
            expires_ms: root.expires_ms + 1,
            ..work.clone()
        },
        Grant {
            expires_ms: 0,
            ..work.clone()
        },
    ] {
        assert!(child.activated(&invalid).is_err());
    }
    assert!(!lock(&hub.sandbox_parents).contains_key("child"));
    child.activated(&work).unwrap();
    assert_eq!(lock(&hub.sandbox_parents).len(), 2);
    drop(child);
    assert_eq!(lock(&hub.sandbox_parents).len(), 1);
}
