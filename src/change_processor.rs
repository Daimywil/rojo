use crossbeam_channel::{select, Receiver, RecvError, Sender};
use jod_thread::JoinHandle;
use memofs::{IoResultExt, Vfs, VfsEvent};
use rbx_dom_weak::types::{Ref, Variant};
use std::path::{Path, PathBuf};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    assets::AssetStore,
    message_queue::MessageQueue,
    serve_events,
    snapshot::{
        apply_patch_set, compute_patch_set, is_path_ignored, is_server_folder_name,
        AppliedPatchSet, InstanceWithMeta, InstigatingSource, PatchSet, Realm, RojoTree,
    },
    snapshot_middleware::{snapshot_from_vfs, snapshot_project_node},
};

/// How often asset directories are checked for changes the file watcher
/// missed.
const ASSET_RESCAN_INTERVAL: Duration = Duration::from_secs(30);

/// How often what asset sync remembers is saved, if it changed.
const ASSET_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// How often to check that the watched directories are still the same ones.
const WATCH_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// File watchers don't say when they dropped events. They only do when so much
/// changes at once that they can't keep up, so everything is compared again
/// after this many events, once nothing changed for a while.
const EVENTS_BEFORE_RESYNC: usize = 200;
const QUIET_BEFORE_RESYNC: Duration = Duration::from_secs(1);

/// How long to wait before trying again to read something that couldn't be read.
/// Every next try waits twice as long, up to the maximum.
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// How many times something is tried again, which takes more than a minute.
const MAX_RETRIES: u32 = 20;

/// How many times something is tried again before it is reported as an error,
/// which takes less than a second. Most problems with reading are over by then.
const RETRIES_BEFORE_REPORT: u32 = 3;

/// Processes file change events, updates the DOM, and sends those updates
/// through a channel for other stuff to consume.
///
/// Owns the connection between Rojo's VFS and its DOM by holding onto another
/// thread that processes messages.
///
/// Consumers of ChangeProcessor, like ServeSession, are intended to communicate
/// with this object via channels.
///
/// ChangeProcessor expects to be the only writer to the RojoTree and Vfs
/// objects passed to it.
pub struct ChangeProcessor {
    /// Controls the runtime of the processor thread. When signaled, the job
    /// thread will finish its current work and terminate.
    ///
    /// This channel should be signaled before dropping ChangeProcessor or we'll
    /// hang forever waiting for the message processing loop to terminate.
    shutdown_sender: Sender<()>,

    /// A handle to the message processing thread. When dropped, we'll block
    /// until it's done.
    ///
    /// Allowed to be unused because dropping this value has side effects.
    #[allow(unused)]
    job_thread: JoinHandle<Result<(), RecvError>>,
}

