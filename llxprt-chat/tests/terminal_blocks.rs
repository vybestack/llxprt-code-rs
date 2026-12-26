//! Removing or expanding one pasted block leaves the others intact in
//! the bytes that are submitted.

use llxprt_chat::chat::compose::insert_paste;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::{chat_registry, plugins::build_app_state};

fn two_blocks() -> (
    llxprt_chat::chat::state::AppState,
    llxprt_chat::host::registry::Registry,
) {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "fixture");
    let mut next = 1;
    insert_paste(&mut state.chat.editor, &mut next, "a\nb\nc\nd", false).expect("first");
    state.chat.editor.insert(" and ");
    insert_paste(&mut state.chat.editor, &mut next, "e\nf\ng\nh", false).expect("second");
    (state, registry)
}

#[test]
fn removing_the_first_block_keeps_the_second() {
    let (mut state, registry) = two_blocks();
    reduce(&mut state, &registry, Action::PasteBlockRemove(1));
    assert_eq!(
        state.chat.editor.expand().expect("expand"),
        " and e\nf\ng\nh"
    );
}

#[test]
fn expanding_the_first_block_keeps_the_second() {
    let (mut state, registry) = two_blocks();
    reduce(&mut state, &registry, Action::PasteBlockExpand(1));
    assert_eq!(
        state.chat.editor.expand().expect("expand"),
        "a\nb\nc\nd and e\nf\ng\nh"
    );
}
