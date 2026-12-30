use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use exthost::scan::scan_extension;
use files::watcher::{Change, ChangeType};
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use crate::editor::Position;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;

/// A workbench over a temp folder whose user settings are `user_settings`.
fn workbench_in<'a>(name: &str, user_settings: &str, cx: &'a mut TestAppContext) -> (PathBuf, gpui::Entity<Workbench>, &'a mut VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-text-files-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("User")).unwrap();
    std::fs::write(dir.join("User/settings.json"), user_settings).unwrap();
    let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
    let settings = Arc::new(Mutex::new(settings));
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.skip_dialogs = true;
        workbench
    });
    (dir, workbench, cx)
}

/// Removes `dir`, which holds the workspace's folders, and tells the workbench what its file watcher would: each folder
/// inside `dir` deleted (`coalesce` drops the deletes below a deleted folder). A test that cleans up while the window
/// still draws leaves no explorer showing files the disk no longer has.
pub(in crate::workbench) fn remove_workspace_from_disk(workbench: &gpui::Entity<Workbench>, dir: &Path, cx: &mut VisualTestContext) {
    std::fs::remove_dir_all(dir).unwrap();
    workbench.update(cx, |workbench, cx| {
        let folders = workbench.workspace().map(|workspace| workspace.folders.iter().map(|folder| folder.fs_path().to_path_buf()).collect::<Vec<_>>()).unwrap_or_default();
        let changes = folders.into_iter().filter(|folder| folder.starts_with(dir)).map(|path| Change { path, kind: ChangeType::Deleted }).collect();
        workbench.files_changed(changes, cx);
    });
}

fn run(workbench: &gpui::Entity<Workbench>, id: &str, args: Vec<serde_json::Value>, cx: &mut VisualTestContext) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(id, args, window, cx)));
    cx.run_until_parked();
}

fn open(workbench: &gpui::Entity<Workbench>, path: &Path, cx: &mut VisualTestContext) {
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(path.to_path_buf(), true, window, cx));
}

fn type_text(workbench: &gpui::Entity<Workbench>, text: &str, cx: &mut VisualTestContext) {
    run(workbench, "type", vec![json!({ "text": text })], cx);
}

fn active_text(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) -> (String, bool) {
    workbench.read_with(cx, |workbench, _| {
        let editor = workbench.editors.active().unwrap();
        (editor.document().lines.join("\n"), editor.is_dirty())
    })
}

#[gpui::test]
fn new_untitled_files_are_named_by_their_first_line(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("untitled", "{}", cx);
    run(&workbench, "workbench.action.files.newUntitledFile", Vec::new(), cx);
    run(&workbench, "workbench.action.files.newUntitledFile", Vec::new(), cx);
    let names = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.editors.iter().map(|editor| workbench.editor_name(editor)).collect::<Vec<_>>());
    assert_eq!(names(cx), ["Untitled-1", "Untitled-2"]);
    type_text(&workbench, "  hello   world", cx);
    assert_eq!(names(cx), ["Untitled-1", "hello world"]);
    std::fs::write(dir.join("User/settings.json"), r#"{ "workbench.editor.untitled.labelFormat": "name" }"#).unwrap();
    workbench.update(cx, |workbench, cx| workbench.reload_changed_settings_files(cx));
    assert_eq!(names(cx), ["Untitled-1", "Untitled-2"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn an_untitled_file_with_a_path_saves_as_that_file_in_its_editor(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as", "{}", cx);
    let target = dir.join("new.txt");
    let uri = json!({ "scheme": "untitled", "path": target.to_string_lossy() });
    workbench.update_in(cx, |workbench, window, cx| workbench.api_open_editor(&[uri], window, cx)).unwrap();
    type_text(&workbench, "abc", cx);
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "abc");
    let (schemes, cursor, dirty) = workbench.read_with(cx, |workbench, _| {
        let schemes: Vec<String> = workbench.editors.editors.iter().chain(&workbench.editors.models).map(|editor| editor.document().scheme.clone()).collect();
        let editor = workbench.editors.active().unwrap();
        (schemes, editor.selection().head, editor.is_dirty())
    });
    assert_eq!(schemes, ["file"], "the untitled model is gone, the file's shows in its place");
    assert_eq!(cursor, Position::new(0, 3), "the cursor stays where it was");
    assert!(!dirty);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn revert_reads_the_file_again_without_writing_it(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("revert", "{}", cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo").unwrap();
    open(&workbench, &file, cx);
    type_text(&workbench, "x", cx);
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    run(&workbench, "workbench.action.files.revert", Vec::new(), cx);
    assert_eq!(active_text(&workbench, cx), ("one\ntwo".to_string(), false));
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), modified, "a revert does not write the file");
    run(&workbench, "undo", Vec::new(), cx);
    assert_eq!(active_text(&workbench, cx), ("xone\ntwo".to_string(), true), "updateModel is one undoable edit");
    std::fs::remove_dir_all(dir).unwrap();
}

fn write_initial_version(path: &Path) {
    std::fs::write(path, "one").unwrap();
    // Make the external write strictly newer even on a file system with coarse timestamps.
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000)).unwrap();
}

