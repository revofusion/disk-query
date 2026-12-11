//! Integration tests for core modules: cli, config, fs, session, review, search,
//! clipboard, keybindings.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use dq_tui::core::{cli, clipboard, config, fs as dfs, keybindings, review, search, session};
use dq_tui::types::{
    ChordKey, CliCommand, Config, EntryMode, KeyChord, NoteKind, ReadError, ReviewNote,
    SearchOptions, Session, SidebarWidth, TextEncoding, TreeFilter,
};
use serde_json::json;

#[test]
fn cli_and_fs_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("hello.rs");
    dfs::write_text_file(&file, "fn main() {}\nlet x = 1;\n", TextEncoding { crlf: true, bom: true, json: None })
        .unwrap();

    // Parse file:line:col argument
    let cmd = cli::parse_args(&[format!("{}:2:5", file.display())], root).unwrap();
    match cmd {
        CliCommand::Open { target, mode } => {
            assert_eq!(mode, EntryMode::SingleFile);
            assert_eq!(target.open_file, Some(file.clone()));
            assert_eq!(target.line, Some(1));
            assert_eq!(target.col, Some(4));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Read text file restores LF and detects CRLF + BOM
    let loaded = dfs::read_text_file(&file).unwrap();
    assert_eq!(loaded.text, "fn main() {}\nlet x = 1;\n");
    assert_eq!(loaded.encoding, TextEncoding { crlf: true, bom: true, json: None });

    // Binary file guard
    let bin = root.join("image.bin");
    fs::write(&bin, b"\x89PNG\r\n\x1a\n\0\0\0").unwrap();
    assert_eq!(dfs::read_text_file(&bin), Err(ReadError::Binary));
}

#[test]
fn config_two_layer_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let user_file = dir.path().join("user/config.json");
    let project_root = dir.path().join("workspace");
    fs::create_dir_all(&project_root).unwrap();

    let user = Config {
        vim: true,
        tab_size: 4,
        sidebar_width: SidebarWidth::Fixed(36),
        ..Config::default()
    };
    config::save_user_config(&user_file, &user).unwrap();

    let loaded_user = config::load_user_config(&user_file);
    assert_eq!(loaded_user, user);

    let mut proj = config::parse_partial(&json!({
        "tabSize": 8,
        "sidebarWidth": "auto",
        "invalidKey": 123,
        "gitScanDepth": 99
    }));
    config::set_key(&mut proj, "wrap", Some(json!(false)));
    config::save_project_config(&project_root, &proj).unwrap();

    let loaded_proj = config::load_project_config(&project_root);
    let effective = config::resolve(&loaded_user, &loaded_proj);
    assert!(effective.vim);
    assert_eq!(effective.tab_size, 8);
    assert_eq!(effective.sidebar_width, SidebarWidth::Auto);
    assert!(!effective.wrap);
    assert_eq!(config::sidebar_columns(effective.sidebar_width, 120), 30);
    assert_eq!(config::sidebar_columns(effective.sidebar_width, 200), 50);
}

