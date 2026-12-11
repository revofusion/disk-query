use std::fs;
use std::io::Write;
use std::path::PathBuf;

use dq::builder::build_and_write_index;
use dq::delta::NodeRef;
use dq::format::delta_path_for;
use dq::index::MmapIndex;
use dq::scanner::{scan_tree, ScanOptions};
use dq::updater::{apply_delta_update, compact_index, DirtyEvent};

#[test]
fn dqi2_scan_delta_overlay_queries_and_compaction() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(root.join("alpha/nested")).unwrap();
    fs::create_dir_all(root.join("beta")).unwrap();

    let write_bytes = |p: PathBuf, len: usize| {
        let mut f = fs::File::create(p).unwrap();
        f.write_all(&vec![b'x'; len]).unwrap();
    };
    write_bytes(root.join("alpha/a.bin"), 40_000);
    write_bytes(root.join("alpha/nested/deep.bin"), 80_000);
    write_bytes(root.join("beta/b.bin"), 10_000);

    // Hardlink test: total apparent size must NOT double-count a.bin!
    fs::hard_link(root.join("alpha/a.bin"), root.join("beta/a_hardlink.bin")).unwrap();

    let idx_path = tmp.path().join("test.dqi");
    let opts = ScanOptions {
        threads: 4,
        ..ScanOptions::default()
    };
    let scan = scan_tree(&root, &opts).unwrap();
    let summary = build_and_write_index(&scan, &idx_path, 42).unwrap();

    assert_eq!(summary.total_size, 130_000);
    assert_eq!(summary.total_files, 4);
    assert_eq!(summary.total_dirs, 4);

    // Zero-copy DQI2 mmap verification
    let idx = MmapIndex::open(&idx_path).unwrap();
    assert_eq!(idx.effective_last_event_id(), 42);
    assert!(idx.overlay().is_none());
    let alpha_ref = idx.lookup_path(&root.join("alpha")).unwrap();
    let beta_ref = idx.lookup_path(&root.join("beta")).unwrap();
    assert_eq!(
        idx.node_view(alpha_ref).size + idx.node_view(beta_ref).size,
        130_000
    );

    let hits = idx.find("deep", NodeRef::Base(0), 0, 10, true, false);
    assert_eq!(hits.len(), 1);
    assert_eq!(idx.name_bytes(hits[0]), b"deep.bin");
    drop(idx);

    // Structural + size mutations -> applied ONLY to tiny `.delta` sidecar (base `.dqi` immutable!)
    let base_mtime_before = fs::metadata(&idx_path).unwrap().modified().unwrap();
    write_bytes(root.join("beta/b.bin"), 50_000); // +40k
    fs::create_dir_all(root.join("beta/gamma")).unwrap();
    write_bytes(root.join("beta/gamma/huge.bin"), 200_000); // +200k
    fs::remove_file(root.join("alpha/nested/deep.bin")).unwrap(); // -80k

    let dirty = vec![
        DirtyEvent {
            path: root.join("beta"),
            rescan_subtree: false,
        },
        DirtyEvent {
            path: root.join("alpha/nested"),
            rescan_subtree: false,
        },
    ];
    let stats = apply_delta_update(&idx_path, &dirty, &opts, 99).unwrap();
    assert_eq!(stats.dirty_dirs_processed, 2);
    assert!(stats.delta_bytes > 0);
    assert!(delta_path_for(&idx_path).exists());
    // Base `.dqi` was NEVER rewritten!
    assert_eq!(fs::metadata(&idx_path).unwrap().modified().unwrap(), base_mtime_before);

    // Verify queries seamlessly reflect base + delta overlay!
    let idx2 = MmapIndex::open(&idx_path).unwrap();
    assert!(idx2.overlay().is_some());
    assert_eq!(idx2.effective_last_event_id(), 99);
    assert_eq!(idx2.node_view(NodeRef::Base(0)).size, 290_000);
    assert_eq!(stats.root_alloc, idx2.node_view(NodeRef::Base(0)).alloc);

    let top2 = idx2.top(NodeRef::Base(0), 10, true, false, false, false);
    assert_eq!(idx2.name_bytes(top2[0]), b"beta");
    assert!(idx2.node_view(top2[0]).size >= 250_000);

    // Parallel recursive top --files must find huge.bin first and NOT return deleted deep.bin!
    let top_files = idx2.top(NodeRef::Base(0), 10, true, true, false, true);
    assert_eq!(idx2.name_bytes(top_files[0]), b"huge.bin");
    assert!(top_files.iter().all(|&r| idx2.name_bytes(r) != b"deep.bin"));

    // Parallel SIMD find must find huge.bin and NOT return deleted deep.bin!
    assert_eq!(idx2.find("huge", NodeRef::Base(0), 0, 10, true, false).len(), 1);
    assert_eq!(idx2.find("deep", NodeRef::Base(0), 0, 10, true, false).len(), 0);
    drop(idx2);

    // Now compact base + delta into clean DQI2 (streaming .meta/.fmask/names) and verify `.delta` disappears!
    let compacted = compact_index(&idx_path).unwrap();
    assert_eq!(compacted.total_size, 290_000);
    assert!(!delta_path_for(&idx_path).exists());

    let idx3 = MmapIndex::open(&idx_path).unwrap();
    assert!(idx3.overlay().is_none());
    assert!(idx3.fmasks().is_some());
    assert_eq!(idx3.effective_last_event_id(), 99);
    assert_eq!(idx3.node_view(NodeRef::Base(0)).size, 290_000);
    assert_eq!(idx3.node_view(NodeRef::Base(0)).alloc, compacted.total_alloc);
    assert!(idx3.lookup_path(&root.join("beta/gamma/huge.bin")).is_some());
    assert!(idx3.lookup_path(&root.join("alpha/nested/deep.bin")).is_none());
    let fuzzy_hits = dq::fuzzy::fuzzy_search(&idx3, "gamma/huge.bin", 10, true, Some(0), Some(2));
    assert_eq!(fuzzy_hits.len(), 1);
    assert_eq!(idx3.name_bytes(fuzzy_hits[0].node), b"huge.bin");
    let meta_mmap = idx3.open_meta().unwrap().expect("meta sidecar after compact");
    assert_eq!(idx3.meta_slice(&meta_mmap).len(), idx3.header().node_count as usize);

    // Verify open_without_fmask skips fmask mmap cleanly
    let idx_no_fmask = MmapIndex::open_without_fmask(&idx_path).unwrap();
    assert!(idx_no_fmask.fmasks().is_none());
    assert_eq!(idx_no_fmask.node_view(NodeRef::Base(0)).size, 290_000);
    drop(idx_no_fmask);
    drop(idx3);

    // Verify isolated `_apply-events` subprocess protocol used by `dq watch`
    use dq::platform::path_bytes;
    use std::process::{Command, Stdio};
    write_bytes(root.join("beta/subproc_added.bin"), 10_000);
    let bin = env!("CARGO_BIN_EXE_dq");
    let mut child = Command::new(bin)
        .args(["-i", idx_path.to_str().unwrap(), "_apply-events", "--cursor", "123"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&[b'D']).unwrap();
        stdin.write_all(path_bytes(&root.join("beta")).as_ref()).unwrap();
        stdin.write_all(&[0u8]).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "_apply-events failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cols: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap()
        .trim()
        .split_whitespace()
        .collect();
    assert_eq!(cols.len(), 9, "unexpected _apply-events output: {:?}", cols);
    assert_eq!(cols[0], "1"); // 1 dirty dir
    assert_eq!(cols[2], "1"); // 1 entry added
    let idx4 = MmapIndex::open(&idx_path).unwrap();
    assert_eq!(idx4.effective_last_event_id(), 123);
    assert_eq!(idx4.node_view(NodeRef::Base(0)).size, 300_000);
    assert!(idx4.lookup_path(&root.join("beta/subproc_added.bin")).is_some());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_fsevents_delta_overlay_catchup() {
    use dq::watch::{current_journal_cursor, update_once};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("fsevents_delta");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/initial.bin"), vec![1u8; 16_384]).unwrap();

    let idx_path = tmp.path().join("fs.dqi");
    let opts = ScanOptions {
        threads: 4,
        ..ScanOptions::default()
    };

    let cursor = current_journal_cursor();
    assert!(cursor > 0);
    let scan = scan_tree(&root, &opts).unwrap();
    let s1 = build_and_write_index(&scan, &idx_path, cursor).unwrap();
    assert_eq!(s1.total_size, 16_384);

    // Add a file and modify an existing file -> caught via FSEvents straight into `.delta`!
    fs::write(root.join("sub/added.bin"), vec![2u8; 65_536]).unwrap();
    fs::write(root.join("sub/initial.bin"), vec![3u8; 32_768]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(250));

    update_once(&root, &idx_path, &opts, None).unwrap();

    let idx = MmapIndex::open(&idx_path).unwrap();
    assert!(idx.overlay().is_some());
    assert_eq!(idx.node_view(NodeRef::Base(0)).size, 32_768 + 65_536);
    assert!(idx.lookup_path(&root.join("sub/added.bin")).is_some());
}

#[test]
fn fuzzy_private_skip_reclaim_diff_and_stale() {
    use dq::analytics::{diff_indexes, find_stale_folders, true_reclaimable};
    use dq::format::prev_path_for;
    use dq::fuzzy::fuzzy_search;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("srv");
    fs::create_dir_all(root.join("cache_a")).unwrap();
    fs::create_dir_all(root.join("cache_b")).unwrap();
    fs::create_dir_all(root.join(".ssh")).unwrap();
    fs::create_dir_all(root.join("src/engine")).unwrap();

    fs::write(root.join(".ssh/id_ed25519"), vec![b's'; 4096]).unwrap();
    fs::write(root.join("cache_a/unique.bin"), vec![b'a'; 100_000]).unwrap();
    fs::write(root.join("cache_a/shared.bin"), vec![b'x'; 200_000]).unwrap();
    // Hardlink shared.bin into cache_b -> deleting cache_a must ONLY reclaim unique.bin!
    fs::hard_link(root.join("cache_a/shared.bin"), root.join("cache_b/shared.bin")).unwrap();
    fs::write(root.join("src/engine/main_loop.rs"), b"fn main_loop() {}\n").unwrap();

    let idx_path = tmp.path().join("srv.dqi");
    let old_path = tmp.path().join("srv-old.dqi");
    let opts = ScanOptions {
        threads: 4,
        ..ScanOptions::default()
    };
    let s1 = scan_tree(&root, &opts).unwrap();
    build_and_write_index(&s1, &old_path, 1).unwrap();
    build_and_write_index(&s1, &idx_path, 1).unwrap();

    let idx = MmapIndex::open(&idx_path).unwrap();
    // 1. Strict private-folder skip list ON by default: .ssh NEVER enters index!
    assert!(idx.lookup_path(&root.join(".ssh")).is_none());
    assert!(idx.lookup_path(&root.join(".ssh/id_ed25519")).is_none());
    assert!(idx.fmasks().is_some());

    // 2. Fuzzy search: multi-segment + 1-typo tolerance
    let hits = fuzzy_search(&idx, "engine/mloop.rs", 10, true, Some(0), Some(2));
    assert_eq!(hits.len(), 1);
    assert_eq!(idx.name_bytes(hits[0].node), b"main_loop.rs");

    let typo_hits = fuzzy_search(&idx, "main_loox.rs", 10, true, None, Some(2));
    assert!(!typo_hits.is_empty());
    assert_eq!(idx.name_bytes(typo_hits[0].node), b"main_loop.rs");

    // 3. True reclaimable space: shared.bin is linked in cache_b, so only unique.bin is freed!
    let ca_ref = idx.lookup_path(&root.join("cache_a")).unwrap();
    let rec = true_reclaimable(&idx, ca_ref, 2).unwrap();
    assert_eq!(rec.unique_files, 1);
    assert_eq!(rec.shared_outside_files, 1);
    assert_eq!(rec.unique_reclaimable_apparent_bytes, 100_000);
    assert!(rec.shared_outside_alloc_bytes > 0);
    use dq::analytics::{
        append_history_snapshot, diff_since_history, find_recent_writes, list_history_snapshots,
        parse_duration_secs,
    };
    append_history_snapshot(&idx, 10_000).unwrap();
    drop(idx);

    // 4. Grow cache_b and re-scan -> must NOT create duplicate `.prev`, and both explicit
    //    `diff_indexes` and rolling `.history` (`since_secs = 0` & `86_400`) report the +500 KB growth!
    fs::write(root.join("cache_b/spike.bin"), vec![b'z'; 500_000]).unwrap();
    let s2 = scan_tree(&root, &opts).unwrap();
    build_and_write_index(&s2, &idx_path, 2).unwrap();
    assert!(!prev_path_for(&idx_path).exists());

    let old_idx = MmapIndex::open(&old_path).unwrap();
    let new_idx = MmapIndex::open(&idx_path).unwrap();
    let diff = diff_indexes(&old_idx, &new_idx, 250_000, 10, 4, true);
    assert_eq!(diff.total_delta_bytes, 500_000);
    assert_eq!(diff.top_grew.len(), 1);
    assert_eq!(diff.top_grew[0].path, "cache_b");
    assert!(diff.top_grew[0].delta_bytes >= 300_000);

    // 5. Stale folders (0 days threshold should surface dirs with size >= 50k)
    let stale = find_stale_folders(&new_idx, NodeRef::Base(0), 0, 50_000, 10, true).unwrap();
    assert!(!stale.folders.is_empty());

    // 6. Rolling dir-only `.history` + `diff_since_history` + single-index `find_recent_writes`
    assert_eq!(parse_duration_secs("24h").unwrap(), 86_400);
    assert_eq!(parse_duration_secs("7d").unwrap(), 7 * 86_400);
    append_history_snapshot(&new_idx, 10_000).unwrap();
    let snaps = list_history_snapshots(&idx_path).unwrap();
    assert_eq!(snaps.len(), 2);

    // Default `dq diff` (`since_secs = 0`) steps back from the just-recorded snapshot to the prior scan!
    let hdiff_prev = diff_since_history(&new_idx, 0, 250_000, 10, 4, true).unwrap();
    assert_eq!(hdiff_prev.total_delta_bytes, 500_000);
    assert_eq!(hdiff_prev.top_grew[0].path, "cache_b");

    let hdiff = diff_since_history(&new_idx, 86_400, 250_000, 10, 4, true).unwrap();
    assert_eq!(hdiff.total_delta_bytes, 500_000);
    assert_eq!(hdiff.top_grew[0].path, "cache_b");

    let recent = find_recent_writes(&new_idx, NodeRef::Base(0), 3600, 100_000, 10, 4, true).unwrap();
    assert!(recent.total_recent_bytes >= 500_000);
    assert!(!recent.folders.is_empty());
}

#[test]
fn git_index_scan_status_and_trigram_grep() {
    use dq::git::{git_status, scan_git_tree};
    use dq::trigram::{build_trigram_index, grep_index};
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("target/debug")).unwrap();

    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git failed");
        assert!(st.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-q"]);
    fs::write(repo.join(".gitignore"), "target/\n*.tmp\n").unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn deserialize_block_header(raw: &[u8]) -> usize { raw.len() }\n",
    )
    .unwrap();
    fs::write(repo.join("src/old.rs"), "pub fn old_fn() {}\n").unwrap();
    fs::write(repo.join("target/debug/ignored.bin"), vec![0u8; 50_000]).unwrap();
    run_git(&["add", ".gitignore", "src/lib.rs", "src/old.rs"]);

    // Modify lib.rs, delete old.rs, add untracked new.rs + ignored foo.tmp
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn deserialize_block_header(raw: &[u8]) -> usize { raw.len() + 1 }\n",
    )
    .unwrap();
    fs::remove_file(repo.join("src/old.rs")).unwrap();
    fs::write(repo.join("src/new.rs"), "pub fn brand_new_helper() {}\n").unwrap();
    fs::write(repo.join("foo.tmp"), "ignored temp\n").unwrap();

    // 1. Parallel git_status via .git/index mmap
    let st = git_status(&repo, 4, true).unwrap();
    assert_eq!(st.tracked_count, 3);
    assert_eq!(st.modified, vec!["src/lib.rs"]);
    assert_eq!(st.deleted, vec!["src/old.rs"]);
    assert_eq!(st.untracked, vec!["src/new.rs"]);

    // 2. Git-aware scan skips target/ and *.tmp, includes tracked + untracked
    let idx_path = tmp.path().join("repo.dqi");
    let scan = scan_git_tree(&repo, 4, false).unwrap();
    build_and_write_index(&scan, &idx_path, 0).unwrap();
    let idx = MmapIndex::open(&idx_path).unwrap();
    assert!(idx.lookup_path(&repo.join("src/lib.rs")).is_some());
    assert!(idx.lookup_path(&repo.join("src/new.rs")).is_some());
    assert!(idx.lookup_path(&repo.join("target/debug/ignored.bin")).is_none());
    assert!(idx.lookup_path(&repo.join("foo.tmp")).is_none());

    // 3. Compact 16-file block trigram index + instant grep
    let tstats = build_trigram_index(&idx, 4).unwrap();
    assert!(tstats.docs_indexed >= 2);
    let g1 = grep_index(&idx, "deserialize_block_header", false, 10, 4).unwrap();
    assert!(g1.used_trigram_index);
    assert_eq!(g1.matches.len(), 1);
    assert_eq!(g1.matches[0].line_num, 1);

    let g2 = grep_index(&idx, "nonexistent_symbol_xyz", false, 10, 4).unwrap();
    assert!(g2.used_trigram_index);
    assert_eq!(g2.candidate_files, 0);
    assert!(g2.matches.is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_cow_clone_reclaim_accuracy() {
    use dq::analytics::true_reclaimable;
    use std::io::{Seek, SeekFrom, Write};
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cow_root");
    let dir_ext = root.join("ext_clone_target");
    let dir_outside = root.join("outside");
    let dir_both = root.join("both_inside");
    let dir_partial = root.join("partial_mod");
    fs::create_dir_all(&dir_ext).unwrap();
    fs::create_dir_all(&dir_outside).unwrap();
    fs::create_dir_all(&dir_both).unwrap();
    fs::create_dir_all(&dir_partial).unwrap();

    // Case 1: 1 MiB file in `ext_clone_target`, CoW-cloned to `outside` -> deleting `ext_clone_target` frees 0 B!
    let f1 = dir_ext.join("model.bin");
    fs::write(&f1, vec![0xABu8; 1024 * 1024]).unwrap();
    let st = Command::new("cp")
        .args(["-c", f1.to_str().unwrap(), dir_outside.join("model_clone.bin").to_str().unwrap()])
        .status()
        .unwrap();
    assert!(st.success(), "cp -c failed on APFS");

    // Case 2: 1 MiB file + its CoW clone BOTH inside `both_inside` -> deleting `both_inside` frees 1 MiB ONCE (not 2 MiB, not 0)!
    let f2 = dir_both.join("a.bin");
    fs::write(&f2, vec![0xCDu8; 1024 * 1024]).unwrap();
    assert!(Command::new("cp")
        .args(["-c", f2.to_str().unwrap(), dir_both.join("b.bin").to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    // Case 3: 1 MiB file in `outside`, CoW-cloned into `partial_mod`, then 128 KiB overwritten -> frees ~128 KiB, ~896 KiB CoW-shared!
    let f3_orig = dir_outside.join("base.bin");
    fs::write(&f3_orig, vec![0xEFu8; 1024 * 1024]).unwrap();
    let f3_mod = dir_partial.join("mod.bin");
    assert!(Command::new("cp")
        .args(["-c", f3_orig.to_str().unwrap(), f3_mod.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    {
        let mut f = fs::OpenOptions::new().write(true).open(&f3_mod).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&vec![0x11u8; 128 * 1024]).unwrap();
    }

    let idx_path = tmp.path().join("cow.dqi");
    let scan = scan_tree(&root, &ScanOptions::default()).unwrap();
    build_and_write_index(&scan, &idx_path, 0).unwrap();
    let idx = MmapIndex::open(&idx_path).unwrap();

    // Check Case 1: external CoW clone -> 0 B freed, 1 MiB CoW-shared
    let r1 = true_reclaimable(&idx, idx.lookup_path(&dir_ext).unwrap(), 4).unwrap();
    assert_eq!(r1.unique_reclaimable_alloc_bytes, 0, "external clone should free 0 B, got {:?}", r1);
    assert_eq!(r1.cow_shared_alloc_bytes, 1024 * 1024, "got {:?}", r1);

    // Check Case 2: both clones inside target -> 1 MiB freed ONCE, 1 MiB intra-target CoW dedup
    let r2 = true_reclaimable(&idx, idx.lookup_path(&dir_both).unwrap(), 4).unwrap();
    assert_eq!(r2.unique_reclaimable_alloc_bytes, 1024 * 1024, "both clones inside should free 1 MiB once, got {:?}", r2);
    assert_eq!(r2.cow_shared_alloc_bytes, 1024 * 1024, "got {:?}", r2);

    // Check Case 3: partially modified clone -> 128 KiB freed, 896 KiB CoW-shared
    let r3 = true_reclaimable(&idx, idx.lookup_path(&dir_partial).unwrap(), 4).unwrap();
    assert_eq!(r3.unique_reclaimable_alloc_bytes, 128 * 1024, "partial clone should free 128 KiB, got {:?}", r3);
    assert_eq!(r3.cow_shared_alloc_bytes, 896 * 1024, "partial clone should report 896 KiB CoW-shared, got {:?}", r3);
}

#[test]
fn unified_store_splice_subsume_disjoint_and_repo_isolation() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("dq-cache");
    let root_all = tmp.path().join("fs_root");
    let ws = root_all.join("home");
    let sub_a = ws.join("sub_a");
    let sub_b = ws.join("sub_b");
    let other = root_all.join("external");
    let repo = ws.join("myrepo");

    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&repo).unwrap();

    fs::write(sub_a.join("a1.bin"), vec![1u8; 100_000]).unwrap();
    fs::write(sub_b.join("b1.bin"), vec![2u8; 200_000]).unwrap();
    fs::write(other.join("ext.bin"), vec![3u8; 150_000]).unwrap();

    // Init git repo inside `home/myrepo`
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    fs::write(repo.join("main.rs"), "fn hello_unified_store() {}\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "main.rs"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());

    let bin = env!("CARGO_BIN_EXE_dq");
    let run_dq = |args: &[&str]| -> String {
        let out = Command::new(bin)
            .args(args)
            .env("DQ_CACHE_DIR", &cache)
            .output()
            .expect("failed to execute dq");
        assert!(
            out.status.success(),
            "dq {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // 1. Scan `home`
    let s1 = run_dq(&["scan", ws.to_str().unwrap()]);
    assert!(s1.contains("Scanned "), "{s1}");

    // 2. Add 300 KB inside `home/sub_a` and run `dq scan home/sub_a` -> MUST splice into `home`, NOT clobber `home`!
    fs::write(sub_a.join("a2.bin"), vec![4u8; 300_000]).unwrap();
    let s2 = run_dq(&["scan", sub_a.to_str().unwrap()]);
    assert!(s2.contains("Refreshed subtree "), "expected subtree splice, got: {s2}");

    // Verify `home/sub_b` is still present and `home/sub_a` reflects the new 300 KB file!
    let stat_b = run_dq(&["stat", sub_b.to_str().unwrap(), "--json"]);
    assert!(stat_b.contains("\"apparent_bytes\":200000"), "{stat_b}");
    let stat_a = run_dq(&["stat", sub_a.to_str().unwrap(), "--json"]);
    assert!(stat_a.contains("\"apparent_bytes\":400000"), "{stat_a}");

    // 3. Scan disjoint `external` -> 2 non-overlapping tree indexes, auto-routed cleanly!
    let _ = run_dq(&["scan", other.to_str().unwrap()]);
    let idx_json = run_dq(&["indexes", "--json"]);
    assert_eq!(idx_json.matches("\"kind\":\"tree\"").count(), 2, "{idx_json}");
    let stat_ext = run_dq(&["stat", other.to_str().unwrap(), "--json"]);
    assert!(stat_ext.contains("\"apparent_bytes\":150000"), "{stat_ext}");

    // 4. Scan broader parent `fs_root` -> subsumes BOTH `home` and `external` into 1 unified tree index!
    let s4 = run_dq(&["scan", root_all.to_str().unwrap()]);
    assert!(s4.contains("Subsumed: 2 narrower index(es)"), "{s4}");
    let idx_json2 = run_dq(&["indexes", "--json"]);
    assert_eq!(idx_json2.matches("\"kind\":\"tree\"").count(), 1, "{idx_json2}");

    // 5. `dq scan --git home/myrepo` -> isolated under `repos/`, never touches the tree index!
    let _ = run_dq(&["scan", "--git", repo.to_str().unwrap()]);
    let idx_json3 = run_dq(&["indexes", "--json"]);
    assert_eq!(idx_json3.matches("\"kind\":\"tree\"").count(), 1, "{idx_json3}");
    assert_eq!(idx_json3.matches("\"kind\":\"repo\"").count(), 1, "{idx_json3}");
}

#[test]
fn private_and_macos_tcc_filtering_in_delta_and_paths() {
    use dq::scanner::is_private_or_tcc_under_root;
    use std::path::Path;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    fs::create_dir_all(root.join("work")).unwrap();
    fs::write(root.join("work/ok.txt"), b"ok").unwrap();

    let idx_path = tmp.path().join("home.dqi");
    let opts = ScanOptions {
        threads: 2,
        ..ScanOptions::default()
    };
    let scan = scan_tree(&root, &opts).unwrap();
    build_and_write_index(&scan, &idx_path, 1).unwrap();

    // Create a private `.ssh` folder after initial scan and send delta events for both `.ssh` and `work`
    fs::create_dir_all(root.join(".ssh")).unwrap();
    fs::write(root.join(".ssh/id_rsa"), b"secret").unwrap();
    fs::write(root.join("work/new.txt"), b"hello").unwrap();

    let stats = apply_delta_update(
        &idx_path,
        &[
            DirtyEvent {
                path: root.clone(),
                rescan_subtree: false,
            },
            DirtyEvent {
                path: root.join(".ssh"),
                rescan_subtree: false,
            },
            DirtyEvent {
                path: root.join("work"),
                rescan_subtree: false,
            },
        ],
        &opts,
        2,
    )
    .unwrap();
    assert_eq!(stats.dirty_dirs_processed, 2); // root + work; `.ssh` event dropped!
    let idx = MmapIndex::open(&idx_path).unwrap();
    assert!(idx.lookup_path(&root.join(".ssh")).is_none());
    assert!(idx.lookup_path(&root.join(".ssh/id_rsa")).is_none());
    assert!(idx.lookup_path(&root.join("work/new.txt")).is_some());

    // macOS TCC path guard checks
    #[cfg(target_os = "macos")]
    {
        let home = Path::new("/Users/alice");
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Desktop")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Desktop/shot.png")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Music")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Music/Music/Media")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Documents/tax.pdf")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Downloads/a.dmg")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Pictures/a.jpg")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Movies/clip.mov")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Calendars/x")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Safari/History.db")));
        assert!(is_private_or_tcc_under_root(
            home,
            Path::new("/Users/alice/Library/Application Support/AddressBook/x")
        ));
        // macOS 15+ App Container / Apple Music / Media Library data protection paths
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Containers/com.apple.Music/Data")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Group Containers/243LU875E5.groups.com.apple.podcasts")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Daemon Containers/abc")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/HTTPStorages/com.apple.Music")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/com.apple.iTunesCloud")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/AppleMediaServices")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Application Support/com.apple.iTunesCloud/URLBags/Music")));
        assert!(is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Caches/com.apple.nsurlsessiond/Downloads/com.apple.Music")));
        assert!(is_private_or_tcc_under_root(
            Path::new("/System/Volumes/Data/Users/alice"),
            Path::new("/System/Volumes/Data/Users/alice/Library/Containers/com.apple.Music")
        ));
        // Developer / Homebrew / normal user caches inside Library MUST remain scannable!
        assert!(!is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Developer/Xcode")));
        assert!(!is_private_or_tcc_under_root(home, Path::new("/Users/alice/Library/Caches/Homebrew")));
        // Nested project dirs named Desktop or Music MUST NOT be skipped!
        assert!(!is_private_or_tcc_under_root(home, Path::new("/Users/alice/Projects/app/Desktop")));
        assert!(!is_private_or_tcc_under_root(home, Path::new("/Users/alice/Projects/app/Music")));
        // Explicit scan of ~/Downloads itself MUST NOT skip entries inside it!
        assert!(!is_private_or_tcc_under_root(
            Path::new("/Users/alice/Downloads"),
            Path::new("/Users/alice/Downloads/archive.tar.gz")
        ));
    }
    let _ = is_private_or_tcc_under_root(Path::new("/tmp"), Path::new("/tmp/.ssh/id_rsa"));

    // Background mode rate-limits full-root rescans within cooldown (< 1h) to a fast single-dir diff
    let mut bg_opts = opts.clone();
    bg_opts.background = true;
    fs::write(root.join("top_added.txt"), b"top").unwrap();
    let bg_stats = apply_delta_update(
        &idx_path,
        &[DirtyEvent {
            path: root.clone(),
            rescan_subtree: true,
        }],
        &bg_opts,
        3,
    )
    .unwrap();
    assert!(!bg_stats.compacted, "background root rescan should be rate-limited within 1h");
    assert_eq!(bg_stats.subtrees_rescanned, 0);
    assert_eq!(bg_stats.dirty_dirs_processed, 1);
    let idx_bg = MmapIndex::open(&idx_path).unwrap();
    assert!(idx_bg.lookup_path(&root.join("top_added.txt")).is_some());
}

