use std::{
    collections::HashSet,
    io,
    net::IpAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use crossbeam_channel::Sender;
use memofs::Vfs;
use thiserror::Error;

use crate::{
    assets::AssetStore,
    change_processor::ChangeProcessor,
    message_queue::MessageQueue,
    project::{Project, ProjectError},
    session_id::SessionId,
    snapshot::{
        apply_patch_set, compute_patch_set, AppliedPatchSet, InstanceContext, InstanceSnapshot,
        PatchSet, RojoTree,
    },
    snapshot_middleware::snapshot_from_vfs,
};

/// Contains all of the state for a Rojo serve session. A serve session is used
/// when we need to build a Rojo tree and possibly rebuild it when input files
/// change.
///
/// Nothing here is specific to any Rojo interface. Though the primary way to
/// interact with a serve session is Rojo's HTTP right now, there's no reason
/// why Rojo couldn't expose an IPC or channels-based API for embedding in the
/// future. `ServeSession` would be roughly the right interface to expose for
/// those cases.
pub struct ServeSession {
    /// The object responsible for listening to changes from the in-memory
    /// filesystem, applying them, updating the Roblox instance tree, and
    /// routing messages through the session's message queue to any connected
    /// clients.
    ///
    /// SHOULD BE DROPPED FIRST! ServeSession and ChangeProcessor communicate
    /// with eachother via channels. If ServeSession hangs up those channels
    /// before dropping the ChangeProcessor, its thread will panic with a
    /// RecvError, causing the main thread to panic on drop.
    ///
    /// Allowed to be unused because it has side effects when dropped.
    #[allow(unused)]
    change_processor: ChangeProcessor,

    /// When the serve session was started. Used only for user-facing
    /// diagnostics.
    start_time: Instant,

    /// The root project for the serve session.
    ///
    /// This will be defined if a folder with a `default.project.json` file was
    /// used for starting the serve session, or if the user specified a full
    /// path to a `.project.json` file.
    root_project: Project,

    /// A randomly generated ID for this serve session. It's used to ensure that
    /// a client doesn't begin connecting to a different server part way through
    /// an operation that needs to be atomic.
    session_id: SessionId,

    /// The tree of Roblox instances associated with this session that will be
    /// updated in real-time. This is derived from the session's VFS and will
    /// eventually be mutable to connected clients.
    tree: Arc<Mutex<RojoTree>>,

    /// An in-memory filesystem containing all of the files relevant for this
    /// live session.
    ///
    /// The main use for accessing it from the session is for debugging issues
    /// with Rojo's live-sync protocol.
    vfs: Arc<Vfs>,

    /// A queue of changes that have been applied to `tree` that affect clients.
    ///
    /// Clients to the serve session will subscribe to this queue either
    /// directly or through the HTTP API to be notified of mutations that need
    /// to be applied.
    message_queue: Arc<MessageQueue<AppliedPatchSet>>,

    /// A channel to send mutation requests on. These will be handled by the
    /// ChangeProcessor and trigger changes in the tree.
    tree_mutation_sender: Sender<PatchSet>,

    /// Keeps the asset directories declared with `$assets` in sync with
    /// clients. Assets are not part of `tree`.
    asset_store: Arc<AssetStore>,
}

impl ServeSession {
    /// Start a new serve session from the given in-memory filesystem and start
    /// path.
    ///
    /// The project file is expected to be loaded out-of-band since it's
    /// currently loaded from the filesystem directly instead of through the
    /// in-memory filesystem layer.
    pub fn new<P: AsRef<Path>>(vfs: Vfs, start_path: P) -> Result<Self, ServeSessionError> {
        let start_time = Instant::now();

        // Nothing has to be read twice for the first snapshot.
        let snapshot_vfs = vfs.cached();
        let start_path = snapshot_vfs.canonicalize(start_path.as_ref())?;
        let start_path = start_path.as_path();

        log::trace!("Starting new ServeSession at path {}", start_path.display());

        let root_project = Project::load_initial_project(&snapshot_vfs, start_path)?;

        let mut tree = RojoTree::new(InstanceSnapshot::new());

        let root_id = tree.get_root_id();

        let instance_context =
            InstanceContext::with_emit_legacy_scripts(root_project.emit_legacy_scripts);

        log::trace!("Generating snapshot of instances from VFS");
        let snapshot = snapshot_from_vfs(&instance_context, &snapshot_vfs, start_path)?;
        drop(snapshot_vfs);

        log::trace!("Computing initial patch set");
        let patch_set = compute_patch_set(snapshot, &tree, root_id);

        log::trace!("Applying initial patch set");
        apply_patch_set(&mut tree, patch_set);

        let session_id = SessionId::new();
        let message_queue = MessageQueue::new();

        let vfs = Arc::new(vfs);

        let asset_store = Arc::new(AssetStore::new(
            root_project.folder_location(),
            Some(Arc::clone(&vfs)),
        ));
        asset_store.refresh_containers(&tree);

        let tree = Arc::new(Mutex::new(tree));
        let message_queue = Arc::new(message_queue);

        let (tree_mutation_sender, tree_mutation_receiver) = crossbeam_channel::unbounded();

        log::trace!("Starting ChangeProcessor");
        let change_processor = ChangeProcessor::start(
            Arc::clone(&tree),
            Arc::clone(&vfs),
            Arc::clone(&message_queue),
            Arc::clone(&asset_store),
            tree_mutation_receiver,
        );

        Ok(Self {
            change_processor,
            start_time,
            session_id,
            root_project,
            tree,
            message_queue,
            tree_mutation_sender,
            vfs,
            asset_store,
        })
    }

    pub fn tree_handle(&self) -> Arc<Mutex<RojoTree>> {
        Arc::clone(&self.tree)
    }

    pub fn tree(&self) -> MutexGuard<'_, RojoTree> {
        self.tree.lock().unwrap()
    }

    pub fn tree_mutation_sender(&self) -> Sender<PatchSet> {
        self.tree_mutation_sender.clone()
    }

    #[allow(unused)]
    pub fn vfs(&self) -> &Vfs {
        &self.vfs
    }

    pub fn message_queue(&self) -> &MessageQueue<AppliedPatchSet> {
        &self.message_queue
    }

    pub fn asset_store(&self) -> &AssetStore {
        &self.asset_store
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub fn project_name(&self) -> &str {
        self.root_project
            .name
            .as_ref()
            .expect("all top-level projects must have their name set")
    }

    pub fn project_port(&self) -> Option<u16> {
        self.root_project.serve_port
    }

    pub fn place_id(&self) -> Option<u64> {
        self.root_project.place_id
    }

    pub fn game_id(&self) -> Option<u64> {
        self.root_project.game_id
    }

    pub fn start_time(&self) -> Instant {
        self.start_time
    }

    pub fn serve_place_ids(&self) -> Option<&HashSet<u64>> {
        self.root_project.serve_place_ids.as_ref()
    }

    /// The places the project may be served to, in an order that is the same
    /// every time, for showing them to people and programs.
    pub fn sorted_serve_place_ids(&self) -> Option<Vec<u64>> {
        self.serve_place_ids().map(|ids| {
            let mut ids: Vec<u64> = ids.iter().copied().collect();
            ids.sort_unstable();
            ids
        })
    }

    pub fn blocked_place_ids(&self) -> Option<&HashSet<u64>> {
        self.root_project.blocked_place_ids.as_ref()
    }

    pub fn serve_address(&self) -> Option<IpAddr> {
        self.root_project.serve_address
    }

    pub fn serve_allowed_hosts(&self) -> &[String] {
        &self.root_project.serve_allowed_hosts
    }

    pub fn root_dir(&self) -> &Path {
        self.root_project.folder_location()
    }

    pub fn root_project(&self) -> &Project {
        &self.root_project
    }
}

#[derive(Debug, Error)]
pub enum ServeSessionError {
    #[error(transparent)]
    Io {
        #[from]
        source: io::Error,
    },

    #[error(transparent)]
    Project {
        #[from]
        source: ProjectError,
    },

    #[error(transparent)]
    Other {
        #[from]
        source: anyhow::Error,
    },
}

#[cfg(test)]
mod test {
    use super::*;

    use std::{
        thread,
        time::{Duration, Instant},
    };

    use memofs::{InMemoryFs, StdBackend, VfsEvent, VfsSnapshot};
    use rbx_dom_weak::{types::Variant, ustr};

    #[test]
    fn tree_is_keyed_by_canonical_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("default.project.json"),
            r#"{ "name": "test", "tree": { "$className": "Folder" } }"#,
        )
        .unwrap();

        // `std::fs::canonicalize` yields a verbatim path on Windows.
        // On other platforms it simply resolves the path (e.g. symlinks),
        // which the session must also handle.
        let start_path = std::fs::canonicalize(dir.path()).unwrap();

        let vfs = Vfs::new(StdBackend::new().unwrap());
        let session = ServeSession::new(vfs, &start_path).unwrap();

        let project_file = start_path.join("default.project.json");
        let canonical = session.vfs().canonicalize(&project_file).unwrap();

        assert!(
            !session.tree().get_ids_at_path(&canonical).is_empty(),
            "project file {} should be tracked in the tree under its canonical \
             path {}, matching what the watcher reports",
            project_file.display(),
            canonical.display(),
        );
    }

    fn module_source(session: &ServeSession) -> String {
        let tree = session.tree();
        let source = tree
            .descendants(tree.get_root_id())
            .find(|instance| instance.name() == "module")
            .and_then(|instance| instance.properties().get(&ustr("Source")).cloned());

        match source {
            Some(Variant::String(source)) => source,
            other => panic!("The module has {other:?} as its source"),
        }
    }

    /// Serves a module and then changes it without an event for it, like when a
    /// file watcher can't keep up. Other events are raised instead. Returns
    /// whether the change was noticed.
    fn change_without_event(events: Vec<VfsEvent>) -> bool {
        let project = r#"{ "name": "test", "tree": { "$path": "src" } }"#;
        let mut imfs = InMemoryFs::new();
        imfs.load_snapshot(
            "/game",
            VfsSnapshot::dir([
                ("default.project.json", VfsSnapshot::file(project)),
                (
                    "src",
                    VfsSnapshot::dir([
                        ("module.luau", VfsSnapshot::file("return 'old'")),
                        ("other.txt", VfsSnapshot::file("")),
                    ]),
                ),
            ]),
        )
        .unwrap();

        let session = ServeSession::new(Vfs::new(imfs.clone()), Path::new("/game")).unwrap();
        assert_eq!(module_source(&session), "return 'old'");

        imfs.load_snapshot("/game/src/module.luau", VfsSnapshot::file("return 'new'"))
            .unwrap();
        for event in events {
            imfs.raise_event(event);
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if module_source(&session) == "return 'new'" {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_burst_of_events_is_checked_for_lost_ones() {
        let other = || VfsEvent::Write("/game/src/other.txt".into());

        assert!(change_without_event((0..300).map(|_| other()).collect()));

        // Comparing everything takes a while, so ordinary changes don't.
        assert!(!change_without_event((0..5).map(|_| other()).collect()));
    }

    #[test]
    fn a_watcher_that_lost_events_has_everything_compared() {
        assert!(change_without_event(vec![VfsEvent::Rescan]));
    }

    /// Serves a project that has a package with a project of its own, which
    /// both ignore the files their globs match.
    fn serve_with_package(globs: &str, package_globs: &str) -> (InMemoryFs, ServeSession) {
        let mut imfs = InMemoryFs::new();
        imfs.load_snapshot(
            "/game",
            VfsSnapshot::dir([
                (
                    "default.project.json",
                    VfsSnapshot::file(project_with_package(globs)),
                ),
                (
                    "src",
                    VfsSnapshot::dir([
                        ("module.luau", VfsSnapshot::file("return 0")),
                        ("one.luau", VfsSnapshot::file("")),
                        ("two.luau", VfsSnapshot::file("")),
                    ]),
                ),
                (
                    "package",
                    VfsSnapshot::dir([
                        (
                            "default.project.json",
                            VfsSnapshot::file(package_project(package_globs)),
                        ),
                        (
                            "lib",
                            VfsSnapshot::dir([
                                ("three.luau", VfsSnapshot::file("")),
                                ("four.luau", VfsSnapshot::file("")),
                            ]),
                        ),
                    ]),
                ),
            ]),
        )
        .unwrap();

        let session = ServeSession::new(Vfs::new(imfs.clone()), Path::new("/game")).unwrap();
        (imfs, session)
    }

    fn project_with_package(globs: &str) -> String {
        format!(
            r#"{{
                "name": "test",
                "globIgnorePaths": {globs},
                "tree": {{
                    "$className": "Folder",
                    "src": {{ "$path": "src" }},
                    "package": {{ "$path": "package" }}
                }}
            }}"#
        )
    }

    fn package_project(globs: &str) -> String {
        format!(
            r#"{{ "name": "package", "globIgnorePaths": {globs}, "tree": {{ "$path": "lib" }} }}"#
        )
    }

    /// The names of all modules, in alphabetical order.
    fn module_names(session: &ServeSession) -> Vec<String> {
        let tree = session.tree();
        let mut names: Vec<String> = tree
            .descendants(tree.get_root_id())
            .filter(|instance| instance.class_name() == "ModuleScript")
            .map(|instance| instance.name().to_owned())
            .collect();
        names.sort();
        names
    }

    fn wait_for_modules(session: &ServeSession, expected: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while module_names(session) != expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(module_names(session), expected);
    }

    /// Every comparison used to add the ignore rules of the project to the ones
    /// that were already there. That made all instances count as changed, and
    /// the memory they take grew with every burst of events.
    #[test]
    fn comparing_everything_only_finds_changes() {
        let (mut imfs, session) = serve_with_package(r#"["**/one.luau"]"#, r#"["**/three.luau"]"#);
        let contexts = || -> Vec<(String, InstanceContext)> {
            let tree = session.tree();
            tree.descendants(tree.get_root_id())
                .map(|instance| {
                    (
                        instance.name().to_owned(),
                        instance.metadata().context.clone(),
                    )
                })
                .collect()
        };
        let contexts_at_start = contexts();

        for round in 1..=3 {
            // This is the only thing to find, and says when the comparison is
            // done.
            let source = format!("return {round}");
            imfs.load_snapshot("/game/src/module.luau", VfsSnapshot::file(source.clone()))
                .unwrap();
            imfs.raise_event(VfsEvent::Rescan);

            let deadline = Instant::now() + Duration::from_secs(3);
            while module_source(&session) != source && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(module_source(&session), source);

            let (cursor, patches) =
                futures::executor::block_on(session.message_queue().subscribe(round - 1)).unwrap();
            assert_eq!(cursor, round);
            assert_eq!(patches.len(), 1);
            assert!(patches[0].added.is_empty() && patches[0].removed.is_empty());
            // The metadata isn't printed, since globs have pages of it.
            assert_eq!(patches[0].updated.len(), 1);
            assert!(patches[0].updated[0].changed_metadata.is_none());
            assert!(contexts() == contexts_at_start, "a context changed");
        }
    }

    #[test]
    fn ignored_files_stay_ignored() {
        let (mut imfs, session) = serve_with_package(
            r#"["**/*.spec.luau", "**/one.luau"]"#,
            r#"["**/*.story.luau", "**/three.luau"]"#,
        );
        assert_eq!(module_names(&session), ["four", "module", "two"]);

        // The package is inside of the project, so the globs of both hold in it.
        let mut write = |path: &str| {
            imfs.load_snapshot(path, VfsSnapshot::file("return 1"))
                .unwrap();
            imfs.raise_event(VfsEvent::Create(path.into()));
        };
        write("/game/src/new.spec.luau");
        write("/game/src/one.luau");
        write("/game/package/lib/new.spec.luau");
        write("/game/package/lib/new.story.luau");
        write("/game/package/lib/three.luau");
        write("/game/src/five.luau");
        write("/game/package/lib/six.luau");
        wait_for_modules(&session, &["five", "four", "module", "six", "two"]);

        imfs.raise_event(VfsEvent::Rescan);
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            module_names(&session),
            ["five", "four", "module", "six", "two"]
        );

        for path in ["/game/src/one.luau", "/game/package/lib/six.luau"] {
            session.vfs().remove_file(path).unwrap();
            imfs.raise_event(VfsEvent::Remove(path.into()));
        }
        wait_for_modules(&session, &["five", "four", "module", "two"]);
    }

    /// A glob that was taken out of the project used to hold until the server
    /// was started again.
    #[test]
    fn changed_ignore_globs_take_effect() {
        let (mut imfs, session) = serve_with_package(r#"["**/one.luau"]"#, r#"["**/three.luau"]"#);
        assert_eq!(module_names(&session), ["four", "module", "two"]);

        let mut write = |path: &str, contents: String| {
            imfs.load_snapshot(path, VfsSnapshot::file(contents))
                .unwrap();
            imfs.raise_event(VfsEvent::Write(path.into()));
        };

        let project = "/game/default.project.json";
        write(project, project_with_package(r#"["**/two.luau"]"#));
        wait_for_modules(&session, &["four", "module", "one"]);

        let package = "/game/package/default.project.json";
        write(package, package_project(r#"["**/four.luau"]"#));
        wait_for_modules(&session, &["module", "one", "three"]);

        // The globs of the project hold in the package too.
        write(project, project_with_package(r#"["**/three.luau"]"#));
        wait_for_modules(&session, &["module", "one", "two"]);

        write(project, project_with_package("[]"));
        write(package, package_project("[]"));
        wait_for_modules(&session, &["four", "module", "one", "three", "two"]);
    }
}
