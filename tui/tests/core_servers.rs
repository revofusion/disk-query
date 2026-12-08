//! Integration tests for multi-server discovery (`core::servers`), SSH remote ops
//! (`core::remote`), and `dq top --json` size queries (`core::dq_sizes`).

use std::fs;
use std::path::{Path, PathBuf};

use dq_tui::core::{dq_sizes, remote, servers};
use dq_tui::types::{ServerConfigEntry, ServerSource, ServerStatus};

#[test]
fn ssh_config_parsing_wildcards_include_and_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let conf_d = dir.path().join("config.d");
    fs::create_dir_all(&conf_d).unwrap();
    fs::write(
        conf_d.join("01-homelab.conf"),
        "Host pv1 pv2\n  HostName 192.168.1.10\n  User root\n\nHost *.ignored\n  User x\n",
    )
    .unwrap();
    fs::write(
        conf_d.join("02-extra.conf"),
        "Host build-box\n  HostName 192.168.1.20\n",
    )
    .unwrap();

    let main_cfg = format!(
        "# Global defaults\n\
         Include {}/*.conf\n\
         Host *\n\
           ServerAliveInterval 30\n\
         Host bastion !bastion-test web?\n\
           HostName bastion.example.com\n\
           User ops\n\
         Host pv1\n\
           # Duplicate alias should not emit twice\n\
           HostName 10.0.0.1\n",
        conf_d.display()
    );

    let parsed = servers::parse_ssh_config(&main_cfg);
    let ids: Vec<&str> = parsed.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["pv1", "pv2", "build-box", "bastion"]);
    for entry in &parsed {
        assert_eq!(entry.source, ServerSource::SshConfig);
        assert_eq!(entry.status, ServerStatus::Idle);
        assert_eq!(entry.root, "~");
        assert_eq!(entry.host.as_deref(), Some(entry.id.as_str()));
    }
}

#[test]
fn herdr_machines_json_array_and_text_fallback() {
    let live_json = r#"{
        "machines": [
            {"name": "basement", "target": "basement", "host": "sidthekid", "state": "connected"},
            {"name": "gpu-rig", "target": "gpu.lan", "host": "gpu", "state": "idle", "root": "/data"}
        ]
    }"#;
    let parsed = servers::parse_herdr_machines(live_json);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].id, "basement");
    assert_eq!(parsed[0].label, "basement");
    assert_eq!(parsed[0].host.as_deref(), Some("basement"));
    assert_eq!(parsed[0].root, "~");
    assert_eq!(parsed[0].source, ServerSource::Herdr);
    assert_eq!(parsed[1].id, "gpu-rig");
    assert_eq!(parsed[1].host.as_deref(), Some("gpu.lan"));
    assert_eq!(parsed[1].root, "/data");

    // Plain-text tabular fallback
    let table = "\
NAME        TARGET      STATE
----------  ----------  ---------
edge-01     edge.lan    connected
edge-02     offline
";
    let text_parsed = servers::parse_herdr_machines(table);
    assert_eq!(text_parsed.len(), 2);
    assert_eq!(text_parsed[0].id, "edge-01");
    assert_eq!(text_parsed[0].host.as_deref(), Some("edge.lan"));
    assert_eq!(text_parsed[1].id, "edge-02");
    assert_eq!(text_parsed[1].host.as_deref(), Some("edge-02"));

    // Empty / malformed returns empty cleanly
    assert!(servers::parse_herdr_machines("").is_empty());
    assert!(servers::parse_herdr_machines("{broken").is_empty());
    assert!(servers::parse_herdr_machines("No machines found.").is_empty());
}