impl ChangeProcessor {
    /// Spin up the ChangeProcessor, connecting it to the given tree, VFS, and
    /// outbound message queue.
    pub fn start(
        tree: Arc<Mutex<RojoTree>>,
        vfs: Arc<Vfs>,
        message_queue: Arc<MessageQueue<AppliedPatchSet>>,
        asset_store: Arc<AssetStore>,
        tree_mutation_receiver: Receiver<PatchSet>,
    ) -> Self {
        let (shutdown_sender, shutdown_receiver) = crossbeam_channel::bounded(1);
        let vfs_receiver = vfs.event_receiver();

        // File watchers can drop events when huge numbers of files change at
        // once, like during a git checkout. Rescanning asset directories every
        // so often makes sure Studio still hears about every change.
        let asset_rescan_ticker = crossbeam_channel::tick(ASSET_RESCAN_INTERVAL);
        let asset_flush_ticker = crossbeam_channel::tick(ASSET_FLUSH_INTERVAL);
        let watch_check_ticker = crossbeam_channel::tick(WATCH_CHECK_INTERVAL);

        let mut task = JobThreadContext {
            tree,
            vfs,
            message_queue,
            asset_store,
            retries: HashMap::new(),
            burst: Burst::default(),
        };

        let job_thread = jod_thread::Builder::new()
            .name("ChangeProcessor thread".to_owned())
            .spawn(move || {
                log::trace!("ChangeProcessor thread started");

                loop {
                    let retry_timer = task
                        .next_wake_up()
                        .map_or_else(crossbeam_channel::never, crossbeam_channel::at);

                    select! {
                        recv(retry_timer) -> _ => {
                            task.handle_retries();
                            task.resync_after_burst();
                        },
                        recv(vfs_receiver) -> event => {
                            // Bursts of changes, like a git checkout, are handled
                            // together so asset files can be read in parallel.
                            let mut events = vec![event?];
                            events.extend(vfs_receiver.try_iter());
                            task.handle_vfs_events(events);
                        },
                        recv(tree_mutation_receiver) -> patch_set => {
                            task.handle_tree_event(patch_set?);
                        },
                        recv(asset_rescan_ticker) -> _ => {
                            task.asset_store.rescan_all();
                        },
                        recv(watch_check_ticker) -> _ => {
                            task.vfs.check_watches();
                        },
                        recv(asset_flush_ticker) -> _ => {
                            task.asset_store.flush();
                        },
                        recv(shutdown_receiver) -> _ => {
                            log::trace!("ChangeProcessor shutdown signal received...");
                            return Ok(());
                        },
                    }
                }
            })
            .expect("Could not start ChangeProcessor thread");

        Self {
            shutdown_sender,
            job_thread,
        }
    }
}

impl Drop for ChangeProcessor {
    fn drop(&mut self) {
        // Signal the job thread to start spinning down. Without this we'll hang
        // forever waiting for the thread to finish its infinite loop.
        let _ = self.shutdown_sender.send(());

        // After this function ends, the job thread will be joined. It might
        // block for a small period of time while it processes its last work.
    }
}

/// Contains all of the state needed to synchronize the DOM and VFS.
struct JobThreadContext {
    /// A handle to the DOM we're managing.
    tree: Arc<Mutex<RojoTree>>,

    /// A handle to the VFS we're managing.
    vfs: Arc<Vfs>,

    /// Whenever changes are applied to the DOM, we should push those changes
    /// into this message queue to inform any connected clients.
    message_queue: Arc<MessageQueue<AppliedPatchSet>>,

    /// Handles changes inside of asset directories, which aren't part of the
    /// DOM.
    asset_store: Arc<AssetStore>,

    /// The paths that couldn't be handled yet.
    retries: HashMap<PathBuf, Retry>,

    burst: Burst,
}

/// Counts the events that arrive close together.
#[derive(Default)]
struct Burst {
    events: usize,
    last_event: Option<Instant>,

    /// Whether events were lost for sure.
    lost_events: bool,
}

impl Burst {
    fn add(&mut self, events: &[VfsEvent]) {
        let now = Instant::now();
        let is_over = self
            .last_event
            .is_none_or(|last| now.duration_since(last) >= QUIET_BEFORE_RESYNC);
        if is_over && self.resync_due().is_none() {
            self.events = 0;
        }

        self.events += events.len();
        self.last_event = Some(now);
        self.lost_events |= events.iter().any(|event| matches!(event, VfsEvent::Rescan));
    }

    /// When everything has to be compared again, if it has to.
    fn resync_due(&self) -> Option<Instant> {
        if self.lost_events || self.events >= EVENTS_BEFORE_RESYNC {
            self.last_event.map(|last| last + QUIET_BEFORE_RESYNC)
        } else {
            None
        }
    }
}

