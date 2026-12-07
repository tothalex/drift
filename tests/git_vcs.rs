//! Conformance tests for the git provider, driven through the `Vcs` trait.
//! A future provider gets the same assertions against its own fixture.

use std::path::Path;
use std::process::Command;

use drift::vcs::model::{FileDiff, FileStatus, LineKind, Scope};
use drift::vcs::{VcsError, detect};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(status.status.success(), "git {args:?} failed");
}

/// Like [`git`], with a fixed committer date — commit ordering tests need
/// distinct timestamps.
fn git_dated(dir: &Path, date: &str, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .env("GIT_COMMITTER_DATE", date)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(status.status.success(), "git {args:?} failed");
}

fn write(dir: &Path, file: &str, content: &str) {
    std::fs::write(dir.join(file), content).unwrap();
}

/// A repo on branch `feature` with committed work (a modification and a
/// rename), an uncommitted edit, and an untracked file.
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);

    write(dir, "lib.rs", "fn main() {}\n");
    write(dir, "notes.txt", "one\ntwo\n");
    write(dir, "oldname.txt", "rename me\n");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "initial"]);

    git(dir, &["checkout", "-qb", "feature"]);
    write(dir, "lib.rs", "fn main() { println!(\"hi\"); }\n");
    git(dir, &["mv", "oldname.txt", "newname.txt"]);
    git(dir, &["commit", "-qam", "committed work"]);

    write(dir, "notes.txt", "one\ntwo\nthree uncommitted\n");
    write(dir, "untracked.rs", "brand new\n");
    tmp
}

#[test]
fn reports_committed_uncommitted_renamed_and_untracked() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();

    let cmp = vcs.comparison(Some("master")).unwrap();
    assert_eq!(cmp.base_label, "master");
    assert_eq!(cmp.work_label, "feature");

    let files = vcs.changed_files(&cmp).unwrap();
    let status_of = |name: &str| {
        files
            .iter()
            .find(|f| f.path == Path::new(name))
            .unwrap_or_else(|| panic!("{name} missing from {files:?}"))
    };

    assert_eq!(status_of("lib.rs").status, FileStatus::Modified);
    assert_eq!(status_of("notes.txt").status, FileStatus::Modified); // uncommitted
    assert_eq!(status_of("untracked.rs").status, FileStatus::Untracked);
    let renamed = status_of("newname.txt");
    assert_eq!(renamed.status, FileStatus::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some(Path::new("oldname.txt")));
    assert_eq!(files.len(), 4);
}

#[test]
fn file_diff_returns_structured_hunks() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();

    let lib = files
        .iter()
        .find(|f| f.path == Path::new("lib.rs"))
        .unwrap();
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, lib).unwrap() else {
        panic!("expected text diff");
    };
    assert_eq!(hunks.len(), 1);
    let kinds: Vec<_> = hunks[0].lines.iter().map(|l| l.kind).collect();
    assert_eq!(kinds, vec![LineKind::Removed, LineKind::Added]);
    assert_eq!(hunks[0].lines[1].content, "fn main() { println!(\"hi\"); }");
    assert_eq!(hunks[0].lines[1].new_lineno, Some(1));
}

#[test]
fn untracked_file_diff_is_all_additions() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();

    let new = files
        .iter()
        .find(|f| f.path == Path::new("untracked.rs"))
        .unwrap();
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, new).unwrap() else {
        panic!("expected text diff");
    };
    assert!(!hunks.is_empty());
    assert!(hunks[0].lines.iter().all(|l| l.kind == LineKind::Added));
}

#[test]
fn pure_rename_has_no_hunks() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();

    let renamed = files
        .iter()
        .find(|f| f.path == Path::new("newname.txt"))
        .unwrap();
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, renamed).unwrap() else {
        panic!("expected text diff");
    };
    assert!(hunks.is_empty());
}

#[test]
fn file_at_revision_reads_local_objects_and_degrades_to_none() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();

    // The ancestor commit exists locally: content comes back.
    assert_eq!(
        vcs.file_at_revision(&cmp.ancestor, Path::new("lib.rs"))
            .as_deref(),
        Some("fn main() {}\n")
    );
    // Absent path at that revision, and an unknown revision (the PR-view
    // case when the PR's commits were never fetched): both are None.
    assert_eq!(
        vcs.file_at_revision(&cmp.ancestor, Path::new("nope.rs")),
        None
    );
    let unknown = drift::vcs::model::RevisionId("f".repeat(40));
    assert_eq!(vcs.file_at_revision(&unknown, Path::new("lib.rs")), None);
}

