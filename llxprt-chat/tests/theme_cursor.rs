use llxprt_chat::{
    chat::chat_registry,
    driver::Driver,
    terminal::Renderer,
    ui::{
        grid::{Color, Style},
        theme::Role,
    },
};
#[test]
fn live_cursor_and_fresh_frame_follow_theme_without_global_color_changes() {
    let mut d = Driver::new(chat_registry().unwrap(), 80, 24);
    let mut renderer = Renderer::default();
    for (bg, block) in [
        (Color::Black, Color::BrightGreen),
        (Color::White, Color::Black),
    ] {
        d.state
            .theme
            .roles
            .insert(Role::Background, Style::new(block, bg));
        d.state
            .theme
            .roles
            .insert(Role::Cursor, Style::new(bg, block));
        let frame = d.frame();
        assert_eq!(frame.cursor_style, Some(Style::new(bg, block)));
        for output in [renderer.frame(&frame), Renderer::default().frame(&frame)] {
            let bytes = String::from_utf8(output).unwrap();
            assert!(bytes.contains(&format!(";{}m", block.bg_ansi())));
            assert!(bytes.contains("\x1b[?25l"));
            assert!(!bytes.contains("\x1b]12;"));
        }
    }
}