/// Canonicalizes a path from a filesystem event even if it no longer exists,
/// by canonicalizing its closest existing ancestor. Files in asset directories
/// are written through temporary files, which are usually gone by the time
/// their events arrive, and so are the directories of files that were deleted
/// together with them.
fn canonicalize_event_path(vfs: &Vfs, path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();

    loop {
        if let Ok(canonical) = vfs.canonicalize(existing) {
            let mut result = canonical;
            result.extend(missing.iter().rev());
            return Some(result);
        }

        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// Whether a path is a script's own file, which is the only kind of file a
/// script's source may be written to.
///
/// An instance isn't always tracked by a file that holds its source: the
/// root of a project is tracked by its project file, a script that is the
/// `init` file of a directory by that directory, and modules made from data
/// like JSON by that data. Writing a source there would replace the file
/// with Lua.
fn is_script_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("lua" | "luau")
    )
}

/// Finds the instances to snapshot again when a change at `path` moves
/// something from one side of a directory that is split with `$realm` to the
/// other.
///
/// That happens when a `Server` folder comes or goes, and when a directory
/// that holds one becomes a module or stops being one. Neither side can handle
/// it by itself, because the instances that are there now don't say what the
/// other side should get. The nearest folder that both sides have does.
fn ids_to_split_again(tree: &RojoTree, vfs: &Vfs, path: &Path) -> Vec<Ref> {
    for ancestor in path.ancestors().skip(1) {
        let ids = tree.get_ids_at_path(ancestor);
        let in_realm = |realm: Realm| {
            ids.iter().any(|&id| {
                is_split_folder(tree, id)
                    && tree.get_metadata(id).and_then(|meta| meta.realm()) == Some(realm)
            })
        };

        if in_realm(Realm::Shared) && in_realm(Realm::Server) {
            if !changes_split(tree, vfs, ancestor, path) {
                return Vec::new();
            }

            return ids
                .iter()
                .copied()
                .filter(|&id| is_split_folder(tree, id))
                .collect();
        }
    }

    Vec::new()
}

/// Whether an instance holds one side of a directory of which the other side
/// has the rest. An instance inside of it that isn't a folder is on one side as
/// a whole. The project node with `$realm` itself stays whatever it is.
fn is_split_folder(tree: &RojoTree, id: Ref) -> bool {
    tree.get_instance(id).is_some_and(|instance| {
        instance.metadata().realm().is_some()
            && (instance.class_name() == "Folder"
                || matches!(
                    instance.metadata().instigating_source,
                    Some(InstigatingSource::ProjectNode { .. })
                ))
    })
}

/// Whether a change at `path` can change what's on which side, for a path in
/// the split directory `base`.
fn changes_split(tree: &RojoTree, vfs: &Vfs, base: &Path, path: &Path) -> bool {
    let is_dir = |path: &Path| vfs.metadata(path).is_ok_and(|meta| meta.is_dir());
    let is_server_in_tree = |path: &Path| {
        tree.get_ids_at_path(path).iter().any(|&id| {
            tree.get_instance(id)
                .is_some_and(|instance| is_server_folder(&instance))
        })
    };

    // Directories that hold no instances, because the project ignores them,
    // would otherwise look like they were just added every time.
    let is_ignored = |path: &Path| {
        tree.get_ids_at_path(base).iter().any(|&id| {
            let Some(instance) = tree.get_instance(id) else {
                return false;
            };

            // The root of a project only has the rules from outside of it. What
            // is inside of it has the ones of the project too, which come last
            // and can make exceptions to the others.
            let rules = std::iter::once(id)
                .chain(instance.children().iter().copied())
                .filter_map(|id| tree.get_metadata(id))
                .map(|meta| &meta.context.path_ignore_rules)
                .max_by_key(|rules| rules.len());
            rules.is_some_and(|rules| is_path_ignored(rules, path))
        })
    };

    // What's in a `Server` folder isn't split any further, so only the first
    // one matters.
    let below = path
        .ancestors()
        .take_while(|&ancestor| ancestor != base)
        .collect::<Vec<_>>();
    let server_folder = below
        .iter()
        .rev()
        .find(|ancestor| ancestor.file_name().is_some_and(is_server_folder_name));
    if let Some(server_folder) = server_folder {
        if is_dir(server_folder) != is_server_in_tree(server_folder) && !is_ignored(server_folder) {
            return true;
        }
    }

    // A file like `init.luau` decides what its directory is.
    let is_init = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("init."));
    let parent = path.parent().unwrap_or(base);
    if is_init {
        let holds_server = is_server_in_tree(parent)
            || tree
                .get_ids_at_path(parent)
                .iter()
                .any(|&id| holds_server_folder(tree, id));
        let was_folder = tree.get_ids_at_path(parent).iter().any(|&id| {
            tree.get_instance(id)
                .is_some_and(|instance| instance.class_name() == "Folder")
        });
        // Other changes to the file leave the directory what it was.
        let is_added = vfs.metadata(path).is_ok();
        if holds_server && was_folder == is_added {
            return true;
        }
    }

    if is_dir(path) {
        // It can have been moved here with everything in it.
        server_folder.is_none()
            && any_server_folder(vfs, path, &|folder| {
                !is_server_in_tree(folder) && !is_ignored(folder)
            })
    } else {
        vfs.metadata(path).is_err()
            && tree
                .get_ids_at_path(path)
                .iter()
                .any(|&id| holds_server_folder(tree, id))
    }
}

