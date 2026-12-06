//! Conformance tests for the git provider, driven through the `Vcs` trait.
//! A future provider gets the same assertions against its own fixture.

use std::path::Path;
use std::process::Command;

use drift::vcs::model::{
    ChangedFile, Comparison, DiffLine, FileDiff, FileStatus, LineKind, Origin, RevisionId, Scope,
};
use drift::vcs::{Vcs, VcsError, detect};

use LineKind::{Added, Context, Removed};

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

/// Commit everything with a fixed author and committer date — blame
/// reports author times, and tests need known ones.
fn commit_at(dir: &Path, date: &str, message: &str) {
    git(dir, &["add", "-A"]);
    let status = Command::new("git")
        .args(["commit", "-qm", message])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(status.status.success(), "git commit {message:?} failed");
}

const POEM: &str = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n";

/// `master` writes a file over three commits — the last one renames
/// it — and `feature` edits it once more:
///
/// - "one" adds `poem.txt`;
/// - "two" puts `intro` on top and rewrites `beta`;
/// - "three" renames it to `verse.txt` and rewrites that line again;
/// - "four", on `feature`, rewrites the line a third time and appends.
fn history_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);

    write(dir, "poem.txt", POEM);
    commit_at(dir, "2030-01-01T00:00:00+00:00", "one\n\nThe first draft.");
    write(
        dir,
        "poem.txt",
        &format!("intro\n{}", POEM.replace("beta", "BETA")),
    );
    commit_at(dir, "2030-01-02T00:00:00+00:00", "two");
    git(dir, &["mv", "poem.txt", "verse.txt"]);
    write(
        dir,
        "verse.txt",
        &format!("intro\n{}", POEM.replace("beta", "BETA!")),
    );
    commit_at(dir, "2030-01-03T00:00:00+00:00", "three");

    git(dir, &["checkout", "-qb", "feature"]);
    write(
        dir,
        "verse.txt",
        &format!("intro\n{}omega\n", POEM.replace("beta", "BETA!!")),
    );
    commit_at(dir, "2030-01-04T00:00:00+00:00", "four");
    tmp
}

fn changed(vcs: &dyn Vcs, cmp: &Comparison, name: &str) -> ChangedFile {
    vcs.changed_files(cmp)
        .unwrap()
        .into_iter()
        .find(|f| f.path == Path::new(name))
        .unwrap_or_else(|| panic!("{name} is not in the change list"))
}

/// The row of `file`'s diff that shows `content` as `kind`.
fn diff_row(
    vcs: &dyn Vcs,
    cmp: &Comparison,
    file: &ChangedFile,
    kind: LineKind,
    content: &str,
) -> DiffLine {
    let FileDiff::Text { hunks } = vcs.file_diff(cmp, file).unwrap() else {
        panic!("expected text diff");
    };
    hunks
        .into_iter()
        .flat_map(|hunk| hunk.lines)
        .find(|line| line.kind == kind && line.content == content)
        .unwrap_or_else(|| panic!("no {kind:?} row {content:?}"))
}

/// What the header would say on that row: the subject of the commit
/// blame names, or that there is none.
fn blamed(
    vcs: &dyn Vcs,
    cmp: &Comparison,
    file: &ChangedFile,
    kind: LineKind,
    content: &str,
) -> String {
    let row = diff_row(vcs, cmp, file, kind, content);
    let blame = vcs.blame(cmp, file);
    let source = drift::vcs::blame::source(cmp, file, &row);
    match drift::vcs::blame::origin(&blame, source) {
        Origin::Commit(index) => blame.commits[index as usize].summary.clone(),
        Origin::NotCommitted => "not committed".to_string(),
        Origin::Unknown => "unknown".to_string(),
    }
}

/// `history_fixture` with uncommitted work on `verse.txt`: a line on
/// top, `gamma` rewritten, a line at the end.
fn edited_fixture() -> tempfile::TempDir {
    let tmp = history_fixture();
    let verse = format!("intro\n{}omega\n", POEM.replace("beta", "BETA!!"));
    let edited = format!("preface\n{}coda\n", verse.replace("gamma", "GAMMA"));
    write(tmp.path(), "verse.txt", &edited);
    tmp
}

