//! The palette's Files source: one file index per context root, walked with
//! `ignore` on a background thread and kept for the next open, so
//! cached rows answer at once while a fresh walk runs
//! (`docs/palette-picker.md`, Files). Queries are scored on the worker too;
//! the UI thread only installs answers, in `App::logic`.

use super::preview::classify;
use super::usage::UsageBook;
use plexi_host_model::picker::{
    usage_rank_key, Coverage, FileMatchRank, PreviewRef, RowKey, UsageEntry, FILES_SOURCE,
    MAX_SOURCE_ROWS,
};
use crate::search::{normalize_rel_path, score_candidate, CandidateInput, MatchScore, WalkConfig};
use std::collections::{BinaryHeap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

/// One indexed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    /// Canonical absolute path: the row's stable id.
    pub path: PathBuf,
    /// Path relative to the walked root, `/`-separated.
    pub rel_path: String,
    pub file_name: String,
    pub depth: usize,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
}

/// What a walk of one context root found.
#[derive(Debug, Default)]
pub(crate) struct FileWalk {
    pub entries: Vec<IndexEntry>,
    /// The walk left something out at its depth, directory or file budget.
    pub capped: bool,
}

/// Walks one context root. Production uses [`walk_root`]; tests substitute
/// a walk they can hold open.
pub(crate) type WalkFn = Arc<dyn Fn(&Path) -> Result<FileWalk, String> + Send + Sync>;

/// The most context roots whose index is kept. The least recently used one
/// is dropped first; its next query walks it again.
const MAX_CACHED_ROOTS: usize = 8;

/// Index regular files under the canonical root, applying Git's ignore rules
/// and the shared search prune list and budgets.
pub(crate) fn walk_root(root: &Path) -> Result<FileWalk, String> {
    let root = root
        .canonicalize()
        .map_err(|err| format!("{err}: resolve context root {}", root.display()))?;
    walk_files(&WalkConfig::new(&root))
}

/// The first `bound` names in order of all the names offered to it.
struct FirstNames {
    bound: usize,
    names: BinaryHeap<String>,
    dropped: bool,
}

impl FirstNames {
    fn new(bound: usize) -> Self {
        Self {
            bound,
            names: BinaryHeap::new(),
            dropped: false,
        }
    }

    fn offer(&mut self, name: String) {
        if self.names.len() < self.bound {
            self.names.push(name);
            return;
        }
        self.dropped = true;
        if let Some(mut last) = self.names.peek_mut() {
            if name < *last {
                *last = name;
            }
        }
    }
}