fn is_server_folder(instance: &InstanceWithMeta) -> bool {
    instance.class_name() == "Folder" && is_server_folder_name(OsStr::new(instance.name()))
}

fn holds_server_folder(tree: &RojoTree, id: Ref) -> bool {
    tree.descendants(id)
        .any(|instance| instance.id() != id && is_server_folder(&instance))
}

/// Whether the predicate holds for a `Server` folder inside of a directory that
/// isn't inside of another one.
fn any_server_folder(vfs: &Vfs, path: &Path, predicate: &dyn Fn(&Path) -> bool) -> bool {
    vfs.read_dir(path).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let entry = entry.path();
            if !vfs.metadata(entry).is_ok_and(|meta| meta.is_dir()) {
                return false;
            }

            if entry.file_name().is_some_and(is_server_folder_name) {
                predicate(entry)
            } else {
                any_server_folder(vfs, entry, predicate)
            }
        })
    })
}

/// Why an instance couldn't be updated.
struct SyncFailure {
    path: PathBuf,
    message: String,

    /// How many times it makes sense to try again.
    max_retries: u32,
}

impl SyncFailure {
    fn new(path: &Path, error: &anyhow::Error) -> Self {
        let io_error = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<io::Error>())
            .map(|error| error.kind());

        Self {
            path: path.to_path_buf(),
            message: format!("{error:#}"),
            max_retries: match io_error {
                // The contents are wrong, and changing them is a new event.
                None | Some(io::ErrorKind::InvalidData) => 0,
                // Most likely something that was deleted while it was read.
                Some(io::ErrorKind::NotFound) => RETRIES_BEFORE_REPORT,
                Some(_) => MAX_RETRIES,
            },
        }
    }
}

/// A path that has to be handled again, because something in it couldn't be
/// read. No event says when it can, for example when antivirus software or a
/// backup is done with a file.
struct Retry {
    count: u32,
    due: Instant,
}

/// What came of a burst of events that is handled together.
#[derive(Default)]
struct Batch {
    applied_patches: Vec<AppliedPatchSet>,

    /// The instances that were snapshotted again since the last of the events,
    /// which makes everything in them up to date.
    up_to_date: HashSet<Ref>,
}

impl Batch {
    /// Whether nothing has to be done for an instance, because it or an
    /// instance around it was already updated or because it's gone.
    fn is_up_to_date(&self, tree: &RojoTree, id: Ref) -> bool {
        let mut current = id;

        while let Some(instance) = tree.get_instance(current) {
            if self.up_to_date.contains(&current) {
                return true;
            }
            current = instance.parent();
        }

        tree.get_instance(id).is_none()
    }
}