#[test]
fn file_at_ancestor_returns_old_side_content() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();

    let lib = files
        .iter()
        .find(|f| f.path == Path::new("lib.rs"))
        .unwrap();
    assert_eq!(
        vcs.file_at_ancestor(&cmp, lib).as_deref(),
        Some("fn main() {}\n")
    );

    // Renames resolve through the old path.
    let renamed = files
        .iter()
        .find(|f| f.path == Path::new("newname.txt"))
        .unwrap();
    assert_eq!(
        vcs.file_at_ancestor(&cmp, renamed).as_deref(),
        Some("rename me\n")
    );

    // Untracked files have no old side.
    let untracked = files
        .iter()
        .find(|f| f.path == Path::new("untracked.rs"))
        .unwrap();
    assert_eq!(vcs.file_at_ancestor(&cmp, untracked), None);
}

#[test]
fn hunk_line_numbers_match_file_content() {
    // Regression: hunk headers/linenos must agree with the content —
    // an insertion mid-file once shifted every lineno by two.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    let original: String = (1..=8).map(|i| format!("line {i}\n")).collect();
    write(dir, "f.txt", &original);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "init"]);
    let edited: String = (1..=8)
        .map(|i| {
            if i == 6 {
                format!("inserted\nline {i}\n")
            } else {
                format!("line {i}\n")
            }
        })
        .collect();
    write(dir, "f.txt", &edited);

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("main")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let file = files.iter().find(|f| f.path == Path::new("f.txt")).unwrap();
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, file).unwrap() else {
        panic!("expected text diff");
    };
    let new_lines: Vec<&str> = edited.lines().collect();
    let old_lines: Vec<&str> = original.lines().collect();
    for hunk in &hunks {
        for line in &hunk.lines {
            if let Some(n) = line.new_lineno {
                assert_eq!(
                    new_lines[n as usize - 1],
                    line.content,
                    "new_lineno {n} doesn't match file content"
                );
            }
            if let Some(n) = line.old_lineno {
                assert_eq!(
                    old_lines[n as usize - 1],
                    line.content,
                    "old_lineno {n} doesn't match old content"
                );
            }
        }
    }
    // The hunk must start where its first context line actually is.
    assert_eq!(hunks[0].lines[0].new_lineno, Some(hunks[0].new_range.0));
}

#[test]
fn commits_lists_branch_commits_newest_first() {
    let tmp = fixture();
    let dir = tmp.path();
    write(dir, "second.txt", "more\n");
    git(dir, &["add", "second.txt"]);
    git_dated(
        dir,
        "2030-01-01T00:00:00",
        &["commit", "-qm", "second change"],
    );

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let commits = vcs.commits(&cmp).unwrap();
    let summaries: Vec<_> = commits.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, vec!["second change", "committed work"]);
    assert!(!commits[0].short_id.is_empty());
    assert!(commits[0].id.0.starts_with(&commits[0].short_id));
}

#[test]
fn commit_detail_carries_author_date_and_the_whole_message() {
    let tmp = fixture();
    let dir = tmp.path();
    write(dir, "second.txt", "more\n");
    git(dir, &["add", "second.txt"]);
    let status = Command::new("git")
        .args([
            "commit",
            "-q",
            "-m",
            "fix: second\n\nWhy it changed,\nin a body.",
        ])
        .env("GIT_AUTHOR_DATE", "2030-01-02T03:04:05+00:00")
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(status.status.success());

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let commit = &vcs.commits(&cmp).unwrap()[0];
    let detail = vcs.commit_detail(&commit.id).unwrap();
    assert_eq!(detail.author, "T");
    assert_eq!(detail.date, "2030-01-02");
    assert_eq!(detail.message, "fix: second\n\nWhy it changed,\nin a body.");
    assert_eq!(detail.summary(), commit.summary);
    assert_eq!(detail.short_id, commit.short_id);

    let missing = drift::vcs::model::RevisionId("0".repeat(40));
    assert!(vcs.commit_detail(&missing).is_none());
}