#[test]
fn discover_servers_always_puts_local_first_and_applies_overrides() {
    let overrides = vec![
        ServerConfigEntry {
            id: "local".into(),
            label: Some("my-mac".into()),
            host: Some("ignored-for-local".into()),
            root: Some("/tmp".into()),
        },
        ServerConfigEntry {
            id: "custom-srv-test".into(),
            label: Some("Custom Server".into()),
            host: Some("10.10.10.10".into()),
            root: Some("/srv/work".into()),
        },
    ];
    let list = servers::discover_servers(&overrides);
    assert!(!list.is_empty());
    assert_eq!(list[0].id, "local");
    assert_eq!(list[0].label, "my-mac");
    assert_eq!(list[0].host, None);
    assert_eq!(list[0].root, "/tmp");
    assert_eq!(list[0].source, ServerSource::Local);
    assert_eq!(list[0].status, ServerStatus::Local);

    let custom = list.iter().find(|s| s.id == "custom-srv-test").unwrap();
    assert_eq!(custom.label, "Custom Server");
    assert_eq!(custom.host.as_deref(), Some("10.10.10.10"));
    assert_eq!(custom.root, "/srv/work");
    assert_eq!(custom.source, ServerSource::Config);
    assert_eq!(custom.status, ServerStatus::Idle);
}

#[test]
fn remote_ssh_base_args_and_session() {
    let sess = remote::RemoteSession::new("pv1", "/home/rev");
    assert_eq!(sess.host, "pv1");
    assert_eq!(sess.root, PathBuf::from("/home/rev"));
    let args = sess.ssh_args();
    assert_eq!(args, remote::ssh_base_args("pv1"));
    assert!(args.iter().any(|a| a == "BatchMode=yes"));
    assert!(args.iter().any(|a| a == "ConnectTimeout=5"));
    assert!(args.iter().any(|a| a == "StrictHostKeyChecking=accept-new"));
    assert_eq!(args.last().map(String::as_str), Some("pv1"));
}

#[test]
fn format_bytes_compact_and_missing_dir_sizes() {
    assert_eq!(dq_sizes::format_bytes_compact(0), "0B");
    assert_eq!(dq_sizes::format_bytes_compact(512), "512B");
    assert_eq!(dq_sizes::format_bytes_compact(4 * 1024), "4K");
    assert_eq!(dq_sizes::format_bytes_compact(820 * 1024 * 1024), "820M");
    assert_eq!(
        dq_sizes::format_bytes_compact((14.2 * 1024.0 * 1024.0 * 1024.0) as u64),
        "14.2G"
    );
    assert_eq!(
        dq_sizes::format_bytes_compact((1.5 * 1024.0 * 1024.0 * 1024.0 * 1024.0) as u64),
        "1.5T"
    );

    // Nonexistent directory never panics and returns empty map cleanly.
    let res = dq_sizes::query_dir_sizes(None, Path::new("/nonexistent/path/for/dq_sizes_test"));
    assert!(res.is_empty());

    // notify_dq_index on an unindexed temp dir is a safe no-op (never creates a new index).
    let tmp = tempfile::tempdir().unwrap();
    dq_sizes::notify_dq_index(None, tmp.path());
}

#[test]
fn lxc_container_parsing_and_default_expansion() {
    let raw = "\
403|running|sandbox|/rpool/data/subvol-403-disk-0
101|stopped|backup|
113|running|go|/rpool/data/subvol-113-disk-0
malformed_line
";
    let containers = remote::parse_containers_output(raw);
    assert_eq!(containers.len(), 3);
    assert_eq!(containers[0].id, 101);
    assert_eq!(containers[0].name, "backup");
    assert!(!containers[0].running());
    assert_eq!(containers[0].mountpoint, None);

    assert_eq!(containers[1].id, 113);
    assert_eq!(containers[1].name, "go");
    assert!(containers[1].running());
    assert_eq!(containers[1].mountpoint.as_deref(), Some("/rpool/data/subvol-113-disk-0"));

    assert_eq!(containers[2].id, 403);
    assert_eq!(containers[2].name, "sandbox");
    assert!(containers[2].running());

    // pv1 & legion default to containers_expanded = true; other hosts default to false
    let herdr = servers::parse_herdr_machines(
        r#"{"machines":[{"name":"pv1"},{"name":"legion"},{"name":"basement"}]}"#,
    );
    assert!(herdr[0].containers_expanded);
    assert!(herdr[1].containers_expanded);
    assert!(!herdr[2].containers_expanded);

    // Local label is "This Mac" on macOS
    #[cfg(target_os = "macos")]
    {
        let discovered = servers::discover_servers(&[]);
        assert_eq!(discovered[0].id, "local");
        assert_eq!(discovered[0].label, "This Mac");
    }
}