impl JobThreadContext {
    /// Computes and applies patches to the DOM for a given file path.
    ///
    /// This function finds the nearest ancestor to the given path that has associated instances
    /// in the tree.
    /// It then computes and applies changes for each affected instance ID and
    /// adds them to the batch.
    fn apply_patches(&mut self, vfs: &Vfs, path: PathBuf, batch: &mut Batch) {
        let mut tree = self.tree.lock().unwrap();
        let retried = self.retries.remove(&path).map_or(0, |retry| retry.count);

        // Find the nearest ancestor to this path that has
        // associated instances in the tree. This helps make sure
        // that we handle additions correctly, especially if we
        // receive events for descendants of a large tree being
        // created all at once.
        let mut current_path = path.as_path();
        let found_ids = loop {
            let ids = tree.get_ids_at_path(current_path);

            log::trace!("Path {} affects IDs {:?}", current_path.display(), ids);

            if !ids.is_empty() {
                break ids.to_vec();
            }

            log::trace!("Trying parent path...");
            match current_path.parent() {
                Some(parent) => current_path = parent,
                None => break Vec::new(),
            }
        };

        // These come first, since they make most of the others up to date.
        let mut affected_ids = ids_to_split_again(&tree, vfs, &path);
        affected_ids.extend(found_ids);

        for id in affected_ids {
            if batch.is_up_to_date(&tree, id) {
                continue;
            }

            match compute_and_apply_changes(&mut tree, vfs, id) {
                Ok(patch) => {
                    batch.up_to_date.insert(id);

                    if !patch.is_empty() {
                        batch.applied_patches.push(patch);
                    }
                }
                Err(failure) => {
                    if retried == failure.max_retries.min(RETRIES_BEFORE_REPORT) {
                        log::error!(
                            "Could not sync {}: {}",
                            failure.path.display(),
                            failure.message
                        );
                        serve_events::sync_error(&failure.path, failure.message);
                    }

                    if retried < failure.max_retries {
                        let delay = FIRST_RETRY_DELAY
                            .saturating_mul(2u32.saturating_pow(retried))
                            .min(MAX_RETRY_DELAY);
                        self.retries.insert(
                            path.clone(),
                            Retry {
                                count: retried + 1,
                                due: Instant::now() + delay,
                            },
                        );
                    }
                }
            }
        }
    }

    fn next_wake_up(&self) -> Option<Instant> {
        self.retries
            .values()
            .map(|retry| retry.due)
            .chain(self.burst.resync_due())
            .min()
    }

    /// Compares the whole tree with the files, for the events that got lost in
    /// a burst of them.
    fn resync_after_burst(&mut self) {
        if self
            .burst
            .resync_due()
            .is_none_or(|due| due > Instant::now())
        {
            return;
        }
        self.burst = Burst::default();

        let root_path = {
            let tree = self.tree.lock().unwrap();
            let root = tree.root();
            let source = root.metadata().instigating_source.as_ref();
            source.map(|source| source.path().to_path_buf())
        };

        if let Some(path) = root_path {
            let vfs = self.vfs.cached();
            let mut batch = Batch::default();
            self.apply_patches(&vfs, path, &mut batch);

            if !batch.applied_patches.is_empty() {
                log::info!("Synced changes that the file watcher missed");
            }
            self.finish_batch(batch);
        }
    }

    fn handle_retries(&mut self) {
        let now = Instant::now();
        let mut paths: Vec<PathBuf> = self
            .retries
            .iter()
            .filter(|(_, retry)| retry.due <= now)
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort();

        let mut batch = Batch::default();
        for path in paths {
            let vfs = self.vfs.cached();
            self.apply_patches(&vfs, path, &mut batch);
        }
        self.finish_batch(batch);
    }