#[test]
fn commits_on_the_base_itself_offer_recent_history() {
    let tmp = fixture();
    let dir = tmp.path();
    git(dir, &["checkout", "-q", "master"]);
    write(dir, "second.txt", "more\n");
    git(dir, &["add", "second.txt"]);
    git_dated(
        dir,
        "2030-01-01T00:00:00",
        &["commit", "-qm", "master change"],
    );

    let vcs = detect(dir).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let commits = vcs.commits(&cmp).unwrap();
    let summaries: Vec<_> = commits.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, vec!["master change", "initial"]);

    // Reviewing one of them works without any branch divergence; the
    // root commit diffs against the empty tree.
    cmp.scope = Scope::Commit(commits[1].id.clone());
    let files = vcs.changed_files(&cmp).unwrap();
    let paths: Vec<_> = files.iter().map(|f| f.path.as_path()).collect();
    assert_eq!(
        paths,
        vec![
            Path::new("lib.rs"),
            Path::new("notes.txt"),
            Path::new("oldname.txt"),
        ]
    );
    assert!(files.iter().all(|f| f.status == FileStatus::Added));
}

#[test]
fn committed_scope_shows_only_committed_work() {
    let tmp = fixture();
    let dir = tmp.path();
    // An uncommitted edit on top of lib.rs's committed change must not
    // leak into the committed view — its new side ends at HEAD.
    write(
        dir,
        "lib.rs",
        "fn main() { println!(\"hi\"); }\nfn extra() {}\n",
    );
    let vcs = detect(dir).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    cmp.scope = Scope::Committed;

    // Only the feature branch's commit: the edit and the rename. The
    // uncommitted notes.txt edit and the untracked file are absent.
    let files = vcs.changed_files(&cmp).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
    assert_eq!(names, vec![Path::new("lib.rs"), Path::new("newname.txt")]);
    assert_eq!(files[0].status, FileStatus::Modified);
    assert_eq!(files[1].status, FileStatus::Renamed);

    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, &files[0]).unwrap() else {
        panic!("text diff expected");
    };
    let added: Vec<_> = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == LineKind::Added)
        .map(|l| l.content.as_str())
        .collect();
    assert_eq!(added, vec!["fn main() { println!(\"hi\"); }"]);
}

/// `git rev-parse <spec>`, trimmed.
fn rev_parse(dir: &Path, spec: &str) -> String {
    let out = Command::new("git")
        .args(["rev-parse", spec])
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(out.status.success(), "git rev-parse {spec} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn new_side_id_is_the_blob_id_of_the_scoped_new_side() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let lib = files
        .iter()
        .find(|f| f.path == Path::new("lib.rs"))
        .unwrap();

    // Untouched since its commit: the working copy hashes like git does.
    let committed = rev_parse(dir, "HEAD:lib.rs");
    assert_eq!(vcs.new_side_id(&cmp, lib), Some(committed.clone()));

    write(dir, "lib.rs", "fn main() { println!(\"edited\"); }\n");
    let edited = vcs.new_side_id(&cmp, lib).unwrap();
    assert_ne!(edited, committed);

    // The committed scope's new side ends at HEAD: the edit is invisible.
    cmp.scope = Scope::Committed;
    assert_eq!(vcs.new_side_id(&cmp, lib), Some(committed));
}

#[test]
fn a_deleted_file_has_no_new_side_id() {
    let tmp = fixture();
    let dir = tmp.path();
    std::fs::remove_file(dir.join("lib.rs")).unwrap();
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let lib = files
        .iter()
        .find(|f| f.path == Path::new("lib.rs"))
        .unwrap();

    assert_eq!(lib.status, FileStatus::Deleted);
    assert_eq!(vcs.new_side_id(&cmp, lib), None);
}

#[test]
fn generated_attrs_follow_gitattributes() {
    let tmp = fixture();
    let dir = tmp.path();
    write(
        dir,
        ".gitattributes",
        "lib.rs linguist-generated\nnotes.txt -linguist-generated\n",
    );
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let attrs = vcs.generated_attrs(&files);
    let attr_of = |name: &str| {
        let index = files
            .iter()
            .position(|f| f.path == Path::new(name))
            .unwrap();
        attrs[index]
    };

    assert_eq!(attr_of("lib.rs"), Some(true));
    assert_eq!(attr_of("notes.txt"), Some(false));
    assert_eq!(attr_of("untracked.rs"), None);
}

#[test]
fn uncommitted_scope_matches_git_status() {
    let tmp = fixture();
    let dir = tmp.path();
    // An uncommitted edit on top of lib.rs's committed change: the old
    // side must be HEAD's content, not the branch ancestor's.
    write(
        dir,
        "lib.rs",
        "fn main() { println!(\"hi\"); }\nfn extra() {}\n",
    );
    let vcs = detect(dir).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    cmp.scope = Scope::Uncommitted;

    // Exactly what `git status` reports: the two uncommitted edits and
    // the untracked file — no committed work, no committed rename.
    let files = vcs.changed_files(&cmp).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
    assert_eq!(
        names,
        vec![
            Path::new("lib.rs"),
            Path::new("notes.txt"),
            Path::new("untracked.rs")
        ]
    );
    assert_eq!(files[0].status, FileStatus::Modified);
    assert_eq!(files[2].status, FileStatus::Untracked);

    // lib.rs diffs against HEAD: only the uncommitted line is a change,
    // the committed println edit reads as context.
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, &files[0]).unwrap() else {
        panic!("text diff expected");
    };
    let added: Vec<_> = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == LineKind::Added)
        .map(|l| l.content.as_str())
        .collect();
    assert_eq!(added, vec!["fn extra() {}"]);
    assert_eq!(
        vcs.file_at_ancestor(&cmp, &files[0]).as_deref(),
        Some("fn main() { println!(\"hi\"); }\n")
    );
}