#[test]
fn session_and_review_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    let a = proj.join("src/a.rs");
    fs::write(&a, "pub fn a() {}\n").unwrap();

    let sess_file = dir.path().join("sessions.json");
    let sess = Session {
        tabs: vec![a.to_string_lossy().into_owned(), "/does/not/exist.rs".into()],
        active_path: Some("/does/not/exist.rs".into()),
        expanded: vec![proj.join("src").to_string_lossy().into_owned()],
        sidebar: false,
    };
    session::save_session(&sess_file, &proj, &sess, 5000).unwrap();
    let loaded = session::load_session(&sess_file, &proj);
    assert_eq!(loaded.tabs, vec![a.to_string_lossy().into_owned()]);
    assert_eq!(loaded.active_path, Some(a.to_string_lossy().into_owned()));
    assert!(!loaded.sidebar);

    let rev_file = dir.path().join("review.json");
    let n1 = ReviewNote {
        id: review::new_note_id(),
        path: a.to_string_lossy().into_owned(),
        line: 0,
        end_line: 0,
        kind: NoteKind::Suggestion,
        body: "add docs".into(),
        at: 1000,
        parent: None,
        author: Some("user".into()),
    };
    let n2 = ReviewNote {
        id: review::new_note_id(),
        path: a.to_string_lossy().into_owned(),
        line: 0,
        end_line: 0,
        kind: NoteKind::Question,
        body: "from agent".into(),
        at: 1001,
        parent: Some(n1.id.clone()),
        author: Some("agent".into()),
    };
    review::save_notes(&rev_file, &proj, &[n1.clone(), n2.clone()], None, 1001).unwrap();

    // Local session only knew about n1 and removed it; n2 (unseen) must survive.
    let seen: HashSet<String> = [n1.id.clone()].into_iter().collect();
    review::save_notes(&rev_file, &proj, &[], Some(&seen), 1002).unwrap();
    let remaining = review::read_notes(&rev_file, &proj).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, n2.id);
}

#[test]
fn fs_tree_and_search_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/alpha.rs"), "fn greet() {\n    println!(\"hello world\");\n}\n").unwrap();
    fs::write(root.join("src/beta.rs"), "fn world_tour() {}\n").unwrap();
    fs::write(root.join(".secret"), "world\n").unwrap();

    let mut expanded = HashSet::new();
    expanded.insert(root.join("src"));
    let tree = dfs::flatten_visible(
        root,
        &expanded,
        &TreeFilter { show_dotfiles: false, ignored: HashSet::new(), respect_gitignore: false },
    );
    assert_eq!(tree.len(), 3); // src/, alpha.rs, beta.rs (.secret hidden, .git excluded)

    let all_files = dfs::list_all_files(root, 100);
    let ranked = search::fuzzy_filter("alpha", &all_files, 5);
    assert_eq!(ranked.len(), 1);
    assert_eq!(all_files[ranked[0].0], "src/alpha.rs");

    let cancel = AtomicBool::new(false);
    let mut groups = Vec::new();
    let (matches, files) = search::search_project(
        root,
        "world",
        SearchOptions { whole_word: true, case_sensitive: false, regex: false },
        &cancel,
        100,
        &mut |g| groups.extend(g),
    )
    .unwrap();
    // Matches "hello world" in alpha.rs and "world" in .secret, NOT "world_tour"
    assert_eq!(matches, 2);
    assert_eq!(files, 2);

    let targets: Vec<PathBuf> = groups.iter().map(|g| g.path.clone()).collect();
    let (fc, rc) = search::replace_in_files(
        &targets,
        "world",
        "druk",
        SearchOptions { whole_word: true, case_sensitive: false, regex: false },
    )
    .unwrap();
    assert_eq!((fc, rc), (2, 2));
    assert!(fs::read_to_string(root.join("src/alpha.rs")).unwrap().contains("hello druk"));
    assert!(fs::read_to_string(root.join("src/beta.rs")).unwrap().contains("world_tour"));
}

#[test]
fn keybindings_and_osc52() {
    let chord = keybindings::parse_chord("Ctrl+Opt+P").unwrap();
    assert_eq!(chord, KeyChord { ctrl: true, alt: true, shift: false, key: ChordKey::Char('p') });
    assert_eq!(keybindings::format_chord(&chord, "Alt"), "Ctrl+Alt+P");
    assert!(keybindings::matches(
        &chord,
        &KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL | KeyModifiers::SHIFT)
    ));
    assert!(keybindings::binding_problem(&chord).is_none());
    assert!(keybindings::binding_problem(&keybindings::parse_chord("Ctrl+M").unwrap()).is_some());

    let seq = clipboard::osc52("druk-rs");
    assert!(seq.contains("ZHJ1ay1ycw=="));
}