    fn handle_vfs_events(&mut self, events: Vec<VfsEvent>) {
        self.burst.add(&events);

        // Update the VFS immediately with the events.
        for event in &events {
            log::trace!("Vfs event: {:?}", event);
            self.vfs
                .commit_event(event)
                .expect("Error applying VFS change");
        }

        let paths: Vec<PathBuf> = events
            .iter()
            .map(|event| match event {
                VfsEvent::Create(path) | VfsEvent::Write(path) | VfsEvent::Remove(path) => {
                    path.clone()
                }
                _ => PathBuf::new(),
            })
            .collect();

        // The watcher reports asset files relative to the asset directory's
        // canonical path, so they're usually matched without canonicalizing
        // them. That saves opening every changed file, which is slow while
        // antivirus software is still scanning it.
        let mut owned = self.asset_store.handle_fs_changes(&paths);

        let unmatched: Vec<usize> = (0..paths.len())
            .filter(|&index| !owned[index] && !paths[index].as_os_str().is_empty())
            .collect();
        if !unmatched.is_empty() {
            let vfs = self.vfs.cached();
            let canonical: Vec<PathBuf> = unmatched
                .iter()
                .map(|&index| canonicalize_event_path(&vfs, &paths[index]).unwrap_or_default())
                .collect();
            let owned_canonical = self.asset_store.handle_fs_changes(&canonical);
            for (position, &index) in unmatched.iter().enumerate() {
                owned[index] = owned_canonical[position];
            }
        }

        // Everything is read once for all of the events, or a change to many
        // files in one directory would list it for each of them. Whatever
        // changes from here on has an event that is handled later.
        let vfs = self.vfs.cached();
        let mut batch = Batch::default();
        for (event, owned) in events.into_iter().zip(owned) {
            if !owned {
                self.handle_vfs_event(&vfs, event, &mut batch);
            }
        }

        self.finish_batch(batch);
    }

    fn finish_batch(&self, batch: Batch) {
        if !batch.applied_patches.is_empty() {
            // The project file may have gained or lost `$assets` declarations.
            let tree = self.tree.lock().unwrap();
            self.asset_store.refresh_containers(&tree);
        }

        // Notify anyone listening to the message queue about the changes we
        // just made.
        self.message_queue.push_messages(&batch.applied_patches);
    }

    fn handle_vfs_event(&mut self, vfs: &Vfs, event: VfsEvent, batch: &mut Batch) {
        // For a given VFS event, we might have many changes to different parts
        // of the tree. Calculate and apply all of these changes.
        match event {
            VfsEvent::Create(path) | VfsEvent::Write(path) => {
                // By now, the path or the directories it was in can be gone
                // again.
                if let Some(path) = canonicalize_event_path(vfs, &path) {
                    self.apply_patches(vfs, path, batch);
                }
            }
            VfsEvent::Remove(path) => {
                // MemoFS does not track parent removals yet, so we can canonicalize
                // the parent path safely and then append the removed path's file name.
                let parent = path.parent().unwrap();
                let file_name = path.file_name().unwrap();
                if let Some(parent) = canonicalize_event_path(vfs, parent) {
                    self.apply_patches(vfs, parent.join(file_name), batch);
                }
            }
            VfsEvent::Rescan => {}
            _ => {
                log::warn!("Unhandled VFS event: {:?}", event);
            }
        }
    }

