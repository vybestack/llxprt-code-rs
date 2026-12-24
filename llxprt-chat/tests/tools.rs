use llxprt_chat::bridge::ToolsPolicy::{self, Native, Yolo};
use llxprt_chat::chat::chat_registry;
use llxprt_chat::chat::reduce_queue::drain_after_completion;
use llxprt_chat::chat::reducer::{enqueue, reduce, Action};
use llxprt_chat::chat::state::Effect;
use llxprt_chat::driver::Driver;
use llxprt_chat::ui::keys::{Key, KeyKind::*};

const OFF: ToolsPolicy = ToolsPolicy::None;

fn launch() -> Driver {
    let mut d = Driver::new(chat_registry().unwrap(), 40, 12);
    d.state.chat.tools_supported = vec![OFF, Native, Yolo];
    d
}

fn open(d: &mut Driver) {
    d.key(Key::ctrl('k'));
    assert!(d.frame_text().contains("Find an action"));
    for c in "tools".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(Enter));
    assert!(d.frame_text().contains("Tools"));
}
#[test]
fn typing_native_then_enter_applies_the_visible_choice() {
    let mut d = launch();
    open(&mut d);
    for c in "native".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.tools, Native);
    assert!(d.state.chat.panel_stack.is_empty());
    d.state.chat.editor.insert("read the fixture");
    let effects = reduce(&mut d.state, &d.registry, Action::Submit);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DispatchTurn { tools: Native, .. }]
    ));
}

#[test]
fn filtered_yolo_needs_explicit_consent_and_a_visible_selection() {
    let mut d = launch();
    open(&mut d);
    d.paste("yolox");
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.tools, OFF);
    d.key(Key::plain(Backspace));
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.picker.selected_id.as_deref(), Some("cancel"));
    assert!(d.frame_text().contains("> Cancel"));
    assert_eq!(d.state.chat.tools, OFF);
    d.key(Key::plain(Down));
    assert!(d.frame_text().contains("> Enable YOLO"));
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.tools, Yolo);
    open(&mut d);
    d.paste("off");
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.tools, OFF);
}

#[test]
fn tools_picker_preserves_the_editor_and_requires_explicit_shell_consent() {
    let mut d = launch();
    d.state.chat.editor.insert("draft");
    d.state.chat.editor.left();
    let caret = d.state.chat.editor.caret;
    open(&mut d);
    assert!(d.frame_text().contains("Off (current)"));
    d.key(Key::plain(Down));
    d.key(Key::plain(Escape));
    assert_eq!(d.state.chat.tools, OFF);
    open(&mut d);
    d.key(Key::plain(Down));
    d.key(Key::plain(Enter));
    assert!(d.frame_text().contains("tools native (no shell)"));
    for enable in [false, true] {
        open(&mut d);
        d.key(Key::plain(Down));
        d.key(Key::plain(Enter));
        assert_eq!(d.state.chat.tools, Native);
        assert_eq!(d.state.chat.picker.selected_id.as_deref(), Some("cancel"));
        if enable {
            d.key(Key::plain(Down));
        }
        d.key(Key::plain(Enter));
        assert_eq!(d.state.chat.tools, if enable { Yolo } else { Native });
    }
    assert!(d.frame_text().contains("tools YOLO (shell)"));
    assert_eq!(d.state.chat.editor.text, "draft");
    assert_eq!(d.state.chat.editor.caret, caret);
    assert!(d.state.chat.panel_stack.is_empty());
}

#[test]
fn old_worker_stays_off_and_new_launch_has_no_permissions() {
    let mut d = Driver::new(chat_registry().unwrap(), 80, 24);
    open(&mut d);
    assert_eq!(d.state.chat.picker.rows.len(), 1);
    assert!(d.frame_text().contains("only supports Off"));
    d.key(Key::plain(Down));
    d.key(Key::plain(Enter));
    d.state.chat.editor.insert("first");
    let effects = reduce(&mut d.state, &d.registry, Action::Submit);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DispatchTurn { tools: OFF, .. }]
    ));
}

#[test]
fn queued_prompts_never_gain_privileges_or_recover_revoked_permissions() {
    let mut d = launch();
    enqueue(&mut d.state, "no tools".into());
    d.state.chat.tools = Yolo;
    enqueue(&mut d.state, "was shell".into());
    open(&mut d);
    d.key(Key::plain(Up));
    d.key(Key::plain(Enter));
    assert_eq!(d.state.chat.tools, Native);
    d.state.chat.tools = Yolo;
    for expected in [OFF, Native] {
        let effects = drain_after_completion(&mut d.state);
        assert!(
            matches!(effects.as_slice(), [Effect::DispatchTurn { tools, .. }] if *tools == expected)
        );
    }
    enqueue(&mut d.state, "do not run tools".into());
    d.state.chat.tools = OFF;
    let effects = drain_after_completion(&mut d.state);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DispatchTurn { tools: OFF, .. }]
    ));
}
