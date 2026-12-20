use super::*;

fn store() -> (tempfile::TempDir, openat::Dir) {
    let temp = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(temp.path()).unwrap();
    nonce_reservation::initialize(&dir).unwrap();
    ensure_private_subdir(&dir, "journal-pages").unwrap();
    (temp, dir)
}

fn objects(temp: &tempfile::TempDir) -> usize {
    std::fs::read_dir(temp.path().join("journal-pages"))
        .unwrap()
        .count()
}

#[test]
fn a_flush_publishes_each_changed_page_once() {
    let (temp, dir) = store();
    let mut draft = Index::default().draft();
    let large = "x".repeat(INLINE);
    for n in 0..5u32 {
        draft.put(&dir, ("small", n), &n).unwrap();
    }
    draft.put(&dir, "small", &1u32).unwrap();
    draft.put(&dir, "small", &2u32).unwrap();
    draft.put(&dir, "large", &large).unwrap();
    // Only the out-of-line value exists before the flush; no root names it yet.
    assert_eq!(objects(&temp), 1);
    assert_eq!(draft.get::<u32>(&dir, "small").unwrap(), Some(2));
    let index = draft.flush(&dir).unwrap();
    assert_eq!(objects(&temp), 2);
    let mut draft = index.draft();
    draft.put(&dir, ("small", 9u32), &9u32).unwrap();
    draft.put(&dir, ("small", 10u32), &10u32).unwrap();
    let index = draft.flush(&dir).unwrap();
    assert_eq!(objects(&temp), 3);
    let stored: Index = serde_json::from_slice(&encode(&index).unwrap()).unwrap();
    assert_eq!(stored, index);
    assert_eq!(stored.get::<u32>(&dir, "small").unwrap(), Some(2));
    assert_eq!(stored.get::<String>(&dir, "large").unwrap(), Some(large));
    assert_eq!(stored.get::<u32>(&dir, ("small", 10u32)).unwrap(), Some(10));
    assert_eq!(stored.get::<u32>(&dir, "absent").unwrap(), None);
}

#[test]
fn split_trees_keep_every_row_across_flushes() {
    let (_temp, dir) = store();
    let mut draft = Index::default().draft();
    for n in 0..200u32 {
        draft.put(&dir, n, &n).unwrap();
    }
    let mut draft = draft.flush(&dir).unwrap().draft();
    for n in (0..200u32).step_by(7) {
        draft.put(&dir, n, &(n + 1000)).unwrap();
    }
    draft.put(&dir, "wide", &"y".repeat(4 * INLINE)).unwrap();
    // A draft reads its own puts over the committed split tree.
    assert_eq!(draft.get::<u32>(&dir, 7u32).unwrap(), Some(1007));
    assert_eq!(draft.get::<u32>(&dir, 8u32).unwrap(), Some(8));
    let index = draft.flush(&dir).unwrap();
    for n in 0..200u32 {
        let expected = if n % 7 == 0 { n + 1000 } else { n };
        assert_eq!(index.get::<u32>(&dir, n).unwrap(), Some(expected));
    }
    assert_eq!(
        index.get::<String>(&dir, "wide").unwrap(),
        Some("y".repeat(4 * INLINE))
    );
    assert_eq!(index.get::<u32>(&dir, 200u32).unwrap(), None);
}

#[test]
fn leaves_of_worst_case_inline_values_split_to_fit_a_page() {
    let (_temp, dir) = store();
    // Quotes encode to exactly INLINE bytes and double again inside the leaf.
    let quotes = "\"".repeat((INLINE - 2) / 2);
    assert_eq!(encode(&quotes).unwrap().len(), INLINE);
    let mut draft = Index::default().draft();
    for n in 0..ROWS {
        draft.put(&dir, n, &quotes).unwrap();
    }
    let index = draft.flush(&dir).unwrap();
    let Page::Node(children) = open(&dir, &index.0.unwrap(), PAGE).unwrap() else {
        panic!("{ROWS} rows of {INLINE} bytes cannot share one page");
    };
    assert!(children.iter().flatten().count() > 1);
    for n in 0..ROWS {
        assert_eq!(
            index.get::<String>(&dir, n).unwrap().as_ref(),
            Some(&quotes)
        );
    }
}

#[test]
fn a_value_one_byte_over_the_inline_limit_is_its_own_object() {
    let (temp, dir) = store();
    let mut draft = Index::default().draft();
    draft.put(&dir, "inline", &"i".repeat(INLINE - 2)).unwrap();
    assert_eq!(objects(&temp), 0);
    draft.put(&dir, "object", &"o".repeat(INLINE - 1)).unwrap();
    assert_eq!(objects(&temp), 1);
    let index = draft.flush(&dir).unwrap();
    assert_eq!(objects(&temp), 2);
    assert_eq!(
        index.get::<String>(&dir, "object").unwrap(),
        Some("o".repeat(INLINE - 1))
    );
}

#[test]
fn flushing_an_unchanged_draft_writes_nothing() {
    let (temp, dir) = store();
    let mut draft = Index::default().draft();
    draft.put(&dir, "key", &1u8).unwrap();
    let index = draft.flush(&dir).unwrap();
    let written = objects(&temp);
    assert_eq!(index.clone().draft().flush(&dir).unwrap(), index);
    assert_eq!(objects(&temp), written);
}