    fn handle_tree_event(&self, patch_set: PatchSet) {
        log::trace!("Applying PatchSet from client: {:#?}", patch_set);

        let applied_patch = {
            let mut tree = self.tree.lock().unwrap();

            for &id in &patch_set.removed_instances {
                if let Some(instance) = tree.get_instance(id) {
                    if let Some(instigating_source) = &instance.metadata().instigating_source {
                        match instigating_source {
                            InstigatingSource::Path(path) => {
                                if let Err(err) = fs::remove_file(path) {
                                    log::error!(
                                        "Failed to remove file {}: {}",
                                        path.display(),
                                        err
                                    );
                                }
                            }
                            InstigatingSource::ProjectNode { .. } => {
                                log::warn!(
                                    "Cannot remove instance {:?}, it's from a project file",
                                    id
                                );
                            }
                        }
                    } else {
                        // TODO
                        log::warn!(
                            "Cannot remove instance {:?}, it is not an instigating source.",
                            id
                        );
                    }
                } else {
                    log::warn!("Cannot remove instance {:?}, it does not exist.", id);
                }
            }

            for update in &patch_set.updated_instances {
                let id = update.id;

                if let Some(instance) = tree.get_instance(id) {
                    if update.changed_name.is_some() {
                        log::warn!("Cannot rename instances yet.");
                    }

                    if update.changed_class_name.is_some() {
                        log::warn!("Cannot change ClassName yet.");
                    }

                    if update.changed_metadata.is_some() {
                        log::warn!("Cannot change metadata yet.");
                    }

                    for (key, changed_value) in &update.changed_properties {
                        if key == "Source" {
                            if let Some(instigating_source) =
                                &instance.metadata().instigating_source
                            {
                                match instigating_source {
                                    InstigatingSource::Path(path) if !is_script_file(path) => {
                                        log::warn!(
                                            "Cannot write the source of instance {:?} to {}, because that is not a Lua file.",
                                            id,
                                            path.display()
                                        );
                                    }
                                    InstigatingSource::Path(path) => {
                                        if let Some(Variant::String(value)) = changed_value {
                                            if let Err(err) = fs::write(path, value) {
                                                log::error!(
                                                    "Failed to write file {}: {}",
                                                    path.display(),
                                                    err
                                                );
                                            }
                                        } else {
                                            log::warn!("Cannot change Source to non-string value.");
                                        }
                                    }
                                    InstigatingSource::ProjectNode { .. } => {
                                        log::warn!(
                                            "Cannot remove instance {:?}, it's from a project file",
                                            id
                                        );
                                    }
                                }
                            } else {
                                log::warn!(
                                    "Cannot update instance {:?}, it is not an instigating source.",
                                    id
                                );
                            }
                        } else {
                            log::warn!("Cannot change properties besides BaseScript.Source.");
                        }
                    }
                } else {
                    log::warn!("Cannot update instance {:?}, it does not exist.", id);
                }
            }

            apply_patch_set(&mut tree, patch_set)
        };

        if !applied_patch.is_empty() {
            self.message_queue.push_messages(&[applied_patch]);
        }
    }
}

fn compute_and_apply_changes(
    tree: &mut RojoTree,
    vfs: &Vfs,
    id: Ref,
) -> Result<AppliedPatchSet, SyncFailure> {
    let metadata = tree
        .get_metadata(id)
        .expect("metadata missing for instance present in tree");

    let instigating_source = match &metadata.instigating_source {
        Some(path) => path,
        None => {
            log::error!(
                "Instance {:?} did not have an instigating source, but was considered for an update.",
                id
            );
            log::error!("This is a bug. Please file an issue!");
            return Ok(AppliedPatchSet::new());
        }
    };

    // How we process a file change event depends on what created this
    // file/folder in the first place.
    let applied_patch_set = match instigating_source {
        InstigatingSource::Path(path) => match vfs.metadata(path).with_not_found() {
            Ok(Some(_)) => {
                // Our instance was previously created from a path and that
                // path still exists. We can generate a snapshot starting at
                // that path and use it as the source for our patch.

                let snapshot = snapshot_from_vfs(&metadata.context, vfs, path)
                    .map_err(|err| SyncFailure::new(path, &err))?;
                serve_events::sync_ok(path);

                let patch_set = compute_patch_set(snapshot, tree, id);
                apply_patch_set(tree, patch_set)
            }
            Ok(None) if id == tree.get_root_id() => {
                // There is no tree without its root. The project file is most
                // likely being replaced by something that deletes it first, and
                // it isn't watched anymore once it's gone.
                return Err(SyncFailure {
                    path: path.clone(),
                    message: "the project file is gone".to_owned(),
                    max_retries: u32::MAX,
                });
            }
            Ok(None) => {
                // Our instance was previously created from a path, but that
                // path no longer exists.
                //
                // We associate deleting the instigating file for an
                // instance with deleting that instance.

                // Whatever was wrong with it went away with it.
                serve_events::sync_ok(path);

                let mut patch_set = PatchSet::new();
                patch_set.removed_instances.push(id);

                apply_patch_set(tree, patch_set)
            }
            Err(err) => return Err(SyncFailure::new(path, &err.into())),
        },

        InstigatingSource::ProjectNode {
            path,
            name,
            node,
            parent_class,
        } => {
            // This instance is the direct subject of a project node. Since
            // there might be information associated with our instance from
            // the project file, we snapshot the entire project node again.

            let snapshot_result = snapshot_project_node(
                &metadata.context,
                path,
                name,
                node,
                vfs,
                parent_class.as_ref().map(|name| name.as_str()),
            );

            let snapshot = snapshot_result.map_err(|err| SyncFailure::new(path, &err))?;
            serve_events::sync_ok(path);

            let patch_set = compute_patch_set(snapshot, tree, id);
            apply_patch_set(tree, patch_set)
        }
    };

    Ok(applied_patch_set)
}