#[test]
fn commit_scope_reviews_one_commit_against_its_parent() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let commits = vcs.commits(&cmp).unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].summary, "committed work");
    cmp.scope = Scope::Commit(commits[0].id.clone());

    // The commit modified lib.rs and renamed oldname.txt; the uncommitted
    // edit and the untracked file are outside this scope.
    let files = vcs.changed_files(&cmp).unwrap();
    assert_eq!(files.len(), 2);
    let lib = files
        .iter()
        .find(|f| f.path == Path::new("lib.rs"))
        .unwrap();
    assert_eq!(lib.status, FileStatus::Modified);
    let renamed = files
        .iter()
        .find(|f| f.path == Path::new("newname.txt"))
        .unwrap();
    assert_eq!(renamed.status, FileStatus::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some(Path::new("oldname.txt")));

    // The new side is the commit's tree, not the working copy: an edit
    // after the commit must not leak into its diff.
    write(dir, "lib.rs", "fn main() { changed again }\n");
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, lib).unwrap() else {
        panic!("expected text diff");
    };
    assert_eq!(hunks[0].lines[1].content, "fn main() { println!(\"hi\"); }");
    assert_eq!(
        vcs.file_at_ancestor(&cmp, lib).as_deref(),
        Some("fn main() {}\n")
    );
}

#[test]
fn branches_lists_local_branches() {
    let tmp = fixture();
    let vcs = detect(tmp.path()).unwrap();
    let branches = vcs.branches().unwrap();
    assert!(branches.contains(&"master".to_string()));
    assert!(branches.contains(&"feature".to_string()));
}

#[test]
fn non_repo_directory_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(matches!(detect(tmp.path()), Err(VcsError::NoRepository(_))));
}

#[test]
fn unborn_branch_reports_missing_revision() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q", "-b", "main"]);
    let vcs = detect(tmp.path()).unwrap();
    assert!(matches!(
        vcs.comparison(Some("main")),
        Err(VcsError::RevisionNotFound(rev)) if rev == "main"
    ));
}

/// An orphan branch pushed to a remote: nothing in common with the
/// default branch, but its upstream tracks it.
fn orphan_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let remote = dir.join("remote.git");
    git(dir, &["init", "-q", "--bare", "remote.git"]);
    let work = dir.join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "t@t.co"]);
    git(&work, &["config", "user.name", "T"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );

    write(&work, "main.txt", "main\n");
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "main root"]);
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    git(&work, &["remote", "set-head", "origin", "main"]);

    git(&work, &["checkout", "-q", "--orphan", "rewrite"]);
    git(&work, &["rm", "-rfq", "."]);
    write(&work, "rewrite.txt", "fresh start\n");
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "orphan root"]);
    git(&work, &["push", "-q", "-u", "origin", "rewrite"]);
    write(&work, "rewrite.txt", "fresh start\nedited\n");
    tmp
}

