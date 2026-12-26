use llxprt_chat::chat::chat_registry;
use llxprt_chat::driver::Driver;
use llxprt_chat::ui::keys::{Key, KeyKind};

fn capture(path: &str, w: u16, h: u16, keys: &[Key]) {
    let mut d = Driver::new(chat_registry().expect("registry"), w, h);
    for k in keys {
        d.key(*k);
    }
    let frame = d.frame();
    let mut out = format!(
        "# frame {}x{} frame_no={} cursor={:?} visible={}\n",
        w, h, frame.frame_no, frame.cursor, frame.cursor_visible
    );
    out.push_str(&format!(
        "focus={} first_visible={:?}\n",
        d.focus_name(),
        d.first_visible_line()
    ));
    out.push_str(&frame.text());
    out.push('\n');
    std::fs::write(path, out).expect("write frame");
}

#[test]
fn capture_synthetic_frames() {
    let dir = std::env::var("LLXPRT_FRAME_DIR").unwrap_or_else(|_| "target/frames".to_string());
    std::fs::create_dir_all(&dir).expect("mkdir");
    let type_hello: Vec<Key> = "hello".chars().map(Key::char).collect();
    for (w, h) in [(120, 40), (80, 24), (40, 12)] {
        capture(&format!("{dir}/before-{w}x{h}.txt"), w, h, &type_hello);
        let mut keys = type_hello.clone();
        keys.push(Key::ctrl('k'));
        capture(&format!("{dir}/active-{w}x{h}.txt"), w, h, &keys);
        let mut keys = type_hello.clone();
        keys.push(Key::ctrl('k'));
        for c in "sessions".chars() {
            keys.push(Key::char(c));
        }
        keys.push(Key::plain(KeyKind::Enter));
        capture(&format!("{dir}/picker-{w}x{h}.txt"), w, h, &keys);
        let mut keys = keys.clone();
        keys.push(Key::plain(KeyKind::Enter));
        capture(&format!("{dir}/confirm-{w}x{h}.txt"), w, h, &keys);
        let mut keys = keys.clone();
        keys.push(Key::plain(KeyKind::Escape));
        keys.push(Key::plain(KeyKind::Escape));
        capture(&format!("{dir}/recovered-{w}x{h}.txt"), w, h, &keys);
    }
}
