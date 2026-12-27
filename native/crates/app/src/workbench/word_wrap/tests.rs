use std::path::Path;

use exthost::scan::scan_extension;
use gpui::TestAppContext;

use crate::editor::injected_text::LINE_LAYOUTS;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;
use crate::workbench::editor_view::LINE_TEXT_RUNS;

/// The layouts and the text styles of a wrapped line do not repeat for each of its view lines.
#[gpui::test]
fn the_view_lines_of_a_wrapped_line_share_its_layout_and_styles(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-wrapped-line-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("long.txt");
    std::fs::write(&file, "word ".repeat(1800)).unwrap();
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), crate::default_settings(), HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.open_file(file.clone(), true, window, cx);
        workbench
    });
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("editor.action.toggleWordWrap", vec![], window, cx));
    cx.run_until_parked();
    let drawn = workbench.read_with(cx, |workbench, _| {
        let editor = workbench.editors.active().unwrap();
        editor.visible_lines(workbench.editors.viewport).len()
    });
    assert!(drawn >= 20, "{drawn} view lines");
    LINE_LAYOUTS.set(0);
    LINE_TEXT_RUNS.set(0);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(LINE_TEXT_RUNS.get(), 1);
    assert!((1..drawn / 2).contains(&LINE_LAYOUTS.get()), "{} layouts for {drawn} view lines", LINE_LAYOUTS.get());
    std::fs::remove_dir_all(dir).unwrap();
}