#[test]
fn orphan_branch_falls_back_to_its_upstream() {
    let tmp = orphan_fixture();
    let vcs = detect(&tmp.path().join("work")).unwrap();

    let cmp = vcs.comparison(None).unwrap();
    assert_eq!(cmp.base_label, "origin/rewrite");
    assert_eq!(cmp.work_label, "rewrite");
    let files = vcs.changed_files(&cmp).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, Path::new("rewrite.txt"));
    assert_eq!(files[0].status, FileStatus::Modified);

    // An explicit base is the user's choice — no silent substitution.
    assert!(matches!(
        vcs.comparison(Some("origin/main")),
        Err(VcsError::NoCommonAncestor { base, .. }) if base == "origin/main"
    ));
}

#[test]
fn orphan_branch_without_upstream_still_errors() {
    let tmp = orphan_fixture();
    let work = tmp.path().join("work");
    git(&work, &["branch", "--unset-upstream"]);
    let vcs = detect(&work).unwrap();
    assert!(matches!(
        vcs.comparison(None),
        Err(VcsError::NoCommonAncestor { base, .. }) if base == "origin/main"
    ));
}

#[test]
fn unignored_filters_gitignored_paths() {
    let tmp = fixture();
    let dir = tmp.path();
    write(dir, ".gitignore", "target/\n*.log\n");
    git(dir, &["add", ".gitignore"]);
    git(dir, &["commit", "-qm", "ignore rules"]);
    let vcs = detect(dir).unwrap();

    let paths = vec![
        "src/main.rs".into(),
        "target/debug/build.d".into(),
        "debug.log".into(),
        "notes.txt".into(),
    ];
    let kept = vcs.unignored(paths);
    assert_eq!(
        kept,
        vec![
            std::path::PathBuf::from("src/main.rs"),
            std::path::PathBuf::from("notes.txt"),
        ]
    );
}

/// A branch reviewed off the board has no working copy of its own: its
/// changeset ends at its tip, whatever is checked out beside drift.
#[test]
fn a_branch_is_reviewed_at_its_tip() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison_at(Some("master"), "feature").unwrap();
    assert_eq!(cmp.work_label, "feature");
    // Committed, always — no working copy exists to hold anything else.
    assert_eq!(cmp.scope, Scope::Committed);

    let files = vcs.changed_files(&cmp).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
    // The fixture's uncommitted notes.txt edit and untracked file
    // belong to the checkout, not to the branch.
    assert_eq!(names, vec![Path::new("lib.rs"), Path::new("newname.txt")]);
}

/// The commits and diffs of a branch nothing has checked out.
#[test]
fn a_branch_review_walks_that_branchs_own_history() {
    let tmp = fixture();
    let dir = tmp.path();
    git(dir, &["checkout", "-q", "-b", "other", "master"]);
    write(dir, "other.txt", "from other\n");
    // Only this file: the fixture's dirty notes.txt would otherwise be
    // carried onto the new branch and committed with it.
    git(dir, &["add", "other.txt"]);
    git(dir, &["commit", "-qm", "other work"]);
    // Back to feature: `other` is now a branch with no working copy.
    git(dir, &["checkout", "-q", "feature"]);

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison_at(Some("master"), "other").unwrap();
    let summaries: Vec<_> = vcs
        .commits(&cmp)
        .unwrap()
        .into_iter()
        .map(|commit| commit.summary)
        .collect();
    assert_eq!(summaries, vec!["other work".to_string()]);

    let files = vcs.changed_files(&cmp).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.clone()).collect();
    assert_eq!(names, vec![Path::new("other.txt")]);
    // The new side is the branch's tip, so the addition is visible even
    // though no working copy holds this file.
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, &files[0]).unwrap() else {
        panic!("text diff expected");
    };
    let added: Vec<_> = hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Added)
        .map(|line| line.content.clone())
        .collect();
    assert_eq!(added, vec!["from other".to_string()]);
}