#[test]
fn capacity_formatting_and_diskutil_df_parsing() {
    // 1.82 TB / 4.00 TB -> 46%
    let total_kib = (4_000_000_000_000u64) / 1024;
    let used_kib = (1_820_000_000_000u64) / 1024;
    assert_eq!(remote::format_capacity(used_kib, total_kib), "1.82/4.00 TB · 46%");

    // macOS diskutil APFS output
    let diskutil = "\
   Container Total Space:     4.0 TB (3996276899840 Bytes) (exactly 7805228320 512-Byte-Units)
   Container Free Space:      2.0 TB (1998138449920 Bytes) (exactly 3902614160 512-Byte-Units)
";
    let mac_cap = remote::parse_capacity_output(diskutil).unwrap();
    assert_eq!(mac_cap, "2.00/4.00 TB · 50%");

    // Linux df -kP / output
    let df_out = "\
Filesystem     1024-blocks      Used Available Capacity Mounted on
/dev/nvme0n1p2   500000000 250000000 250000000      50% /
";
    let linux_cap = remote::parse_capacity_output(df_out).unwrap();
    assert_eq!(linux_cap, "256.00/512.00 GB · 50%");

    #[cfg(unix)]
    {
        let live = remote::query_capacity(None);
        assert!(live.is_some());
        assert!(live.unwrap().contains(" · "));
    }
}

#[test]
fn dq_top_json_converts_to_sorted_tree_nodes() {
    // Includes leading shell banner noise like bork's zshenv
    let output = "Welcome banner line\n{\"query_us\":1200,\"items\":[\
        {\"path\":\"/srv/z.rs\",\"is_dir\":false,\"alloc_bytes\":2048,\"apparent_bytes\":1500},\
        {\"path\":\"/srv/src\",\"is_dir\":true,\"alloc_bytes\":4096000,\"apparent_bytes\":3900000},\
        {\"path\":\"/srv/.git\",\"is_dir\":true,\"alloc_bytes\":999999,\"apparent_bytes\":999999},\
        {\"path\":\"/srv/.env\",\"is_dir\":false,\"alloc_bytes\":0,\"apparent_bytes\":128},\
        {\"path\":\"/srv/A.rs\",\"is_dir\":false,\"alloc_bytes\":512,\"apparent_bytes\":512}\
    ]}\n";

    let with_dots = remote::parse_dq_top_tree_nodes(Path::new("/srv"), output, true).unwrap();
    let names: Vec<&str> = with_dots.iter().map(|n| n.name.as_str()).collect();
    // Dirs first, .git excluded, case-insensitive sort
    assert_eq!(names, vec!["src", ".env", "A.rs", "z.rs"]);
    assert!(with_dots[0].is_dir);
    assert_eq!(with_dots[0].size_bytes, Some(4096000));
    assert_eq!(with_dots[1].size_bytes, Some(128)); // apparent fallback when alloc == 0
    assert_eq!(with_dots[2].path, PathBuf::from("/srv/A.rs"));

    let no_dots = remote::parse_dq_top_tree_nodes(Path::new("/srv"), output, false).unwrap();
    let names_no_dots: Vec<&str> = no_dots.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names_no_dots, vec!["src", "A.rs", "z.rs"]);

    // Empty items list returns None so caller falls back to live shell listing
    assert!(remote::parse_dq_top_tree_nodes(Path::new("/srv"), "{\"items\":[]}", true).is_none());
}