fn walk_files(config: &WalkConfig<'_>) -> Result<FileWalk, String> {
    let root = config.root;
    let mut matcher = ignore::WalkBuilder::new(root)
        .build_matchers()
        .pop()
        .expect("one ignore matcher for the context root");
    let mut queue = VecDeque::from([(PathBuf::new(), 0)]);
    let mut walk = FileWalk::default();
    let mut dirs_visited = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        if depth >= config.max_depth || dirs_visited >= config.max_dirs {
            walk.capped = true;
            break;
        }
        dirs_visited += 1;

        let path = root.join(&dir);
        let children = match fs::read_dir(&path) {
            Ok(children) => children,
            Err(err) if depth == 0 => {
                return Err(format!("{err}: read directory {}", root.display()));
            }
            Err(err) => {
                log::warn!("palette files: read directory {}: {err}", path.display());
                continue;
            }
        };
        // Only what the remaining budgets can still index is held, however
        // many entries the directory has.
        let mut files = FirstNames::new(config.max_files - walk.entries.len());
        let mut dirs = FirstNames::new(config.max_dirs - dirs_visited - queue.len());
        for child in children {
            let child = match child {
                Ok(child) => child,
                Err(err) if depth == 0 => {
                    return Err(format!("{err}: read entry in {}", root.display()));
                }
                Err(err) => {
                    log::warn!("palette files: read entry in {}: {err}", path.display());
                    continue;
                }
            };
            let Ok(name) = child.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = child.file_type().inspect_err(|err| {
                log::warn!(
                    "palette files: file type for {}: {err}",
                    child.path().display()
                );
            }) else {
                continue;
            };
            let is_dir = kind.is_dir();
            if is_dir {
                if config.is_pruned_dir(&name) {
                    continue;
                }
            } else if !kind.is_file() {
                continue;
            }

            let (matched, err) = matcher.matched_with_errors(dir.join(&name), is_dir);
            if let Some(err) = err {
                log::warn!(
                    "palette files: ignore rules for {}: {err}",
                    child.path().display()
                );
            }
            if matched.is_ignore() {
                continue;
            }
            if !is_dir {
                files.offer(name);
            } else if depth + 1 >= config.max_depth {
                walk.capped = true;
            } else {
                dirs.offer(name);
            }
        }

        for name in files.names.into_sorted_vec() {
            let relative_path = dir.join(&name);
            let path = root.join(&relative_path);
            let metadata = fs::symlink_metadata(&path)
                .inspect_err(|err| {
                    log::warn!("palette files: metadata for {}: {err}", path.display());
                })
                .ok();
            walk.entries.push(IndexEntry {
                rel_path: normalize_rel_path(&relative_path),
                file_name: name,
                depth: depth + 1,
                path,
                size: metadata.as_ref().map(fs::Metadata::len),
                modified: metadata.and_then(|meta| meta.modified().ok()),
            });
        }
        // Queue only directories that passed ignore checks. Their contents
        // are opened once, when they reach the queue front.
        queue.extend(
            dirs.names
                .into_sorted_vec()
                .into_iter()
                .map(|name| (dir.join(name), depth + 1)),
        );
        walk.capped |= dirs.dropped;
        if files.dropped {
            walk.capped = true;
            break;
        }
    }
    if walk.capped {
        log::info!(
            "palette files: walk of {} stopped at its budget ({} files, {dirs_visited} directories)",
            root.display(),
            walk.entries.len()
        );
    }
    Ok(walk)
}

/// How `score` ranks `entry`'s filename, or `None` when the name did not match.
fn file_match_rank(entry: &IndexEntry, score: &MatchScore) -> Option<FileMatchRank> {
    if score.basename_tier == 0 {
        return None;
    }
    let name_len = entry.file_name.len();
    let stem_len = Path::new(&entry.file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map_or(name_len, str::len);
    let prefix_end = match score.primary_ranges.as_slice() {
        [range] if range.start == 0 => Some(range.end),
        _ => None,
    };
    let unmatched_prefix_tail = prefix_end.map_or(0, |end| {
        if end <= stem_len {
            stem_len - end
        } else {
            name_len - end
        }
    });
    Some(FileMatchRank::new(
        prefix_end == Some(stem_len) || prefix_end == Some(name_len),
        score.basename_tier,
        entry.depth,
        unmatched_prefix_tail,
    ))
}

/// A file row of an answer, ranked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FileHit {
    pub key: RowKey,
    pub path: PathBuf,
    pub rel_path: String,
    pub file_name: String,
    pub score: Option<i64>,
    pub file_match: Option<FileMatchRank>,
    pub usage: Option<UsageEntry>,
    pub modified: Option<u64>,
    pub preview: PreviewRef,
}

/// One answer to a query. Coverage is `Partial` while a walk of its root
/// runs: the hits came from the cache (or there is no cache yet).
#[derive(Debug)]
pub(crate) struct FilesAnswer {
    pub generation: u64,
    pub hits: Vec<FileHit>,
    pub coverage: Coverage,
    /// The thread that walked the index these hits came from.
    #[cfg(test)]
    pub walked_on: Option<thread::ThreadId>,
}

/// A file row's key: the source id and the canonical path.
pub(crate) fn file_key(path: &Path) -> Option<RowKey> {
    path.to_str().map(|id| RowKey::new(FILES_SOURCE, id))
}

struct Query {
    root: PathBuf,
    text: String,
    generation: u64,
    usage: UsageBook,
}

enum Message {
    /// The owner dropped the index. The worker holds a sender of its own
    /// (for walk results), so a closed channel alone never stops it.
    Stop,
    Refresh(PathBuf),
    Query(Query),
    Walked {
        root: PathBuf,
        result: Result<FileWalk, String>,
        #[cfg(test)]
        thread: thread::ThreadId,
    },
}

struct Index {
    walk: FileWalk,
    stale: bool,
    #[cfg(test)]
    walked_on: thread::ThreadId,
}

