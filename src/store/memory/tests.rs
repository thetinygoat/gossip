use super::{Action, Memory, Outcome, Store, Who};
use crate::store::Registration;

fn save(content: &str) -> Action {
    Action::Remember {
        content: content.into(),
        source: None,
        ttl_days: None,
        distinct_from: vec![],
    }
}

fn recall(store: &mut Store, query: &str, vector: Option<Vec<f32>>, now: i64) -> Vec<Memory> {
    let result = store
        .memory(
            None,
            Action::Recall {
                query: query.into(),
            },
            vector,
            now,
        )
        .unwrap();
    let Outcome::Results(items) = result else {
        panic!("expected search results")
    };
    items
}

#[test]
fn memory_survives_reopening_but_recall_never_extends_its_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    {
        let mut store = Store::open(&path, 6).unwrap();
        store.enable_memory().unwrap();
        let mut fact = save("Workaround for nightly backup failures");
        if let Action::Remember { ttl_days, .. } = &mut fact {
            *ttl_days = Some(1);
        }
        store.memory(None, fact, Some(vec![1., 0.]), 0).unwrap();
    }
    let mut store = Store::open(&path, 6).unwrap();
    store.enable_memory().unwrap();
    let vector = Some(vec![1., 0.]);
    assert_eq!(recall(&mut store, "backup", None, 100)[0].id, 1);
    assert_eq!(
        recall(&mut store, "archiving", vector.clone(), 86_399_999)[0].id,
        1
    );
    assert!(recall(&mut store, "backup", vector, 86_400_000).is_empty());
}

#[test]
fn stale_edits_and_invalid_replacements_do_not_lose_data() {
    let mut store = Store::in_memory(6).unwrap();
    store.enable_memory().unwrap();
    store.memory(None, save("limit is two"), None, 0).unwrap();
    let replace = |reason: &str| Action::Supersede {
        id: 1,
        content: "limit is three".into(),
        reason: reason.into(),
        source: None,
        ttl_days: None,
    };
    assert!(store.memory(None, replace(" "), None, 1).is_err());
    assert_eq!(recall(&mut store, "limit", None, 2).len(), 1);
    assert!(matches!(
        store.memory(None, replace("approved"), None, 3).unwrap(),
        Outcome::Saved(2)
    ));
    assert!(store.memory(None, replace("late edit"), None, 4).is_err());
    store.index_memory(1, &[1., 0.], 5).unwrap();
    assert!(recall(&mut store, "two", Some(vec![1., 0.]), 6).is_empty());
    assert_eq!(recall(&mut store, "limit", None, 7)[0].id, 2);
    assert_eq!(store.unindexed(0, 7).unwrap().unwrap().0, 2);
}

#[test]
fn review_keeps_related_facts_distinct_and_filters_both_indexes() {
    let mut store = Store::in_memory(6).unwrap();
    store.enable_memory().unwrap();
    let vector = Some(vec![1., 0.]);
    store
        .memory(None, save("Policy on payments"), vector.clone(), 0)
        .unwrap();
    let mut next = save("Refund period");
    assert!(matches!(
        store
            .memory(None, save("Refund period"), vector.clone(), 1)
            .unwrap(),
        Outcome::Related(_)
    ));
    if let Action::Remember { distinct_from, .. } = &mut next {
        distinct_from.push(1);
    }
    assert!(matches!(
        store.memory(None, next, vector.clone(), 2).unwrap(),
        Outcome::Saved(2)
    ));
    assert_eq!(recall(&mut store, "payments", vector.clone(), 3)[0].id, 1);
    assert!(recall(&mut store, "apples", Some(vec![0., 1.]), 4).is_empty());
    store
        .memory(None, Action::Delete { id: 1 }, None, 5)
        .unwrap();
    store
        .memory(
            None,
            Action::Forget {
                id: 2,
                reason: "obsolete".into(),
            },
            None,
            6,
        )
        .unwrap();
    assert!(recall(&mut store, "payments", vector, 7).is_empty());
    let count: i64 = store
        .db
        .query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn only_the_owner_can_delete_or_read_history() {
    let mut store = Store::in_memory(6).unwrap();
    store.enable_memory().unwrap();
    let session = "session".to_owned();
    store
        .register(
            &Registration {
                session: session.clone(),
                client: "codex".into(),
                folder: "docs".into(),
                machine: "local".into(),
                name: None,
                fresh: false,
                hooked: false,
            },
            0,
        )
        .unwrap();
    let agent = Who::Session(session);
    store
        .memory(Some(&agent), save("Agent fact"), None, 0)
        .unwrap();
    for action in [
        Action::Delete { id: 1 },
        Action::List {
            all: true,
            before: None,
        },
    ] {
        assert!(store.memory(Some(&agent), action, None, 1).is_err());
    }
    assert_eq!(recall(&mut store, "agent", None, 2).len(), 1);
}

#[test]
fn query_text_is_literal_and_results_are_bounded() {
    let mut store = Store::in_memory(6).unwrap();
    store.enable_memory().unwrap();
    for i in 0..8 {
        let mut item = save(&format!("archive number {i}"));
        if let Action::Remember { distinct_from, .. } = &mut item {
            *distinct_from = (1..=i).collect();
        }
        store.memory(None, item, None, 0).unwrap();
    }
    assert_eq!(recall(&mut store, "archive \" OR *** (", None, 1).len(), 5);
    assert!(recall(&mut store, "***", None, 1).is_empty());
    assert!(store.memory(None, save("  "), None, 1).is_err());
    assert!(store.memory(None, save(&"é".repeat(501)), None, 1).is_err());
    assert!(
        store
            .memory(
                None,
                Action::Remember {
                    content: "no source".into(),
                    source: Some(123),
                    distinct_from: vec![],
                    ttl_days: None
                },
                None,
                1
            )
            .is_err()
    );
}

#[test]
fn a_correction_that_matches_another_memory_still_retires_the_old_one() {
    let mut store = Store::in_memory(6).unwrap();
    store.enable_memory().unwrap();
    store.memory(None, save("limit is two"), None, 0).unwrap();
    let mut other = save("limit is three");
    if let Action::Remember { distinct_from, .. } = &mut other {
        distinct_from.push(1);
    }
    store.memory(None, other, None, 1).unwrap();
    let replace = |id, content: &str| Action::Supersede {
        id,
        content: content.into(),
        reason: "approved".into(),
        source: None,
        ttl_days: Some(1),
    };
    store
        .memory(None, replace(1, "Limit is three"), None, 2)
        .unwrap();
    let found = recall(&mut store, "limit", None, 3);
    assert_eq!(found.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);

    // The same words with a new lifetime are a revision, not a duplicate of themselves.
    store
        .memory(None, replace(2, "limit is three"), None, 4)
        .unwrap();
    let found = recall(&mut store, "limit", None, 5);
    assert_eq!((found[0].id, found[0].expires_at), (3, Some(86_400_004)));
}
