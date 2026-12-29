use llxprt_chat::{
    chat::chat_registry,
    driver::Driver,
    i18n::{render, select},
    ui::keys::Key,
};
#[test]
fn live_language_preserves_query_draft_and_values() {
    let mut d = Driver::new(chat_registry().unwrap(), 80, 25);
    d.state.chat.editor.insert("Á界a\u{301}");
    d.key(Key::ctrl('k'));
    for (lang, word) in [("es", "Buscar"), ("pt", "Buscar"), ("en", "Find an action")] {
        select(lang, &mut d.registry);
        let frame = d.frame_text();
        assert!(frame.contains(word), "{frame}");
        assert_eq!(d.state.chat.editor.text, "Á界a\u{301}");
        assert!(render("turn.failure", &["{1}", "12", "Ω{0}"]).contains("{1}"));
        assert!(render("turn.failure", &["abc", "12", "Ω{0}"]).ends_with("Ω{0}"));
    }
}