/// The indexes of the [`MAX_CACHED_ROOTS`] most recently used roots, oldest
/// use first.
#[derive(Default)]
struct RootCache(VecDeque<(PathBuf, Index)>);

impl RootCache {
    fn get(&self, root: &Path) -> Option<&Index> {
        self.0
            .iter()
            .find(|(cached, _)| cached == root)
            .map(|(_, index)| index)
    }

    fn invalidate(&mut self, root: &Path) {
        if let Some((_, index)) = self.0.iter_mut().find(|(key, _)| key == root) {
            index.stale = true;
        }
    }

    /// Mark `root` as just used and report whether its index is fresh.
    fn touch(&mut self, root: &Path) -> bool {
        let Some(at) = self.0.iter().position(|(cached, _)| cached == root) else {
            return false;
        };
        let Some(used) = self.0.remove(at) else {
            return false;
        };
        let fresh = !used.1.stale;
        self.0.push_back(used);
        fresh
    }

    fn insert(&mut self, root: PathBuf, index: Index) {
        self.0.retain(|(cached, _)| *cached != root);
        self.0.push_back((root, index));
        if self.0.len() > MAX_CACHED_ROOTS {
            self.0.pop_front();
            log::info!(
                "palette files: dropped the least recently used root index (keeps {MAX_CACHED_ROOTS})"
            );
        }
    }
}

/// The index worker. Owned by the host; dropping it stops the worker. A
/// walk still running finishes on its own thread and is discarded.
pub(crate) struct FileIndex {
    messages: Sender<Message>,
    answers: Receiver<FilesAnswer>,
}

impl FileIndex {
    pub(crate) fn spawn(
        walk: WalkFn,
        wake: Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> Result<Self, String> {
        let (messages, inbox) = mpsc::channel();
        let (answer_tx, answers) = mpsc::channel();
        let walk_tx = messages.clone();
        thread::Builder::new()
            .name("plexi-palette-files".to_owned())
            .spawn(move || {
                Worker {
                    walk,
                    wake,
                    walk_tx,
                    answers: answer_tx,
                    cache: RootCache::default(),
                    walking: HashSet::new(),
                    latest: None,
                }
                .run(inbox)
            })
            .map_err(|err| format!("spawn palette files worker: {err}"))?;
        Ok(Self { messages, answers })
    }

    /// Refresh on the next query so even an immediate failure reaches it.
    pub(crate) fn refresh(&self, root: PathBuf) {
        self.send(Message::Refresh(root));
    }

    /// Answer `text` over `root`'s index, ranked with `usage`.
    pub(crate) fn query(&self, root: PathBuf, text: String, generation: u64, usage: UsageBook) {
        self.send(Message::Query(Query {
            root,
            text,
            generation,
            usage,
        }));
    }

    /// Answers that arrived since the last call. Serviced from `App::logic`.
    pub(crate) fn answers(&self) -> Vec<FilesAnswer> {
        self.answers.try_iter().collect()
    }

    fn send(&self, message: Message) {
        if self.messages.send(message).is_err() {
            log::warn!("palette files: worker is gone; the Files stop cannot answer");
        }
    }
}

impl Drop for FileIndex {
    fn drop(&mut self) {
        // Gone already is fine: the worker only exits on Stop or a panic.
        let _stopped = self.messages.send(Message::Stop);
    }
}

struct Worker {
    walk: WalkFn,
    wake: Arc<dyn crate::app::ui_mailbox::UiWake>,
    walk_tx: Sender<Message>,
    answers: Sender<FilesAnswer>,
    cache: RootCache,
    walking: HashSet<PathBuf>,
    latest: Option<Query>,
}

impl Worker {
    fn run(mut self, inbox: Receiver<Message>) {
        while let Ok(message) = inbox.recv() {
            match message {
                Message::Stop => return,
                Message::Refresh(root) => self.cache.invalidate(&root),
                Message::Query(query) => {
                    let error = if self.cache.touch(&query.root) {
                        None
                    } else {
                        self.start_walk(query.root.clone()).err()
                    };
                    self.answer(&query, error);
                    self.latest = Some(query);
                }
                Message::Walked {
                    root,
                    result,
                    #[cfg(test)]
                    thread,
                } => {
                    self.walking.remove(&root);
                    let error = match result {
                        Ok(walk) => {
                            log::info!("palette files: indexed {} file(s)", walk.entries.len());
                            self.cache.insert(
                                root.clone(),
                                Index {
                                    walk,
                                    stale: false,
                                    #[cfg(test)]
                                    walked_on: thread,
                                },
                            );
                            None
                        }
                        Err(err) => {
                            log::warn!("palette files: walk of {} failed: {err}", root.display());
                            Some(err)
                        }
                    };
                    if let Some(query) = self.latest.as_ref().filter(|query| query.root == root) {
                        self.answer(query, error);
                    }
                }
            }
        }
    }