/// The board's `+N` counts work, not history: a branch already in the
/// base is ahead by nothing, even though `commits` offers it recent
/// history there for the scope picker's sake.
#[test]
fn a_merged_branch_counts_no_work() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();

    // `master` is the base: its own tip is the merge base.
    let base = vcs.comparison_at(Some("master"), "master").unwrap();
    assert_eq!(vcs.work_tip(&base), Some(base.ancestor.clone()));
    assert_eq!(
        drift::vcs::branch_stats(dir, "master", "master")
            .unwrap()
            .commits,
        0
    );
    // Recent history is still offered for picking a commit.
    assert!(!vcs.commits(&base).unwrap().is_empty());

    // A branch with work of its own counts it.
    assert_eq!(
        drift::vcs::branch_stats(dir, "master", "feature")
            .unwrap()
            .commits,
        1
    );
}

/// Branch rows are drawn before anything is counted, so the tips and
/// ages come straight off the refs, newest first.
#[test]
fn branch_tips_are_listed_newest_first() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();
    let branches = vcs.branch_tips().unwrap();
    let names: Vec<_> = branches.iter().map(|b| b.name.clone()).collect();
    assert_eq!(names, vec!["feature".to_string(), "master".to_string()]);
    assert!(branches[0].last_commit >= branches[1].last_commit);
    // The plain name list the base picker uses is the same order.
    assert_eq!(vcs.branches().unwrap(), names);
    // A tip resolves to the same commit the comparison reviews.
    let cmp = vcs.comparison_at(Some("master"), "feature").unwrap();
    assert_eq!(cmp.work, Some(branches[0].tip.clone()));
}

#[test]
fn an_edit_that_keeps_size_and_mtime_is_still_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    // Rewriting moves ctime, and a second boundary would then give the
    // edit away on its own.
    git(dir, &["config", "core.trustctime", "false"]);

    // The state a fast editor or agent leaves behind: the file changed
    // without its size or mtime moving, in the second the index was
    // written. Stat data alone calls it clean; git rereads it because
    // the index is no newer than the file.
    let stamp = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let stamped = |path: &Path| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    };
    write(dir, "a.rs", "fn main() { let limit = 1000; }\n");
    stamped(&dir.join("a.rs"));
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "base"]);
    write(dir, "a.rs", "fn main() { let limit = 9999; }\n");
    stamped(&dir.join("a.rs"));
    stamped(&dir.join(".git/index"));

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    assert_eq!(files.len(), 1, "the edit went unseen: {files:?}");
    assert_eq!(files[0].path, Path::new("a.rs"));
    assert_eq!(files[0].status, FileStatus::Modified);
}

#[test]
fn content_size_is_the_larger_side_without_reading_either() {
    let tmp = fixture();
    let dir = tmp.path();
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let size = |name: &str| {
        let file = files.iter().find(|f| f.path == Path::new(name)).unwrap();
        vcs.content_size(&cmp, file)
    };

    // Grown in the working copy: the new side is the larger.
    let notes = "one\ntwo\nthree uncommitted\n".len() as u64;
    assert_eq!(size("notes.txt"), Some(notes));
    // Untracked: only a new side exists.
    assert_eq!(size("untracked.rs"), Some("brand new\n".len() as u64));

    // Shrunk: the old side, still in the object store, is the larger.
    write(dir, "notes.txt", "1\n");
    assert_eq!(size("notes.txt"), Some("one\ntwo\n".len() as u64));
}