/// `history_fixture` with a fifth commit that renames `verse.txt` to
/// `stanza.txt` and rewrites `delta`, and an uncommitted line on top.
fn renamed_fixture() -> tempfile::TempDir {
    let tmp = history_fixture();
    let dir = tmp.path();
    git(dir, &["mv", "verse.txt", "stanza.txt"]);
    let verse = format!("intro\n{}omega\n", POEM.replace("beta", "BETA!!"));
    write(dir, "stanza.txt", &verse.replace("delta", "DELTA"));
    commit_at(dir, "2030-01-05T00:00:00+00:00", "five");
    let edited = format!("preface\n{}", verse.replace("delta", "DELTA"));
    write(dir, "stanza.txt", &edited);
    tmp
}

/// A branch that edits one plain file and three that git does not
/// diff as text: by `-diff`, by the `binary` macro, by content.
fn undiffed_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    write(dir, ".gitattributes", "*.lock -diff\n*.dat binary\n");
    for name in ["deps.lock", "table.dat", "plain.txt"] {
        write(dir, name, "a\nb\nc\n");
    }
    write(dir, "image.bin", "a\0b\n");
    commit_at(dir, "2030-01-01T00:00:00+00:00", "one");
    git(dir, &["checkout", "-qb", "feature"]);
    for name in ["deps.lock", "table.dat", "plain.txt"] {
        write(dir, name, "a\nB\nc\nd\n");
    }
    write(dir, "image.bin", "a\0B\n");
    commit_at(dir, "2030-01-02T00:00:00+00:00", "two");
    tmp
}

#[test]
fn blame_names_the_commit_behind_each_row() {
    let tmp = history_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();

    // What a line's commit is does not depend on what the diff is
    // anchored to: all changes and committed work agree.
    for scope in [Scope::All, Scope::Committed] {
        cmp.scope = scope;
        let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
        let at = |kind, content| blamed(vcs.as_ref(), &cmp, &verse, kind, content);
        // Unchanged rows: lines written before the rename keep their
        // commit.
        assert_eq!(at(Context, "intro"), "two");
        assert_eq!(at(Context, "alpha"), "one");
        // A removed row exists at the base only, and names its commit
        // there.
        assert_eq!(at(Removed, "BETA!"), "three");
        // An added row names the branch commit that wrote it.
        assert_eq!(at(Added, "BETA!!"), "four");
        assert_eq!(at(Added, "omega"), "four");
    }

    cmp.scope = Scope::All;
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let blame = vcs.blame(&cmp, &verse);
    assert_eq!((blame.old.len(), blame.new.len()), (7, 8));
    let three = blame
        .commits
        .iter()
        .find(|commit| commit.summary == "three")
        .unwrap();
    assert_eq!(three.author, "T");
    assert_eq!(three.time, 1_893_628_800); // 2030-01-03T00:00:00Z
    assert_eq!(three.id.0, rev_parse(tmp.path(), "master"));
    assert!(three.id.0.starts_with(&three.short_id));
}