    fn start_walk(&mut self, root: PathBuf) -> Result<(), String> {
        if !self.walking.insert(root.clone()) {
            return Ok(());
        }
        let walk = Arc::clone(&self.walk);
        let done = self.walk_tx.clone();
        let walked = root.clone();
        let spawned = thread::Builder::new()
            .name("plexi-palette-walk".to_owned())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| walk(&walked)))
                        .unwrap_or_else(|payload| {
                            let reason = payload
                                .downcast_ref::<String>()
                                .map(String::as_str)
                                .or_else(|| payload.downcast_ref::<&str>().copied());
                            Err(reason.map_or_else(
                                || "walk panicked".to_owned(),
                                |why| format!("walk panicked: {why}"),
                            ))
                        });
                // The worker is gone only when the host shut the index down.
                let _closed = done.send(Message::Walked {
                    root: walked,
                    result,
                    #[cfg(test)]
                    thread: thread::current().id(),
                });
            });
        if let Err(err) = spawned {
            self.walking.remove(&root);
            log::warn!("palette files: spawn walk: {err}");
            return Err(format!("spawn walk: {err}"));
        }
        Ok(())
    }

    fn answer(&self, query: &Query, error: Option<String>) {
        let walking = self.walking.contains(&query.root);
        let index = self.cache.get(&query.root);
        let hits = index.map_or_else(Vec::new, |index| rank(&index.walk.entries, query));
        let answer = FilesAnswer {
            generation: query.generation,
            hits,
            coverage: if let Some(reason) = error {
                Coverage::Failed(format!("Could not index files: {reason}"))
            } else if walking {
                Coverage::Partial
            } else if index.is_some_and(|index| index.walk.capped) {
                Coverage::Capped
            } else {
                Coverage::Complete
            },
            #[cfg(test)]
            walked_on: index.map(|index| index.walked_on),
        };
        if self.answers.send(answer).is_ok() {
            self.wake.wake("palette_files");
        }
    }
}