fn assert_save_conflict(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) {
    let actions = workbench.read_with(cx, |workbench, _| {
        workbench.notifications.model.items.iter().flat_map(|item| &item.primary).map(|action| action.label.clone()).collect::<Vec<_>>()
    });
    assert_eq!(actions, ["Compare", "Overwrite"]);
}

#[gpui::test]
fn saving_a_file_first_opened_in_a_diff_detects_an_external_change(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("diff-save-conflict", "{}", cx);
    let original = dir.join("original.txt");
    let file = dir.join("working.txt");
    std::fs::write(&original, "base").unwrap();
    write_initial_version(&file);
    let uri = crate::editor::uri_value("file", &file);
    run(&workbench, "_workbench.diff", vec![crate::editor::uri_value("file", &original), uri.clone()], cx);
    assert!(workbench.read_with(cx, |workbench, _| workbench.editors.active_diff().is_some()));
    type_text(&workbench, "local-", cx);
    assert_eq!(active_text(&workbench, cx), ("local-one".into(), true));

    std::fs::write(&file, "changed elsewhere").unwrap();
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed elsewhere");
    assert_save_conflict(&workbench, cx);
    assert_eq!(active_text(&workbench, cx), ("local-one".into(), true));
    run(&workbench, "workbench.files.action.saveIgnoreModifiedSince", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "local-one");
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "base");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The host sends the bytes of a `vscode-userdata` file along; its stat must still be kept (`try_open_document`: not on Windows).
#[cfg(not(windows))]
#[gpui::test]
fn saving_a_user_data_file_opened_by_the_host_detects_an_external_change(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("user-data-save-conflict", "{}", cx);
    let file = dir.join("User/snippets.json");
    write_initial_version(&file);
    let uri = crate::editor::uri_value("vscode-userdata", &file);
    workbench.update(cx, |workbench, cx| {
        workbench.try_open_document(&uri, &json!({}), &json!(b"one"), false, cx).unwrap();
        let edits = json!([{ "resource": uri, "textEdit": { "text": "local-one" } }]);
        workbench.apply_workspace_text_edits(&edits, &json!([]), files::operations::new_undo_group(), None, cx).unwrap();
    });
    std::fs::write(&file, "changed elsewhere").unwrap();
    run(&workbench, "workbench.files.action.saveModel", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed elsewhere");
    assert_save_conflict(&workbench, cx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(not(windows))]
#[gpui::test]
fn saving_after_a_provider_save_compares_with_the_version_it_wrote(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("user-data-provider-save", "{}", cx);
    let file = dir.join("User/snippets.json");
    write_initial_version(&file);
    let uri = crate::editor::uri_value("vscode-userdata", &file);
    let edit = |text: &str, workbench: &mut Workbench, cx: &mut gpui::Context<Workbench>| {
        let edits = json!([{ "resource": uri, "textEdit": { "text": text } }]);
        workbench.apply_workspace_text_edits(&edits, &json!([]), files::operations::new_undo_group(), None, cx).unwrap();
    };
    workbench.update(cx, |workbench, cx| {
        workbench.try_open_document(&uri, &json!({}), &json!(b"one"), false, cx).unwrap();
        edit("saved by the provider", workbench, cx);
        std::fs::write(&file, "saved by the provider").unwrap();
        workbench.provider_saved(&uri, cx).unwrap();
        edit("local", workbench, cx);
    });
    run(&workbench, "workbench.files.action.saveModel", vec![uri.clone()], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "local");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The provider ignores a `vscode-userdata` query, which the model's path keeps.
#[gpui::test]
fn a_user_data_file_with_a_query_opens_with_the_providers_bytes(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("user-data-query", "{}", cx);
    let mut uri = crate::editor::uri_value("vscode-userdata", &dir.join("User/snippets.json"));
    uri["query"] = json!("v=1");
    let lines = workbench.update(cx, |workbench, cx| {
        workbench.try_open_document(&uri, &json!({}), &json!(b"one"), false, cx).unwrap();
        let (scheme, path) = crate::workbench::host_requests::uri_parts(&uri).unwrap();
        workbench.editors.model(scheme, &path).unwrap().document().lines.join("\n")
    });
    assert_eq!(lines, "one");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn saving_after_reopening_with_an_encoding_compares_with_the_file_read_then(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("encoding-save-stat", "{}", cx);
    let file = dir.join("a.txt");
    write_initial_version(&file);
    let uri = crate::editor::uri_value("file", &file);
    workbench.update(cx, |workbench, cx| workbench.try_open_document(&uri, &json!({}), &json!(null), false, cx).unwrap());
    std::fs::write(&file, "changed elsewhere").unwrap();
    workbench.update(cx, |workbench, cx| {
        workbench.try_open_document(&uri, &json!({ "encoding": "iso88591" }), &json!(null), false, cx).unwrap();
        let edits = json!([{ "resource": uri, "textEdit": { "text": "local" } }]);
        workbench.apply_workspace_text_edits(&edits, &json!([]), files::operations::new_undo_group(), None, cx).unwrap();
    });
    run(&workbench, "workbench.files.action.saveModel", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "local");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn saving_a_workspace_edit_to_a_closed_file_detects_an_external_change(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("workspace-edit-save-conflict", "{}", cx);
    let file = dir.join("closed.txt");
    write_initial_version(&file);
    let uri = crate::editor::uri_value("file", &file);
    let edits = json!([{ "resource": uri, "textEdit": { "text": "local-one" } }]);
    workbench.update(cx, |workbench, cx| {
        workbench.apply_workspace_text_edits(&edits, &json!([]), files::operations::new_undo_group(), None, cx).unwrap();
    });
    std::fs::write(&file, "changed elsewhere").unwrap();
    run(&workbench, "workbench.files.action.saveModel", vec![uri.clone()], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed elsewhere");
    assert_save_conflict(&workbench, cx);
    run(&workbench, "workbench.files.action.saveIgnoreModifiedSince", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "local-one");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn a_file_changed_on_disk_fails_the_save_until_overwrite(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("conflict", "{}", cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    open(&workbench, &file, cx);
    type_text(&workbench, "x", cx);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "changed elsewhere").unwrap();
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed elsewhere");
    let message = workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.first().map(|item| (item.message.text(), item.primary.iter().map(|action| action.label.clone()).collect::<Vec<_>>())));
    let expected = "Failed to save 'a.txt': The content of the file is newer. Please compare your version with the file contents or overwrite the content of the file with your changes.";
    assert_eq!(message, Some((expected.to_string(), vec!["Compare".to_string(), "Overwrite".to_string()])));
    let uri = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().uri());
    run(&workbench, "workbench.files.action.saveIgnoreModifiedSince", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "xone");
    assert!(workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.is_empty()), "the message closes once the model saves");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Compare opens the file on disk against the model with the help message; Save again from there shows the help,
/// the title's accept action overwrites the file, reopens the file's editor and closes the conflict editor.
#[gpui::test]
fn compare_opens_the_save_conflict_editor(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("conflict-compare", "{}", cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    open(&workbench, &file, cx);
    type_text(&workbench, "x", cx);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "changed elsewhere").unwrap();
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    let uri = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().uri());
    run(&workbench, "workbench.files.action.resolveConflict", vec![uri.clone()], cx);
    let messages = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().map(|item| item.message.text()).collect::<Vec<_>>());
    let help = super::super::save_conflict::CONFLICT_EDITOR_HELP.to_string();
    assert_eq!(messages(cx), [help.clone()], "the help replaces the save error of the same model");
    workbench.update_in(cx, |workbench, window, cx| {
        let diff = workbench.editors.active_diff().expect("the conflict editor");
        assert_eq!(diff.label.as_deref(), Some("a.txt (in file) \u{2194} a.txt (in RSCode) - Resolve save conflict"));
        assert_eq!((diff.original.scheme.as_str(), diff.modified.scheme.as_str()), ("conflictResolution", "file"));
        let original = workbench.editors.model("conflictResolution", &file).unwrap();
        assert_eq!(original.document().lines.join("\n"), "changed elsewhere");
        assert_eq!(workbench.key_context(window).get("saveConflictResolutionContext"), Some(&json!(true)));
        let _ = cx;
    });
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed elsewhere");
    assert!(messages(cx).iter().all(|message| *message == help), "a save from the conflict editor shows the help again");
    run(&workbench, "workbench.files.action.acceptLocalChanges", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "xone");
    assert!(messages(cx).is_empty());
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.editors.active_diff().is_none(), "the conflict editor closed");
        assert_eq!(workbench.editors.active().unwrap().document().scheme, "file");
    });
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn reverting_a_user_data_conflict_reopens_the_user_data_editor(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("conflict-user-data", "{}", cx);
    let file = dir.join("User/settings.json");
    workbench.update_in(cx, |workbench, window, cx| workbench.open_disk_resource("vscode-userdata", file.clone(), true, window, cx));
    type_text(&workbench, "x", cx);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "{ \"a\": 1 }").unwrap();
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    let uri = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().uri());
    run(&workbench, "workbench.files.action.resolveConflict", vec![uri.clone()], cx);
    run(&workbench, "workbench.files.action.revertLocalChanges", vec![uri], cx);
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.editors.active_diff().is_none(), "the conflict editor closed");
        let document = workbench.editors.active().unwrap().document();
        assert_eq!((document.scheme.as_str(), document.lines.join("\n")), ("vscode-userdata", "{ \"a\": 1 }".to_string()));
    });
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn save_without_formatting_skips_the_save_participants(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("without-formatting", r#"{ "files.trimTrailingWhitespace": true }"#, cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    open(&workbench, &file, cx);
    run(&workbench, "cursorEnd", Vec::new(), cx);
    type_text(&workbench, "  ", cx);
    run(&workbench, "workbench.action.files.saveWithoutFormatting", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one  ");
    type_text(&workbench, " ", cx);
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    std::fs::remove_dir_all(dir).unwrap();
}

/// textFileService.ts `save`: a placeholder has no text model, so a save writes nothing. Its empty document is not
/// written over the file, nor over another one by Save As.
#[gpui::test]
fn saving_a_placeholder_keeps_the_file(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-placeholder", r#"{ "workbench.editorLargeFileConfirmation": 0.001 }"#, cx);
    let (binary, large) = (b"\0\0\0\x14ftypqt  ".to_vec(), vec![b'a'; 4096]);
    let target = dir.join("target.txt");
    std::fs::write(&target, "target").unwrap();
    for (name, bytes) in [("a.bin", &binary), ("large.txt", &large)] {
        let file = dir.join(name);
        std::fs::write(&file, bytes).unwrap();
        open(&workbench, &file, cx);
        assert!(workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().open_error.is_some()), "{name}");
        type_text(&workbench, "x", cx);
        assert_eq!(active_text(&workbench, cx), (String::new(), false), "typing in {name}");
        for command in ["workbench.action.files.save", "workbench.action.files.saveWithoutFormatting", "workbench.action.files.saveAs"] {
            run(&workbench, command, Vec::new(), cx);
            assert_eq!(std::fs::read(&file).unwrap().len(), bytes.len(), "{command} of {name}");
        }
        assert!(!workbench.update(cx, |workbench, cx| workbench.do_save_as("file", &file, target.clone(), Default::default(), cx)), "{name}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target", "Save As of {name}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// textFileService.ts `doSaveAs`: a file without a text model is copied, and the copy opens in place of its placeholder.
#[gpui::test]
fn save_as_of_a_placeholder_copies_the_file(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-copy", r#"{ "workbench.editorLargeFileConfirmation": 0.001 }"#, cx);
    let (binary, large) = (b"\0\0\0\x14ftypqt  ".to_vec(), vec![b'a'; 4096]);
    let file = |name: &str| dir.join(name);
    std::fs::write(file("a.bin"), &binary).unwrap();
    std::fs::write(file("large.txt"), &large).unwrap();
    for name in ["clean.txt", "dirty.txt"] {
        std::fs::write(file(name), "one").unwrap();
    }
    std::fs::hard_link(file("a.bin"), file("link.bin")).unwrap();
    let save_as = |source: &str, target: &str, cx: &mut VisualTestContext| {
        let (source, target) = (dir.join(source), dir.join(target));
        open(&workbench, &source, cx);
        assert!(workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().open_error.is_some()), "{}", source.display());
        let saved = workbench.update(cx, |workbench, cx| workbench.save_as("file".into(), source, Default::default(), cx));
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        cx.run_until_parked();
        super::saved_now(saved)
    };
    let tabs = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.editors.iter().map(|editor| editor.document().name()).collect::<Vec<_>>());

    open(&workbench, &file("a.bin"), cx);
    open(&workbench, &file("clean.txt"), cx);
    open(&workbench, &file("dirty.txt"), cx);
    type_text(&workbench, "x", cx);
    assert_eq!(save_as("a.bin", "b.bin", cx), Some(true));
    assert_eq!((std::fs::read(file("a.bin")).unwrap(), std::fs::read(file("b.bin")).unwrap()), (binary.clone(), binary.clone()));
    assert_eq!(tabs(cx), ["b.bin", "clean.txt", "dirty.txt"]);
    assert_eq!(save_as("b.bin", "missing/c.bin", cx), Some(false));
    assert_eq!(tabs(cx), ["b.bin", "clean.txt", "dirty.txt"]);
    assert!(workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().any(|item| item.message.text().starts_with("Failed to save 'c.bin': "))));

    // The file itself, under its own name and another one.
    assert_eq!(save_as("a.bin", "a.bin", cx), Some(false));
    assert_eq!(save_as("a.bin", "link.bin", cx), Some(true));
    assert_eq!((std::fs::read(file("a.bin")).unwrap(), std::fs::read(file("link.bin")).unwrap()), (binary.clone(), binary));

    // An open target: clean text follows the file, unsaved text stays and its save finds the conflict.
    assert_eq!(save_as("large.txt", "clean.txt", cx), Some(true));
    assert_eq!(active_text(&workbench, cx), ("a".repeat(4096), false));
    assert_eq!(save_as("large.txt", "dirty.txt", cx), Some(true));
    assert_eq!(active_text(&workbench, cx), ("xone".to_owned(), true));
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read(file("dirty.txt")).unwrap(), large);
    assert!(!tabs(cx).contains(&"large.txt".to_owned()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Another name of the same file as the target writes nothing, so unsaved text open under that name still saves.
#[gpui::test]
fn save_as_of_a_placeholder_onto_the_same_file_leaves_its_text(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-copy-same", r#"{ "workbench.editorLargeFileConfirmation": 0.001 }"#, cx);
    let (large, link) = (dir.join("large.txt"), dir.join("link.txt"));
    std::fs::write(&large, "a".repeat(4096)).unwrap();
    std::fs::hard_link(&large, &link).unwrap();
    open(&workbench, &large, cx);
    let saved = workbench.update(cx, |workbench, cx| {
        let document = workbench.resolve_document("file", &link, &json!(null)).unwrap();
        workbench.editors.open_model(document);
        workbench.update_model("file", &link, "edited", false, cx);
        workbench.save_as("file".into(), large.clone(), Default::default(), cx)
    });
    cx.simulate_new_path_selection(|_| Some(link.clone()));
    cx.run_until_parked();
    assert_eq!(super::saved_now(saved), Some(true));
    assert_eq!(active_text(&workbench, cx), ("edited".to_owned(), true));
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "edited", "the save finds the file it last saw");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The copy is what the target's open editors show: a missing file's page becomes the page of the new file, and clean
/// text is read again though the copy has the size and time of the file it replaced.
#[gpui::test]
fn save_as_of_a_placeholder_refreshes_the_open_target(cx: &mut TestAppContext) {
    use crate::editor::OpenError;
    let (dir, workbench, cx) = workbench_in("save-as-copy-open", "{}", cx);
    let (source, missing, clean) = (dir.join("a.bin"), dir.join("missing.bin"), dir.join("clean.txt"));
    for (file, bytes) in [(&source, b"a\0\0\0b"), (&clean, b"older")] {
        std::fs::write(file, bytes).unwrap();
        std::fs::File::options().write(true).open(file).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap();
    }
    workbench.update(cx, |workbench, cx| {
        let document = workbench.read_file_editor_document("file", &missing, false, false);
        assert_eq!(document.open_error, Some(OpenError::NotFound));
        workbench.editors.open(document, false);
        workbench.editors_changed(cx);
    });
    open(&workbench, &clean, cx);
    for (target, text, error) in [(&missing, "", Some(OpenError::Binary(5))), (&clean, "a\0\0\0b", None)] {
        open(&workbench, &source, cx);
        let saved = workbench.update(cx, |workbench, cx| workbench.save_as("file".into(), source.clone(), Default::default(), cx));
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        cx.run_until_parked();
        assert_eq!(super::saved_now(saved), Some(true));
        workbench.read_with(cx, |workbench, _| {
            let document = workbench.editors.active().unwrap().document();
            assert_eq!((&document.path, document.lines.concat(), document.open_error.clone()), (target, text.to_owned(), error));
        });
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// textFileEditorModel.ts `resolveFromContent`: clean text of the target takes the copy's encoding with its text, so a
/// save writes the copy's encoding again.
#[gpui::test]
fn save_as_of_a_placeholder_gives_the_open_target_its_encoding(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-copy-encoding", r#"{ "workbench.editorLargeFileConfirmation": 0.001 }"#, cx);
    let (source, target) = (dir.join("utf16.txt"), dir.join("target.txt"));
    let utf16 = |text: &str| [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect::<Vec<u8>>();
    let text = "é".repeat(2048);
    std::fs::write(&source, utf16(&text)).unwrap();
    std::fs::write(&target, "older").unwrap();
    open(&workbench, &target, cx);
    open(&workbench, &source, cx);
    let saved = workbench.update(cx, |workbench, cx| workbench.save_as("file".into(), source.clone(), Default::default(), cx));
    cx.simulate_new_path_selection(|_| Some(target.clone()));
    cx.run_until_parked();
    assert_eq!(super::saved_now(saved), Some(true));
    assert_eq!(active_text(&workbench, cx), (text.clone(), false));
    run(&workbench, "cursorTop", Vec::new(), cx);
    type_text(&workbench, "x", cx);
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read(&target).unwrap(), utf16(&format!("x{text}")));
    std::fs::remove_dir_all(dir).unwrap();
}

/// One group shows the page of a missing file, the other the text it has since. The copy's text shows in both.
#[gpui::test]
fn save_as_of_a_placeholder_refreshes_a_page_beside_the_text_model(cx: &mut TestAppContext) {
    use crate::editor::OpenError;
    let (dir, workbench, cx) = workbench_in("save-as-copy-two-groups", "{}", cx);
    let (source, target) = (dir.join("a.bin"), dir.join("missing.txt"));
    std::fs::write(&source, b"a\0\0\0b").unwrap();
    workbench.update(cx, |workbench, cx| {
        let document = workbench.read_file_editor_document("file", &target, false, false);
        workbench.editors.open(document, false);
        workbench.editors_changed(cx);
    });
    run(&workbench, "workbench.action.splitEditor", Vec::new(), cx);
    std::fs::write(&target, "older").unwrap();
    workbench.update(cx, |workbench, cx| workbench.reopen_file_editor("file", &target, false, true, cx));
    let shown = |cx: &mut VisualTestContext| {
        workbench.read_with(cx, |workbench, _| {
            let tabs = workbench.editors.all_tabs().filter(|tab| tab.document().path == target);
            tabs.map(|tab| (tab.document().open_error.clone(), tab.document().lines.concat())).collect::<Vec<_>>()
        })
    };
    assert_eq!(shown(cx), [(None, "older".to_owned()), (Some(OpenError::NotFound), String::new())]);
    open(&workbench, &source, cx);
    let saved = workbench.update(cx, |workbench, cx| workbench.save_as("file".into(), source.clone(), Default::default(), cx));
    cx.simulate_new_path_selection(|_| Some(target.clone()));
    cx.run_until_parked();
    assert_eq!(super::saved_now(saved), Some(true));
    let tabs = shown(cx);
    assert!(tabs.len() > 1 && tabs.iter().all(|tab| *tab == (None, "a\0\0\0b".to_owned())), "{tabs:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A binary file open as a placeholder is not replaced by a Save As: nothing changes until its tab is closed.
#[gpui::test]
fn save_as_over_an_open_placeholder_changes_nothing(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-over-placeholder", "{}", cx);
    let (source, target, bytes) = (dir.join("a.txt"), dir.join("b.bin"), b"\0\0\0\x14ftypqt  ");
    std::fs::write(&source, "one").unwrap();
    std::fs::write(&target, bytes).unwrap();
    open(&workbench, &source, cx);
    open(&workbench, &target, cx);
    let save_as = |workbench: &mut Workbench, cx: &mut gpui::Context<Workbench>| workbench.do_save_as("file", &source, target.clone(), Default::default(), cx);
    assert!(!workbench.update(cx, save_as));
    let shown = workbench.read_with(cx, |workbench, _| (workbench.editors.active().unwrap().document().open_error.clone(), workbench.notifications.model.items.first().map(|item| item.message.text())));
    let message = "Failed to save 'b.bin': The file is not displayed in the text editor because it is either binary or uses an unsupported text encoding.";
    assert_eq!(shown, (Some(crate::editor::OpenError::Binary(bytes.len() as u64)), Some(message.to_owned())));
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    run(&workbench, "workbench.action.closeActiveEditor", Vec::new(), cx);
    assert!(workbench.update(cx, save_as));
    assert_eq!((std::fs::read_to_string(&target).unwrap(), active_text(&workbench, cx)), ("one".to_owned(), ("one".to_owned(), false)));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A Save As to a missing file whose placeholder is open. A read-only path keeps the placeholder. After a write that
/// fails the tab has the text, which Retry writes. A file created since the placeholder opened is a conflict.
#[gpui::test]
fn save_as_to_a_missing_file_with_a_placeholder(cx: &mut TestAppContext) {
    use crate::editor::OpenError;
    let (dir, workbench, cx) = workbench_in("save-as-missing", r#"{ "files.readonlyInclude": { "**/locked.txt": true } }"#, cx);
    let source = dir.join("a.txt");
    std::fs::write(&source, "one").unwrap();
    let save_as = |target: &Path, before: &dyn Fn(), cx: &mut VisualTestContext| {
        open(&workbench, &source, cx);
        workbench.update(cx, |workbench, cx| {
            let document = workbench.read_file_editor_document("file", target, false, false);
            assert_eq!(document.open_error, Some(OpenError::NotFound));
            workbench.editors.open(document, false);
            workbench.editors_changed(cx);
            before();
            let saved = workbench.do_save_as("file", &source, target.to_path_buf(), Default::default(), cx);
            (saved, workbench.editors.model("file", target).unwrap().document().open_error.clone())
        })
    };
    let (locked, new, late) = (dir.join("locked.txt"), dir.join("new.txt"), dir.join("late.txt"));
    assert_eq!(save_as(&locked, &|| (), cx), (false, Some(OpenError::NotFound)));
    assert!(!locked.exists());
    assert_eq!(save_as(&new, &|| (), cx), (true, None));
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "one");
    assert_eq!(save_as(&late, &|| std::fs::write(&late, "late").unwrap(), cx), (false, None));
    assert_eq!(std::fs::read_to_string(&late).unwrap(), "late");
    for (folder, created, left) in [("retry", None, "one"), ("conflict", Some("someone else's"), "someone else's"), ("empty", Some(""), "")] {
        let target = dir.join(folder).join("b.txt");
        assert_eq!(save_as(&target, &|| (), cx), (false, None), "{folder}");
        std::fs::create_dir(dir.join(folder)).unwrap();
        if let Some(created) = created {
            std::fs::write(&target, created).unwrap();
        }
        let uri = workbench.read_with(cx, |workbench, _| workbench.editors.model("file", &target).unwrap().document().uri());
        run(&workbench, "workbench.files.action.saveModel", vec![uri], cx);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), left, "{folder}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A workspace edit does not start from a placeholder's empty document, and rejects before it opens another file.
#[gpui::test]
fn a_workspace_edit_of_a_placeholder_is_rejected(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("edit-placeholder", "{}", cx);
    let (text, binary) = (dir.join("a.txt"), dir.join("b.bin"));
    std::fs::write(&text, "one").unwrap();
    std::fs::write(&binary, b"a\0\0\0b").unwrap();
    open(&workbench, &binary, cx);
    let range = json!({ "startLineNumber": 1, "startColumn": 1, "endLineNumber": 1, "endColumn": 1 });
    let edit = |path: &Path| json!({ "resource": { "scheme": "file", "path": path.to_string_lossy() }, "textEdit": { "range": range, "text": "x" } });
    let applied = workbench.update(cx, |workbench, cx| workbench.apply_workspace_text_edits(&json!([edit(&text), edit(&binary)]), &json!([]), files::operations::new_undo_group(), None, cx));
    assert!(applied.is_err());
    assert_eq!(active_text(&workbench, cx), (String::new(), false));
    assert!(workbench.read_with(cx, |workbench, _| workbench.editors.model("file", &text).is_none()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// One group shows the target's placeholder, the other its text after Open Anyway, edited since. That text is the
/// file's model: another encoding does not read over it, and `doSaveAsTextFile` takes it, so its edits undo.
#[gpui::test]
fn save_as_over_a_placeholder_takes_the_text_model_of_another_group(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-over-two-groups", "{}", cx);
    let (source, target) = (dir.join("a.txt"), dir.join("b.bin"));
    std::fs::write(&source, "one").unwrap();
    std::fs::write(&target, b"a\0\0\0b").unwrap();
    open(&workbench, &target, cx);
    run(&workbench, "workbench.action.splitEditor", Vec::new(), cx);
    workbench.update(cx, |workbench, cx| workbench.reopen_file_editor("file", &target, false, true, cx));
    type_text(&workbench, "unsaved ", cx);
    run(&workbench, "workbench.action.focusFirstEditorGroup", Vec::new(), cx);
    let encoded = workbench.update(cx, |workbench, cx| {
        let editor = workbench.editors.active().unwrap();
        assert!(editor.document().open_error.is_some());
        let uri = editor.document().uri();
        workbench.set_model_encoding(&uri, "file", &target, "utf16le", None, cx)
    });
    assert!(encoded.is_err(), "the file has unsaved text");
    open(&workbench, &source, cx);
    assert!(workbench.update(cx, |workbench, cx| workbench.do_save_as("file", &source, target.clone(), Default::default(), cx)));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
    let texts = |cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|tab| (tab.document().open_error.clone(), tab.document().lines.concat())).collect::<Vec<_>>());
    assert_eq!(texts(cx), vec![(None, "one".to_owned()); 2]);
    run(&workbench, "undo", Vec::new(), cx);
    assert_eq!(texts(cx), vec![(None, "unsaved a\0\0\0b".to_owned()); 2]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn clean_models_follow_their_file_and_deleted_files_orphan_them(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("on-disk", "{}", cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    open(&workbench, &file, cx);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "two\nlines").unwrap();
    let changed = |kind| vec![Change { path: file.clone(), kind }];
    workbench.update(cx, |workbench, cx| workbench.files_changed(changed(ChangeType::Updated), cx));
    assert_eq!(active_text(&workbench, cx), ("two\nlines".to_string(), false));

    // textFileEditorModelManager.ts: never reload dirty models.
    run(&workbench, "cursorTop", Vec::new(), cx);
    type_text(&workbench, "x", cx);
    std::fs::write(&file, "three").unwrap();
    workbench.update(cx, |workbench, cx| workbench.files_changed(changed(ChangeType::Updated), cx));
    assert_eq!(active_text(&workbench, cx), ("xtwo\nlines".to_string(), true));

    std::fs::remove_file(&file).unwrap();
    workbench.update(cx, |workbench, cx| workbench.files_changed(changed(ChangeType::Deleted), cx));
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| workbench.text_files.orphaned.contains(&file)));
    std::fs::write(&file, "back").unwrap();
    workbench.update(cx, |workbench, cx| workbench.files_changed(changed(ChangeType::Added), cx));
    assert!(workbench.read_with(cx, |workbench, _| !workbench.text_files.orphaned.contains(&file)));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn files_associations_change_the_language_of_models_without_a_picked_one(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("associations", "{}", cx);
    let (a, b) = (dir.join("a.foo"), dir.join("b.foo"));
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    open(&workbench, &a, cx);
    open(&workbench, &b, cx);
    workbench.update(cx, |workbench, cx| workbench.set_active_language("plaintext", cx));
    std::fs::write(dir.join("User/settings.json"), r#"{ "files.associations": { "*.foo": "markdown" } }"#).unwrap();
    workbench.update(cx, |workbench, cx| workbench.reload_changed_settings_files(cx));
    let languages = workbench.read_with(cx, |workbench, _| workbench.editors.editors.iter().map(|editor| editor.document().language_id.clone()).collect::<Vec<_>>());
    assert_eq!(languages, ["markdown", "plaintext"], "b's language was picked");
    std::fs::remove_dir_all(dir).unwrap();
}

/// textFileEditorModel.ts `onDidChangeFilesAssociation` fires for every model of the manager, whichever group shows it.
#[gpui::test]
fn files_associations_change_the_language_of_a_model_in_another_group(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("associations-other-group", "{}", cx);
    let a = dir.join("a.foo");
    std::fs::write(&a, "a").unwrap();
    open(&workbench, &a, cx);
    crate::workbench::editor_groups::tests::move_active_editor_to_another_group(&workbench, cx);
    std::fs::write(dir.join("User/settings.json"), r#"{ "files.associations": { "*.foo": "markdown" } }"#).unwrap();
    workbench.update(cx, |workbench, cx| workbench.reload_changed_settings_files(cx));
    let language = workbench.read_with(cx, |workbench, _| workbench.editors.model("file", &a).unwrap().document().language_id.clone());
    assert_eq!(language, "markdown");
    std::fs::remove_dir_all(dir).unwrap();
}

/// textFileEditorModelManager.ts keeps a model while an editor of any group holds it: its picked language and orphan
/// mark stay when its only editor is in another group.
#[gpui::test]
fn a_model_in_another_group_keeps_its_picked_language_and_orphan_mark(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("model-state-other-group", "{}", cx);
    let a = dir.join("a.txt");
    std::fs::write(&a, "a").unwrap();
    open(&workbench, &a, cx);
    workbench.update(cx, |workbench, _| {
        workbench.text_files.preferred_languages.insert(("file".into(), a.clone()));
        workbench.text_files.orphaned.insert(a.clone());
    });
    crate::workbench::editor_groups::tests::move_active_editor_to_another_group(&workbench, cx);
    let kept = workbench.read_with(cx, |workbench, _| (workbench.text_files.preferred_languages.contains(&("file".into(), a.clone())), workbench.text_files.orphaned.contains(&a)));
    assert_eq!(kept, (true, true));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn a_write_locked_file_saves_after_overwrite(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("locked", "{}", cx);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one").unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    open(&workbench, &file, cx);
    type_text(&workbench, "x", cx);
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    let message = workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.first().map(|item| (item.message.text(), item.primary.iter().map(|action| action.label.clone()).collect::<Vec<_>>())));
    let expected = "Failed to save 'a.txt': File is read-only. Select 'Overwrite' to attempt to make it writeable.";
    assert_eq!(message, Some((expected.to_string(), vec!["Overwrite".to_string(), "Save As...".to_string(), "Revert".to_string()])));
    let uri = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().uri());
    run(&workbench, "workbench.files.action.unlock", vec![uri], cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "xone");
    assert!(!files::disk::write_locked(&std::fs::metadata(&file).unwrap()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A `vscode-userdata` model reads, saves and follows its file on disk through FileUserDataProvider, as `file` ones do.
#[gpui::test]
fn user_data_models_save_and_follow_their_file(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("user-data", "{}", cx);
    let file = dir.join("User/settings.json");
    workbench.update_in(cx, |workbench, window, cx| workbench.open_disk_resource(files::user_data::SCHEME, file.clone(), true, window, cx));
    let scheme = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().scheme.clone());
    assert_eq!(scheme, files::user_data::SCHEME);
    assert_eq!(active_text(&workbench, cx), ("{}".to_string(), false));
    type_text(&workbench, "x", cx);
    run(&workbench, "workbench.action.files.save", Vec::new(), cx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x{}");
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "{ \"a\": 1 }").unwrap();
    workbench.update(cx, |workbench, cx| workbench.files_changed(vec![Change { path: file.clone(), kind: ChangeType::Updated }], cx));
    assert_eq!(active_text(&workbench, cx), ("{ \"a\": 1 }".to_string(), false));
    std::fs::remove_dir_all(dir).unwrap();
}

/// explorerService.ts `onDidChangeFiles`: the watcher reports a workspace folder deleted from outside as the folder
/// alone (`coalesce` drops the deletes below it), and the explorer, which read the folder's children as it drew,
/// draws again without them.
#[gpui::test]
fn a_workspace_folder_deleted_from_outside_draws_the_explorer_again(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = crate::workbench::goto_symbol::tests::open(cx, "deleted-root", "text\n");
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let _observer = {
        let notified = notified.clone();
        cx.update(|_, cx| cx.observe(&workbench, move |_, _| notified.set(notified.get() + 1)))
    };
    std::fs::remove_dir_all(&dir).unwrap();
    workbench.update(cx, |workbench, cx| workbench.files_changed(vec![Change { path: dir.clone(), kind: ChangeType::Deleted }], cx));
    assert!(notified.get() > 0, "the explorer still shows the folder's children");
}

/// A gate for a release build: a branch switch that changes 30,000 files, the most upstream's watcher buffers
/// (parcelWatcher.ts `maxBufferedWork`), with 50 tabs open stays inside one 60 Hz frame.
#[gpui::test]
#[ignore]
fn a_branch_switch_with_many_tabs_takes_less_than_a_frame(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("branch-switch", "{}", cx);
    for tab in 0..50 {
        let file = dir.join(format!("tab-{tab}.txt"));
        std::fs::write(&file, "one").unwrap();
        open(&workbench, &file, cx);
    }
    let edited = dir.join("tab-7.txt");
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&edited, "two").unwrap();
    let mut changes: Vec<Change> = (0..30_000).map(|file| Change { path: dir.join(format!("src/folder-{}/file-{file}.ts", file % 300)), kind: ChangeType::Updated }).collect();
    changes.push(Change { path: edited.clone(), kind: ChangeType::Updated });
    let mut times: Vec<f64> = (0..20)
        .map(|_| {
            let changes = changes.clone();
            let start = std::time::Instant::now();
            workbench.update(cx, |workbench, cx| workbench.files_changed(changes, cx));
            start.elapsed().as_secs_f64() * 1000.
        })
        .collect();
    times.sort_by(f64::total_cmp);
    eprintln!("branch switch: median {:.2} ms, max {:.2} ms", times[10], times[19]);
    let text = workbench.read_with(cx, |workbench, _| workbench.editors.model("file", &edited).unwrap().document().lines.join("\n"));
    assert_eq!(text, "two", "the open file still follows the disk");
    assert!(times[10] < 16., "median {:.2} ms, the gate is 16 ms", times[10]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A Save As over a file whose only editor is in another group shows it in the source's place too, one model in both.
#[gpui::test]
fn save_as_over_a_file_open_in_another_group(cx: &mut TestAppContext) {
    let (dir, workbench, cx) = workbench_in("save-as-other-group", "{}", cx);
    let (source, target) = (dir.join("a.txt"), dir.join("b.txt"));
    std::fs::write(&source, "one").unwrap();
    std::fs::write(&target, "two").unwrap();
    open(&workbench, &target, cx);
    crate::workbench::editor_groups::tests::move_active_editor_to_another_group(&workbench, cx);
    open(&workbench, &source, cx);
    assert!(workbench.update(cx, |workbench, cx| workbench.do_save_as("file", &source, target.clone(), Default::default(), cx)));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
    type_text(&workbench, "new ", cx);
    let tabs = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().filter(|tab| tab.document().scheme == "file").map(|tab| (tab.document().path.clone(), tab.document().lines.concat(), tab.preview)).collect::<Vec<_>>());
    assert_eq!(tabs, vec![(target.clone(), "new one".to_owned(), false); 2]);
    std::fs::remove_dir_all(dir).unwrap();
}
