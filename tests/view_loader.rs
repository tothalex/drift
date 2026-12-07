//! The view workers against a real repository: they open it themselves,
//! so only one on disk exercises them end to end.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use drift::app::view_loader::{Context, Fetched, Request, ViewLoader};
use drift::events::AppEvent;
use drift::processor::ViewOptions;
use drift::processor::view::{Deferred, FileView};
use drift::vcs::detect;
use drift::vcs::model::ChangedFile;

/// Far more than any of these takes; only a hung worker reaches it.
const PATIENCE: Duration = Duration::from_secs(60);

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(status.status.success(), "git {args:?} failed");
}

/// A repo with six small uncommitted edits and one minified bundle.
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@t.co"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    for n in 0..6 {
        std::fs::write(dir.join(format!("f{n}.txt")), "one\ntwo\n").unwrap();
    }
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "initial"]);
    for n in 0..6 {
        std::fs::write(dir.join(format!("f{n}.txt")), "one\ntwo\nthree\n").unwrap();
    }
    std::fs::write(dir.join("bundle.min.txt"), "var a=1;".repeat(5_000)).unwrap();
    tmp
}

/// The fixture's changed files and a way to ask for the view of one.
fn requests(dir: &Path) -> (Vec<ChangedFile>, impl Fn(&ChangedFile, bool) -> Request) {
    let vcs = detect(dir).unwrap();
    let cmp = vcs.comparison(Some("master")).unwrap();
    let files = vcs.changed_files(&cmp).unwrap();
    let context = Arc::new(Context { cmp, session: None });
    let request = move |file: &ChangedFile, unbounded: bool| Request {
        stamp: 3,
        file: file.clone(),
        options: ViewOptions {
            unbounded,
            ..ViewOptions::default()
        },
        context: Arc::clone(&context),
    };
    (files, request)
}

#[test]
fn the_shown_file_comes_straight_back_and_the_queue_arrives_as_events() {
    let tmp = fixture();
    let (files, request) = requests(tmp.path());
    let (tx, rx) = channel();
    let loader = ViewLoader::spawn(tmp.path().to_path_buf(), tx);

    let shown = files
        .iter()
        .find(|f| f.path == Path::new("f0.txt"))
        .unwrap();
    let Fetched::Ready(Ok(FileView::Sections { diffstat, .. })) =
        loader.fetch(request(shown, false), PATIENCE)
    else {
        panic!("the shown file's view was not handed back");
    };
    assert_eq!(diffstat, (1, 0));

    let rest: Vec<&ChangedFile> = files
        .iter()
        .filter(|f| f.path != Path::new("f0.txt") && f.path != Path::new("bundle.min.txt"))
        .collect();
    loader.prefetch(rest.iter().map(|file| request(file, false)).collect());
    let mut arrived = HashSet::new();
    for _ in 0..rest.len() {
        let AppEvent::ViewReady {
            stamp,
            path,
            result,
        } = rx.recv_timeout(PATIENCE).expect("a queued view")
        else {
            panic!("only views travel this channel");
        };
        assert_eq!(stamp, 3);
        assert!(matches!(result, Ok(FileView::Sections { .. })));
        assert!(arrived.insert(path), "a view arrived twice");
    }
    let expected: HashSet<PathBuf> = rest.iter().map(|file| file.path.clone()).collect();
    assert_eq!(arrived, expected);
    // The file handed back to its waiter never also came as an event.
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn a_minified_file_is_withheld_until_it_is_asked_for_in_full() {
    let tmp = fixture();
    let (files, request) = requests(tmp.path());
    let (tx, _rx) = channel();
    let loader = ViewLoader::spawn(tmp.path().to_path_buf(), tx);
    let bundle = files
        .iter()
        .find(|f| f.path == Path::new("bundle.min.txt"))
        .unwrap();

    assert!(matches!(
        loader.fetch(request(bundle, false), PATIENCE),
        Fetched::Ready(Ok(FileView::Deferred(Deferred::LongLine(40_000))))
    ));
    assert!(matches!(
        loader.fetch(request(bundle, true), PATIENCE),
        Fetched::Ready(Ok(FileView::Sections { .. }))
    ));
}