#[test]
fn blame_tells_committed_lines_from_the_working_trees() {
    let tmp = edited_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &verse, kind, content);

    // All changes: the new side is the working tree.
    assert_eq!(at(Added, "preface"), "not committed");
    assert_eq!(at(Added, "GAMMA"), "not committed");
    assert_eq!(at(Added, "coda"), "not committed");
    // The line above pushed these down one; they are still "four"'s.
    assert_eq!(at(Added, "BETA!!"), "four");
    assert_eq!(at(Added, "omega"), "four");
    assert_eq!(at(Removed, "BETA!"), "three");
    assert_eq!(at(Removed, "gamma"), "one");
    assert_eq!(at(Context, "delta"), "one");

    // Uncommitted work is measured against HEAD, where "four" stands;
    // every line it adds is in no commit.
    cmp.scope = Scope::Uncommitted;
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(at(Added, "preface"), "not committed");
    assert_eq!(at(Added, "GAMMA"), "not committed");
    assert_eq!(at(Context, "BETA!!"), "four");
    assert_eq!(at(Removed, "gamma"), "one");
    assert!(vcs.blame(&cmp, &verse).new.is_empty());

    // Committed work ends at HEAD: the working tree is not in it.
    cmp.scope = Scope::Committed;
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(at(Added, "omega"), "four");
    assert_eq!(at(Context, "gamma"), "one");

    // A commit is measured against its first parent, and its added
    // rows name the commit itself.
    cmp.scope = Scope::Commit(RevisionId(rev_parse(tmp.path(), "HEAD")));
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(at(Removed, "BETA!"), "three");
    assert_eq!(at(Added, "BETA!!"), "four");
}

#[test]
fn a_file_added_on_the_branch_names_its_commit_on_every_line() {
    let tmp = history_fixture();
    let dir = tmp.path();
    write(dir, "added.txt", "new\nfile\n");
    commit_at(dir, "2030-01-05T00:00:00+00:00", "five");
    write(dir, "added.txt", "new\nfile\nmore\n");
    write(dir, "staged.txt", "new\n");
    git(dir, &["add", "staged.txt"]);
    write(dir, "untracked.txt", "new\n");
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();

    // "Added" is relative to the base; the file's lines are committed.
    let added = changed(vcs.as_ref(), &cmp, "added.txt");
    assert_eq!(added.status, FileStatus::Added);
    let at = |content| blamed(vcs.as_ref(), &cmp, &added, Added, content);
    assert_eq!(at("new"), "five");
    assert_eq!(at("file"), "five");
    assert_eq!(at("more"), "not committed");
    assert!(vcs.blame(&cmp, &added).old.is_empty());

    // A file the tip does not have is in no commit, staged or not.
    let staged = changed(vcs.as_ref(), &cmp, "staged.txt");
    assert_eq!(
        blamed(vcs.as_ref(), &cmp, &staged, Added, "new"),
        "not committed"
    );
    let untracked = changed(vcs.as_ref(), &cmp, "untracked.txt");
    assert_eq!(untracked.status, FileStatus::Untracked);
    assert_eq!(
        blamed(vcs.as_ref(), &cmp, &untracked, Added, "new"),
        "not committed"
    );
    // The rule alone says so: nothing is read for an untracked file.
    let blame = vcs.blame(&cmp, &untracked);
    assert!(blame.old.is_empty() && blame.new.is_empty());
}

#[test]
fn blame_reads_a_file_renamed_on_the_branch_at_its_new_path() {
    let tmp = renamed_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();

    // The old path is the base's; the tip has the file at the new one.
    let stanza = changed(vcs.as_ref(), &cmp, "stanza.txt");
    assert_eq!(stanza.old_path.as_deref(), Some(Path::new("verse.txt")));
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &stanza, kind, content);
    assert_eq!(at(Added, "DELTA"), "five");
    assert_eq!(at(Added, "BETA!!"), "four");
    assert_eq!(at(Added, "preface"), "not committed");
    assert_eq!(at(Removed, "delta"), "one");
    assert_eq!(at(Context, "intro"), "two");
}

#[test]
fn blame_says_nothing_about_files_git_does_not_diff_as_text() {
    let tmp = undiffed_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();

    let plain = changed(vcs.as_ref(), &cmp, "plain.txt");
    assert_eq!(blamed(vcs.as_ref(), &cmp, &plain, Added, "B"), "two");
    // gix diffs neither as text and would lose track of their lines:
    // no answer beats a wrong one.
    for name in ["deps.lock", "table.dat"] {
        let file = changed(vcs.as_ref(), &cmp, name);
        let at = |kind, content| blamed(vcs.as_ref(), &cmp, &file, kind, content);
        assert_eq!(at(Added, "B"), "unknown", "{name}");
        assert_eq!(at(Context, "a"), "unknown", "{name}");
    }
    let image = changed(vcs.as_ref(), &cmp, "image.bin");
    let blame = vcs.blame(&cmp, &image);
    assert!(blame.old.is_empty() && blame.new.is_empty());
}