#[test]
fn linked_worktrees_are_listed_by_their_own_heads() {
    let tmp = fixture();
    let dir = tmp.path();
    let linked = tempfile::tempdir().unwrap();
    let at = |name: &str| linked.path().join(name).to_str().unwrap().to_string();
    git(
        dir,
        &["worktree", "add", "-q", "-b", "side", &at("side"), "master"],
    );
    git(dir, &["worktree", "add", "-q", "--detach", &at("loose")]);
    git(dir, &["worktree", "add", "-q", "-b", "gone", &at("gone")]);
    // Deleted without `git worktree prune`: its git dir lingers.
    std::fs::remove_dir_all(linked.path().join("gone")).unwrap();
    write(&linked.path().join("side"), "side.txt", "side work\n");
    git(&linked.path().join("side"), &["add", "."]);
    git_dated(
        &linked.path().join("side"),
        "2001-01-01T00:00:00Z",
        &["commit", "-qm", "on the side"],
    );

    // Asked from the main worktree or from a linked one, the same rows.
    for from in [dir.to_path_buf(), linked.path().join("loose")] {
        let worktrees = detect(&from).unwrap().worktrees().unwrap();
        let row = |name: &str| worktrees.iter().find(|w| w.name == name);
        assert_eq!(worktrees.len(), 3, "{worktrees:?}");
        assert!(row("gone").is_none());

        let side = row("side").expect("the branch worktree");
        assert_eq!(side.branch.as_deref(), Some("side"));
        assert_eq!(side.last_commit, 978_307_200);
        assert_eq!(
            side.path,
            linked.path().join("side").canonicalize().unwrap()
        );

        let loose = row("loose").expect("the detached worktree");
        assert_eq!(loose.branch, None);
        assert!(loose.last_commit > side.last_commit);

        let main = worktrees
            .iter()
            .find(|w| w.path == dir.canonicalize().unwrap())
            .expect("the main worktree");
        assert_eq!(main.branch.as_deref(), Some("feature"));
        // Oldest tip last.
        assert_eq!(worktrees.last().unwrap().name, "side");
    }
}

/// A repo on `feature` whose base holds three files worth renaming.
fn rename_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    let body = |name: &str| {
        (0..40)
            .map(|n| format!("{name} line {n}\n"))
            .collect::<String>()
    };
    write(dir, "plain.txt", &body("plain"));
    write(dir, "edited.txt", &body("edited"));
    write(dir, "staged.txt", &body("staged"));
    write(dir, "gone.txt", &body("gone"));
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "initial"]);
    git(dir, &["checkout", "-qb", "feature"]);
    tmp
}

#[test]
fn renames_are_paired_whether_staged_or_only_moved_on_disk() {
    let tmp = rename_fixture();
    let dir = tmp.path();
    // Moved with the shell, never told to git.
    std::fs::rename(dir.join("plain.txt"), dir.join("moved.txt")).unwrap();
    // Moved and touched up: most of it is still the same file.
    let edited = std::fs::read_to_string(dir.join("edited.txt")).unwrap();
    std::fs::remove_file(dir.join("edited.txt")).unwrap();
    write(
        dir,
        "reworked.txt",
        &format!("{edited}and a new last line\n"),
    );
    // Moved through git, so the real index knows the new path's blob.
    git(dir, &["mv", "staged.txt", "restaged.txt"]);
    // Deleted, with nothing like it left behind.
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    write(dir, "unrelated.txt", "nothing in common with anything\n");

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let seen: Vec<(&str, FileStatus, Option<&str>)> = files
        .iter()
        .map(|f| {
            (
                f.path.to_str().unwrap(),
                f.status,
                f.old_path.as_deref().and_then(Path::to_str),
            )
        })
        .collect();
    assert_eq!(
        seen,
        vec![
            ("gone.txt", FileStatus::Deleted, None),
            ("moved.txt", FileStatus::Renamed, Some("plain.txt")),
            ("restaged.txt", FileStatus::Renamed, Some("staged.txt")),
            ("reworked.txt", FileStatus::Renamed, Some("edited.txt")),
            ("unrelated.txt", FileStatus::Untracked, None),
        ]
    );
}

#[test]
fn a_file_far_from_any_deleted_ones_size_is_never_its_rename() {
    let tmp = rename_fixture();
    let dir = tmp.path();
    let plain = std::fs::read_to_string(dir.join("plain.txt")).unwrap();
    std::fs::remove_file(dir.join("plain.txt")).unwrap();
    // The deleted file's every line, and ten times as much besides: no
    // reading it could score this half alike.
    write(
        dir,
        "bulk.txt",
        &format!("{plain}{}", "padding\n".repeat(2_000)),
    );

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let seen: Vec<(&str, FileStatus)> = files
        .iter()
        .map(|f| (f.path.to_str().unwrap(), f.status))
        .collect();
    assert_eq!(
        seen,
        vec![
            ("bulk.txt", FileStatus::Untracked),
            ("plain.txt", FileStatus::Deleted),
        ]
    );
}
