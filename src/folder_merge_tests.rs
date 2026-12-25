//! Folder merge on paste and drop, through whole jobs: what lands, what
//! stays, what the dialog is told and what the done toast says.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::{apply_label, conflict_title, counts_line, keep_both_name};
use crate::error::{Error, Result};
use crate::fsops::{self, Cancel, Conflict, ConflictChoice, ConflictKind, ConflictPrompt};
use crate::ops::{self, Env, Job, JobKind, Outcome};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "robin-merge-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write files, making their folders; a trailing `/` makes an empty one.
fn put(root: &Path, files: &[(&str, &str)]) {
    for (path, body) in files {
        let at = root.join(path);
        if path.ends_with('/') {
            fs::create_dir_all(&at).unwrap();
            continue;
        }
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, body).unwrap();
    }
}

/// Every file as path → contents, and every folder as `path/`.
fn tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, at: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(entries) = fs::read_dir(at) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            if e.file_type().unwrap().is_dir() {
                out.insert(format!("{rel}/"), String::new());
                walk(base, &path, out);
            } else {
                out.insert(rel, fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn want(list: &[(&str, &str)]) -> BTreeMap<String, String> {
    list.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn no_partials(t: &BTreeMap<String, String>) {
    assert!(
        !t.keys().any(|k| k.contains(".robin-partial")),
        "a partial file was left: {t:?}"
    );
}

fn pick(action: Conflict, apply_all: bool) -> Result<ConflictChoice> {
    Ok(ConflictChoice { action, apply_all })
}

struct Ran {
    out: Outcome,
    asked: Vec<ConflictPrompt>,
}

/// Run a job of `names` from `root/src` into `root/dest`, answering each
/// clash with `answer`.
fn run(
    kind: JobKind,
    root: &Path,
    names: &[&str],
    mut answer: impl FnMut(&ConflictPrompt) -> Result<ConflictChoice>,
) -> Ran {
    let job = Job::new(
        kind,
        &root.join("src"),
        names.iter().map(OsString::from).collect(),
        &root.join("dest"),
    );
    run_job(&job, root, &mut answer)
}

fn run_job(
    job: &Job,
    root: &Path,
    answer: &mut dyn FnMut(&ConflictPrompt) -> Result<ConflictChoice>,
) -> Ran {
    let mut asked = Vec::new();
    let out = ops::run_asking(
        job,
        &Env::for_home(root),
        &Cancel::new(),
        &mut |_| {},
        &mut |p| {
            asked.push(p.clone());
            answer(p)
        },
    );
    Ran { out, asked }
}

/// Merge the folders; answer a file clash with `file`.
fn merge_then(file: Conflict) -> impl FnMut(&ConflictPrompt) -> Result<ConflictChoice> {
    move |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => pick(file, false),
    }
}

const BOTH: [JobKind; 2] = [JobKind::Copy, JobKind::Move];

#[test]
fn a_merge_with_no_clashes_adds_everything_and_deletes_nothing() {
    for kind in BOTH {
        let root = scratch("plain");
        put(
            &root.join("src"),
            &[("photos/a.jpg", "A"), ("photos/new/n.jpg", "N")],
        );
        put(
            &root.join("dest"),
            &[("photos/z.jpg", "Z"), ("photos/old/o.jpg", "O")],
        );
        let r = run(kind, &root, &["photos"], merge_then(Conflict::Skip));
        assert_eq!(r.asked.len(), 1, "only the folders are asked about");
        let p = &r.asked[0];
        assert_eq!(p.kind, ConflictKind::FolderFolder);
        assert_eq!(p.rel, None, "the top clash has no path");
        assert_eq!(
            p.merge,
            Some(fsops::MergeCount {
                adds: 2,
                clashes: 0
            })
        );
        assert_eq!(
            counts_line(p),
            "Merge adds 2 items and nothing clashes",
            "{kind:?}"
        );
        assert_eq!(
            tree(&root.join("dest")),
            want(&[
                ("photos/", ""),
                ("photos/a.jpg", "A"),
                ("photos/z.jpg", "Z"),
                ("photos/new/", ""),
                ("photos/new/n.jpg", "N"),
                ("photos/old/", ""),
                ("photos/old/o.jpg", "O"),
            ])
        );
        let src = tree(&root.join("src"));
        if kind == JobKind::Copy {
            assert_eq!(src.len(), 4, "a copy leaves the source whole: {src:?}");
        } else {
            assert!(src.is_empty(), "a move empties the source: {src:?}");
        }
        assert_eq!(r.out.toast(kind).text, "Merged photos: 2 added");
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn a_file_clash_inside_a_merge_takes_replace_keep_both_and_skip() {
    // (answer, what dest/photos holds, the toast)
    type Case = (
        Conflict,
        &'static [(&'static str, &'static str)],
        &'static str,
    );
    let cases: [Case; 3] = [
        (
            Conflict::Replace,
            &[("clash.jpg", "new"), ("a.jpg", "A"), ("z.jpg", "Z")],
            "Merged photos: 1 added, 1 replaced",
        ),
        (
            Conflict::Rename,
            &[
                ("clash.jpg", "old"),
                ("clash (2).jpg", "new"),
                ("a.jpg", "A"),
                ("z.jpg", "Z"),
            ],
            "Merged photos: 2 added",
        ),
        (
            Conflict::Skip,
            &[("clash.jpg", "old"), ("a.jpg", "A"), ("z.jpg", "Z")],
            "Merged photos: 1 added, 1 skipped",
        ),
    ];
    for kind in BOTH {
        for (choice, files, toast) in cases {
            let root = scratch("choices");
            put(
                &root.join("src"),
                &[("photos/clash.jpg", "new"), ("photos/a.jpg", "A")],
            );
            put(
                &root.join("dest"),
                &[("photos/clash.jpg", "old"), ("photos/z.jpg", "Z")],
            );
            let r = run(kind, &root, &["photos"], merge_then(choice));
            let at = |f: &str| format!("photos/{f}");
            let mut expect: Vec<(String, &str)> = files.iter().map(|(f, b)| (at(f), *b)).collect();
            expect.push(("photos/".into(), ""));
            let expect: BTreeMap<String, String> = expect
                .into_iter()
                .map(|(k, v)| (k, v.to_string()))
                .collect();
            let got = tree(&root.join("dest"));
            assert_eq!(got, expect, "{kind:?} {choice:?}");
            no_partials(&got);
            assert_eq!(r.out.toast(kind).text, toast, "{kind:?} {choice:?}");
            let file_prompt = r
                .asked
                .iter()
                .find(|p| p.kind == ConflictKind::FileFile)
                .expect("the clash is asked about");
            assert_eq!(file_prompt.rel.as_deref(), Some("photos/clash.jpg"));
            let src = tree(&root.join("src"));
            match (kind, choice) {
                (JobKind::Copy, _) => assert_eq!(src.len(), 3, "{src:?}"),
                (_, Conflict::Skip) => assert_eq!(
                    src,
                    want(&[("photos/", ""), ("photos/clash.jpg", "new")]),
                    "a skipped file stays in the source"
                ),
                _ => assert!(src.is_empty(), "{src:?}"),
            }
            fs::remove_dir_all(&root).unwrap();
        }
    }
}

#[test]
fn apply_to_all_covers_only_the_kind_being_asked() {
    let root = scratch("scope");
    put(
        &root.join("src"),
        &[
            ("top/f1", "new"),
            ("top/f2", "new"),
            ("top/sub1/x", "new"),
            ("top/sub2/y", "new"),
        ],
    );
    put(
        &root.join("dest"),
        &[
            ("top/f1", "old"),
            ("top/f2", "old"),
            ("top/sub1/x", "old"),
            ("top/sub2/y", "old"),
        ],
    );
    let r = run(JobKind::Copy, &root, &["top"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, true),
        _ => pick(Conflict::Skip, true),
    });
    let kinds: Vec<_> = r.asked.iter().map(|p| p.kind).collect();
    assert_eq!(
        kinds,
        [ConflictKind::FolderFolder, ConflictKind::FileFile],
        "merging every folder doesn't answer for files, and skipping every file doesn't answer for folders"
    );
    assert_eq!(r.asked[0].of_kind, Some(3), "top, sub1 and sub2");
    assert_eq!(r.asked[1].of_kind, Some(4));
    assert_eq!(
        apply_label(r.asked[0].kind, r.asked[0].of_kind),
        "Apply to all 3 folder conflicts"
    );
    assert_eq!(
        apply_label(r.asked[1].kind, r.asked[1].of_kind),
        "Apply to all 4 file conflicts"
    );
    let dest = tree(&root.join("dest"));
    assert!(dest
        .iter()
        .filter(|(k, _)| !k.ends_with('/'))
        .all(|(_, v)| v == "old"));
    assert_eq!(r.out.toast(JobKind::Copy).text, "Merged top: 4 skipped");

    // Without apply-to-all each file clash is asked, counting down.
    let root2 = scratch("scope-each");
    put(
        &root2.join("src"),
        &[("top/f1", "n"), ("top/f2", "n"), ("top/s/x", "n")],
    );
    put(
        &root2.join("dest"),
        &[("top/f1", "o"), ("top/f2", "o"), ("top/s/x", "o")],
    );
    let r = run(JobKind::Copy, &root2, &["top"], merge_then(Conflict::Skip));
    let mut left: Vec<_> = r
        .asked
        .iter()
        .filter(|p| p.kind == ConflictKind::FileFile)
        .map(|p| p.of_kind.unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [1, 2, 3]);
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&root2).unwrap();
}

#[test]
fn nested_folders_merge_at_every_level_and_say_where_each_clash_is() {
    for kind in BOTH {
        let root = scratch("nested");
        put(
            &root.join("src"),
            &[("a/b/c/f", "new"), ("a/b/c/g", "G"), ("a/b/h", "H")],
        );
        put(
            &root.join("dest"),
            &[("a/b/c/f", "old"), ("a/b/c/keep", "K"), ("a/keepme", "M")],
        );
        let r = run(kind, &root, &["a"], |_| pick(Conflict::Replace, false));
        let seen: Vec<_> = r
            .asked
            .iter()
            .map(|p| (p.name.as_str(), p.rel.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                ("a", None),
                ("b", Some("a/b")),
                ("c", Some("a/b/c")),
                ("f", Some("a/b/c/f")),
            ]
        );
        assert_eq!(
            r.asked[0].merge,
            Some(fsops::MergeCount {
                adds: 2,
                clashes: 3
            })
        );
        assert_eq!(
            counts_line(&r.asked[0]),
            "Merge adds 2 items and asks about 3 that clash"
        );
        assert_eq!(
            tree(&root.join("dest")),
            want(&[
                ("a/", ""),
                ("a/keepme", "M"),
                ("a/b/", ""),
                ("a/b/h", "H"),
                ("a/b/c/", ""),
                ("a/b/c/f", "new"),
                ("a/b/c/g", "G"),
                ("a/b/c/keep", "K"),
            ]),
            "{kind:?}: nothing the source lacks is deleted"
        );
        assert_eq!(
            r.out.toast(kind).text,
            "Merged a: 2 added, 1 replaced",
            "{kind:?}"
        );
        if kind == JobKind::Move {
            assert!(tree(&root.join("src")).is_empty());
        }
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn a_move_merge_leaves_what_it_skipped_and_removes_the_rest() {
    // Same filesystem, and the phone path (a copy, then a delete).
    for onto_phone in [false, true] {
        let root = scratch("move-skip");
        put(
            &root.join("src"),
            &[
                ("photos/clash", "new"),
                ("photos/a", "A"),
                ("photos/sub/x", "new"),
                ("photos/sub/y", "Y"),
                ("photos/gone/z", "Z"),
            ],
        );
        put(
            &root.join("dest"),
            &[("photos/clash", "old"), ("photos/sub/x", "old")],
        );
        let mut job = Job::new(
            JobKind::Move,
            &root.join("src"),
            vec!["photos".into()],
            &root.join("dest"),
        );
        job.dest_media = onto_phone;
        let mut answer = merge_then(Conflict::Skip);
        let r = run_job(&job, &root, &mut answer);
        assert_eq!(
            tree(&root.join("src")),
            want(&[
                ("photos/", ""),
                ("photos/clash", "new"),
                ("photos/sub/", ""),
                ("photos/sub/x", "new"),
            ]),
            "phone={onto_phone}: only the skipped files and the folders holding them stay"
        );
        let dest = tree(&root.join("dest"));
        no_partials(&dest);
        assert_eq!(dest["photos/clash"], "old");
        assert_eq!(dest["photos/sub/x"], "old");
        assert_eq!(dest["photos/a"], "A");
        assert_eq!(dest["photos/sub/y"], "Y");
        assert_eq!(dest["photos/gone/z"], "Z");
        assert_eq!(
            r.out.toast(JobKind::Move).text,
            "Merged photos: 3 added, 2 skipped"
        );
        // Asking again, now merging them over: the source goes once empty.
        let again = run_job(&job, &root, &mut |_| pick(Conflict::Replace, false));
        assert!(tree(&root.join("src")).is_empty(), "{onto_phone}");
        assert_eq!(tree(&root.join("dest"))["photos/clash"], "new");
        assert_eq!(
            again.out.toast(JobKind::Move).text,
            "Merged photos: 2 replaced"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn cancelling_at_a_clash_mid_merge_leaves_both_sides_consistent() {
    for kind in BOTH {
        let root = scratch("cancel-ask");
        put(
            &root.join("src"),
            &[
                ("photos/a", "A"),
                ("photos/b", "B"),
                ("photos/z", "Z"),
                ("photos/new/n", "N"),
                ("photos/sub/x", "new"),
            ],
        );
        put(
            &root.join("dest"),
            &[("photos/sub/x", "old"), ("photos/keep", "K")],
        );
        let before = (tree(&root.join("src")), tree(&root.join("dest")));
        let r = run(kind, &root, &["photos"], |p| match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ => Err(Error::Cancelled),
        });
        assert!(r.out.cancelled, "{kind:?}");
        let after = (tree(&root.join("src")), tree(&root.join("dest")));
        if kind == JobKind::Copy {
            assert_eq!(after, before, "nothing was added or removed");
        } else {
            // A move renamed what came before the clash in whole: a, b and
            // new are in the destination and gone from the source; the
            // clash and what follows it were never touched.
            assert_eq!(
                after.0,
                want(&[
                    ("photos/", ""),
                    ("photos/sub/", ""),
                    ("photos/sub/x", "new"),
                    ("photos/z", "Z"),
                ])
            );
            assert_eq!(
                after.1,
                want(&[
                    ("photos/", ""),
                    ("photos/a", "A"),
                    ("photos/b", "B"),
                    ("photos/keep", "K"),
                    ("photos/new/", ""),
                    ("photos/new/n", "N"),
                    ("photos/sub/", ""),
                    ("photos/sub/x", "old"),
                ])
            );
        }
        no_partials(&after.1);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn cancelling_the_copy_itself_mid_merge_takes_back_only_what_it_added() {
    let root = scratch("cancel-bytes");
    let big = "x".repeat(20_000);
    put(
        &root.join("src"),
        &[
            ("photos/p1", &big),
            ("photos/p2", &big),
            ("photos/sub/q", "q"),
        ],
    );
    put(
        &root.join("dest"),
        &[("photos/keep", "K"), ("photos/sub/old", "O")],
    );
    let before = (tree(&root.join("src")), tree(&root.join("dest")));
    let src = crate::safety::DirFd::open(&root.join("src")).unwrap();
    let dest = crate::safety::DirFd::open(&root.join("dest")).unwrap();
    let cancel = Cancel::new();
    // The first big file lands whole, the second is cut off.
    cancel.stop_after_bytes(30_000);
    let mut policy = fsops::ConflictPolicy::new();
    let mut ask = |p: &ConflictPrompt| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => pick(Conflict::Skip, false),
    };
    let mut opts = fsops::MoveOpts {
        force_copy: true,
        fail_before_unlink: false,
        copy: fsops::CopyOpts {
            cancel: &cancel,
            policy: &mut policy,
            ask: &mut ask,
            plain: false,
        },
        report: fsops::TransferReport::default(),
        check_removable: true,
        keep_source: false,
    };
    // A move: the source stays until the whole copy is in.
    let photos = std::ffi::OsStr::new("photos");
    let out = fsops::move_child(&src, photos, &dest, photos, &mut opts);
    assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
    let after = (tree(&root.join("src")), tree(&root.join("dest")));
    assert_eq!(
        after, before,
        "what landed was taken back, the source is whole"
    );
    no_partials(&after.1);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_folder_and_a_file_with_one_name_never_replace_each_other() {
    for kind in BOTH {
        // A folder arriving where a file is.
        let root = scratch("folder-over-file");
        put(&root.join("src"), &[("x/inner", "I")]);
        put(&root.join("dest"), &[("x", "F")]);
        let r = run(kind, &root, &["x"], |_| pick(Conflict::Rename, false));
        let p = &r.asked[0];
        assert_eq!(p.kind, ConflictKind::FileFolder);
        assert!(!p.can_replace());
        assert_eq!(conflict_title("dest", p), "dest already has “x”");
        assert_eq!(
            counts_line(p),
            "A file and a folder can't replace each other"
        );
        assert_eq!(
            tree(&root.join("dest")),
            want(&[("x", "F"), ("x (2)/", ""), ("x (2)/inner", "I")]),
            "{kind:?}: Keep both makes x (2)"
        );
        fs::remove_dir_all(&root).unwrap();

        // Forced to Replace (a remembered answer): refused, nothing lost.
        let root = scratch("folder-over-file-replace");
        put(&root.join("src"), &[("x/inner", "I")]);
        put(&root.join("dest"), &[("x", "F")]);
        let r = run(kind, &root, &["x"], |_| pick(Conflict::Replace, false));
        assert_eq!(r.out.failed.len(), 1, "{:?}", r.out);
        assert!(
            r.out.failed[0].contains("can't replace each other"),
            "{:?}",
            r.out
        );
        assert_eq!(tree(&root.join("dest")), want(&[("x", "F")]));
        assert_eq!(
            tree(&root.join("src")),
            want(&[("x/", ""), ("x/inner", "I")])
        );
        fs::remove_dir_all(&root).unwrap();

        // A file arriving where a folder is.
        let root = scratch("file-over-folder");
        put(&root.join("src"), &[("x", "F")]);
        put(&root.join("dest"), &[("x/inner", "I")]);
        let r = run(kind, &root, &["x"], |_| pick(Conflict::Skip, false));
        let p = &r.asked[0];
        assert_eq!(p.kind, ConflictKind::FolderFile);
        assert_eq!(conflict_title("dest", p), "dest already has a folder “x”");
        assert_eq!(
            tree(&root.join("dest")),
            want(&[("x/", ""), ("x/inner", "I")])
        );
        assert_eq!(
            tree(&root.join("src")),
            want(&[("x", "F")]),
            "skipped stays"
        );
        let r = run(kind, &root, &["x"], |_| pick(Conflict::Replace, false));
        assert_eq!(r.out.failed.len(), 1);
        assert_eq!(
            tree(&root.join("dest")),
            want(&[("x/", ""), ("x/inner", "I")])
        );
        let r = run(kind, &root, &["x"], |_| pick(Conflict::Rename, false));
        assert_eq!(r.out.failed.len(), 0, "{:?}", r.out);
        assert_eq!(tree(&root.join("dest"))["x (2)"], "F");
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn the_counts_line_reads_each_case_and_falls_back_when_counting_runs_long() {
    let mut p = ConflictPrompt {
        name: "raw-exports".into(),
        kind: ConflictKind::FolderFolder,
        ..Default::default()
    };
    let line = |adds, clashes| {
        let mut p = p.clone();
        p.merge = Some(fsops::MergeCount { adds, clashes });
        counts_line(&p)
    };
    assert_eq!(
        line(12, 4),
        "Merge adds 12 items and asks about 4 that clash"
    );
    assert_eq!(
        line(12, 1),
        "Merge adds 12 items and asks about 1 that clashes"
    );
    assert_eq!(line(1, 4), "Merge adds 1 item and asks about 4 that clash");
    assert_eq!(line(12, 0), "Merge adds 12 items and nothing clashes");
    assert_eq!(
        line(0, 4),
        "Merge adds nothing new and asks about 4 that clash"
    );
    assert_eq!(
        line(0, 0),
        "Merge adds nothing: everything is already there"
    );
    p.merge = None;
    assert_eq!(
        counts_line(&p),
        "Merge adds the items that aren't already there"
    );
    // A file clash has no counts line.
    p.kind = ConflictKind::FileFile;
    assert_eq!(counts_line(&p), "");

    // Counting over its 200ms gives up: the real prompt carries no
    // counts, the job still merges, and the dialog says the fallback.
    assert_eq!(fsops::SCAN_LIMIT, Duration::from_millis(200));
    assert_eq!(fsops::scan_budget(), fsops::SCAN_LIMIT);
    let root = scratch("slow-count");
    put(&root.join("src"), &[("photos/a", "A"), ("photos/s/x", "n")]);
    put(&root.join("dest"), &[("photos/s/x", "o")]);
    fsops::set_scan_budget(Duration::ZERO);
    let r = run(
        JobKind::Copy,
        &root,
        &["photos"],
        merge_then(Conflict::Replace),
    );
    fsops::set_scan_budget(fsops::SCAN_LIMIT);
    let top = &r.asked[0];
    assert_eq!((top.merge, top.of_kind), (None, None));
    assert_eq!(
        counts_line(top),
        "Merge adds the items that aren't already there"
    );
    assert_eq!(
        apply_label(top.kind, top.of_kind),
        "Apply to all folder conflicts"
    );
    assert_eq!(tree(&root.join("dest"))["photos/s/x"], "n");
    assert_eq!(tree(&root.join("dest"))["photos/a"], "A");

    // And a count that does finish matches what then happens.
    let root2 = scratch("fast-count");
    put(
        &root2.join("src"),
        &[("photos/a", "A"), ("photos/s/x", "n"), ("photos/s/w", "w")],
    );
    put(&root2.join("dest"), &[("photos/s/x", "o")]);
    let r = run(
        JobKind::Copy,
        &root2,
        &["photos"],
        merge_then(Conflict::Replace),
    );
    assert_eq!(
        r.asked[0].merge,
        Some(fsops::MergeCount {
            adds: 2,
            clashes: 2
        })
    );
    assert_eq!(
        r.out.toast(JobKind::Copy).text,
        "Merged photos: 2 added, 1 replaced"
    );
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&root2).unwrap();
}

#[test]
fn a_folder_can_not_merge_into_itself_or_one_of_its_subfolders() {
    for kind in BOTH {
        // Into a subfolder that already holds a folder of that name.
        let root = scratch("self-sub");
        put(
            &root,
            &[
                ("raw-exports/2026/raw-exports/x", "X"),
                ("raw-exports/y", "Y"),
            ],
        );
        let before = tree(&root);
        let job = Job::new(
            kind,
            &root,
            vec!["raw-exports".into()],
            &root.join("raw-exports/2026"),
        );
        let r = run_job(&job, &root, &mut |_| {
            panic!("nothing to ask: it is refused")
        });
        assert_eq!(r.out.self_merges, ["raw-exports"]);
        let t = r.out.toast(kind);
        assert_eq!(t.text, "Can't merge raw-exports into itself");
        assert_eq!(t.tone, "warning");
        assert!(t.details.is_empty());
        assert_eq!(tree(&root), before, "{kind:?}: nothing touched");
        fs::remove_dir_all(&root).unwrap();
    }

    // Beside another item that copied, it is one failure among the results.
    let root = scratch("self-beside");
    put(
        &root,
        &[("raw-exports/2026/raw-exports/x", "X"), ("note.txt", "n")],
    );
    let job = Job::new(
        JobKind::Copy,
        &root,
        vec!["raw-exports".into(), "note.txt".into()],
        &root.join("raw-exports/2026"),
    );
    let r = run_job(&job, &root, &mut |_| pick(Conflict::Rename, false));
    assert_eq!((r.out.done, r.out.self_merges.len()), (1, 1), "{:?}", r.out);
    let t = r.out.toast(JobKind::Copy);
    assert_eq!(t.text, "Copied 1 item, 1 failed");
    assert_eq!(
        t.details,
        ["raw-exports: Can't merge raw-exports into itself"]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_done_toast_leaves_out_counts_that_are_zero() {
    let m = |name: &str, added, replaced, skipped| fsops::MergedFolder {
        name: name.into(),
        added,
        replaced,
        skipped,
    };
    let text = |v: &[fsops::MergedFolder]| ops::merged_text(v);
    assert_eq!(
        text(&[m("raw-exports", 12, 3, 1)]),
        "Merged raw-exports: 12 added, 3 replaced, 1 skipped"
    );
    assert_eq!(
        text(&[m("raw-exports", 12, 0, 0)]),
        "Merged raw-exports: 12 added"
    );
    assert_eq!(
        text(&[m("raw-exports", 0, 3, 0)]),
        "Merged raw-exports: 3 replaced"
    );
    assert_eq!(
        text(&[m("raw-exports", 0, 0, 1)]),
        "Merged raw-exports: 1 skipped"
    );
    assert_eq!(
        text(&[m("raw-exports", 12, 0, 1)]),
        "Merged raw-exports: 12 added, 1 skipped"
    );
    assert_eq!(
        text(&[m("raw-exports", 0, 3, 1)]),
        "Merged raw-exports: 3 replaced, 1 skipped"
    );
    assert_eq!(
        text(&[m("raw-exports", 0, 0, 0)]),
        "Merged raw-exports: nothing new"
    );
    assert_eq!(
        text(&[m("a", 4, 0, 0), m("b", 1, 0, 1)]),
        "Merged 2 folders: 5 added, 1 skipped"
    );

    // As a job's toast: a merge beside a plain item is the usual line.
    let root = scratch("toast-mixed");
    put(&root.join("src"), &[("photos/a", "A"), ("note.txt", "n")]);
    put(&root.join("dest"), &[("photos/z", "Z")]);
    let r = run(
        JobKind::Copy,
        &root,
        &["photos", "note.txt"],
        merge_then(Conflict::Skip),
    );
    assert_eq!(r.out.toast(JobKind::Copy).text, "Copied 2 items");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_clash_title_names_a_folder_as_one() {
    let p = |kind| ConflictPrompt {
        name: "raw-exports".into(),
        kind,
        ..Default::default()
    };
    assert_eq!(
        conflict_title("Pictures", &p(ConflictKind::FolderFolder)),
        "Pictures already has a folder “raw-exports”"
    );
    assert_eq!(
        conflict_title("Pictures", &p(ConflictKind::FileFile)),
        "Pictures already has “raw-exports”"
    );
}

#[test]
fn an_error_partway_through_a_merge_reaches_the_toast() {
    let root = scratch("partial");
    put(
        &root.join("src"),
        &[("photos/a", "A"), ("photos/b", "B"), ("photos/c", "C")],
    );
    put(&root.join("dest"), &[("photos/keep", "K")]);
    fsops::FAIL_LANDING.with(|f| *f.borrow_mut() = Some("b".into()));
    let r = run(
        JobKind::Copy,
        &root,
        &["photos"],
        merge_then(Conflict::Skip),
    );
    fsops::FAIL_LANDING.with(|f| *f.borrow_mut() = None);
    let t = r.out.toast(JobKind::Copy);
    assert!(t.text.starts_with("Merged ") && t.text.ends_with("into photos before an error"));
    assert!(t.pinned);
    let dest = tree(&root.join("dest"));
    assert_eq!(dest["photos/keep"], "K", "the merge keeps what was there");
    no_partials(&dest);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_replace_inside_a_merge_onto_a_phone_that_refuses_rename_keeps_the_original() {
    let root = scratch("phone-merge-norename");
    put(
        &root.join("src"),
        &[("photos/clash", "new"), ("photos/a", "A")],
    );
    put(&root.join("dest"), &[("photos/clash", "old")]);
    let mut job = Job::new(
        JobKind::Copy,
        &root.join("src"),
        vec!["photos".into()],
        &root.join("dest"),
    );
    job.dest_media = true;
    fsops::RENAME_FAULT.with(|f| f.set(fsops::RenameFault::All));
    let r = run_job(&job, &root, &mut merge_then(Conflict::Replace));
    fsops::RENAME_FAULT.with(|f| f.set(fsops::RenameFault::None));
    assert_eq!(r.out.failed.len(), 1, "{:?}", r.out);
    let dest = tree(&root.join("dest"));
    assert_eq!(dest["photos/clash"], "old", "never deleted first");
    no_partials(&dest);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_nested_file_clash_is_titled_by_the_folder_that_holds_it() {
    let nested = |rel: &str| ConflictPrompt {
        name: "IMG_0412.jpg".into(),
        kind: ConflictKind::FileFile,
        rel: Some(rel.into()),
        ..Default::default()
    };
    assert_eq!(
        conflict_title("Pictures", &nested("raw-exports/2026/IMG_0412.jpg")),
        "2026 already has “IMG_0412.jpg”"
    );
    assert_eq!(
        conflict_title("Pictures", &nested("raw-exports/IMG_0412.jpg")),
        "raw-exports already has “IMG_0412.jpg”"
    );
    // Outside a merge it is still the folder pasted into.
    assert_eq!(
        conflict_title(
            "Pictures",
            &ConflictPrompt {
                rel: None,
                ..nested("")
            }
        ),
        "Pictures already has “IMG_0412.jpg”"
    );

    // And a real walk hands the dialog that path.
    let root = scratch("nested-title");
    put(
        &root,
        &[
            ("src/raw-exports/2026/IMG_0412.jpg", "new"),
            ("dest/raw-exports/2026/IMG_0412.jpg", "old"),
        ],
    );
    let r = run(
        JobKind::Copy,
        &root,
        &["raw-exports"],
        merge_then(Conflict::Skip),
    );
    let p = r
        .asked
        .iter()
        .find(|p| p.kind == ConflictKind::FileFile)
        .unwrap();
    assert_eq!(p.rel.as_deref(), Some("raw-exports/2026/IMG_0412.jpg"));
    assert_eq!(conflict_title("dest", p), "2026 already has “IMG_0412.jpg”");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn pasting_back_where_it_came_from_duplicates_without_asking() {
    let root = scratch("same-parent");
    put(
        &root,
        &[
            ("raw-exports/2026/IMG_0412.jpg", "A"),
            ("v1.2/notes", "N"),
            ("IMG_0412.jpg", "P"),
        ],
    );
    // A second spelling of the same folder, through a symlink.
    let alias = std::env::temp_dir().join(format!("robin-merge-alias-{}", std::process::id()));
    let _ = fs::remove_file(&alias);
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    for dest in [&root, &alias] {
        let job = Job::new(
            JobKind::Copy,
            &root,
            vec!["raw-exports".into(), "v1.2".into(), "IMG_0412.jpg".into()],
            dest,
        );
        let r = run_job(&job, &root, &mut |p| {
            panic!("no dialog for a paste in place, got {}", p.name)
        });
        assert!(r.asked.is_empty() && r.out.failed.is_empty(), "{:?}", r.out);
        assert!(r.out.self_merges.is_empty());
        assert_eq!(r.out.toast(JobKind::Copy).text, "Copied 3 items");
    }
    let t = tree(&root);
    assert_eq!(t["raw-exports (2)/2026/IMG_0412.jpg"], "A");
    assert_eq!(t["v1.2 (2)/notes"], "N");
    assert_eq!(t["IMG_0412 (2).jpg"], "P");
    // The second paste took the next free numbers, and nothing was lost.
    assert_eq!(t["raw-exports (3)/2026/IMG_0412.jpg"], "A");
    assert_eq!(t["v1.2 (3)/notes"], "N");
    assert_eq!(t["IMG_0412 (3).jpg"], "P");
    assert_eq!(t["raw-exports/2026/IMG_0412.jpg"], "A");
    no_partials(&t);
    fs::remove_file(&alias).unwrap();
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn dropping_a_folder_onto_itself_or_a_subfolder_is_still_refused() {
    let root = scratch("drop-self");
    put(
        &root,
        &[
            ("raw-exports/2026/raw-exports/keep", "K"),
            ("raw-exports/y", "Y"),
        ],
    );
    let before = tree(&root);
    for onto in ["raw-exports", "raw-exports/2026"] {
        let job = Job::new(
            JobKind::Copy,
            &root,
            vec!["raw-exports".into()],
            &root.join(onto),
        );
        let r = run_job(&job, &root, &mut |_| panic!("refused, not asked"));
        assert_eq!(r.out.self_merges, ["raw-exports"], "onto {onto}");
        assert_eq!(
            r.out.toast(JobKind::Copy).text,
            "Can't merge raw-exports into itself"
        );
        assert_eq!(tree(&root), before);
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn keep_both_names_a_folder_with_a_dot_by_its_whole_name() {
    // One function names both the preview and the copy.
    assert_eq!(keep_both_name("v1.2", true), "v1.2 (2)");
    assert_eq!(keep_both_name("IMG_0412.jpg", false), "IMG_0412 (2).jpg");
    assert_eq!(keep_both_name(".bashrc", false), ".bashrc (2)");
    assert_eq!(fsops::keep_both_name("v1.2", true, 3), "v1.2 (3)");
    assert_eq!(fsops::keep_both_name("a.tar.gz", false, 3), "a.tar (3).gz");

    // The real result, for a copy and for a move, folder and file alike.
    for kind in BOTH {
        let root = scratch("dotted");
        put(
            &root,
            &[
                ("src/v1.2/new", "new"),
                ("dest/v1.2/old", "old"),
                ("src/IMG_0412.jpg", "new"),
                ("dest/IMG_0412.jpg", "old"),
            ],
        );
        let r = run(kind, &root, &["v1.2", "IMG_0412.jpg"], |p| {
            let (_, dir) = (&p.name, p.kind == ConflictKind::FolderFolder);
            assert_eq!(
                keep_both_name(&p.name, dir),
                if dir { "v1.2 (2)" } else { "IMG_0412 (2).jpg" },
                "the preview"
            );
            pick(Conflict::Rename, false)
        });
        assert_eq!(r.asked.len(), 2, "{kind:?}");
        let t = tree(&root.join("dest"));
        assert_eq!(t["v1.2 (2)/new"], "new", "{kind:?}: {t:?}");
        assert_eq!(t["v1.2/old"], "old");
        assert_eq!(t["IMG_0412 (2).jpg"], "new");
        assert_eq!(t["IMG_0412.jpg"], "old");
        assert!(!t.keys().any(|k| k.starts_with("v1 (2)")), "{t:?}");
        fs::remove_dir_all(&root).unwrap();
    }
}

fn ino(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).unwrap().ino()
}

/// Run a move-merge of `photos` from `root/src` into `root/dest`.
fn move_photos(
    root: &Path,
    media: bool,
    answer: &mut dyn FnMut(&ConflictPrompt) -> Result<ConflictChoice>,
) -> Ran {
    let mut job = Job::new(
        JobKind::Move,
        &root.join("src"),
        vec!["photos".into()],
        &root.join("dest"),
    );
    // A phone, which can't rename into place, takes the copy path.
    job.src_media = media;
    run_job(&job, root, answer)
}

fn seed_photos(root: &Path) {
    put(
        root,
        &[
            ("src/photos/a", "A"),
            ("src/photos/b", "B"),
            ("src/photos/new/n", "N"),
            ("src/photos/new/deep/m", "M"),
            ("src/photos/sub/x", "new"),
            ("src/photos/sub/y", "Y"),
            ("dest/photos/keep", "K"),
            ("dest/photos/sub/x", "old"),
        ],
    );
}

#[test]
fn a_same_disk_move_merge_renames_what_does_not_clash() {
    let root = scratch("rename-merge");
    seed_photos(&root);
    let (a, new, y) = (
        ino(&root.join("src/photos/a")),
        ino(&root.join("src/photos/new")),
        ino(&root.join("src/photos/sub/y")),
    );
    let r = move_photos(&root, false, &mut merge_then(Conflict::Skip));
    // Only the folder on both sides and the one file that clashes asked.
    let asked: Vec<_> = r.asked.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(asked, ["photos", "sub", "x"]);
    // The same inodes are in the destination: renamed, not copied.
    let dest = root.join("dest/photos");
    assert_eq!(ino(&dest.join("a")), a);
    assert_eq!(ino(&dest.join("new")), new, "a whole folder in one rename");
    assert_eq!(ino(&dest.join("sub/y")), y);
    let t = tree(&root.join("dest"));
    assert_eq!(t["photos/new/deep/m"], "M");
    assert_eq!(t["photos/keep"], "K");
    assert_eq!(t["photos/sub/x"], "old", "skipped: the destination's stays");
    // The skipped one keeps its folders behind, and only it.
    assert_eq!(
        tree(&root.join("src")),
        want(&[
            ("photos/", ""),
            ("photos/sub/", ""),
            ("photos/sub/x", "new")
        ])
    );
    // Done toast: a, b, n, m and y added, the clash skipped.
    assert_eq!(
        r.out.toast(JobKind::Move).text,
        "Merged photos: 5 added, 1 skipped"
    );
    no_partials(&t);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_move_merge_needs_no_free_space_and_says_the_same_as_a_copy_would() {
    use crate::app::renames_in_place;
    let root = scratch("rename-space");
    seed_photos(&root);
    let job = |kind| {
        Job::new(
            kind,
            &root.join("src"),
            vec!["photos".into()],
            &root.join("dest"),
        )
    };
    // Same disk: nothing new is written, so no space and no FAT32 check,
    // even when the drive's path isn't a parent of the source.
    assert!(renames_in_place(
        &job(JobKind::Move),
        Path::new("/mnt/elsewhere")
    ));
    assert!(!renames_in_place(
        &job(JobKind::Copy),
        Path::new("/mnt/elsewhere")
    ));
    let other = Path::new("/dev/shm");
    let across = Job::new(
        JobKind::Move,
        &root.join("src"),
        vec!["photos".into()],
        other,
    );
    assert_eq!(
        renames_in_place(&across, Path::new("/mnt/elsewhere")),
        crate::ops::same_filesystem(&root, other)
    );

    // The toast says what the copy-then-remove path says.
    let by_rename = move_photos(&root, false, &mut merge_then(Conflict::Replace));
    let again = scratch("rename-space-copy");
    seed_photos(&again);
    let by_copy = move_photos(&again, true, &mut merge_then(Conflict::Replace));
    assert_eq!(
        by_rename.out.toast(JobKind::Move),
        by_copy.out.toast(JobKind::Move)
    );
    assert_eq!(by_rename.out.report.moved, by_copy.out.report.moved);
    assert_eq!(by_rename.out.report.merged, by_copy.out.report.merged);
    assert_eq!(tree(&root), tree(&again));
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&again).unwrap();
}

#[test]
fn a_clash_during_a_move_merge_goes_through_the_dialog() {
    for (choice, label) in [
        (Conflict::Replace, "replace"),
        (Conflict::Rename, "keep both"),
        (Conflict::Skip, "skip"),
    ] {
        let root = scratch("rename-clash");
        seed_photos(&root);
        let x = ino(&root.join("src/photos/sub/x"));
        let r = move_photos(&root, false, &mut merge_then(choice));
        let p = r.asked.iter().find(|p| p.name == "x").expect("asked");
        assert_eq!(p.rel.as_deref(), Some("photos/sub/x"));
        let t = tree(&root.join("dest"));
        let sub = root.join("dest/photos/sub");
        match choice {
            Conflict::Replace => {
                assert_eq!(ino(&sub.join("x")), x, "{label}: the moved file is there");
                assert!(!root.join("src/photos").exists());
                assert_eq!(
                    r.out.toast(JobKind::Move).text,
                    "Merged photos: 5 added, 1 replaced"
                );
            }
            Conflict::Rename => {
                assert_eq!(ino(&sub.join("x (2)")), x);
                assert_eq!(t["photos/sub/x"], "old");
                assert!(!root.join("src/photos").exists());
            }
            _ => {
                assert_eq!(t["photos/sub/x"], "old");
                assert_eq!(
                    fs::read_to_string(root.join("src/photos/sub/x")).unwrap(),
                    "new"
                );
            }
        }
        no_partials(&t);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn a_name_taken_just_before_its_rename_goes_to_the_conflict_flow() {
    let root = scratch("rename-race");
    put(
        &root,
        &[("src/photos/early", "1"), ("src/photos/late", "mine")],
    );
    put(&root, &[("dest/photos/keep", "K")]);
    let raced = root.join("dest/photos/late");
    let fired = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = fired.clone();
    fsops::BEFORE_RENAME.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_, name| {
            if name == "late" {
                count.set(count.get() + 1);
                // Another program creates it in the window.
                fs::write(&raced, "theirs").unwrap();
            }
        }));
    });
    let r = move_photos(&root, false, &mut merge_then(Conflict::Rename));
    fsops::BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
    assert_eq!(fired.get(), 1);
    // Nothing was overwritten: it was asked about, and both are kept.
    let late: Vec<_> = r.asked.iter().filter(|p| p.name == "late").collect();
    assert_eq!(late.len(), 1);
    assert_eq!(late[0].kind, ConflictKind::FileFile);
    let t = tree(&root.join("dest"));
    assert_eq!(t["photos/late"], "theirs");
    assert_eq!(t["photos/late (2)"], "mine");
    assert_eq!(t["photos/early"], "1");
    assert!(!root.join("src/photos").exists());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_move_merge_across_filesystems_still_copies_then_removes() {
    // A phone's copy path, forced.
    let root = scratch("exdev-forced");
    seed_photos(&root);
    let a = ino(&root.join("src/photos/a"));
    let r = move_photos(&root, true, &mut merge_then(Conflict::Skip));
    assert_ne!(ino(&root.join("dest/photos/a")), a, "a copy, not a rename");
    assert!(!root.join("src/photos/a").exists(), "then removed");
    assert_eq!(
        r.out.toast(JobKind::Move).text,
        "Merged photos: 5 added, 1 skipped"
    );
    fs::remove_dir_all(&root).unwrap();

    // And a real second filesystem, where there is one.
    let other = Path::new("/dev/shm");
    let here = scratch("exdev-real");
    if !other.is_dir() || crate::ops::same_filesystem(&here, other) {
        eprintln!("skipped: no second filesystem at /dev/shm");
        fs::remove_dir_all(&here).unwrap();
        return;
    }
    let far = other.join(format!("robin-exdev-{}", std::process::id()));
    let _ = fs::remove_dir_all(&far);
    put(&here, &[("src/photos/a", "A"), ("src/photos/sub/x", "new")]);
    put(&far, &[("photos/sub/x", "old"), ("photos/keep", "K")]);
    let job = Job::new(
        JobKind::Move,
        &here.join("src"),
        vec!["photos".into()],
        &far,
    );
    let r = run_job(&job, &here, &mut merge_then(Conflict::Replace));
    assert!(r.out.failed.is_empty(), "{:?}", r.out);
    let t = tree(&far);
    assert_eq!(t["photos/a"], "A");
    assert_eq!(t["photos/sub/x"], "new");
    assert_eq!(t["photos/keep"], "K");
    assert!(!here.join("src/photos").exists());
    fs::remove_dir_all(&far).unwrap();
    fs::remove_dir_all(&here).unwrap();
}

#[test]
fn cancelling_mid_move_merge_leaves_every_item_whole_on_one_side() {
    let root = scratch("rename-cancel");
    put(
        &root,
        &[
            ("src/photos/a", "A"),
            ("src/photos/b", "B"),
            ("src/photos/c/deep/m", "M"),
            ("src/photos/d", "D"),
            ("src/photos/e", "E"),
            ("dest/photos/keep", "K"),
        ],
    );
    let all: Vec<String> = ["a", "b", "c/deep/m", "d", "e"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let cancel = std::rc::Rc::new(Cancel::new());
    let seen = std::rc::Rc::new(std::cell::Cell::new(0));
    let (n, stop) = (seen.clone(), cancel.clone());
    fsops::BEFORE_RENAME.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_, name| {
            if name == "c" {
                n.set(n.get() + 1);
            }
            // Cancel while the third item's rename is under way: it still
            // lands whole, and the walk stops before the next one.
            if name == "c" {
                stop.cancel();
            }
        }));
    });
    let src = crate::safety::DirFd::open(&root.join("src")).unwrap();
    let dest = crate::safety::DirFd::open(&root.join("dest")).unwrap();
    let mut policy = fsops::ConflictPolicy::new();
    let mut ask = |p: &ConflictPrompt| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => pick(Conflict::Skip, false),
    };
    let mut opts = fsops::MoveOpts {
        force_copy: false,
        fail_before_unlink: false,
        copy: fsops::CopyOpts {
            cancel: &cancel,
            policy: &mut policy,
            ask: &mut ask,
            plain: false,
        },
        report: fsops::TransferReport::default(),
        check_removable: true,
        keep_source: false,
    };
    let photos = std::ffi::OsStr::new("photos");
    let out = fsops::move_child(&src, photos, &dest, photos, &mut opts);
    fsops::BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
    assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
    assert_eq!(seen.get(), 1);
    let (src, dest) = (tree(&root.join("src")), tree(&root.join("dest")));
    for f in &all {
        let (s, d) = (
            src.contains_key(&format!("photos/{f}")),
            dest.contains_key(&format!("photos/{f}")),
        );
        assert!(s != d, "{f} is on exactly one side (src {s}, dest {d})");
    }
    // a, b and c came before the stop, d and e are untouched.
    assert!(dest.contains_key("photos/c/deep/m") && dest.contains_key("photos/b"));
    assert!(src.contains_key("photos/d") && src.contains_key("photos/e"));
    assert_eq!(dest["photos/keep"], "K");
    no_partials(&dest);
    fs::remove_dir_all(&root).unwrap();
}

/// A tree where a move of `photos` renames `a` and `b`, replaces the file
/// `c`, renames `new`, then asks about the clash on `sub/x`, and the
/// answer is Cancel.
fn cancelled_after_four(label: &str, kind: JobKind, forced_copy: bool) -> (PathBuf, Ran) {
    let root = scratch(label);
    put(
        &root.join("src"),
        &[
            ("photos/a", "A"),
            ("photos/b", "B"),
            ("photos/c", "new c"),
            ("photos/z", "Z"),
            ("photos/new/n", "N"),
            ("photos/sub/x", "new"),
        ],
    );
    put(
        &root.join("dest"),
        &[
            ("photos/sub/x", "old"),
            ("photos/c", "old c"),
            ("photos/keep", "K"),
        ],
    );
    let mut job = Job::new(
        kind,
        &root.join("src"),
        vec!["photos".into()],
        &root.join("dest"),
    );
    job.src_media = forced_copy;
    let ran = run_job(&job, &root, &mut |p| match (p.kind, p.name.as_str()) {
        (ConflictKind::FolderFolder, _) | (_, "c") => pick(Conflict::Replace, false),
        _ => Err(Error::Cancelled),
    });
    assert!(ran.out.cancelled);
    (root, ran)
}

#[test]
fn cancelling_a_same_disk_move_merge_says_what_it_merged_so_far() {
    let (root, r) = cancelled_after_four("cancel-toast", JobKind::Move, false);
    let t = r.out.toast(JobKind::Move);
    // The done toast's own words, with the counts recorded on Cancel.
    assert_eq!(t.text, "Merged photos: 3 added, 1 replaced, then cancelled");
    assert_eq!(t.tone, "info", "info, not a warning: nothing went wrong");
    assert_eq!(
        crate::app::toast_glyph(t.tone),
        "󰋽",
        "not the success check"
    );
    assert_ne!(crate::app::toast_glyph(t.tone), crate::app::toast_glyph(""));
    assert!(!t.pinned);
    // What moved is listed first, then what did not.
    assert!(t.details[0].ends_with("— moved"), "{:?}", t.details);
    assert_eq!(
        t.details.iter().filter(|d| d.ends_with("— moved")).count(),
        4
    );
    for moved in ["photos/a", "photos/b", "photos/c", "photos/new"] {
        assert!(
            t.details.contains(&format!("{moved} — moved")),
            "{moved} is listed as moved: {:?}",
            t.details
        );
    }
    for left in ["photos/sub", "photos/z"] {
        assert!(
            t.details.contains(&format!("{left} — not moved")),
            "{left} is listed as not moved: {:?}",
            t.details
        );
    }
    assert!(
        !t.details.iter().any(|d| d.contains("photos/keep")),
        "what was already there is not listed"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_cancelled_move_merge_that_moved_nothing_says_so() {
    let root = scratch("cancel-toast-none");
    put(&root.join("src"), &[("photos/sub/x", "new")]);
    put(&root.join("dest"), &[("photos/sub/x", "old")]);
    let r = run(JobKind::Move, &root, &["photos"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => Err(Error::Cancelled),
    });
    assert!(r.out.cancelled && r.out.report.cancelled_merges.is_empty());
    let t = r.out.toast(JobKind::Move);
    assert_eq!(t.text, "Cancelled merging photos");
    assert_eq!(t.tone, "info");
    assert_eq!(crate::app::toast_glyph(t.tone), "󰋽");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn copy_and_cross_device_move_cancels_keep_their_toast() {
    // Both take everything back, so there is nothing to say about what moved.
    for (label, kind, forced, text) in [
        (
            "cancel-toast-copy",
            JobKind::Copy,
            false,
            "Copied 0 items, then cancelled",
        ),
        (
            "cancel-toast-xdev",
            JobKind::Move,
            true,
            "Moved 0 items, then cancelled",
        ),
    ] {
        let (root, r) = cancelled_after_four(label, kind, forced);
        assert!(
            r.out.report.cancelled_merges.is_empty() && r.out.report.cancelled_merge.is_none(),
            "{label}"
        );
        let t = r.out.toast(kind);
        assert_eq!(t.text, text, "{label}");
        assert_eq!(t.tone, "warning", "{label}");
        assert!(
            !t.details.iter().any(|d| d.ends_with("— moved")),
            "{label}: {:?}",
            t.details
        );
        fs::remove_dir_all(&root).unwrap();
    }
}

/// Move `names` from `root/src` into `root/dest`, merging folders and
/// cancelling at the file clash on `stop`.
fn move_and_cancel_at(
    label: &str,
    src: &[(&str, &str)],
    dest: &[(&str, &str)],
    names: &[&str],
    stop: &str,
) -> (PathBuf, Ran) {
    let root = scratch(label);
    put(&root.join("src"), src);
    put(&root.join("dest"), dest);
    let r = run(JobKind::Move, &root, names, |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ if p.name == stop => Err(Error::Cancelled),
        _ => pick(Conflict::Replace, false),
    });
    assert!(r.out.cancelled, "{label}");
    (root, r)
}

#[test]
fn cancelling_in_a_later_folder_counts_the_merges_that_finished_before_it() {
    let (root, r) = move_and_cancel_at(
        "multi-cancel-two",
        &[
            ("alpha/a1", "1"),
            ("alpha/a2", "2"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
            ("beta/b3", "3"),
        ],
        &[("alpha/old", "o"), ("beta/b2", "old")],
        &["alpha", "beta"],
        "b2",
    );
    let t = r.out.toast(JobKind::Move);
    // Both folders, not just the one the cancel stopped in.
    assert_eq!(t.text, "Merged 2 folders: 3 added, then cancelled");
    assert_eq!(t.tone, "info");
    assert!(!t.pinned);
    // What moved, earlier folder first, then what did not.
    assert_eq!(
        t.details,
        [
            "alpha/a1 — moved",
            "alpha/a2 — moved",
            "beta/b1 — moved",
            "beta/b2 — not moved",
            "beta/b3 — not moved",
        ]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn cancelling_in_a_third_folder_counts_all_three() {
    let (root, r) = move_and_cancel_at(
        "multi-cancel-three",
        &[
            ("alpha/a1", "1"),
            ("beta/b1", "1"),
            ("gamma/g1", "1"),
            ("gamma/g2", "new"),
        ],
        &[("alpha/o", "o"), ("beta/o", "o"), ("gamma/g2", "old")],
        &["alpha", "beta", "gamma"],
        "g2",
    );
    let t = r.out.toast(JobKind::Move);
    assert_eq!(t.text, "Merged 3 folders: 3 added, then cancelled");
    assert_eq!(
        t.details,
        [
            "alpha/a1 — moved",
            "beta/b1 — moved",
            "gamma/g1 — moved",
            "gamma/g2 — not moved",
        ]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_later_folder_cancelled_before_anything_moved_still_counts_the_earlier_merge() {
    let (root, r) = move_and_cancel_at(
        "multi-cancel-nothing-yet",
        &[("alpha/a1", "1"), ("alpha/a2", "2"), ("beta/b0", "new")],
        &[("alpha/old", "o"), ("beta/b0", "old")],
        &["alpha", "beta"],
        "b0",
    );
    let t = r.out.toast(JobKind::Move);
    // alpha's items did move, so this is not "Cancelled merging …".
    assert_eq!(t.text, "Merged 2 folders: 2 added, then cancelled");
    assert_eq!(t.tone, "info");
    assert_eq!(t.details, ["alpha/a1 — moved", "alpha/a2 — moved"]);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn several_folders_cancelled_with_nothing_moved_say_so() {
    let root = scratch("multi-cancel-none");
    put(
        &root.join("src"),
        &[("alpha/a0", "new"), ("beta/b0", "new")],
    );
    put(
        &root.join("dest"),
        &[("alpha/a0", "old"), ("beta/b0", "old")],
    );
    let r = run(JobKind::Move, &root, &["alpha", "beta"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ if p.name == "a0" => pick(Conflict::Skip, false),
        _ => Err(Error::Cancelled),
    });
    assert!(r.out.cancelled);
    let t = r.out.toast(JobKind::Move);
    assert_eq!(t.text, "Cancelled merging 2 folders");
    assert_eq!(t.tone, "info");
    assert_eq!(t.details, ["alpha/a0 — skipped, kept the existing one"]);
    assert_eq!(tree(&root.join("dest"))["alpha/a0"], "old");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn skips_in_an_earlier_merge_are_counted_and_listed_when_a_later_one_is_cancelled() {
    let root = scratch("multi-cancel-skip");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("alpha/a2", "new"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    put(
        &root.join("dest"),
        &[("alpha/a2", "old"), ("beta/b2", "old")],
    );
    let r = run(JobKind::Move, &root, &["alpha", "beta"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ if p.name == "a2" => pick(Conflict::Skip, false),
        _ if p.name == "b2" => Err(Error::Cancelled),
        _ => pick(Conflict::Replace, false),
    });
    let t = r.out.toast(JobKind::Move);
    assert_eq!(
        t.text,
        "Merged 2 folders: 2 added, 1 skipped, then cancelled"
    );
    assert_eq!(
        t.details,
        [
            "alpha/a1 — moved",
            "beta/b1 — moved",
            "beta/b2 — not moved",
            "alpha/a2 — skipped, kept the existing one",
        ]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_single_cancelled_move_merge_keeps_its_wording() {
    let (root, r) = cancelled_after_four("multi-cancel-single", JobKind::Move, false);
    let t = r.out.toast(JobKind::Move);
    assert_eq!(t.text, "Merged photos: 3 added, 1 replaced, then cancelled");
    assert!(r.out.report.finished_merges.is_empty());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_copy_cancelled_in_a_later_folder_takes_back_the_earlier_folders_too() {
    let root = scratch("copy-cancel-multi");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("alpha/sub/a2", "2"),
            ("alpha/empty/", ""),
            ("notes.txt", "n"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(&root.join("dest"), &[("beta/b2", "old"), ("keep.txt", "k")]);
    let before = tree(&root.join("dest"));
    let r = run(
        JobKind::Copy,
        &root,
        &["alpha", "notes.txt", "beta"],
        |p| match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ => Err(Error::Cancelled),
        },
    );
    assert!(r.out.cancelled);
    // The new folder alpha, its subfolders and notes.txt are gone again;
    // beta keeps only what was there before.
    assert_eq!(tree(&root.join("dest")), before);
    assert!(root.join("src/alpha/sub/a2").exists() && root.join("src/notes.txt").exists());
    let t = r.out.toast(JobKind::Copy);
    assert_eq!(t.text, "Copied 0 items, then cancelled");
    assert_eq!(t.tone, "warning");
    assert!(t.details.is_empty(), "{:?}", t.details);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_cancelled_multi_folder_copy_keeps_replaced_files_and_rolls_back_added_ones() {
    let root = scratch("copy-cancel-replace");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("alpha/a2", "new"),
            ("gamma/g1", "g"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(
        &root.join("dest"),
        &[("alpha/a2", "old"), ("beta/b2", "old")],
    );
    let r = run(
        JobKind::Copy,
        &root,
        &["alpha", "gamma", "beta"],
        |p| match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ if p.name == "a2" => pick(Conflict::Replace, false),
            _ => Err(Error::Cancelled),
        },
    );
    assert!(r.out.cancelled);
    // a1 was added by the earlier merge and goes; a2 was replaced, so it
    // keeps the new contents; the new folder gamma goes.
    assert_eq!(
        tree(&root.join("dest")),
        want(&[
            ("alpha/", ""),
            ("alpha/a2", "new"),
            ("beta/", ""),
            ("beta/b2", "old"),
        ])
    );
    let t = r.out.toast(JobKind::Copy);
    assert_eq!(t.text, "Copied 0 items, then cancelled");
    assert!(!t.text.starts_with("Merged"), "{}", t.text);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_copy_cancelled_between_items_keeps_what_finished() {
    let root = scratch("copy-cancel-between");
    put(
        &root.join("src"),
        &[("alpha/a1", "1"), ("notes.txt", "n"), ("beta/b1", "1")],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    let job = Job::new(
        JobKind::Copy,
        &root.join("src"),
        vec!["alpha".into(), "notes.txt".into(), "beta".into()],
        &root.join("dest"),
    );
    let cancel = Cancel::new();
    let out = ops::run_asking(
        &job,
        &Env::for_home(&root),
        &cancel,
        &mut |p| {
            if p.done == 1 {
                cancel.cancel();
            }
        },
        &mut |_| pick(Conflict::Replace, false),
    );
    assert!(out.cancelled);
    assert_eq!(
        tree(&root.join("dest")),
        want(&[("alpha/", ""), ("alpha/a1", "1"), ("notes.txt", "n")])
    );
    assert_eq!(
        out.toast(JobKind::Copy).text,
        "Copied 2 items, then cancelled"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_single_folder_copy_cancel_still_takes_back_what_it_added() {
    let (root, r) = cancelled_after_four("copy-cancel-single", JobKind::Copy, false);
    assert_eq!(
        tree(&root.join("dest")),
        want(&[
            ("photos/", ""),
            ("photos/c", "new c"),
            ("photos/keep", "K"),
            ("photos/sub/", ""),
            ("photos/sub/x", "old"),
        ])
    );
    assert_eq!(
        r.out.toast(JobKind::Copy).text,
        "Copied 0 items, then cancelled"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_cancelled_move_counts_plain_items_moved_before_the_merge() {
    let (root, r) = move_and_cancel_at(
        "multi-cancel-plain",
        &[
            ("notes.txt", "n"),
            ("fresh/f1", "f"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
            ("beta/b3", "3"),
        ],
        &[("beta/b2", "old")],
        &["notes.txt", "fresh", "beta"],
        "b2",
    );
    let t = r.out.toast(JobKind::Move);
    assert_eq!(
        t.text,
        "Moved 2 items, merged beta: 1 added, then cancelled"
    );
    assert_eq!(t.tone, "info");
    assert_eq!(
        t.details,
        [
            "notes.txt — moved",
            "fresh — moved",
            "beta/b1 — moved",
            "beta/b2 — not moved",
            "beta/b3 — not moved",
        ]
    );
    let dest = tree(&root.join("dest"));
    assert_eq!(dest["notes.txt"], "n");
    assert_eq!(dest["fresh/f1"], "f");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn plain_items_moved_between_merges_are_listed_in_job_order() {
    let root = scratch("multi-cancel-plain-order");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("dup.txt", "d"),
            ("skipme.txt", "s"),
            ("fresh/f1", "f"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(
        &root.join("dest"),
        &[
            ("alpha/o", "o"),
            ("dup.txt", "old"),
            ("skipme.txt", "old"),
            ("beta/b2", "old"),
        ],
    );
    let r = run(
        JobKind::Move,
        &root,
        &["alpha", "dup.txt", "skipme.txt", "fresh", "beta"],
        |p| match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ if p.name == "dup.txt" => pick(Conflict::Rename, false),
            _ if p.name == "skipme.txt" => pick(Conflict::Skip, false),
            _ if p.name == "b2" => Err(Error::Cancelled),
            _ => pick(Conflict::Replace, false),
        },
    );
    assert!(r.out.cancelled);
    let t = r.out.toast(JobKind::Move);
    // dup.txt and fresh moved; the skipped file did not.
    assert_eq!(
        t.text,
        "Moved 2 items, merged 2 folders: 2 added, then cancelled"
    );
    assert_eq!(
        t.details,
        [
            "alpha/a1 — moved",
            "dup (2).txt — moved",
            "fresh — moved",
            "beta/b1 — moved",
            "beta/b2 — not moved",
        ]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_plain_item_moved_before_a_merge_cancelled_with_nothing_moved_counts() {
    let root = scratch("multi-cancel-plain-none");
    put(&root.join("src"), &[("notes.txt", "n"), ("beta/b0", "new")]);
    fs::create_dir_all(root.join("dest")).unwrap();
    put(&root.join("dest"), &[("beta/b0", "old")]);
    let r = run(JobKind::Move, &root, &["notes.txt", "beta"], |p| {
        match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ => Err(Error::Cancelled),
        }
    });
    let t = r.out.toast(JobKind::Move);
    assert_eq!(t.text, "Moved 1 item, cancelled merging beta");
    assert_eq!(t.details, ["notes.txt — moved"]);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn cross_device_and_phone_move_cancels_keep_earlier_items_moved() {
    for (label, dest_media) in [("xdev-multi", false), ("phone-multi", true)] {
        let root = scratch(label);
        put(
            &root.join("src"),
            &[
                ("alpha/a1", "1"),
                ("notes.txt", "n"),
                ("beta/b1", "1"),
                ("beta/b2", "new"),
            ],
        );
        fs::create_dir_all(root.join("dest")).unwrap();
        put(&root.join("dest"), &[("beta/b2", "old")]);
        let mut job = Job::new(
            JobKind::Move,
            &root.join("src"),
            vec!["alpha".into(), "notes.txt".into(), "beta".into()],
            &root.join("dest"),
        );
        job.src_media = !dest_media;
        job.dest_media = dest_media;
        let r = run_job(&job, &root, &mut |p| match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ => Err(Error::Cancelled),
        });
        assert!(r.out.cancelled, "{label}");
        // Earlier items were moved, and their sources are gone: they stay.
        let dest = tree(&root.join("dest"));
        assert_eq!(dest["alpha/a1"], "1", "{label}");
        assert_eq!(dest["notes.txt"], "n", "{label}");
        assert!(!root.join("src/alpha").exists() && !root.join("src/notes.txt").exists());
        let t = r.out.toast(JobKind::Move);
        assert_eq!(t.text, "Moved 2 items, then cancelled", "{label}");
        assert!(r.out.report.cancelled_merge.is_none(), "{label}");
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn copy_rollback_leaves_a_landed_file_whose_inode_was_swapped() {
    let root = scratch("copy-rollback-swap-file");
    put(
        &root.join("src"),
        &[("alpha/a1", "1"), ("beta/b1", "1"), ("beta/b2", "new")],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(&root.join("dest"), &[("beta/b2", "old")]);
    let dest = root.join("dest");
    let r = run(JobKind::Copy, &root, &["alpha", "beta"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => {
            // Another program puts its own file under the landed name.
            // Written aside and renamed over, so the new file cannot
            // reuse the landed file's freed inode.
            fs::write(dest.join("alpha/other"), "someone else").unwrap();
            fs::rename(dest.join("alpha/other"), dest.join("alpha/a1")).unwrap();
            Err(Error::Cancelled)
        }
    });
    assert!(r.out.cancelled);
    let after = tree(&dest);
    assert_eq!(after["alpha/a1"], "someone else");
    assert!(!after.contains_key("beta/b1"), "{after:?}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn copy_rollback_leaves_a_parent_folder_whose_inode_was_swapped() {
    let root = scratch("copy-rollback-swap-parent");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("notes.txt", "n"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(&root.join("dest"), &[("beta/b2", "old")]);
    let dest = root.join("dest");
    let r = run(JobKind::Copy, &root, &["alpha", "notes.txt", "beta"], |p| {
        match p.kind {
            ConflictKind::FolderFolder => pick(Conflict::Replace, false),
            _ => {
                // Another program moves the copied folder away and puts
                // its own folder of the same name, with the same file
                // name inside, in its place.
                fs::rename(dest.join("alpha"), dest.join("moved-away")).unwrap();
                fs::create_dir(dest.join("alpha")).unwrap();
                fs::write(dest.join("alpha/a1"), "someone else").unwrap();
                Err(Error::Cancelled)
            }
        }
    });
    assert!(r.out.cancelled);
    let after = tree(&dest);
    assert_eq!(after["alpha/a1"], "someone else", "{after:?}");
    assert_eq!(after["moved-away/a1"], "1", "{after:?}");
    assert!(!after.contains_key("notes.txt"), "{after:?}");
    assert!(!after.contains_key("beta/b1"), "{after:?}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn copy_rollback_removes_a_keep_both_file_from_an_earlier_folder() {
    let root = scratch("copy-rollback-keep-both");
    put(
        &root.join("src"),
        &[
            ("alpha/a1", "1"),
            ("alpha/dup.txt", "new"),
            ("beta/b1", "1"),
            ("beta/b2", "new"),
        ],
    );
    fs::create_dir_all(root.join("dest")).unwrap();
    put(
        &root.join("dest"),
        &[("alpha/dup.txt", "old"), ("beta/b2", "old")],
    );
    let r = run(JobKind::Copy, &root, &["alpha", "beta"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ if p.name == "dup.txt" => pick(Conflict::Rename, false),
        _ => Err(Error::Cancelled),
    });
    assert!(r.out.cancelled);
    assert_eq!(
        tree(&root.join("dest")),
        want(&[
            ("alpha/", ""),
            ("alpha/dup.txt", "old"),
            ("beta/", ""),
            ("beta/b2", "old"),
        ])
    );
    assert_eq!(
        r.out.toast(JobKind::Copy).text,
        "Copied 0 items, then cancelled"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn copy_rollback_does_not_report_special_files_skipped_in_rolled_back_folders() {
    let root = scratch("copy-rollback-skipped-pipe");
    put(
        &root.join("src"),
        &[("alpha/a1", "1"), ("beta/b1", "1"), ("beta/b2", "new")],
    );
    let fifo = root.join("src/alpha/pipe");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    fs::create_dir_all(root.join("dest")).unwrap();
    put(&root.join("dest"), &[("beta/b2", "old")]);
    let r = run(JobKind::Copy, &root, &["alpha", "beta"], |p| match p.kind {
        ConflictKind::FolderFolder => pick(Conflict::Replace, false),
        _ => Err(Error::Cancelled),
    });
    assert!(r.out.cancelled);
    assert!(
        r.out.report.skipped.is_empty(),
        "{:?}",
        r.out.report.skipped
    );
    let t = r.out.toast(JobKind::Copy);
    assert_eq!(t.text, "Copied 0 items, then cancelled");
    assert!(t.details.is_empty(), "{:?}", t.details);
    fs::remove_dir_all(&root).unwrap();
}