/// The subjects of the commits behind that row, newest first; `None`
/// when the line is in no commit.
fn history(
    vcs: &dyn Vcs,
    cmp: &Comparison,
    file: &ChangedFile,
    kind: LineKind,
    content: &str,
) -> Option<Vec<String>> {
    let row = diff_row(vcs, cmp, file, kind, content);
    let steps = vcs.line_history(cmp, file, &row)?;
    Some(steps.into_iter().map(|step| step.commit.summary).collect())
}

fn subjects(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| name.to_string()).collect())
}

#[test]
fn line_history_walks_a_line_back_through_edits_and_a_rename() {
    let tmp = history_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");

    // A removed row is followed from the base.
    let row = diff_row(vcs.as_ref(), &cmp, &verse, Removed, "BETA!");
    let steps = vcs.line_history(&cmp, &verse, &row).unwrap();
    let places: Vec<_> = steps
        .iter()
        .map(|step| {
            (
                step.commit.summary.as_str(),
                step.path.to_str().unwrap(),
                step.lineno,
            )
        })
        .collect();
    assert_eq!(
        places,
        vec![
            ("three", "verse.txt", 3),
            ("two", "poem.txt", 3),
            ("one", "poem.txt", 2),
        ]
    );
    assert_eq!(steps[2].message, "one\n\nThe first draft.");

    // A line added where nothing was removed starts with its commit.
    let intro = history(vcs.as_ref(), &cmp, &verse, Context, "intro");
    assert_eq!(intro, subjects(&["two"]));
    // A line past the end of the file has no history.
    let past = DiffLine {
        old_lineno: Some(99),
        ..row
    };
    assert_eq!(vcs.line_history(&cmp, &verse, &past), Some(Vec::new()));
}