#[test]
fn history_diff_respects_max_depth_for_deleted_dirs() {
    use dq::analytics::{append_history_snapshot, diff_since_history};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("srv");
    fs::create_dir_all(root.join("keep/deep/deeper")).unwrap();
    fs::create_dir_all(root.join("gone/inner")).unwrap();
    fs::write(root.join("keep/deep/deeper/big.bin"), vec![b'k'; 300_000]).unwrap();
    fs::write(root.join("gone/inner/big.bin"), vec![b'g'; 300_000]).unwrap();

    let idx_path = tmp.path().join("srv.dqi");
    let opts = ScanOptions {
        threads: 2,
        ..ScanOptions::default()
    };
    let s1 = scan_tree(&root, &opts).unwrap();
    build_and_write_index(&s1, &idx_path, 1).unwrap();
    let idx = MmapIndex::open(&idx_path).unwrap();
    append_history_snapshot(&idx, 10_000).unwrap();
    drop(idx);

    // Only `gone` (depth 1) really disappears; `keep/deep/deeper` is unchanged.
    fs::remove_dir_all(root.join("gone")).unwrap();
    let s2 = scan_tree(&root, &opts).unwrap();
    build_and_write_index(&s2, &idx_path, 2).unwrap();
    let idx = MmapIndex::open(&idx_path).unwrap();

    // With max_depth = 1, rows deeper than depth 1 must not appear: the live walk never
    // visits them, so they used to be reported as false "shrank to 0" entries.
    let d1 = diff_since_history(&idx, 0, 100_000, 10, 1, true).unwrap();
    assert!(d1.top_grew.is_empty());
    let shrank: Vec<&str> = d1.top_shrank.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(shrank, vec!["gone"]);

    // A deeper max_depth still reports the deleted subtree, and nothing under `keep`.
    let d3 = diff_since_history(&idx, 0, 100_000, 10, 3, true).unwrap();
    let mut shrank3: Vec<&str> = d3.top_shrank.iter().map(|e| e.path.as_str()).collect();
    shrank3.sort_unstable();
    assert_eq!(shrank3, vec!["gone", "gone/inner"]);
}