/// Score every entry against the query and keep the best `MAX_SOURCE_ROWS`
/// by the same key the reducer's `RankingPreset::Usage` sorts with.
fn rank(entries: &[IndexEntry], query: &Query) -> Vec<FileHit> {
    let now = SystemTime::now();
    let text = query.text.trim();
    let mut hits: Vec<FileHit> = entries
        .iter()
        .filter_map(|entry| {
            let key = file_key(&entry.path)?;
            let score = if text.is_empty() {
                None
            } else {
                let candidate = CandidateInput::new(&entry.file_name)
                    .with_relative_path(&entry.rel_path)
                    .with_mtime(entry.modified)
                    .with_depth(entry.depth);
                Some(score_candidate(text, &candidate, now)?)
            };
            let usage = query.usage.get(key.as_str());
            Some(FileHit {
                usage,
                file_match: score
                    .as_ref()
                    .and_then(|score| file_match_rank(entry, score)),
                score: score.map(|score| score.total),
                modified: entry
                    .modified
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                    .map(|age| age.as_secs()),
                preview: classify(&entry.path, entry.size),
                path: entry.path.clone(),
                rel_path: entry.rel_path.clone(),
                file_name: entry.file_name.clone(),
                key,
            })
        })
        .collect();
    hits.sort_by_cached_key(|hit| {
        usage_rank_key(hit.file_match, hit.score, hit.usage, hit.modified)
    });
    hits.truncate(MAX_SOURCE_ROWS);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct NoWake;
    impl crate::app::ui_mailbox::UiWake for NoWake {
        fn wake(&self, _source: &'static str) {}
    }

    /// The index and the answers drained from it but not yet read.
    struct Answers<'a>(&'a FileIndex, std::collections::VecDeque<FilesAnswer>);

    impl Answers<'_> {
        fn next(&mut self) -> FilesAnswer {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(answer) = self.1.pop_front() {
                    return answer;
                }
                self.1.extend(self.0.answers());
                assert!(
                    Instant::now() < deadline || !self.1.is_empty(),
                    "no files answer arrived"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn names(answer: &FilesAnswer) -> Vec<&str> {
        answer
            .hits
            .iter()
            .map(|hit| hit.rel_path.as_str())
            .collect()
    }

    fn readme_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        for path in ["a/b", "ignored", "worktrees/feature", ".git/info"] {
            std::fs::create_dir_all(root.join(path)).expect("fixture directory");
        }
        for path in [
            "README.md",
            "a/b/README.md",
            "readfile.tcl",
            "readme-guide.md",
            "ignored/README.md",
            "worktrees/feature/README.md",
        ] {
            std::fs::write(root.join(path), "fixture").expect("fixture file");
        }
        std::fs::write(root.join(".gitignore"), "/ignored/\n").expect("gitignore");
        std::fs::write(root.join(".git/info/exclude"), "/worktrees/\n").expect("git exclude");
        std::fs::File::open(root.join("README.md"))
            .expect("open root README")
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .expect("make root README older than the other files");
        dir
    }

    #[test]
    fn files_rank_shallow_short_names_first() {
        let dir = readme_workspace();
        let entries = walk_root(dir.path()).expect("walk").entries;
        for text in ["read", "readme"] {
            let hits = rank(
                &entries,
                &Query {
                    root: dir.path().to_path_buf(),
                    text: text.to_owned(),
                    generation: 1,
                    usage: UsageBook::default(),
                },
            );
            let names: Vec<_> = hits.iter().map(|hit| hit.rel_path.as_str()).collect();
            assert_eq!(names.first(), Some(&"README.md"), "{text}: {names:?}");
            if text == "readme" {
                assert_eq!(names, ["README.md", "a/b/README.md", "readme-guide.md"]);
            }
        }
    }

    #[test]
    fn files_honour_gitignore_and_git_exclude() {
        let dir = readme_workspace();
        let entries = walk_root(dir.path()).expect("walk").entries;
        let mut names: Vec<_> = entries
            .iter()
            .map(|entry| entry.rel_path.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "README.md",
                "a/b/README.md",
                "readfile.tcl",
                "readme-guide.md"
            ]
        );
    }

    #[test]
    fn files_index_shallow_siblings_before_deep_files_under_budget() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(root.join("a/deep")).expect("deep directory");
        std::fs::create_dir(root.join("z")).expect("later directory");
        for n in 0..8 {
            std::fs::write(root.join(format!("a/deep/{n}.txt")), "deep").expect("deep file");
        }
        std::fs::write(root.join("z/README.md"), "shallow").expect("shallow file");

        let walk = walk_files(&WalkConfig::new(&root).with_max_files(2)).expect("walk");
        let entries = walk.entries;
        let names: Vec<_> = entries
            .iter()
            .map(|entry| entry.rel_path.as_str())
            .collect();
        assert_eq!(names, ["z/README.md", "a/deep/0.txt"]);
        assert!(walk.capped, "seven deep files were left out");
    }

    #[test]
    fn file_walk_never_runs_on_the_ui_thread() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("a.txt"), "a").expect("write");
        let index = FileIndex::spawn(Arc::new(walk_root), Arc::new(NoWake)).expect("spawn");
        let mut answers = Answers(&index, Default::default());
        index.query(
            dir.path().to_path_buf(),
            String::new(),
            1,
            UsageBook::default(),
        );
        let first = answers.next();
        assert!(
            first.coverage == Coverage::Partial && first.hits.is_empty(),
            "no cache: walking"
        );
        let walked = answers.next();
        assert_eq!(walked.coverage, Coverage::Complete);
        assert_eq!(names(&walked), ["a.txt"]);
        let walked_on = walked.walked_on.expect("walk thread recorded");
        assert_ne!(walked_on, thread::current().id());
    }

    #[cfg(unix)]
    #[test]
    fn files_stay_inside_the_active_context_root() {
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("secret.txt"), "s").expect("write");
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("ctx");
        std::fs::create_dir_all(root.join("src")).expect("mkdir");
        std::fs::write(root.join("src/main.rs"), "fn main() {}").expect("write");
        std::fs::write(dir.path().join("sibling.txt"), "x").expect("write");
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).expect("dir link");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.join("secret-link.txt"),
        )
        .expect("file link");

        let entries = walk_root(&root).expect("walk").entries;
        let canonical = root.canonicalize().expect("canonical root");
        assert_eq!(
            entries
                .iter()
                .map(|e| e.rel_path.as_str())
                .collect::<Vec<_>>(),
            ["src/main.rs"]
        );
        for entry in &entries {
            assert!(entry.path.starts_with(&canonical), "{entry:?}");
            assert_eq!(
                file_key(&entry.path).expect("utf-8").as_str(),
                format!("files:{}", canonical.join("src/main.rs").display())
            );
        }
    }

    #[test]
    fn cached_rows_show_before_the_walk_finishes() {
        let walks = Arc::new(std::sync::Mutex::new(0usize));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let walk: WalkFn = {
            let walks = Arc::clone(&walks);
            Arc::new(move |root: &Path| {
                let n = {
                    let mut walks = walks.lock().expect("walks");
                    *walks += 1;
                    *walks
                };
                if n > 1 {
                    // The second walk is slow: held until the test releases it.
                    let _released = release_rx.lock().expect("gate").recv();
                }
                Ok(FileWalk {
                    entries: vec![IndexEntry {
                        path: root.join(format!("walk{n}.txt")),
                        rel_path: format!("walk{n}.txt"),
                        file_name: format!("walk{n}.txt"),
                        depth: 1,
                        size: Some(1),
                        modified: None,
                    }],
                    capped: false,
                })
            })
        };
        let root = PathBuf::from("/ctx");
        let index = FileIndex::spawn(walk, Arc::new(NoWake)).expect("spawn");
        let mut answers = Answers(&index, Default::default());
        index.query(root.clone(), String::new(), 1, UsageBook::default());
        let _walking = answers.next();
        assert_eq!(names(&answers.next()), ["walk1.txt"]);

        // The palette opens again: a refresh walk starts and is held.
        index.refresh(root.clone());
        index.query(root.clone(), String::new(), 2, UsageBook::default());
        let cached = answers.next();
        assert_eq!(cached.generation, 2);
        assert_eq!(
            cached.coverage,
            Coverage::Partial,
            "the walk is still running"
        );
        assert_eq!(names(&cached), ["walk1.txt"], "cached rows answer at once");

        release_tx.send(()).expect("release the walk");
        let fresh = answers.next();
        assert_eq!(fresh.coverage, Coverage::Complete);
        assert_eq!(names(&fresh), ["walk2.txt"]);
    }

    #[test]
    fn walk_root_reports_a_root_that_cannot_be_enumerated() {
        // A regular file resolves successfully but read_dir fails regardless of permissions.
        let file = tempfile::NamedTempFile::new().expect("fixture");
        let root = file.path().canonicalize().expect("canonical root");
        let reason = walk_root(&root).expect_err("unreadable root must not yield an empty index");
        assert!(reason.contains(&root.display().to_string()), "{reason}");
        assert!(reason.contains("read directory"), "{reason}");
        // The UI cuts the end of a long line, so the OS reason comes first.
        assert!(!reason.starts_with("read directory"), "{reason}");
    }

    #[test]
    fn failed_refresh_keeps_cached_rows_and_retries_on_next_query() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().to_path_buf();
        fs::write(root.join("cached.txt"), "cached").expect("fixture");
        let count = std::sync::atomic::AtomicUsize::new(0);
        let walk: WalkFn = Arc::new(move |root| {
            if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                return Err("permission denied".to_owned());
            }
            walk_root(root)
        });
        let index = FileIndex::spawn(walk, Arc::new(NoWake)).expect("spawn");
        let mut answers = Answers(&index, Default::default());
        index.query(root.clone(), String::new(), 1, UsageBook::default());
        assert_eq!(answers.next().coverage, Coverage::Partial);
        assert_eq!(names(&answers.next()), ["cached.txt"]);

        index.refresh(root.clone());
        index.query(root.clone(), String::new(), 2, UsageBook::default());
        assert_eq!(answers.next().coverage, Coverage::Partial);
        let failed = answers.next();
        assert_eq!(names(&failed), ["cached.txt"]);
        assert!(
            matches!(failed.coverage, Coverage::Failed(reason) if reason.contains("permission denied"))
        );

        fs::write(root.join("new.txt"), "new").expect("fixture");
        index.query(root, "new".to_owned(), 3, UsageBook::default());
        assert_eq!(answers.next().coverage, Coverage::Partial);
        let fresh = answers.next();
        assert_eq!(fresh.coverage, Coverage::Complete);
        assert_eq!(names(&fresh), ["new.txt"]);
    }

    fn touch_files(dir: &Path, names: impl IntoIterator<Item = String>) {
        for name in names {
            std::fs::write(dir.join(name), "x").expect("fixture file");
        }
    }

    #[test]
    fn capped_walk_reports_each_budget_and_an_exact_fit_does_not() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(root.join("a/b")).expect("directories");
        touch_files(&root, ["1.txt".into(), "2.txt".into()]);
        touch_files(&root.join("a/b"), ["3.txt".into()]);
        let config = WalkConfig::new(&root);
        // Three files in three directories, three levels deep.
        let capped = |config: &WalkConfig<'_>| walk_files(config).expect("walk").capped;
        assert!(!capped(&config));
        assert!(!capped(&config.clone().with_max_files(3)));
        assert!(capped(&config.clone().with_max_files(2)));
        assert!(!capped(&config.clone().with_max_dirs(3)));
        assert!(capped(&config.clone().with_max_dirs(2)));
        assert!(!capped(&config.clone().with_max_depth(3)));
        assert!(capped(&config.clone().with_max_depth(2)));

        // What Git ignores was never going to be listed.
        std::fs::create_dir(root.join(".git")).expect("git directory");
        std::fs::write(root.join(".gitignore"), "/a/\n").expect("gitignore");
        assert!(!capped(&config.with_max_files(2).with_max_dirs(1)));
    }

    #[test]
    fn capped_walk_answers_capped_once_it_is_done() {
        let walk: WalkFn = Arc::new(|root: &Path| {
            Ok(FileWalk {
                entries: vec![entry(&root.join("a.txt").to_string_lossy(), 1)],
                capped: true,
            })
        });
        let index = FileIndex::spawn(walk, Arc::new(NoWake)).expect("spawn");
        let mut answers = Answers(&index, Default::default());
        index.query(
            PathBuf::from("/ctx"),
            String::new(),
            1,
            UsageBook::default(),
        );
        assert_eq!(answers.next().coverage, Coverage::Partial);
        assert_eq!(answers.next().coverage, Coverage::Capped);
    }

    #[test]
    fn large_directory_never_buffers_past_its_bound() {
        let mut first = FirstNames::new(3);
        let mut most = 0;
        for n in (0..10_000).rev() {
            first.offer(format!("{n:05}"));
            most = most.max(first.names.len());
        }
        assert_eq!(most, 3, "never holds more than its bound");
        assert!(first.names.capacity() < 16, "{}", first.names.capacity());
        assert!(first.dropped);
        assert_eq!(first.names.into_sorted_vec(), ["00000", "00001", "00002"]);

        let mut none = FirstNames::new(0);
        none.offer("a".into());
        assert!(none.dropped && none.names.is_empty());
    }

    #[test]
    fn large_directory_walk_keeps_the_first_names_and_skips_ignored_ones() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical root");
        std::fs::create_dir(root.join(".git")).expect("git directory");
        std::fs::write(root.join(".gitignore"), "*.log\n").expect("gitignore");
        touch_files(&root, (0..2_000).map(|n| format!("{n:04}.log")));
        touch_files(&root, (0..500).map(|n| format!("{n:04}.txt")));
        let walk = walk_files(&WalkConfig::new(&root).with_max_files(3)).expect("walk");
        let names: Vec<_> = walk.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(names, ["0000.txt", "0001.txt", "0002.txt"]);
        assert!(walk.capped);

        // A directory of directories is bounded by the directories left.
        for n in 0..50 {
            std::fs::create_dir(root.join(format!("d{n:02}"))).expect("directory");
            touch_files(&root.join(format!("d{n:02}")), ["inner.md".into()]);
        }
        std::fs::write(root.join(".gitignore"), "*.log\n*.txt\n").expect("gitignore");
        let walk = walk_files(&WalkConfig::new(&root).with_max_dirs(3)).expect("walk");
        let names: Vec<_> = walk.entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(names, ["d00/inner.md", "d01/inner.md"]);
        assert!(walk.capped);
    }

    #[test]
    fn root_cache_holds_a_bounded_number_and_evicts_the_least_recently_used() {
        let index = || Index {
            walk: FileWalk::default(),
            stale: false,
            walked_on: thread::current().id(),
        };
        let root = |n: usize| PathBuf::from(format!("/ctx{n}"));
        let mut cache = RootCache::default();
        for n in 0..MAX_CACHED_ROOTS {
            cache.insert(root(n), index());
        }
        // Walked again: replaced, not added.
        cache.insert(root(MAX_CACHED_ROOTS - 1), index());
        assert_eq!(cache.0.len(), MAX_CACHED_ROOTS);
        assert!(cache.touch(&root(0)), "the oldest root is used again");

        cache.insert(root(MAX_CACHED_ROOTS), index());
        assert_eq!(cache.0.len(), MAX_CACHED_ROOTS);
        assert!(cache.get(&root(1)).is_none(), "now the least recently used");
        assert!(cache.get(&root(0)).is_some());
        assert!(cache.get(&root(MAX_CACHED_ROOTS)).is_some());
        assert!(!cache.touch(&root(1)));
    }

    #[test]
    fn evicted_root_is_walked_again() {
        let walks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let walk: WalkFn = {
            let walks = Arc::clone(&walks);
            Arc::new(move |root: &Path| {
                walks.lock().expect("walks").push(root.to_path_buf());
                Ok(FileWalk::default())
            })
        };
        let index = FileIndex::spawn(walk, Arc::new(NoWake)).expect("spawn");
        let mut answers = Answers(&index, Default::default());
        let root = |n: usize| PathBuf::from(format!("/ctx{n}"));
        // Settle each root's walk before the next one is asked.
        for n in 0..=MAX_CACHED_ROOTS {
            index.query(root(n), String::new(), n as u64, UsageBook::default());
            assert_eq!(answers.next().coverage, Coverage::Partial);
            assert_eq!(answers.next().coverage, Coverage::Complete);
        }
        // Still cached: answered without a walk.
        index.query(root(1), String::new(), 100, UsageBook::default());
        assert_eq!(answers.next().coverage, Coverage::Complete);
        // Evicted: walked again.
        index.query(root(0), String::new(), 101, UsageBook::default());
        assert_eq!(answers.next().coverage, Coverage::Partial);
        assert_eq!(answers.next().coverage, Coverage::Complete);
        let walks = walks.lock().expect("walks");
        assert_eq!(walks.iter().filter(|walked| **walked == root(0)).count(), 2);
        assert_eq!(walks.iter().filter(|walked| **walked == root(1)).count(), 1);
    }

    fn entry(name: &str, modified: u64) -> IndexEntry {
        IndexEntry {
            path: PathBuf::from("/ctx").join(name),
            rel_path: name.to_owned(),
            file_name: name.to_owned(),
            depth: 1,
            size: Some(1),
            modified: Some(UNIX_EPOCH + Duration::from_secs(modified)),
        }
    }

    #[test]
    fn source_cuts_its_answer_by_the_reducers_order() {
        let entries: Vec<IndexEntry> = (0..MAX_SOURCE_ROWS as u64 + 10)
            .map(|i| entry(&format!("f{i}.txt"), i))
            .collect();
        let mut usage = UsageBook::default();
        usage.record("files:/ctx/f0.txt", SystemTime::now());
        let query = Query {
            root: PathBuf::from("/ctx"),
            text: String::new(),
            generation: 1,
            usage,
        };
        let hits = rank(&entries, &query);
        assert_eq!(hits.len(), MAX_SOURCE_ROWS);
        assert_eq!(
            hits[0].rel_path, "f0.txt",
            "the used file leads, though oldest"
        );
        let newest = format!("f{}.txt", MAX_SOURCE_ROWS + 9);
        assert_eq!(hits[1].rel_path, newest, "then newest modified");
    }
}