#[test]
fn line_history_starts_on_the_side_the_row_is_blamed_on() {
    let tmp = edited_fixture();
    write(tmp.path(), "untracked.txt", "new\n");
    let vcs = detect(tmp.path()).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");

    // A committed added row is followed from the tip — at the line it
    // has there, one above where the working tree shows it.
    let row = diff_row(vcs.as_ref(), &cmp, &verse, Added, "BETA!!");
    let steps = vcs.line_history(&cmp, &verse, &row).unwrap();
    assert_eq!((row.new_lineno, steps[0].lineno), (Some(4), 3));
    let at = |kind, content| history(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(
        at(Added, "BETA!!"),
        subjects(&["four", "three", "two", "one"])
    );
    assert_eq!(at(Added, "omega"), subjects(&["four"]));
    // A line of the working tree alone has no history to list.
    assert_eq!(at(Added, "GAMMA"), None);
    assert_eq!(at(Added, "preface"), None);
    let untracked = changed(vcs.as_ref(), &cmp, "untracked.txt");
    assert_eq!(history(vcs.as_ref(), &cmp, &untracked, Added, "new"), None);

    cmp.scope = Scope::Uncommitted;
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| history(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(at(Added, "GAMMA"), None);
    assert_eq!(at(Removed, "gamma"), subjects(&["one"]));

    cmp.scope = Scope::Committed;
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    let at = |kind, content| history(vcs.as_ref(), &cmp, &verse, kind, content);
    assert_eq!(at(Added, "omega"), subjects(&["four"]));
}

#[test]
fn line_history_follows_a_file_renamed_on_the_branch() {
    let tmp = renamed_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let stanza = changed(vcs.as_ref(), &cmp, "stanza.txt");
    let at = |kind, content| history(vcs.as_ref(), &cmp, &stanza, kind, content);
    // From the tip, where the file has its new name...
    assert_eq!(at(Added, "DELTA"), subjects(&["five", "one"]));
    // ...and from the base, where it has the old one.
    assert_eq!(at(Removed, "delta"), subjects(&["one"]));
}

#[test]
fn line_history_is_empty_for_files_git_does_not_diff_as_text() {
    let tmp = undiffed_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    for name in ["deps.lock", "table.dat"] {
        let file = changed(vcs.as_ref(), &cmp, name);
        let at = |kind, content| history(vcs.as_ref(), &cmp, &file, kind, content);
        assert_eq!(at(Removed, "b"), subjects(&[]), "{name}");
        assert_eq!(at(Added, "B"), subjects(&[]), "{name}");
    }
}

#[test]
fn line_history_stops_at_the_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    for round in 0..25 {
        write(dir, "counter.txt", &format!("top\nround {round}\nbottom\n"));
        commit_at(dir, "2030-01-01T00:00:00+00:00", &format!("round {round}"));
    }
    git(dir, &["checkout", "-qb", "feature"]);
    write(dir, "counter.txt", "top\nround 25\nbottom\n");

    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let counter = changed(vcs.as_ref(), &cmp, "counter.txt");
    let row = diff_row(vcs.as_ref(), &cmp, &counter, Removed, "round 24");
    let steps = vcs.line_history(&cmp, &counter, &row).unwrap();
    assert_eq!(steps.len(), drift::vcs::blame::HISTORY_CAP);
    assert_eq!(steps[0].commit.summary, "round 24");
    assert_eq!(steps[19].commit.summary, "round 5");
}

#[test]
fn a_history_step_opens_as_a_single_commit_review() {
    let tmp = history_fixture();
    let vcs = detect(tmp.path()).unwrap();
    let mut cmp = vcs.comparison(Some("master")).unwrap();
    let verse = changed(vcs.as_ref(), &cmp, "verse.txt");
    // "two" is older than the comparison's ancestor ("three").
    let row = diff_row(vcs.as_ref(), &cmp, &verse, Removed, "BETA!");
    let step = vcs.line_history(&cmp, &verse, &row).unwrap().remove(1);
    assert!(
        vcs.commits(&cmp)
            .unwrap()
            .iter()
            .all(|c| c.id != step.commit.id)
    );

    cmp.scope = Scope::Commit(step.commit.id.clone());
    let file = changed(vcs.as_ref(), &cmp, step.path.to_str().unwrap());
    let FileDiff::Text { hunks } = vcs.file_diff(&cmp, &file).unwrap() else {
        panic!("expected text diff");
    };
    let row = hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .find(|line| line.new_lineno == Some(step.lineno))
        .unwrap();
    assert_eq!(row.kind, LineKind::Added);
    assert_eq!(row.content, "BETA");
}

#[test]
fn blame_takes_the_diff_attribute_from_the_index_as_gix_does() {
    let tmp = undiffed_fixture();
    // The working copy drops the attributes, unstaged: gix's blame
    // reads them from the index, where `-diff` still stands.
    write(tmp.path(), ".gitattributes", "");
    let vcs = detect(tmp.path()).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let file = changed(vcs.as_ref(), &cmp, "deps.lock");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &file, kind, content);
    assert_eq!(at(Added, "B"), "unknown");
    assert_eq!(at(Context, "a"), "unknown");
}

#[test]
fn blame_says_nothing_about_a_file_a_diff_driver_calls_binary() {
    let tmp = undiffed_fixture();
    let dir = tmp.path();
    // A driver the attributes name and the config marks binary, with
    // no textconv: gix diffs its blobs as empty, as it does for `-diff`.
    git(dir, &["config", "diff.lockfile.binary", "true"]);
    write(dir, ".gitattributes", "*.lock diff=lockfile\n");
    git(dir, &["add", ".gitattributes"]);
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let file = changed(vcs.as_ref(), &cmp, "deps.lock");
    let at = |kind, content| blamed(vcs.as_ref(), &cmp, &file, kind, content);
    assert_eq!(at(Added, "B"), "unknown");
    assert_eq!(at(Context, "a"), "unknown");
}
