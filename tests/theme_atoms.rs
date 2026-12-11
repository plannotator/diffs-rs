//! Theme files and the highlighter's table of scope atoms, which the whole process shares.
//! In its own test binary, so that no other test's theme files count against the budget.

use std::{fs, sync::mpsc, time::Duration};

use diffs_rs::{
    engine::{Engine, Input, Layout, Options, SidebarPreference},
    theme::CustomTheme,
};
use ratatui::{Terminal, backend::TestBackend, layout::Rect, style::Color};
use syntect::parsing::Scope;

/// How many atoms the table holds: a new atom's number is its position in the table.
fn table_size(fresh: &str) -> u16 {
    Scope::new(fresh)
        .expect("the scope table has room")
        .atom_at(0)
}

#[test]
fn theme_files_leave_room_in_the_scope_table_for_the_grammars() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("review.patch");
    fs::write(
        &path,
        "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,1 +1,1 @@\n-fn start() {}\n+fn begin() {}\n",
    )
    .unwrap();
    let (wake, ready) = mpsc::sync_channel(1);
    let options = Options {
        layout: Layout::Split,
        sidebar: SidebarPreference::Hide,
        ..Options::default()
    };
    let mut engine = Engine::open(Input::Patch(path), options, wake).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    let area = Rect::new(0, 0, 80, 10);
    let mut settle = |engine: &mut Engine| loop {
        let _ = ready.try_recv();
        engine.poll().unwrap();
        terminal
            .draw(|frame| engine.draw(frame, area).unwrap())
            .unwrap();
        engine.after_draw();
        let status = engine.status();
        if !status.loading && !status.coloring && !status.preparing_source {
            return terminal.backend().buffer().clone();
        }
        let _ = ready.recv_timeout(Duration::from_millis(20));
    };
    settle(&mut engine);
    let before = table_size("theme_atoms_before");
    // Each file: a keyword color, then 260 entries whose selectors hold 260 new atoms each.
    // `(` is part of an atom, so the 67,600 atoms of one file would fill the table alone.
    for file in 0..3 {
        let mut tokens = vec![
            r##"{ "scope": ["keyword", "storage"], "settings": { "foreground": "#ab12cd" } }"##
                .to_owned(),
        ];
        tokens.extend((0..260).map(|i| {
            let scopes: Vec<String> = (0..260).map(|j| format!(r#""f{file}q{i}(q{j}""#)).collect();
            format!(
                r##"{{ "scope": [{}], "settings": {{ "foreground": "#123456" }} }}"##,
                scopes.join(",")
            )
        }));
        let json = format!(
            r##"{{ "colors": {{}}, "tokenColors": [{}] }}"##,
            tokens.join(",")
        );
        engine
            .set_theme(Some(CustomTheme::from_json(&json).unwrap()))
            .unwrap();
        let buffer = settle(&mut engine);
        // The theme still loads: its first entries color the syntax.
        assert!(
            buffer
                .content()
                .iter()
                .any(|cell| cell.fg == Color::Rgb(0xab, 0x12, 0xcd)),
            "file {file}"
        );
    }
    // All three files together added no more than the budget, 8,192.
    let added = table_size("theme_atoms_after") - before;
    assert!(added <= 8192 + 1, "{added}");
}
