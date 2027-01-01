//! Source discovery must neither silently drop a log nor read a source more than once.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Case(PathBuf);

impl Case {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ebira-import-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str], success: bool) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_ebira"))
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("CODEX_HOME", self.0.join(".codex"))
            .env_remove("EBIRA_CORPUS")
            .args(args)
            .arg("--corpus")
            .arg(self.0.join("corpus"))
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn import(&self) -> PathBuf {
        let logs = self.0.join("logs");
        fs::create_dir_all(logs.join("nested")).unwrap();
        for (log, text) in [("a.jsonl", "first"), ("nested/b.jsonl", "second")] {
            fs::write(logs.join(log), record(text)).unwrap();
        }
        self.run(&import_args(&logs), true);
        self.run(&["sync"], true);
        fs::read_dir(self.0.join("corpus/managed-imports"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn import_args(logs: &Path) -> [&str; 7] {
    [
        "import",
        "--source",
        path(logs),
        "--label",
        "sample",
        "--provenance",
        "backup",
    ]
}

fn record(text: &str) -> String {
    format!("{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"{text}\"}}}}\n")
}

#[test]
fn import_does_not_replace_an_unrelated_registry_or_staging_file() {
    let case = Case::new("collision");
    let log = case.0.join("source.jsonl");
    fs::write(&log, record("sample")).unwrap();
    let corpus = case.0.join("corpus");
    fs::create_dir(&corpus).unwrap();
    let registry = corpus.join("managed-imports.tsv");
    let staging = corpus.join("managed-imports.tsv.partial");
    fs::write(&registry, "unrelated records").unwrap();
    fs::write(&staging, "pending records").unwrap();
    case.run(&import_args(&log), false);
    assert_eq!(fs::read_to_string(&registry).unwrap(), "unrelated records");
    assert!(!corpus.join("managed-imports").exists());
    fs::remove_file(&registry).unwrap();
    case.run(&import_args(&log), true);
    assert_eq!(fs::read_to_string(&staging).unwrap(), "pending records");
}

#[test]
fn incomplete_import_is_reported_without_publishing_a_partial_replacement() {
    let case = Case::new("missing");
    let root = case.import();
    let copy = root.join("jsonl/nested/b.jsonl");
    let catalog = case.0.join("corpus/sources.tsv");
    let before = fs::read(&catalog).unwrap();
    fs::remove_file(&copy).unwrap();
    let status = case.run(&["status"], true);
    assert!(
        status.contains(r#""unavailable_managed_imports":1"#),
        "{status}"
    );
    assert!(status.contains(r#""disposition":"incomplete""#), "{status}");
    for args in [&["sync"][..], &["sync", "--rebuild"]] {
        let failure = case.run(args, false);
        assert!(failure.contains("files.tsv"), "{failure}");
        assert_eq!(fs::read(&catalog).unwrap(), before);
    }
    let found = case.run(&["search", "--query", "second"], true);
    assert!(found.contains(r#""total_candidates":1"#), "{found}");

    fs::write(&copy, "").unwrap();
    case.run(&["sync"], false);
    fs::write(&copy, record("second")).unwrap();
    let recovered = case.run(&["sync"], true);
    assert!(
        recovered.contains(r#""unavailable_managed_imports":0"#),
        "{recovered}"
    );
}

#[test]
fn the_manifest_must_match_paths_even_if_counts_and_sizes_are_unchanged() {
    let case = Case::new("manifest");
    let root = case.import();
    let first = root.join("jsonl/a.jsonl");
    let renamed = root.join("jsonl/moved.jsonl");
    fs::rename(&first, &renamed).unwrap();
    case.run(&["sync"], false);
    fs::rename(&renamed, &first).unwrap();
    let manifest = root.join("files.tsv");
    fs::write(&manifest, "#ebira-managed-import-files\tv=1\nmalformed\n").unwrap();
    case.run(&["sync"], false);
    fs::remove_file(manifest).unwrap();
    case.run(&["sync"], false);
}

#[test]
fn bad_first_block_of_an_external_archive_is_an_incomplete_source() {
    let case = Case::new("broken");
    let log = case.0.join("broken.jsonl.zst");
    fs::write(&log, "not a frame").unwrap();
    for args in [&["sync", "--source", path(&log)][..], &["sync"]] {
        let sync = case.run(args, true);
        for expected in [
            r#""disposition":"incomplete""#,
            r#""sources_seen":1"#,
            "source_undecodable",
        ] {
            assert!(sync.contains(expected), "{sync}");
        }
    }
    let status = case.run(&["status"], true);
    assert!(status.contains(r#""incomplete_sources":1"#), "{status}");
}

#[cfg(unix)]
#[test]
fn links_and_a_directory_cycle_cannot_schedule_the_same_source_twice() {
    use std::os::unix::fs::symlink;
    let case = Case::new("links");
    let logs = case.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let log = logs.join("real.jsonl");
    fs::write(&log, record("first")).unwrap();
    symlink(&log, logs.join("alias.jsonl")).unwrap();
    symlink(&logs, logs.join("cycle")).unwrap();

    let first = case.run(&["sync", "--source", path(&logs)], true);
    assert!(first.contains(r#""sources_seen":1"#), "{first}");
    assert!(first.contains(r#""unreadable_source_paths":0"#), "{first}");
    fs::write(&log, record("first") + &record("second")).unwrap();
    let again = case.run(&["sync"], true);
    assert!(again.contains(r#""sources_appended":1"#), "{again}");
    let found = case.run(&["search", "--query", "second"], true);
    assert!(found.contains(r#""total_candidates":1"#), "{found}");
}