#[cfg(test)]
mod test {
    use super::*;

    use memofs::{InMemoryFs, VfsSnapshot};

    use crate::serve_session::ServeSession;

    /// A `Server` folder that is ignored holds no instances, which has to be
    /// told apart from one that was just added.
    #[test]
    fn ignored_server_folders_split_nothing() {
        let file = || VfsSnapshot::file("");
        let mut imfs = InMemoryFs::new();
        imfs.load_snapshot(
            "/game",
            VfsSnapshot::dir([
                (
                    "default.project.json",
                    VfsSnapshot::file(
                        r#"{
                            "name": "test",
                            "globIgnorePaths": ["**/by-project/Server"],
                            "tree": {
                                "$className": "Folder",
                                "shared": { "$path": "src", "$realm": "shared" },
                                "server": { "$path": "src", "$realm": "server" }
                            }
                        }"#,
                    ),
                ),
                (
                    "src",
                    VfsSnapshot::dir([(
                        "package",
                        VfsSnapshot::dir([
                            (
                                "default.project.json",
                                VfsSnapshot::file(
                                    r#"{
                                        "name": "package",
                                        "globIgnorePaths": [
                                            "**/by-package/Server",
                                            "!**/kept/by-project/Server"
                                        ],
                                        "tree": { "$path": "lib" }
                                    }"#,
                                ),
                            ),
                            (
                                "lib",
                                VfsSnapshot::dir([
                                    ("Server", VfsSnapshot::dir([("a.luau", file())])),
                                    ("shared.luau", file()),
                                    (
                                        "by-project",
                                        VfsSnapshot::dir([(
                                            "Server",
                                            VfsSnapshot::dir([("b.luau", file())]),
                                        )]),
                                    ),
                                    (
                                        "by-package",
                                        VfsSnapshot::dir([(
                                            "Server",
                                            VfsSnapshot::dir([("c.luau", file())]),
                                        )]),
                                    ),
                                ]),
                            ),
                        ]),
                    )]),
                ),
            ]),
        )
        .unwrap();

        let session = ServeSession::new(Vfs::new(imfs.clone()), Path::new("/game")).unwrap();
        let splits_again = |path: &str| {
            let path = Path::new("/game/src/package/lib").join(path);
            !ids_to_split_again(&session.tree(), session.vfs(), &path).is_empty()
        };

        assert!(!splits_again("Server/a.luau"));
        assert!(!splits_again("by-project/Server/b.luau"));
        assert!(!splits_again("by-package/Server/c.luau"));

        // The package makes an exception for the second one.
        for path in ["added/Server", "kept/by-project/Server"] {
            imfs.load_snapshot(
                Path::new("/game/src/package/lib").join(path),
                VfsSnapshot::dir([("d.luau", file())]),
            )
            .unwrap();
            assert!(splits_again(&format!("{path}/d.luau")), "{path}");
        }
    }
}
