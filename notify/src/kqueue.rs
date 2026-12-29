//! Watcher implementation for the kqueue API
//!
//! The kqueue() system call provides a generic method of notifying the user
//! when an event happens or a condition holds, based on the results of small
//! pieces of kernel code termed filters.

use super::event::*;
use super::{
    Config, Error, ErrorKind, EventHandler, EventKindMask, RecursiveMode, Result, WatchedPath,
    Watcher,
};
use crate::paths::{WatchPath, absolute_path};
use crate::walk::{
    WalkFailure,
    recursive::{
        WalkRoots, WatchMetadata as Watch, preserved_watch_roots, recursive_user_watch_ancestor,
        subtree, update_watch_user_data, watch_removal_paths,
    },
};
use crate::{Receiver, Sender, unbounded};
use kqueue::{EventData, EventFilter, FilterFlag, Ident};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use walkdir::WalkDir;

const KQUEUE: mio::Token = mio::Token(0);
const MESSAGE: mio::Token = mio::Token(1);

// The EventLoop will set up a mio::Poll and use it to wait for the following:
//
// -  messages telling it what to do
//
// -  events telling it that something has happened on one of the watched files.
struct EventLoop {
    running: bool,
    poll: mio::Poll,
    event_loop_waker: Arc<mio::Waker>,
    event_loop_tx: Sender<EventLoopMsg>,
    event_loop_rx: Receiver<EventLoopMsg>,
    kqueue: kqueue::Watcher,
    event_handler: Box<dyn EventHandler>,
    watches: HashMap<PathBuf, Watch>,
    /// The paths in `watches`, ordered so that removing a directory finds the watches below it
    /// without scanning every watch.
    watch_paths: BTreeSet<PathBuf>,
    /// Entries of recursively watched directories that exist, but could not be watched, such as
    /// unreadable files and special files. They are not reported as created again when something
    /// else changes in their directory.
    unwatched: BTreeSet<PathBuf>,
    /// The watches that are not registered yet, in the order they were added, and the device and
    /// inode of what was there when they were.
    unregistered: Vec<(PathBuf, (u64, u64))>,
    follow_symlinks: bool,
    event_kinds: EventKindMask,
}

/// Watcher implementation based on inotify
#[derive(Debug)]
pub struct KqueueWatcher {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
}

enum EventLoopMsg {
    AddWatch(WatchPath, RecursiveMode, Sender<Result<()>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    GetWatchedPaths(Sender<Vec<WatchedPath>>),
    Shutdown,
}

/// Errors from one watch request or event batch. Failed paths are retried in later batches.
#[derive(Default)]
struct WatchErrors {
    reported: HashSet<PathBuf>,
    errors: Vec<Error>,
}

impl WatchErrors {
    fn handle(&mut self, error: Error, absolute: Option<&Path>, is_user_watch: bool) -> Result<()> {
        if is_user_watch {
            return Err(error);
        }
        // The directory of this entry can have been replaced by a file since it was read.
        if matches!(&error.kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::NotADirectory)
            && absolute.is_some_and(is_gone)
        {
            return Ok(());
        }
        match WalkFailure::of(&error.kind) {
            WalkFailure::Skip => {}
            WalkFailure::Report => {
                if absolute.is_none_or(|path| self.reported.insert(path.to_path_buf())) {
                    self.errors.push(error);
                }
            }
            // A previous error for this path must not hide a watch limit failure.
            WalkFailure::Abort => return Err(error),
        }
        Ok(())
    }
}

impl EventLoop {
    pub fn new(
        kqueue: kqueue::Watcher,
        event_handler: Box<dyn EventHandler>,
        follow_symlinks: bool,
        event_kinds: EventKindMask,
    ) -> Result<Self> {
        let (event_loop_tx, event_loop_rx) = unbounded::<EventLoopMsg>();
        let poll = mio::Poll::new()?;

        let event_loop_waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGE)?);

        let kqueue_fd = kqueue.as_raw_fd();
        let mut evented_kqueue = mio::unix::SourceFd(&kqueue_fd);
        poll.registry()
            .register(&mut evented_kqueue, KQUEUE, mio::Interest::READABLE)?;

        let event_loop = EventLoop {
            running: true,
            poll,
            event_loop_waker,
            event_loop_tx,
            event_loop_rx,
            kqueue,
            event_handler,
            watches: HashMap::new(),
            watch_paths: BTreeSet::new(),
            unwatched: BTreeSet::new(),
            unregistered: Vec::new(),
            follow_symlinks,
            event_kinds,
        };
        Ok(event_loop)
    }

    // Run the event loop.
    pub fn run(self) -> Result<()> {
        thread::Builder::new()
            .name("notify-rs kqueue loop".to_string())
            .spawn(|| self.event_loop_thread())?;
        Ok(())
    }

    fn event_loop_thread(mut self) {
        let mut events = mio::Events::with_capacity(16);
        loop {
            // Wait for something to happen.
            match self.poll.poll(&mut events, None) {
                Err(ref e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {
                    // System call was interrupted, we will retry
                    // TODO: Not covered by tests (to reproduce likely need to setup signal handlers)
                }
                Err(e) => panic!("poll failed: {e}"),
                Ok(()) => {}
            }

            // Process whatever happened.
            for event in &events {
                self.handle_event(event);
            }

            // Stop, if we're done.
            if !self.running {
                break;
            }
        }
    }

    // Handle a single event.
    fn handle_event(&mut self, event: &mio::event::Event) {
        match event.token() {
            MESSAGE => {
                // The channel is readable - handle messages.
                self.handle_messages()
            }
            KQUEUE => {
                // inotify has something to tell us.
                self.handle_kqueue()
            }
            _ => unreachable!(),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.event_loop_rx.try_recv() {
            match msg {
                EventLoopMsg::AddWatch(path, recursive_mode, tx) => {
                    // The watch of a renamed or removed file ends when its event is handled.
                    // Handle the pending events first: a watch that is about to end would
                    // otherwise make the request skip the file that its path names now.
                    self.handle_kqueue();
                    let _ = tx.send(self.add_watch(path, recursive_mode.is_recursive(), true));
                }
                EventLoopMsg::RemoveWatch(path, tx) => {
                    let _ = tx.send(self.unwatch(path));
                }
                EventLoopMsg::GetWatchedPaths(tx) => {
                    let _ = tx.send(
                        self.watches
                            .iter()
                            .filter(|(_path, watch)| watch.is_user_watch)
                            .map(|(_path, watch)| {
                                WatchedPath::new(
                                    watch.reported_path.clone(),
                                    if watch.user_is_recursive {
                                        RecursiveMode::Recursive
                                    } else {
                                        RecursiveMode::NonRecursive
                                    },
                                )
                            })
                            .collect(),
                    );
                }
                EventLoopMsg::Shutdown => {
                    self.running = false;
                    break;
                }
            }
        }
    }

    fn handle_kqueue(&mut self) {
        let mut remove_watches = Vec::new();
        let mut events = Vec::new();
        // The event of each is replaced by the creation of its new entries, if there are any.
        let mut directory_writes = Vec::new();
        let mut errors = WatchErrors::default();

        while let Some(event) = self.kqueue.poll(None) {
            log::trace!("kqueue event: {event:?}");

            match event {
                kqueue::Event {
                    data: EventData::Vnode(data),
                    ident: Ident::Filename(_, path),
                } => {
                    let path = PathBuf::from(path);
                    let watch = self.watches.get(&path);
                    let event_path = watch
                        .map(|watch| watch.reported_path.clone())
                        .unwrap_or_else(|| path.clone());
                    let mut event = match data {
                        // kqueue does not report the deleted entry's type, and watches
                        // do not retain it, so removals use RemoveKind::Any.
                        kqueue::Vnode::Delete => {
                            remove_watches.push((path.clone(), true));
                            Event::new(EventKind::Remove(RemoveKind::Any)).add_path(event_path)
                        }

                        // A write to a recursively watched directory may mean that a new file
                        // was created in it. Non-recursive directory watches do not track
                        // children, so guessing from read_dir would be unreliable.
                        // Non-recursive watches report the directory's data change instead.
                        // Context: https://github.com/notify-rs/notify/issues/644
                        kqueue::Vnode::Write
                            if watch.is_some_and(|watch| watch.is_recursive) && path.is_dir() =>
                        {
                            let user_data = watch.and_then(|watch| watch.user_data);
                            let mut event =
                                Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                                    .add_path(event_path.clone());
                            if let Some(user_data) = user_data {
                                event = event.set_user_data(user_data);
                            }
                            let dir = WatchPath::from_parts(path, event_path, user_data);
                            directory_writes.push((dir, event));
                            continue;
                        }

                        // data was written to this file
                        kqueue::Vnode::Write => {
                            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                                .add_path(event_path)
                        }

                        /*
                        Extend and Truncate are just different names for the same
                        operation, extend is only used on FreeBSD, truncate everywhere
                        else
                        */
                        kqueue::Vnode::Extend | kqueue::Vnode::Truncate => {
                            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Size)))
                                .add_path(event_path)
                        }

                        /*
                        this kevent has the same problem as the delete kevent. The
                        only way i can think of providing "better" event with more
                        information is to do the diff our self, while this maybe do
                        able of delete. In this case it would somewhat expensive to
                        keep track and compare ever peace of metadata for every file
                        */
                        kqueue::Vnode::Attrib => {
                            Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)))
                                .add_path(event_path)
                        }

                        // The link count changed, for example because a subdirectory was created
                        // or removed. mkdir, rmdir and rename also post NOTE_WRITE on the
                        // directory. The NOTE_WRITE handler adds watches for the new entries.
                        kqueue::Vnode::Link => {
                            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(event_path)
                        }

                        // Kqueue not provide us with the information necessary to provide
                        // the new file name to the event.
                        kqueue::Vnode::Rename => {
                            remove_watches.push((path.clone(), true));
                            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                                .add_path(event_path)
                        }

                        // Access to the file was revoked via revoke(2) or the underlying file system was unmounted.
                        kqueue::Vnode::Revoke => {
                            remove_watches.push((path.clone(), true));
                            Event::new(EventKind::Remove(RemoveKind::Any)).add_path(event_path)
                        }

                        // On different BSD variants, different extra events may be present
                        #[allow(unreachable_patterns)]
                        _ => Event::new(EventKind::Other),
                    };
                    if let Some(user_data) = watch.and_then(|watch| watch.user_data) {
                        event = event.set_user_data(user_data);
                    }
                    events.push(event);
                }
                // as we don't add any other EVFILTER to kqueue we should never get here
                kqueue::Event { ident: _, data: _ } => unreachable!(),
            }
        }

        for (path, remove_recursive) in remove_watches {
            self.remove_watch(path, remove_recursive).ok();
        }

        // Until the removals above run, an entry that was removed and created again under the
        // same name still has the watch of the removed entry. A scan before the removals would
        // skip the new entry.
        let mut scanned = HashSet::new();
        let mut abort_additions = false;
        for (dir, event) in directory_writes {
            if abort_additions {
                events.push(event);
                continue;
            }
            // If the directory's watch was removed above, for example because the directory was
            // moved away, the path now names a different directory or nothing.
            if !self.watches.contains_key(&dir.absolute) || !scanned.insert(dir.absolute.clone()) {
                continue;
            }
            // A scan finds what is there now. It is reported after the other events, which can
            // include the removal of an earlier entry with the same name.
            // If this fails, the error is reported instead.
            if let Ok(changes) = self.add_new_entries(dir, &mut errors, &mut abort_additions) {
                let has_new = changes.iter().any(|change| change.kind.is_create());
                events.extend(changes);
                if !has_new {
                    events.push(event);
                }
            }
        }

        // Apply recursive watch changes before reporting the events that caused them. Event
        // handlers may react to a newly created directory immediately; once its create event is
        // delivered, changes made by that handler must be covered by the new directory watch.
        for error in errors.errors {
            self.event_handler.handle_event(Err(error));
        }
        // Errors always pass through, events only if they match the mask.
        for event in events {
            if self.event_kinds.matches(&event.kind) {
                self.event_handler.handle_event(Ok(event));
            }
        }
    }

    /// Watches the new entries of a directory and everything in them, and returns their creation,
    /// and the removal of entries that had no watch to report it.
    ///
    /// Fails if the directory cannot be read. Once the watch limit is reached, `abort` is set, and
    /// the entries that are already found are reported without being watched.
    fn add_new_entries(
        &mut self,
        dir: WatchPath,
        errors: &mut WatchErrors,
        abort: &mut bool,
    ) -> std::result::Result<Vec<Event>, ()> {
        let mut changes = Vec::new();
        let mut is_changed_dir = true;
        let mut dirs = vec![dir];
        let mut entries = Vec::new();
        // Entries that were already reported, but are only watched now.
        let mut known = HashSet::new();
        while !*abort && (!dirs.is_empty() || !entries.is_empty()) {
            for dir in std::mem::take(&mut dirs) {
                match self.untracked_entries(&dir, !is_changed_dir, errors) {
                    Ok(Some((untracked, gone))) => {
                        entries.extend(untracked);
                        changes.extend(
                            gone.into_iter().map(|entry| {
                                entry_event(EventKind::Remove(RemoveKind::Any), &entry)
                            }),
                        );
                    }
                    Ok(None) if is_changed_dir => return Err(()),
                    Ok(None) => {}
                    Err(err) => {
                        errors.errors.push(err);
                        *abort = true;
                        break;
                    }
                }
            }
            let mut found = Vec::new();
            for entry in std::mem::take(&mut entries) {
                // Another walk can have added it already.
                if self.watches.contains_key(&entry.absolute) {
                    continue;
                }
                if self.unwatched.contains(&entry.absolute) {
                    if !is_changed_dir {
                        // This batch has just tried to watch it.
                        continue;
                    }
                    known.insert(entry.absolute.clone());
                }
                if !*abort
                    && let Err(err) = self.add_watch_entries(entry.clone(), true, false, errors)
                {
                    errors.errors.push(err);
                    *abort = true;
                }
                self.note_unwatched(&entry.absolute);
                if !self.watches.contains_key(&entry.absolute)
                    && !self.unwatched.contains(&entry.absolute)
                {
                    // It was gone before it could be watched. If there is something of that name
                    // again, the directory has another write.
                    if known.remove(&entry.absolute) {
                        changes.push(entry_event(EventKind::Remove(RemoveKind::Any), &entry));
                    }
                    continue;
                }
                found.push(entry.clone());
                let below = self.descendants(&entry.absolute);
                found.extend(
                    below
                        .filter(|(_, watch)| !watch.is_user_watch)
                        .map(|(path, watch)| watch_path(path, watch)),
                );
                let below = subtree(&self.unwatched, &entry.absolute);
                found.extend(
                    below
                        .filter(|path| **path != entry.absolute)
                        .map(|path| entry.child(path.clone())),
                );
            }
            is_changed_dir = false;

            // Registration passes every watch to the kernel, so do it once for all of them,
            // including any that were added before a walk failed.
            if !self.unregistered.is_empty() {
                match self.register_watches() {
                    Ok(replaced) => entries = replaced,
                    Err(err) => errors.errors.push(err),
                }
            }

            for entry in found {
                // What replaced it is added and reported in the next round, if it's still there.
                if entries
                    .iter()
                    .any(|replaced| entry.absolute.starts_with(&replaced.absolute))
                {
                    continue;
                }
                // A watch that is registered after its entry was removed never reports that.
                if is_gone(&entry.absolute) {
                    self.unwatched.remove(&entry.absolute);
                    if known.remove(&entry.absolute) {
                        changes.push(entry_event(EventKind::Remove(RemoveKind::Any), &entry));
                    }
                    if self.watches.contains_key(&entry.absolute) {
                        self.remove_watch(entry.absolute, true).ok();
                    }
                    continue;
                }
                if !known.contains(&entry.absolute) {
                    let kind = if entry.absolute.is_dir() {
                        CreateKind::Folder
                    } else if entry.absolute.is_file() {
                        CreateKind::File
                    } else {
                        CreateKind::Other
                    };
                    changes.push(entry_event(EventKind::Create(kind), &entry));
                }
                // Entries that were created after this directory was read, but before its watch
                // was registered, are only found by reading it again.
                if self
                    .watches
                    .get(&entry.absolute)
                    .is_some_and(|watch| watch.is_recursive)
                {
                    dirs.push(entry);
                }
            }
        }
        Ok(changes)
    }

    /// Registers the watches that were added, and returns the entries that have to be added again.
    ///
    /// Adding a watch opens the path, but nothing is reported about it until it is registered. If
    /// something else has the path by then, the watch is on the wrong file, and no event would ever
    /// tell. Such watches are removed here. The file they opened cannot have been deleted for good
    /// before that, so nothing else can have its inode.
    fn register_watches(&mut self) -> Result<Vec<WatchPath>> {
        let added = std::mem::take(&mut self.unregistered);
        self.kqueue.watch().map_err(map_kqueue_io_error)?;
        let mut replaced = Vec::new();
        for (path, id) in added {
            // Removing the watch of a directory has removed those of its entries.
            let Some(watch) = self.watches.get(&path) else {
                continue;
            };
            if watch.is_user_watch {
                continue;
            }
            let is_same = match self.entry_metadata(&path) {
                // The entry can also have been replaced after a walk saw that it's a directory, or
                // that it isn't, and before it was opened.
                Ok((metadata, is_dir)) => file_id(&metadata) == id && watch.is_recursive == is_dir,
                Err(err) => !is_gone_error(&err),
            };
            if !is_same {
                replaced.push(watch_path(&path, watch));
                self.remove_watch(path, true).ok();
            }
        }
        Ok(replaced)
    }

    /// The metadata of what an entry leads to, and whether a walk enters it.
    fn entry_metadata(&self, path: &Path) -> io::Result<(std::fs::Metadata, bool)> {
        let entry = std::fs::symlink_metadata(path)?;
        if entry.is_symlink() {
            let target = metadata(path)?;
            let is_entered = self.follow_symlinks && target.is_dir();
            return Ok((target, is_entered));
        }
        let is_dir = entry.is_dir();
        Ok((entry, is_dir))
    }

    /// Remembers whether an entry of a recursively watched directory could not be watched.
    fn note_unwatched(&mut self, path: &Path) {
        if self.watches.contains_key(path) || std::fs::symlink_metadata(path).is_err() {
            self.unwatched.remove(path);
        } else {
            self.unwatched.insert(path.to_path_buf());
        }
    }

    /// The entries of a directory that have no watch, and those that could not be watched and are
    /// gone, or `None` if it cannot be read.
    ///
    /// If the directory is new, it's not an error that something else has replaced it: its watch
    /// reports that next.
    fn untracked_entries(
        &mut self,
        dir: &WatchPath,
        is_new: bool,
        errors: &mut WatchErrors,
    ) -> Result<Option<(Vec<WatchPath>, Vec<WatchPath>)>> {
        let entries = match std::fs::read_dir(&dir.absolute) {
            Ok(entries) => entries,
            Err(err) if is_new && err.kind() == io::ErrorKind::NotADirectory => return Ok(None),
            Err(err) => {
                errors.handle(
                    map_kqueue_io_error(err)
                        .add_path(dir.requested.clone())
                        .set_user_data_opt(dir.user_data),
                    Some(&dir.absolute),
                    false,
                )?;
                return Ok(None);
            }
        };
        let mut paths = Vec::new();
        let mut gone: HashSet<_> = subtree(&self.unwatched, &dir.absolute)
            .filter(|path| path.parent().is_some_and(|parent| parent == dir.absolute))
            .cloned()
            .collect();
        for entry in entries {
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    gone.remove(&path);
                    if !self.watches.contains_key(&path) {
                        let user_data = recursive_user_watch_ancestor(&path, |ancestor| {
                            self.watches.get(ancestor)
                        })
                        .and_then(|root| root.user_data);
                        // Keep the parent's spelling even when a different ancestor owns
                        // the recursive watch.
                        let mut child = dir.child(path);
                        child.user_data = user_data;
                        paths.push(child);
                    }
                }
                Err(err) => {
                    // The parent is known, but not which entry failed. Do not deduplicate these.
                    errors.handle(
                        map_kqueue_io_error(err)
                            .add_path(dir.requested.clone())
                            .set_user_data_opt(dir.user_data),
                        None,
                        false,
                    )?;
                }
            }
        }
        self.unwatched.retain(|path| !gone.contains(path));
        let gone = gone.into_iter().map(|path| dir.child(path)).collect();
        Ok(Some((paths, gone)))
    }

    fn add_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
    ) -> Result<()> {
        let mut errors = WatchErrors::default();
        let mut result = self.add_watch_entries(path, is_recursive, is_user_watch, &mut errors);
        // Register the watches that were added even if adding failed partway. A watch that is in
        // `self.watches` but not registered never reports the deletion of its path, so it would
        // never be removed.
        let mut registration = Ok(());
        if !matches!(result, Ok(false)) {
            loop {
                let replaced = match self.register_watches() {
                    Ok(replaced) => replaced,
                    Err(err) => {
                        registration = Err(err);
                        break;
                    }
                };
                if replaced.is_empty() || result.is_err() {
                    break;
                }
                for entry in replaced {
                    if let Err(err) = self.add_watch_entries(entry, true, false, &mut errors) {
                        result = Err(err);
                        break;
                    }
                }
            }
        }
        for error in errors.errors {
            self.event_handler.handle_event(Err(error));
        }
        registration.and(result.map(|_| ()))
    }

    /// Returns whether the caller needs to register the watches with kqueue.
    /// Errors may leave partial additions that also need registration.
    fn add_watch_entries(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<bool> {
        let user_data =
            Watch::user_data_for(&path, is_user_watch, self.watches.get(&path.absolute));
        let path_is_dir = match metadata(&path.absolute) {
            Ok(metadata) => metadata.is_dir(),
            Err(err) => {
                return errors
                    .handle(
                        map_kqueue_io_error(err)
                            .add_path(path.requested)
                            .set_user_data_opt(user_data),
                        Some(&path.absolute),
                        is_user_watch,
                    )
                    .map(|()| false);
            }
        };
        let requested_is_recursive = is_recursive && path_is_dir;
        // Registration passes every watch to the kernel again, so only a new descriptor asks for
        // it. A path that is already watched keeps its descriptor and adds no entry.
        let mut watch_count = self.watches.len();
        if is_user_watch
            && let Some(watch) = self
                .watches
                .get(&path.absolute)
                .filter(|watch| watch.is_user_watch)
        {
            if watch.user_is_recursive == requested_is_recursive
                && watch.reported_path == path.requested
            {
                // The same request again keeps the watches, and the walk below adds the
                // entries that an earlier walk could not watch.
                if watch.user_data != path.user_data {
                    let preserved_roots =
                        preserved_watch_roots(&path.absolute, false, self.watches.iter());
                    update_watch_user_data(
                        &path.absolute,
                        requested_is_recursive,
                        path.user_data,
                        &preserved_roots,
                        self.watches.iter_mut(),
                    );
                }
            } else {
                // Rewatching an explicit user watch replaces its requested mode and reported
                // path instead of merging with the previous metadata. If the current entry
                // also carries recursive coverage from an ancestor, remember that ancestor
                // before removal so we can rebuild that inherited coverage below.
                let inherited_recursive_root =
                    if !requested_is_recursive && path_is_dir && watch.is_recursive {
                        recursive_user_watch_ancestor(&path.absolute, |ancestor| {
                            self.watches.get(ancestor)
                        })
                    } else {
                        None
                    };
                let replaced_path = walked_path(&path.absolute);
                self.remove_watch(replaced_path.clone(), false)?;
                // The watches that are added again below have new descriptors.
                watch_count = self.watches.len();

                if let Some(ancestor) = inherited_recursive_root {
                    // Removing a directory watch removes its recursively inherited children
                    // too. Re-add them as non-user watches so the ancestor recursive watch
                    // still covers this subtree after the user watch is replaced.
                    self.add_recursive_watch(ancestor.child(replaced_path), false, errors)?;
                }
            }
        }

        // If the watch is not recursive, or if we determine (by stat'ing the path to get its
        // metadata) that the watched path is not a directory, add a single path watch.
        if !requested_is_recursive {
            let absolute = path.absolute.clone();
            if let Err(err) = self.add_single_watch(path, false, is_user_watch) {
                errors.handle(err, Some(&absolute), is_user_watch)?;
            }
        } else {
            self.add_recursive_watch(path, is_user_watch, errors)?;
        }

        Ok(self.watches.len() > watch_count)
    }

    fn add_recursive_watch(
        &mut self,
        root: WatchPath,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<()> {
        // Only the path that a user asked for is always entered. A walk that continues a recursive
        // watch above `root` watches a link there, and enters it only when it follows links.
        let mut walk = WalkDir::new(&root.absolute)
            .follow_links(self.follow_symlinks)
            .follow_root_links(is_user_watch)
            .into_iter();
        let mut roots = WalkRoots::new(root);
        while let Some(entry) = walk.next() {
            if self.add_walk_entry(entry, &mut roots, is_user_watch, errors)? {
                walk.skip_current_dir();
            }
        }
        Ok(())
    }

    /// Add one walk entry, returning whether to skip its directory after a failed registration.
    fn add_walk_entry(
        &mut self,
        entry: walkdir::Result<walkdir::DirEntry>,
        roots: &mut WalkRoots,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<bool> {
        let (depth, absolute, result, is_dir) = match entry {
            Ok(entry) => {
                let depth = entry.depth();
                let is_dir = entry.file_type().is_dir();
                let absolute = entry.into_path();
                let path = roots.entry(absolute.clone(), self.watches.get(&absolute));
                // The watch records whether the walk enters the path: a directory, a link that
                // the walk follows, or the path that a user asked for. Later decisions rely on
                // the record, because the path can become unreadable.
                let is_entered = is_dir || (is_user_watch && depth == 0);
                let result = self.add_single_watch(path, is_entered, is_user_watch && depth == 0);
                (depth, Some(absolute), result, is_dir)
            }
            Err(err) => {
                let depth = err.depth();
                let absolute = err.path().map(Path::to_path_buf);
                let path = absolute
                    .as_ref()
                    .map(|path| roots.entry(path.clone(), self.watches.get(path)));
                let user_data = path.as_ref().and_then(|path| {
                    Watch::user_data_for(
                        path,
                        is_user_watch && depth == 0,
                        self.watches.get(&path.absolute),
                    )
                });
                let error = map_walkdir_error(err)
                    .set_paths(path.into_iter().map(|path| path.requested).collect())
                    .set_user_data_opt(user_data);
                (depth, absolute, Err(error), false)
            }
        };
        let skip_directory = is_dir && result.is_err();
        if let Some(path) = &absolute
            && !(is_user_watch && depth == 0)
        {
            self.note_unwatched(path);
        }
        if let Err(err) = result {
            // An entry that is not the directory it was a moment ago has been replaced, which is
            // noticed when its watch is registered.
            if !(is_user_watch && depth == 0)
                && matches!(&err.kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::NotADirectory)
            {
                return Ok(skip_directory);
            }
            // WalkDir can yield the root and then a depth-zero error from reading it.
            errors.handle(err, absolute.as_deref(), is_user_watch && depth == 0)?;
        }
        Ok(skip_directory)
    }

    /// Adds a single watch to the kqueue.
    ///
    /// The caller of this function must call `register_watches` afterwards to register the new watch.
    fn add_single_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
    ) -> Result<()> {
        let existing_watch = self.watches.get(&path.absolute);
        let user_data = Watch::user_data_for(&path, is_user_watch, existing_watch);
        // add_filename opens the path for reading, which can block on a FIFO. Check the
        // target type, including through symlinks, before either watch-addition path opens it.
        let metadata = metadata(&path.absolute).map_err(|err| {
            map_kqueue_io_error(err)
                .add_path(path.requested.clone())
                .set_user_data_opt(user_data)
        })?;
        let file_type = metadata.file_type();
        if !file_type.is_file() && !file_type.is_dir() {
            if is_user_watch {
                return Err(Error::io(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "kqueue only supports watching regular files and directories",
                ))
                .add_path(path.requested)
                .set_user_data_opt(user_data));
            }
            log::debug!(
                "skipping kqueue watch for special file: {}",
                path.absolute.display()
            );
            return Ok(());
        }

        let event_filter = EventFilter::EVFILT_VNODE;
        let filter_flags = FilterFlag::NOTE_DELETE
            | FilterFlag::NOTE_WRITE
            | FilterFlag::NOTE_EXTEND
            | FilterFlag::NOTE_ATTRIB
            | FilterFlag::NOTE_LINK
            | FilterFlag::NOTE_RENAME
            | FilterFlag::NOTE_REVOKE;

        // A watched path keeps its descriptor. `add_filename` would open the path again and close
        // the old descriptor, which drops its pending events, and the new descriptor reports
        // nothing until the caller registers it.
        if existing_watch.is_none() {
            log::trace!("adding kqueue watch: {}", path.absolute.display());

            self.kqueue
                .add_filename(&path.absolute, event_filter, filter_flags)
                .map_err(|e| {
                    map_kqueue_io_error(e)
                        .add_path(path.requested.clone())
                        .set_user_data_opt(user_data)
                })?;
            self.unregistered
                .push((path.absolute.clone(), file_id(&metadata)));
        }
        let watch = Watch::new(&path, is_recursive, is_user_watch, existing_watch);
        self.watch_paths.insert(path.absolute.clone());
        self.watches.insert(path.absolute, watch);

        Ok(())
    }

    /// Removes the user watch of `path`.
    ///
    /// A recursive watch above `path` covers it again, as it did before the user watched `path`.
    fn unwatch(&mut self, path: PathBuf) -> Result<()> {
        if !self
            .watches
            .get(&path)
            .is_some_and(|watch| watch.is_user_watch)
        {
            // A watch that a recursive walk added is part of the recursive watch above it.
            return Err(Error::watch_not_found().add_path(path));
        }
        // A recursive watch covers `path` when its walk entered the parent, as it does for a new
        // entry.
        let root = path
            .parent()
            .and_then(|parent| self.watches.get(parent))
            .filter(|parent| parent.is_recursive)
            .and_then(|_| {
                recursive_user_watch_ancestor(&path, |ancestor| self.watches.get(ancestor))
            });
        let Some(root) = root else {
            return self.remove_watch(path, false);
        };
        let path = walked_path(&path);
        // A path that cannot be examined keeps its watches: the recursive watch may need them.
        let is_link =
            |path: &PathBuf| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
        let (owned, _) = watch_removal_paths(false, self.descendants(&path));
        if !self.follow_symlinks {
            // The walk of the recursive watch watches a link but does not enter it.
            if is_link(&path) {
                self.remove_descendants(&path, false)?;
                if let Some(watch) = self.watches.get_mut(&path) {
                    watch.is_recursive = false;
                }
            }
        } else {
            // The walk of `path` followed the links to the directories above it. To the walk of
            // the recursive watch, which passes through those directories, such a link is a loop.
            let above: Vec<_> = path
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(&root.absolute))
                .filter_map(|dir| metadata(dir).ok())
                .map(|meta| (meta.dev(), meta.ino()))
                .collect();
            let loops: Vec<_> = owned
                .iter()
                .chain([&path])
                .filter(|link| {
                    is_link(link)
                        && metadata(link)
                            .is_ok_and(|meta| above.contains(&(meta.dev(), meta.ino())))
                })
                .cloned()
                .collect();
            for link in loops {
                if self.watches.contains_key(&link) {
                    self.remove_watch(link, false)?;
                }
            }
        }
        // The remaining descriptors stay, because adding them again can fail, and only what they
        // report changes.
        for owned in owned.into_iter().chain([path]) {
            if let Some(watch) = self.watches.get_mut(&owned) {
                watch.inherit(&root, owned);
            }
        }
        Ok(())
    }

    fn remove_watch(&mut self, path: PathBuf, remove_recursive: bool) -> Result<()> {
        log::trace!("removing kqueue watch: {}", path.display());

        // The kqueue crate finds a path by the spelling it was added with, which is the key.
        let (path, watch) = self
            .watches
            .remove_entry(&path)
            .ok_or_else(Error::watch_not_found)?;
        self.watch_paths.remove(&path);
        self.kqueue
            .remove_filename(&path, EventFilter::EVFILT_VNODE)
            .map_err(|e| Error::io(e).add_path(path.clone()))?;
        if watch.is_recursive || remove_recursive {
            self.remove_descendants(&path, remove_recursive)?;
        }
        Ok(())
    }

    fn descendants<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Watch)> {
        subtree(&self.watch_paths, path)
            .filter(move |below| *below != path)
            .map(|below| (below, &self.watches[below]))
    }

    /// Removes the watches below `path`. Unless `remove_recursive`, the user watches below it
    /// and what they cover stay.
    fn remove_descendants(&mut self, path: &Path, remove_recursive: bool) -> Result<()> {
        let (remove_list, reset_list) =
            watch_removal_paths(remove_recursive, self.descendants(path));
        for p in &remove_list {
            self.kqueue
                .remove_filename(p, EventFilter::EVFILT_VNODE)
                .map_err(|e| Error::io(e).add_path(p.clone()))?;
        }
        for p in remove_list {
            self.watches.remove(&p);
            self.watch_paths.remove(&p);
        }
        if !self.unwatched.is_empty() {
            let below: Vec<_> = subtree(&self.unwatched, path)
                .filter(|below| !self.watches.contains_key(below.parent().unwrap_or(below)))
                .cloned()
                .collect();
            for p in below {
                self.unwatched.remove(&p);
            }
        }
        for p in reset_list {
            if let Some(watch) = self.watches.get_mut(&p) {
                watch.is_recursive = watch.user_is_recursive;
            }
        }
        Ok(())
    }
}

/// Whether nothing is at `path`, rather than something that cannot be examined.
fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|err| is_gone_error(&err))
}

fn is_gone_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The device and inode, which nothing else has while the file exists or is open.
fn file_id(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn entry_event(kind: EventKind, entry: &WatchPath) -> Event {
    let event = Event::new(kind).add_path(entry.requested.clone());
    match entry.user_data {
        Some(user_data) => event.set_user_data(user_data),
        None => event,
    }
}

fn watch_path(path: &Path, watch: &Watch) -> WatchPath {
    WatchPath::from_parts(
        path.to_path_buf(),
        watch.reported_path.clone(),
        watch.user_data,
    )
}

/// Spells `path` as the walk of a recursive watch above it does. With a trailing separator, the
/// path of a link names the directory that the link points to.
fn walked_path(path: &Path) -> PathBuf {
    path.components().collect()
}

fn map_walkdir_error(e: walkdir::Error) -> Error {
    if e.io_error().is_some() {
        // Safe to unwrap because the error has an I/O source.
        map_kqueue_io_error(e.into_io_error().unwrap())
    } else {
        Error::generic(&e.to_string())
    }
}

fn map_kqueue_io_error(error: io::Error) -> Error {
    match error.raw_os_error() {
        Some(libc::EMFILE) | Some(libc::ENFILE) => Error::new(ErrorKind::MaxFilesWatch),
        _ => Error::io_watch(error),
    }
}

impl KqueueWatcher {
    fn from_event_handler(
        event_handler: Box<dyn EventHandler>,
        follow_symlinks: bool,
        event_kinds: EventKindMask,
    ) -> Result<Self> {
        let kqueue = kqueue::Watcher::new()?;
        let event_loop = EventLoop::new(kqueue, event_handler, follow_symlinks, event_kinds)?;
        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        event_loop.run()?;
        Ok(KqueueWatcher { channel, waker })
    }

    fn watch_inner(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        let pb = WatchPath::new(path, config.user_data())?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatch(pb, config.recursive_mode(), tx);

        self.channel
            .send(msg)
            .map_err(|e| Error::generic(&e.to_string()))?;
        self.waker
            .wake()
            .map_err(|e| Error::generic(&e.to_string()))?;
        rx.recv().map_err(|e| Error::generic(&e.to_string()))?
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = absolute_path(path)?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::RemoveWatch(pb, tx);

        self.channel
            .send(msg)
            .map_err(|e| Error::generic(&e.to_string()))?;
        self.waker
            .wake()
            .map_err(|e| Error::generic(&e.to_string()))?;
        rx.recv().map_err(|e| Error::generic(&e.to_string()))?
    }

    fn watched_paths_inner(&self) -> Result<Vec<WatchedPath>> {
        let (tx, rx) = unbounded();
        self.channel.send(EventLoopMsg::GetWatchedPaths(tx))?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)
    }
}

impl Watcher for KqueueWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(
            Box::new(event_handler),
            config.follow_symlinks(),
            config.event_kinds(),
        )
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, crate::WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        let user_data = config.user_data();
        self.watch_inner(path, config)
            .map_err(|err| err.set_user_data_opt(user_data))
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.watched_paths_inner()
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Kqueue
    }
}

impl Drop for KqueueWatcher {
    fn drop(&mut self) {
        // we expect the event loop to live => unwrap must not panic
        self.channel.send(EventLoopMsg::Shutdown).unwrap();
        self.waker.wake().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test::{self, *};

    fn watcher() -> (TestWatcher<KqueueWatcher>, test::Receiver) {
        channel()
    }

    fn test_event_loop() -> std::result::Result<EventLoop, Box<dyn std::error::Error>> {
        let kqueue = kqueue::Watcher::new()?;
        Ok(EventLoop::new(
            kqueue,
            Box::new(|_| {}),
            false,
            EventKindMask::ALL,
        )?)
    }

    fn recording_event_loop() -> (EventLoop, std::sync::mpsc::Receiver<Result<Event>>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let event_loop = EventLoop::new(
            kqueue::Watcher::new().unwrap(),
            Box::new(tx),
            true,
            EventKindMask::ALL,
        )
        .unwrap();
        (event_loop, rx)
    }

    #[test]
    fn rescan_errors_keep_the_directory_user_data() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("directory-replaced-by-file");
        std::fs::write(&path, "file").unwrap();
        let (mut event_loop, _) = recording_event_loop();
        for value in [None, Some(0), Some(u64::MAX)] {
            let dir = WatchPath::from_parts(path.clone(), PathBuf::from("reported-dir"), value);
            let mut errors = WatchErrors::default();
            assert!(
                event_loop
                    .untracked_entries(&dir, false, &mut errors)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(errors.errors.len(), 1);
            assert_eq!(errors.errors[0].user_data(), value);
            assert_eq!(errors.errors[0].paths, [PathBuf::from("reported-dir")]);
        }
    }

    #[test]
    fn walk_errors_preserve_nested_watch_user_data() {
        for value in [None, Some(7)] {
            let tmp = tempfile::tempdir().unwrap();
            let nested = tmp.path().join("nested");
            std::fs::create_dir(&nested).unwrap();
            let (mut event_loop, rx) = recording_event_loop();
            event_loop
                .add_watch(WatchPath::new(&nested, value).unwrap(), true, true)
                .unwrap();
            std::os::unix::fs::symlink(&nested, nested.join("loop")).unwrap();
            event_loop
                .add_watch(WatchPath::new(tmp.path(), Some(1)).unwrap(), true, true)
                .unwrap();
            let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].user_data(), value);
            assert_eq!(errors[0].paths, [nested.join("loop")]);
        }
    }

    #[test]
    fn rewatching_updates_user_data_and_adds_untracked_entries() {
        let dir = testdir();
        let root = dir.path();
        for path in ["flat/deep", "nested/deep"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut event_loop = test_event_loop().unwrap();
        event_loop
            .add_watch(WatchPath::new(root, Some(1)).unwrap(), true, true)
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root.join("flat"), Some(2)).unwrap(),
                false,
                true,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root.join("nested"), None).unwrap(),
                true,
                true,
            )
            .unwrap();
        let watch_count = event_loop.watches.len();
        // No event was handled for this entry, so only the walk of a rewatch finds it.
        std::fs::create_dir(root.join("pending")).unwrap();
        let mut errors = WatchErrors::default();
        for (value, adds_entry) in [(Some(42), true), (None, false)] {
            let needs_registration = event_loop
                .add_watch_entries(
                    WatchPath::new(root, value).unwrap(),
                    true,
                    true,
                    &mut errors,
                )
                .unwrap();
            // Only a new entry has a descriptor to register.
            assert_eq!(needs_registration, adds_entry);
            assert_eq!(event_loop.watches.len(), watch_count + 1);
            assert_eq!(event_loop.watches[&root.join("pending")].user_data, value);
            assert_eq!(event_loop.watches[root].user_data, value);
            assert_eq!(event_loop.watches[&root.join("flat")].user_data, Some(2));
            assert_eq!(event_loop.watches[&root.join("flat/deep")].user_data, value);
            assert_eq!(
                event_loop.watches[&root.join("nested/deep")].user_data,
                None
            );
        }
        assert!(
            !event_loop
                .add_watch_entries(
                    WatchPath::new(&root.join("flat"), Some(7)).unwrap(),
                    false,
                    true,
                    &mut errors
                )
                .unwrap()
        );
        assert_eq!(event_loop.watches[&root.join("flat")].user_data, Some(7));
        assert_eq!(event_loop.watches[&root.join("flat/deep")].user_data, None);
    }

    #[test]
    fn dynamic_user_data_uses_recursive_owner_and_keeps_parent_spelling() {
        let dir = testdir();
        let root = dir.path().to_path_buf();
        let flat = root.join("flat");
        std::fs::create_dir(&flat).unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(
                WatchPath::from_parts(root.clone(), "root-spelling".into(), Some(1)),
                true,
                true,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(flat.clone(), "flat-spelling".into(), Some(2)),
                false,
                true,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(root, "root-spelling".into(), Some(3)),
                true,
                true,
            )
            .unwrap();
        let deep = flat.join("new/deep");
        std::fs::create_dir_all(&deep).unwrap();
        event_loop.handle_kqueue();
        assert_eq!(event_loop.watches[&deep].user_data, Some(3));
        assert_eq!(
            event_loop.watches[&deep].reported_path,
            Path::new("flat-spelling/new/deep")
        );
        rx.try_iter().for_each(drop);
        std::fs::write(deep.join("file"), "content").unwrap();
        event_loop.handle_kqueue();
        let event = rx
            .try_iter()
            .map(Result::unwrap)
            .find(|event| event.kind.is_create())
            .unwrap();
        assert_eq!(event.paths, [Path::new("flat-spelling/new/deep/file")]);
        assert_eq!(event.user_data(), Some(3));
        event_loop
            .add_watch(WatchPath::new(&flat, Some(4)).unwrap(), true, true)
            .unwrap();
        event_loop
            .add_watch(WatchPath::new(&flat, Some(2)).unwrap(), false, true)
            .unwrap();
        assert_eq!(event_loop.watches[&flat].user_data, Some(2));
        assert_eq!(event_loop.watches[&deep].user_data, Some(3));
    }

    fn assert_watch_does_not_block(test: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            test();
            let _ = tx.send(());
        });
        // A regression must fail instead of hanging the test suite on a FIFO without a writer.
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            rx.recv_timeout(Duration::from_secs(10))
        {
            panic!("watching special files did not finish");
        }
        worker.join().unwrap();
    }

    #[test]
    fn watch_io_error_kinds() {
        for errno in [libc::EMFILE, libc::ENFILE] {
            let error = map_kqueue_io_error(io::Error::from_raw_os_error(errno));
            assert!(matches!(error.kind, ErrorKind::MaxFilesWatch));
            assert_eq!(WalkFailure::of(&error.kind), WalkFailure::Abort);
        }
        let error = map_kqueue_io_error(io::Error::from_raw_os_error(libc::ENOENT));
        assert!(matches!(error.kind, ErrorKind::PathNotFound));
        let error = map_kqueue_io_error(io::Error::from_raw_os_error(libc::EACCES));
        assert!(
            matches!(error.kind, ErrorKind::Io(err) if err.raw_os_error() == Some(libc::EACCES))
        );
    }

    #[test]
    fn reported_error_does_not_hide_root_or_limit_failures() {
        let path = Path::new("/unreadable");
        let mut errors = WatchErrors::default();
        let denied = || Error::io(io::ErrorKind::PermissionDenied.into()).add_path(path.into());
        errors.handle(denied(), Some(path), false).unwrap();
        errors.handle(denied(), Some(path), false).unwrap();
        assert_eq!(errors.errors.len(), 1);

        assert!(errors.handle(denied(), Some(path), true).is_err());
        assert!(
            errors
                .handle(Error::path_not_found(), Some(path), true)
                .is_err()
        );
        let error = errors
            .handle(Error::new(ErrorKind::MaxFilesWatch), Some(path), false)
            .unwrap_err();
        assert!(matches!(error.kind, ErrorKind::MaxFilesWatch));

        // Distinct unknown entries can fail while reading the same directory.
        errors.handle(denied(), None, false).unwrap();
        errors.handle(denied(), None, false).unwrap();
        assert_eq!(errors.errors.len(), 3);
    }

    #[test]
    fn missing_root_returns_path_not_found() {
        let dir = testdir();
        let (mut event_loop, rx) = recording_event_loop();
        let root =
            WatchPath::from_parts(dir.path().join("missing"), "reported/missing".into(), None);
        let error = event_loop.add_watch(root, true, true).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::PathNotFound));
        assert_eq!(error.paths, [PathBuf::from("reported/missing")]);
        assert!(event_loop.watches.is_empty());
        assert!(rx.try_iter().next().is_none());
    }

    #[test]
    fn unreadable_root_returns_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = testdir();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&root).is_ok();
        let result = event_loop.add_watch(WatchPath::new(&root, None).unwrap(), true, true);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        let error = result.unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(error.paths, [root]);
        assert!(rx.try_iter().next().is_none());
    }

    #[test]
    fn root_read_error_after_root_entry_is_still_returned() {
        use std::os::unix::fs::PermissionsExt;

        let dir = testdir();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&root).is_ok();
        let mut walk = WalkDir::new(&root).into_iter();
        let entry = walk.next();
        let read_error = walk.next();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }

        // Keep WalkDir's actual root/read-error sequence, but let opening the root succeed.
        // This reproduces a deferred read failure without racing a permission-changing thread.
        let mut roots =
            WalkRoots::new(WatchPath::from_parts(root.clone(), "reported".into(), None));
        let mut errors = WatchErrors::default();
        assert!(
            !event_loop
                .add_walk_entry(entry.unwrap(), &mut roots, true, &mut errors)
                .unwrap()
        );
        assert!(event_loop.watches.contains_key(&root));
        let error = event_loop
            .add_walk_entry(read_error.unwrap(), &mut roots, true, &mut errors)
            .unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(error.paths, [PathBuf::from("reported")]);
        assert!(errors.errors.is_empty());
        assert!(rx.try_iter().next().is_none());
    }

    #[test]
    fn walk_reports_cycles_and_skips_missing_children() {
        let dir = testdir();
        let root = dir.path();
        let child = root.join("child");
        let file = child.join("file");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
        std::os::unix::fs::symlink(".", root.join("cycle")).unwrap();
        let (mut event_loop, rx) = recording_event_loop();

        event_loop
            .add_watch(
                WatchPath::from_parts(root.into(), "reported".into(), None),
                true,
                true,
            )
            .unwrap();
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert!(matches!(errors[0].kind, ErrorKind::Generic(_)));
        assert_eq!(errors[0].paths, [PathBuf::from("reported/cycle")]);
        assert!(event_loop.watches.contains_key(&file));

        std::fs::write(&file, "changed").unwrap();
        event_loop.handle_kqueue();
        assert!(rx.try_iter().any(|event| event.is_ok_and(|event| {
            event.kind.is_modify() && event.paths == [PathBuf::from("reported/child/file")]
        })));
    }

    #[test]
    fn recursive_watches_skip_special_files() {
        assert_watch_does_not_block(|| {
            for follow_symlinks in [false, true] {
                for triggered_by_event in [false, true] {
                    let dir = testdir();
                    let root = dir.path();
                    let (mut event_loop, rx) = recording_event_loop();
                    event_loop.follow_symlinks = follow_symlinks;
                    if triggered_by_event {
                        event_loop
                            .add_watch(WatchPath::new(root, None).unwrap(), true, true)
                            .unwrap();
                    }

                    let child = root.join("child");
                    let file = child.join("file");
                    std::fs::create_dir(&child).unwrap();
                    std::fs::write(&file, "").unwrap();
                    for fifo in [root.join("fifo"), child.join("fifo")] {
                        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
                    }
                    let _socket =
                        std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap();
                    std::os::unix::fs::symlink("fifo", root.join("fifo-link")).unwrap();
                    std::os::unix::fs::symlink("socket", root.join("socket-link")).unwrap();
                    std::os::unix::fs::symlink("/dev/null", root.join("device-link")).unwrap();
                    std::os::unix::fs::symlink("child/file", root.join("file-link")).unwrap();
                    std::os::unix::fs::symlink("child", root.join("dir-link")).unwrap();

                    if triggered_by_event {
                        event_loop.handle_kqueue();
                    } else {
                        event_loop
                            .add_watch(WatchPath::new(root, None).unwrap(), true, true)
                            .unwrap();
                    }
                    for path in [
                        "fifo",
                        "child/fifo",
                        "fifo-link",
                        "socket",
                        "socket-link",
                        "device-link",
                    ] {
                        assert!(!event_loop.watches.contains_key(&root.join(path)), "{path}");
                    }
                    for path in ["child", "child/file", "file-link", "dir-link"] {
                        assert!(event_loop.watches.contains_key(&root.join(path)), "{path}");
                    }
                    // A link is entered only when the watcher follows links.
                    assert_eq!(
                        event_loop.watches.contains_key(&root.join("dir-link/file")),
                        follow_symlinks
                    );
                    assert!(!event_loop.watches.contains_key(&root.join("dir-link/fifo")));
                    assert!(rx.try_iter().all(|event| event.is_ok()));

                    // Ordinary files remain covered even when special files were skipped.
                    std::fs::write(&file, "changed").unwrap();
                    event_loop.handle_kqueue();
                    let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
                    assert!(
                        events
                            .iter()
                            .any(|event| { event.kind.is_modify() && event.paths.contains(&file) })
                    );

                    // Skipping a FIFO must not exclude a regular file that later replaces it.
                    let replaced = root.join("fifo");
                    std::fs::remove_file(&replaced).unwrap();
                    std::fs::write(&replaced, "regular file").unwrap();
                    event_loop.handle_kqueue();
                    assert!(event_loop.watches.contains_key(&replaced));
                    assert!(rx.try_iter().all(|event| event.is_ok()));
                    std::fs::write(&replaced, "changed").unwrap();
                    event_loop.handle_kqueue();
                    let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
                    assert!(events.iter().any(|event| {
                        event.kind.is_modify() && event.paths.contains(&replaced)
                    }));
                }
            }
        });
    }

    #[test]
    fn special_file_roots_return_errors() {
        assert_watch_does_not_block(|| {
            let dir = testdir();
            let fifo = dir.path().join("fifo");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
            let socket = dir.path().join("socket");
            let _socket = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("fifo", &link).unwrap();
            let (mut event_loop, rx) = recording_event_loop();

            for is_recursive in [false, true] {
                for path in [&fifo, &socket, &link, &PathBuf::from("/dev/null")] {
                    let error = event_loop
                        .add_watch(
                            WatchPath::from_parts(path.clone(), "reported".into(), None),
                            is_recursive,
                            true,
                        )
                        .unwrap_err();
                    assert!(
                        matches!(error.kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::Unsupported)
                    );
                    assert_eq!(error.paths, [PathBuf::from("reported")]);
                }
            }
            assert!(event_loop.watches.is_empty());
            assert!(rx.try_iter().next().is_none());
        });
    }

    #[test]
    fn failed_entries_are_retried_after_parent_writes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = testdir();
        let root = dir.path();
        let locked = root.join("locked");
        std::fs::write(&locked, "").unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::File::open(&locked).is_ok();

        let result = event_loop.add_watch(WatchPath::new(root, None).unwrap(), true, true);
        let initial: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        let created = std::fs::write(root.join("first"), "");
        event_loop.handle_kqueue();
        let retried: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        if readable {
            return;
        }
        result.unwrap();
        created.unwrap();
        for errors in [initial, retried] {
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].paths, std::slice::from_ref(&locked));
        }

        // A later parent write retries the now-readable file; no persistent exclusion hides it.
        std::fs::write(root.join("second"), "").unwrap();
        event_loop.handle_kqueue();
        assert!(event_loop.watches.contains_key(&locked));
        assert!(rx.try_iter().all(|event| event.is_ok()));
        std::fs::write(&locked, "changed").unwrap();
        event_loop.handle_kqueue();
        assert!(rx.try_iter().any(|event| {
            event.is_ok_and(|event| event.kind.is_modify() && event.paths.contains(&locked))
        }));
    }

    #[test]
    fn refresh_reports_unreadable_directory_once_per_batch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = testdir();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop.event_kinds = EventKindMask::empty();
        event_loop
            .add_watch(WatchPath::new(&root, None).unwrap(), true, true)
            .unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&root).is_ok();
        event_loop.handle_kqueue();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].paths, [root]);
        assert!(
            matches!(&errors[0].kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    #[ignore = "changes the process FD limit; run alone with --ignored --exact --test-threads=1"]
    fn fd_limit_stops_watches() {
        for triggered_by_event in [false, true] {
            let dir = testdir();
            let root = dir.path();
            let (mut event_loop, rx) = recording_event_loop();
            if triggered_by_event {
                event_loop
                    .add_watch(WatchPath::new(root, None).unwrap(), true, true)
                    .unwrap();
            }
            for index in 0..128 {
                std::fs::write(root.join(index.to_string()), "").unwrap();
            }

            let restore = RestoreLimit::lower(64);
            let result = if triggered_by_event {
                event_loop.handle_kqueue();
                Ok(())
            } else {
                event_loop.add_watch(WatchPath::new(root, None).unwrap(), true, true)
            };
            drop(restore);

            let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
            if triggered_by_event {
                assert_eq!(errors.len(), 1);
                assert!(matches!(errors[0].kind, ErrorKind::MaxFilesWatch));
            } else {
                assert!(matches!(result.unwrap_err().kind, ErrorKind::MaxFilesWatch));
                assert!(errors.is_empty());
            }
            assert!(event_loop.watches.contains_key(root));
            assert!(event_loop.watches.len() < 129);

            // A file added before exhaustion must have a live kernel watch, not just a map entry.
            let file = event_loop
                .watches
                .keys()
                .find(|path| path.as_path() != root)
                .unwrap()
                .clone();
            std::fs::write(&file, "changed").unwrap();
            event_loop.handle_kqueue();
            assert!(rx.try_iter().any(|event| {
                event.is_ok_and(|event| event.kind.is_modify() && event.paths.contains(&file))
            }));
        }

        let dir = testdir();
        let roots = [dir.path().join("first"), dir.path().join("second")];
        let (mut event_loop, rx) = recording_event_loop();
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            event_loop
                .add_watch(WatchPath::new(root, None).unwrap(), true, true)
                .unwrap();
        }
        for root in &roots {
            std::fs::write(root.join("file"), "").unwrap();
        }

        // Keep both directory FDs alive, but make read_dir fail for both pending NOTE_WRITEs.
        // The event loop must report the batch's descriptor exhaustion only once.
        let restore = RestoreLimit::lower(0);
        event_loop.handle_kqueue();
        drop(restore);
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert!(matches!(errors[0].kind, ErrorKind::MaxFilesWatch));
        assert_eq!(event_loop.watches.len(), roots.len());
    }

    #[test]
    fn test_remove_recursive() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let path = PathBuf::from("src");

        let mut watcher = KqueueWatcher::new(|event| println!("{event:?}"), Config::default())?;
        watcher.watch(&path, RecursiveMode::Recursive)?;
        let result = watcher.unwatch(&path);
        assert!(
            result.is_ok(),
            "unwatch yielded error: {}",
            result.unwrap_err()
        );
        Ok(())
    }

    #[test]
    fn recursive_watch_is_installed_before_directory_create_event_is_delivered() {
        let tmpdir = testdir();
        let root = tmpdir.path();
        let child = root.join("child");
        let file = child.join("created-from-handler.txt");

        let callback_child = child.clone();
        let callback_file = file.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = KqueueWatcher::new(
            move |event: Result<Event>| {
                if event.as_ref().is_ok_and(|event| {
                    matches!(event.kind, EventKind::Create(CreateKind::Folder))
                        && event.paths.contains(&callback_child)
                }) {
                    std::fs::write(&callback_file, "created by event handler")
                        .expect("create file from directory-create event handler");
                }
                let _ = tx.send(event);
            },
            Config::default(),
        )
        .expect("create watcher");
        watcher
            .watch(root, RecursiveMode::Recursive)
            .expect("watch recursively");

        std::fs::create_dir(&child).expect("create child directory");

        let mut rx = test::Receiver {
            rx,
            timeout: Duration::from_secs(5),
            detect_changes: None,
            kind: crate::WatcherKind::Kqueue,
        };
        rx.wait_unordered([
            expected(&child).create_folder(),
            expected(&file).create_file(),
        ]);
    }

    #[test]
    fn internal_recursive_refresh_preserves_explicit_child()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        std::fs::create_dir(&child)?;

        let mut event_loop = test_event_loop()?;

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;
        event_loop.add_watch(WatchPath::new(&child, None)?, false, true)?;

        event_loop.remove_watch(dir.path().to_path_buf(), false)?;
        assert!(
            event_loop
                .watches
                .get(&child)
                .is_some_and(|watch| watch.is_user_watch && !watch.user_is_recursive),
            "internal refresh removed explicit child watch"
        );

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        let watched: HashMap<_, _> = event_loop
            .watches
            .iter()
            .filter(|(_path, watch)| watch.is_user_watch)
            .map(|(path, watch)| (path.clone(), watch.user_is_recursive))
            .collect();
        assert_eq!(watched.get(dir.path()), Some(&true));
        assert_eq!(watched.get(&child), Some(&false));

        Ok(())
    }

    #[test]
    fn write_watches_every_new_entry() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let file = dir.path().join("file");
        std::fs::create_dir_all(first.join("nested"))?;
        std::fs::create_dir_all(second.join("nested"))?;
        std::fs::write(&file, "")?;
        event_loop.handle_kqueue();

        assert!(event_loop.watches.contains_key(&first.join("nested")));
        assert!(event_loop.watches.contains_key(&second.join("nested")));
        assert!(event_loop.watches.contains_key(&file));

        Ok(())
    }

    #[test]
    fn refresh_reports_cycle_and_registers_other_watches()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (mut event_loop, rx) = recording_event_loop();
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        let child = dir.path().join("child");
        let cycle = child.join("cycle");
        std::fs::create_dir(&child)?;
        std::os::unix::fs::symlink(".", &cycle)?;

        // The walk reports the cycle and continues installing the other watches.
        event_loop.handle_kqueue();
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].paths, std::slice::from_ref(&cycle));

        // Even that partial walk must register its watches to detect later changes.
        std::fs::remove_file(&cycle)?;
        let new = child.join("new");
        std::fs::write(&new, "")?;
        event_loop.handle_kqueue();

        assert!(event_loop.watches.contains_key(&new));

        Ok(())
    }

    fn created(rx: &std::sync::mpsc::Receiver<Result<Event>>) -> Vec<PathBuf> {
        let mut created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .flat_map(|event| event.paths)
            .collect();
        created.sort();
        created
    }

    #[test]
    fn write_reports_every_new_entry() {
        let dir = testdir();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();

        let mut expected: Vec<_> = (0..20)
            .map(|n| dir.path().join(format!("file{n}")))
            .collect();
        for file in &expected {
            std::fs::write(file, "").unwrap();
        }
        event_loop.handle_kqueue();
        expected.sort();
        assert_eq!(created(&rx), expected);

        // They are only new once.
        std::fs::write(dir.path().join("last"), "").unwrap();
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), [dir.path().join("last")]);
    }

    #[test]
    fn write_reports_what_is_in_a_new_directory() {
        let dir = testdir();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), Some(42)).unwrap(), true, true)
            .unwrap();

        let outer = dir.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join("file"), "").unwrap();
        std::fs::write(inner.join("file"), "").unwrap();
        event_loop.handle_kqueue();

        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert!(events.iter().all(|event| event.user_data() == Some(42)));
        let position = |path: &Path, kind| {
            let is_it = |event: &Event| {
                event.kind == EventKind::Create(kind) && event.paths == [path.to_path_buf()]
            };
            assert_eq!(events.iter().filter(|event| is_it(event)).count(), 1);
            events.iter().position(is_it).unwrap()
        };
        // A directory comes before what is in it.
        let outer_at = position(&outer, CreateKind::Folder);
        let inner_at = position(&inner, CreateKind::Folder);
        assert!(outer_at < inner_at);
        assert!(outer_at < position(&outer.join("file"), CreateKind::File));
        assert!(inner_at < position(&inner.join("file"), CreateKind::File));
    }

    #[test]
    fn entries_without_a_watch_are_reported_once() {
        let dir = testdir();
        let fifo = |name: &str| {
            let path = dir.path().join(name);
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
            path
        };
        fifo("a-before");
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();

        let new = fifo("b-new");
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), std::slice::from_ref(&new));

        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), std::slice::from_ref(&file));

        // Another one of the same name is new.
        std::fs::remove_file(&new).unwrap();
        event_loop.handle_kqueue();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert_eq!(events[0].kind, EventKind::Remove(RemoveKind::Any));
        assert_eq!(events[0].paths, std::slice::from_ref(&new));
        assert!(!events.iter().any(|event| event.kind.is_create()));
        let new = fifo("b-new");
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), [new]);

        // Nothing is remembered about directories that are not watched.
        assert_eq!(event_loop.unwatched.len(), 2);
        event_loop.unwatch(dir.path().to_path_buf()).unwrap();
        assert!(event_loop.unwatched.is_empty());
    }

    #[test]
    fn write_without_new_entries_reports_the_directory() {
        let dir = testdir();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();

        std::fs::remove_file(&file).unwrap();
        event_loop.handle_kqueue();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert!(events.iter().any(|event| {
            event.kind == EventKind::Modify(ModifyKind::Data(DataChange::Any))
                && event.paths == [dir.path().to_path_buf()]
        }));
    }

    #[test]
    #[cfg_attr(
        target_os = "dragonfly",
        ignore = "DragonFly's tmpfs has no event for a directory that is replaced by a rename"
    )]
    fn a_replacement_is_created_after_the_removal() {
        let dir = testdir();
        let child = dir.path().join("child");
        let other = dir.path().join("other");
        std::fs::create_dir(&child).unwrap();
        std::fs::create_dir(&other).unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();

        std::fs::rename(&other, &child).unwrap();
        event_loop.handle_kqueue();
        let kinds: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.paths == [child.clone()])
            .map(|event| event.kind)
            .filter(|kind| kind.is_create() || kind.is_remove())
            .collect();
        assert_eq!(
            kinds,
            [
                EventKind::Remove(RemoveKind::Any),
                EventKind::Create(CreateKind::Folder)
            ]
        );
    }

    #[test]
    fn entries_of_a_directory_that_became_a_file_are_gone() {
        let dir = testdir();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let entry = file.join("entry");
        let (mut event_loop, _rx) = recording_event_loop();
        let mut errors = WatchErrors::default();
        event_loop
            .add_watch_entries(
                WatchPath::new(&entry, None).unwrap(),
                true,
                false,
                &mut errors,
            )
            .unwrap();
        assert!(errors.errors.is_empty(), "{:?}", errors.errors);
        assert!(is_gone(&entry));
        assert!(!is_gone(&file));
    }

    #[test]
    fn a_rename_is_reported_when_it_follows_a_change() {
        let dir = testdir();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        std::fs::write(&old, "").unwrap();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();

        // Both are in one kevent.
        std::fs::write(&old, "content").unwrap();
        std::fs::rename(&old, &new).unwrap();
        event_loop.handle_kqueue();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert!(events.iter().any(|event| {
            event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Any))
                && event.paths == [old.clone()]
        }));
        assert!(events.iter().any(|event| {
            event.kind == EventKind::Create(CreateKind::File) && event.paths == [new.clone()]
        }));
        assert!(!event_loop.watches.contains_key(&old));
    }

    #[test]
    fn an_entry_replaced_before_its_watch_is_registered_is_added_again() {
        let dir = testdir();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), Some(42)).unwrap(), true, true)
            .unwrap();
        let kept = dir.path().join("kept");
        let replaced = dir.path().join("replaced");
        let removed = dir.path().join("removed");
        let added = [&kept, &replaced, &removed];
        for path in added {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("entry"), "").unwrap();
            let path = WatchPath::new(path, Some(42)).unwrap();
            let mut errors = WatchErrors::default();
            event_loop
                .add_watch_entries(path, true, false, &mut errors)
                .unwrap();
            assert!(errors.errors.is_empty());
        }

        std::fs::remove_dir_all(&removed).unwrap();
        std::fs::remove_dir_all(&replaced).unwrap();
        std::fs::create_dir(&replaced).unwrap();
        let again: Vec<_> = event_loop
            .register_watches()
            .unwrap()
            .into_iter()
            .map(|entry| (entry.absolute, entry.user_data))
            .collect();
        assert_eq!(
            again,
            [(replaced.clone(), Some(42)), (removed.clone(), Some(42))]
        );
        assert!(event_loop.unregistered.is_empty());
        for path in added {
            let is_kept = *path == kept;
            assert_eq!(event_loop.watches.contains_key(path), is_kept);
            assert_eq!(
                event_loop.watches.contains_key(&path.join("entry")),
                is_kept
            );
        }

        // The write to the parent finds the replacement, and its watch works.
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), std::slice::from_ref(&replaced));
        let entry = replaced.join("entry");
        std::fs::write(&entry, "").unwrap();
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), [entry]);
    }

    #[test]
    fn a_file_that_became_a_directory_during_the_walk_is_added_again() {
        let dir = testdir();
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();
        // The walk has seen a file, and what's opened is a directory.
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        event_loop
            .add_single_watch(WatchPath::new(&child, None).unwrap(), false, false)
            .unwrap();
        let again = event_loop.register_watches().unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].absolute, child);

        // A link to a directory isn't entered, so it's fine as it is.
        event_loop.follow_symlinks = false;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&child, &link).unwrap();
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), [child.clone(), link.clone()]);
        assert!(event_loop.watches[&child].is_recursive);
        assert!(!event_loop.watches[&link].is_recursive);
    }

    #[test]
    fn an_entry_that_can_be_watched_later_is_read_and_not_reported_again() {
        let dir = testdir();
        let child = dir.path().join("child");
        let (mut event_loop, rx) = recording_event_loop();
        event_loop
            .add_watch(WatchPath::new(dir.path(), None).unwrap(), true, true)
            .unwrap();
        // It was there, but could not be watched at that moment.
        event_loop.unwatched.insert(child.clone());
        let entry = child.join("entry");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(&entry, "").unwrap();
        event_loop.handle_kqueue();
        assert_eq!(created(&rx), [entry]);
        assert!(event_loop.unwatched.is_empty());

        // Its removal is still reported, whether or not it had a watch.
        std::fs::remove_dir_all(&child).unwrap();
        event_loop.handle_kqueue();
        event_loop.unwatched.insert(child.clone());
        std::fs::write(dir.path().join("other"), "").unwrap();
        event_loop.handle_kqueue();
        let removals = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_remove() && event.paths == [child.clone()])
            .count();
        assert_eq!(removals, 2);
    }

    // rmdir and mkdir of the same name can arrive in one batch. The scan for new entries has to
    // run after the NOTE_DELETE of the old subdirectory removed its watch.
    #[test]
    fn write_rewatches_recreated_subdir() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        std::fs::create_dir(&child)?;
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        std::fs::remove_dir(&child)?;
        std::fs::create_dir(&child)?;
        event_loop.handle_kqueue();

        // A watch on the removed directory does not report entries created in the new one.
        let new = child.join("new");
        std::fs::write(&new, "")?;
        event_loop.handle_kqueue();

        assert!(event_loop.watches.contains_key(&new));

        Ok(())
    }

    #[test]
    fn write_watches_file_that_replaced_subdir()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        std::fs::create_dir(&child)?;
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        std::fs::remove_dir(&child)?;
        std::fs::write(&child, "")?;
        event_loop.handle_kqueue();

        // The watch of the removed directory is recursive. A watch on the new file is not.
        let watch = event_loop.watches.get(&child).expect("child watch");
        assert!(!watch.is_recursive);

        Ok(())
    }

    #[test]
    fn link_change_keeps_non_recursive_watch() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, false, true)?;

        let child = dir.path().join("child");
        std::fs::create_dir(&child)?;
        event_loop.handle_kqueue();

        assert!(!event_loop.watches.contains_key(&child));
        let watch = event_loop.watches.get(dir.path()).expect("root watch");
        assert!(!watch.is_recursive);
        assert!(!watch.user_is_recursive);

        Ok(())
    }

    #[test]
    fn recursive_remove_uses_tracked_watches() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        std::fs::write(&child, "")?;

        let mut event_loop = test_event_loop()?;

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;
        assert!(event_loop.watches.contains_key(&child));

        std::fs::remove_file(&child)?;
        event_loop.remove_watch(dir.path().to_path_buf(), false)?;

        assert!(!event_loop.watches.contains_key(&child));

        Ok(())
    }

    #[test]
    fn unreadable_child_is_reported_and_other_watches_are_registered()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        let locked = child.join("locked");
        std::fs::create_dir_all(&locked)?;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
        let readable = std::fs::read_dir(&locked).is_ok();

        let (mut event_loop, rx) = recording_event_loop();
        let result = event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
        // root can open the directory anyway, so the walk does not fail.
        if readable {
            return Ok(());
        }
        result?;
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].paths, [locked]);
        assert!(
            matches!(&errors[0].kind, ErrorKind::Io(err) if err.kind() == io::ErrorKind::PermissionDenied)
        );

        let new = child.join("new");
        std::fs::create_dir(&new)?;
        event_loop.handle_kqueue();

        assert!(event_loop.watches.contains_key(&new));

        Ok(())
    }

    #[test]
    fn rewatching_same_path_replaces_recursive_state()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        std::fs::create_dir(&child)?;

        let mut event_loop = test_event_loop()?;

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;
        assert!(event_loop.watches.contains_key(&child));

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, false, true)?;

        let watch = event_loop.watches.get(dir.path()).expect("root watch");
        assert!(watch.is_user_watch);
        assert!(!watch.user_is_recursive);
        assert!(!watch.is_recursive);
        assert!(!event_loop.watches.contains_key(&child));

        Ok(())
    }

    /// `watches` finds a path by its components, the kqueue crate by the string it was added
    /// with.
    #[test]
    fn another_spelling_of_a_watched_path_removes_its_watches() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir_all(dir.join("child")).unwrap();
        let with_slash = dir.join("");
        let mut event_loop = test_event_loop().unwrap();
        let watch = |event_loop: &mut EventLoop, path: &Path, is_recursive| {
            event_loop.add_watch(WatchPath::new(path, None).unwrap(), is_recursive, true)
        };

        watch(&mut event_loop, &with_slash, true).unwrap();
        assert_eq!(event_loop.watches.len(), 2);
        event_loop.unwatch(dir.clone()).unwrap();
        assert!(event_loop.watches.is_empty());
        assert!(event_loop.watch_paths.is_empty());

        // Watching the path again with another mode replaces its watch.
        watch(&mut event_loop, &with_slash, true).unwrap();
        watch(&mut event_loop, &dir, false).unwrap();
        assert_eq!(event_loop.watches.len(), 1);
        assert!(!event_loop.watches[&dir].is_recursive);
        event_loop.unwatch(with_slash).unwrap();
        assert!(event_loop.watches.is_empty());
    }

    /// The rename event of a replaced directory can still be pending when its path is watched
    /// again.
    #[test]
    fn rewatching_a_replaced_directory_drops_the_watches_of_the_old_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let logs = tmp.path().join("logs");
        std::fs::create_dir_all(logs.join("old")).unwrap();
        let (mut event_loop, _events) = recording_event_loop();
        let watch = |event_loop: &mut EventLoop| {
            let (tx, rx) = crate::unbounded();
            let message = EventLoopMsg::AddWatch(
                WatchPath::new(&logs, None).unwrap(),
                RecursiveMode::Recursive,
                tx,
            );
            assert!(event_loop.event_loop_tx.send(message).is_ok());
            event_loop.handle_messages();
            rx.recv().unwrap().unwrap();
        };
        watch(&mut event_loop);
        std::fs::rename(&logs, tmp.path().join("logs.1")).unwrap();
        std::fs::create_dir_all(logs.join("new")).unwrap();
        watch(&mut event_loop);

        let mut watched: Vec<_> = event_loop.watches.keys().cloned().collect();
        watched.sort();
        assert_eq!(watched, [logs.clone(), logs.join("new")]);
    }

    #[test]
    fn rewatching_child_preserves_recursive_parent_state()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild)?;

        let (mut event_loop, rx) = recording_event_loop();

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;
        event_loop.add_watch(WatchPath::new(&child, None)?, false, true)?;
        let cycle = child.join("cycle");
        std::os::unix::fs::symlink(".", &cycle)?;
        event_loop.add_watch(
            WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
            false,
            true,
        )?;
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].paths, [cycle]);

        let child_watch = event_loop.watches.get(&child).expect("child watch");
        assert!(child_watch.is_user_watch);
        assert!(!child_watch.user_is_recursive);
        assert!(child_watch.is_recursive);
        assert_eq!(child_watch.reported_path, PathBuf::from("reported-child"));

        let grandchild_watch = event_loop
            .watches
            .get(&grandchild)
            .expect("grandchild still covered by recursive parent");
        assert!(!grandchild_watch.is_user_watch);
        assert!(grandchild_watch.is_recursive);

        Ok(())
    }

    #[test]
    fn unwatching_a_child_restores_the_watches_of_the_recursive_watch_above_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");
        let nested = grandchild.join("nested");
        std::fs::create_dir_all(&nested)?;

        let mut event_loop = test_event_loop()?;
        for (path, reported, user_data) in [
            (&root, "reported-root", 1),
            (&child, "reported-child", 2),
            (&nested, "reported-nested", 3),
        ] {
            event_loop.add_watch(
                WatchPath::from_parts(path.clone(), reported.into(), Some(user_data)),
                true,
                true,
            )?;
        }
        // The watch of an entry that appears later is not marked recursive.
        let file = root.join("file");
        std::fs::write(&file, "")?;
        event_loop.handle_kqueue();
        event_loop.add_watch(WatchPath::new(&file, Some(4))?, false, true)?;

        // Only a path that the user watched can be unwatched.
        let err = event_loop.unwatch(grandchild.clone()).unwrap_err();
        assert!(matches!(err.kind, ErrorKind::WatchNotFound), "{err:?}");
        assert_eq!(err.paths, [grandchild.as_path()]);

        event_loop.unwatch(child.clone())?;
        event_loop.unwatch(file.clone())?;

        let watch = |path: &Path| {
            let watch = &event_loop.watches[path];
            (
                watch.is_user_watch,
                watch.reported_path.clone(),
                watch.user_data,
            )
        };
        assert_eq!(
            watch(&child),
            (false, PathBuf::from("reported-root/child"), Some(1))
        );
        assert_eq!(
            watch(&grandchild),
            (
                false,
                PathBuf::from("reported-root/child/grandchild"),
                Some(1)
            )
        );
        assert_eq!(
            watch(&file),
            (false, PathBuf::from("reported-root/file"), Some(1))
        );
        // A watch of the user below the unwatched path stays as the user asked for it.
        assert_eq!(
            watch(&nested),
            (true, PathBuf::from("reported-nested"), Some(3))
        );

        Ok(())
    }

    #[test]
    fn unwatching_a_link_keeps_only_what_the_recursive_watch_above_it_watches()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        let target = dir.path().join("target");
        let link = root.join("link");
        std::fs::create_dir(&root)?;
        std::fs::create_dir_all(target.join("nested"))?;
        std::os::unix::fs::symlink(&target, &link)?;

        // This event loop does not follow links.
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(&root, None)?, true, true)?;
        assert!(!event_loop.watches.contains_key(&link.join("nested")));
        event_loop.add_watch(WatchPath::new(&link, None)?, true, true)?;
        assert!(event_loop.watches.contains_key(&link.join("nested")));

        event_loop.unwatch(link.clone())?;

        assert!(!event_loop.watches[&link].is_user_watch);
        assert!(!event_loop.watches[&link].is_recursive);
        assert!(!event_loop.watches.contains_key(&link.join("nested")));

        Ok(())
    }

    /// A trailing separator names the directory that a link points to, but the walk of the
    /// recursive watch above the link names the link.
    #[test]
    fn a_link_with_a_trailing_separator_stays_a_link_for_the_recursive_watch_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let target = dir.path().join("target");
        let link = root.join("link");
        let nested = link.join("nested");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        // This event loop does not follow links.
        let mut event_loop = test_event_loop().unwrap();
        let watch = |event_loop: &mut EventLoop, path: &Path, is_recursive| {
            let path = WatchPath::new(path, None).unwrap();
            event_loop.add_watch(path, is_recursive, true).unwrap();
        };
        watch(&mut event_loop, &root, true);
        watch(&mut event_loop, &link, true);
        assert!(event_loop.watches.contains_key(&nested));

        watch(&mut event_loop, &link.join(""), false);
        assert!(!event_loop.watches[&link].is_recursive);
        assert!(!event_loop.watches.contains_key(&nested));

        watch(&mut event_loop, &link, true);
        assert!(event_loop.watches.contains_key(&nested));
        event_loop.unwatch(link.join("")).unwrap();
        assert!(!event_loop.watches[&link].is_user_watch);
        assert!(!event_loop.watches[&link].is_recursive);
        assert!(!event_loop.watches.contains_key(&nested));
    }

    #[test]
    fn recursive_watch_of_a_link_watches_new_entries_without_following_links()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target)?;
        std::os::unix::fs::symlink(&target, &link)?;

        // This event loop does not follow links, but a walk always enters the path it starts at.
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(&link, None)?, true, true)?;

        std::fs::write(target.join("new"), "")?;
        event_loop.handle_kqueue();

        assert!(event_loop.watches.contains_key(&link.join("new")));

        Ok(())
    }

    /// Nothing below a locked directory can be examined or watched again.
    #[test]
    fn unwatching_a_child_keeps_the_watches_of_the_recursive_watch_above_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        for follow_symlinks in [false, true] {
            let dir = tempfile::tempdir()?;
            let root = dir.path().join("root");
            let locked = root.join("locked");
            let child = locked.join("parent/child");
            let grandchild = child.join("grandchild");
            std::fs::create_dir_all(&grandchild)?;

            let (mut event_loop, rx) = recording_event_loop();
            event_loop.follow_symlinks = follow_symlinks;
            for path in [&root, &child] {
                event_loop.add_watch(WatchPath::new(path, None)?, true, true)?;
            }

            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
            let result = event_loop.unwatch(child.clone());
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
            result?;

            for path in [&child, &grandchild] {
                let watch = event_loop.watches.get(path).expect("watch");
                assert!(!watch.is_user_watch);
            }
            assert!(rx.try_iter().all(|event| event.is_ok()));

            // The watches that stayed still find the new entries.
            let file = grandchild.join("file");
            std::fs::write(&file, "")?;
            event_loop.handle_kqueue();
            assert!(event_loop.watches.contains_key(&file));
        }

        Ok(())
    }

    #[test]
    fn unwatching_below_a_link_that_is_not_followed_removes_the_watch()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        let target = dir.path().join("target");
        let file = root.join("link/file");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&target)?;
        std::fs::write(target.join("file"), "")?;
        std::os::unix::fs::symlink(&target, root.join("link"))?;

        // This event loop does not follow links, so the root watches the link but not the file.
        let mut event_loop = test_event_loop()?;
        event_loop.add_watch(WatchPath::new(&root, None)?, true, true)?;
        assert!(event_loop.watches.contains_key(&root.join("link")));
        event_loop.add_watch(WatchPath::new(&file, None)?, false, true)?;

        event_loop.unwatch(file.clone())?;

        assert!(!event_loop.watches.contains_key(&file));

        Ok(())
    }

    #[test]
    fn unwatching_a_child_drops_the_links_that_loop_for_the_recursive_watch_above_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        let child = root.join("child");
        let sibling = root.join("sibling");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&sibling)?;
        std::fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, &child)?;
        std::os::unix::fs::symlink(&root, outside.join("back"))?;

        // From `root`, `back` is a loop. From `child`, the walk starts at `outside`
        // and can reach `sibling` through `back`.
        let (mut event_loop, _rx) = recording_event_loop();
        event_loop.add_watch(WatchPath::new(&root, None)?, true, true)?;
        assert!(!event_loop.watches.contains_key(&child.join("back")));
        event_loop.add_watch(WatchPath::new(&child, None)?, true, true)?;
        assert!(event_loop.watches.contains_key(&child.join("back/sibling")));

        event_loop.unwatch(child.clone())?;

        assert!(!event_loop.watches[&child].is_user_watch);
        assert!(event_loop.watches.contains_key(&sibling));
        for path in ["back", "back/sibling"] {
            assert!(
                !event_loop.watches.contains_key(&child.join(path)),
                "{path}"
            );
        }

        Ok(())
    }

    #[test]
    fn unwatching_an_outer_watch_keeps_what_a_nested_recursive_watch_covers() {
        let dir = testdir();
        let outer = dir.path().join("outer");
        let inner = outer.join("inner");
        let flat = inner.join("flat");
        std::fs::create_dir_all(&flat).unwrap();
        let mut event_loop = test_event_loop().unwrap();
        for (path, is_recursive) in [(&outer, true), (&inner, true), (&flat, false)] {
            event_loop
                .add_watch(WatchPath::new(path, None).unwrap(), is_recursive, true)
                .unwrap();
        }

        event_loop.unwatch(outer).unwrap();

        // `inner` still watches the entries that appear below `flat`.
        assert!(event_loop.watches[&flat].is_recursive);
    }

    #[test]
    fn unwatching_a_child_keeps_the_recursive_watch_above_it() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("write");

        watcher.watch_recursively(&tmpdir);
        watcher.watch_nonrecursively(&subdir);
        watcher.watcher.unwatch(&subdir).expect("unwatch");
        assert_eq!(
            watcher.watcher.watched_paths().expect("watched paths"),
            [WatchedPath::new(
                tmpdir.path().to_path_buf(),
                RecursiveMode::Recursive
            )]
        );

        std::fs::write(&file, "123").expect("write");

        rx.wait_unordered([expected(&file).modify_data_any()]);
    }

    #[test]
    fn nested_recursive_watch_keeps_its_spelling_under_an_outer_watch()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild)?;

        let mut event_loop = test_event_loop()?;

        event_loop.add_watch(
            WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
            true,
            true,
        )?;
        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;

        let reported = |event_loop: &EventLoop, path: &Path| {
            let watch = event_loop.watches.get(path).expect("watch");
            watch.reported_path.clone()
        };
        assert_eq!(reported(&event_loop, dir.path()), dir.path());
        assert_eq!(reported(&event_loop, &child), Path::new("reported-child"));
        assert_eq!(
            reported(&event_loop, &grandchild),
            Path::new("reported-child/grandchild")
        );

        event_loop.remove_watch(dir.path().to_path_buf(), false)?;

        assert_eq!(
            reported(&event_loop, &grandchild),
            Path::new("reported-child/grandchild")
        );

        Ok(())
    }

    #[test]
    fn rewatching_carved_out_child_does_not_restore_parent_recursive_state()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild)?;

        let mut event_loop = test_event_loop()?;

        event_loop.add_watch(WatchPath::new(dir.path(), None)?, true, true)?;
        event_loop.remove_watch(child.clone(), false)?;
        event_loop.add_watch(WatchPath::new(&child, None)?, false, true)?;
        event_loop.add_watch(
            WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
            false,
            true,
        )?;

        let child_watch = event_loop.watches.get(&child).expect("child watch");
        assert!(child_watch.is_user_watch);
        assert!(!child_watch.user_is_recursive);
        assert!(!child_watch.is_recursive);
        assert_eq!(child_watch.reported_path, PathBuf::from("reported-child"));
        assert!(!event_loop.watches.contains_key(&grandchild));

        Ok(())
    }

    #[test]
    fn create_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        rx.wait_unordered([expected(path).create_file()]);
    }

    #[test]
    fn write_file() {
        let tmpdir = testdir();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        let (mut watcher, mut rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::write(&path, b"123").expect("write");

        rx.wait_unordered([expected(&path).modify_data_any()]);
    }

    #[test]
    fn chmod_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");
        let mut permissions = file.metadata().expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        file.set_permissions(permissions).expect("set_permissions");

        rx.wait_unordered([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn rename_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(path).rename_any(), expected(new_path).create()]);
    }

    #[test]
    fn delete_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::remove_file(&file).expect("remove");

        // kqueue reports a write event on the directory when a file is deleted
        rx.wait_unordered([expected(tmpdir.path()).modify_data_any()]);
    }

    #[test]
    fn create_file_in_non_recursive_directory_with_existing_child() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let existing = tmpdir.path().join("existing");
        let created = tmpdir.path().join("created");
        std::fs::write(&existing, "").expect("write");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::write(&created, "").expect("write");

        // kqueue does not report which directory entry changed, so the backend
        // must not guess an arbitrary pre-existing child as the created path.
        rx.wait_unordered([expected(tmpdir.path()).modify_data_any()]);
    }

    #[test]
    fn delete_self_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&file);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_unordered([expected(file).remove_any()]);
    }

    #[test]
    fn delete_self_dir() {
        let tmpdir = testdir();
        let dir = tmpdir.path().join("dir");
        std::fs::create_dir(&dir).expect("create");

        let (mut watcher, mut rx) = watcher();
        watcher.watch_nonrecursively(&dir);

        std::fs::remove_dir(&dir).expect("remove");

        rx.wait_unordered([expected(&dir).remove_any()]);
    }

    #[test]
    #[ignore = "non-recursive kqueue directory watches do not report individual child events"]
    fn create_write_overwrite() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let overwritten_file = tmpdir.path().join("overwritten_file");
        let overwriting_file = tmpdir.path().join("overwriting_file");
        std::fs::write(&overwritten_file, "123").expect("write1");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::File::create(&overwriting_file).expect("create");
        std::fs::write(&overwriting_file, "321").expect("write2");
        std::fs::rename(&overwriting_file, &overwritten_file).expect("rename");

        rx.wait_unordered([
            expected(&overwriting_file).create_file(),
            expected(&overwriting_file).modify_data_any().multiple(),
            expected(&overwriting_file).rename_any(),
            expected(&overwritten_file).rename_any(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn create_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create");

        rx.wait_unordered([expected(&path).create_folder()]);
    }

    #[test]
    fn chmod_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        std::fs::set_permissions(&path, permissions).expect("set_permissions");

        rx.wait_unordered([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn rename_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_ordered([
            expected(&path).rename_any(),
            expected(&new_path).create_folder(),
        ]);
    }

    #[test]
    fn delete_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::remove_dir(&path).expect("remove");

        rx.wait_unordered([expected(path).remove_any()]);
    }

    #[test]
    #[ignore = "kqueue directory scans can miss the intermediate path between rapid renames"]
    fn rename_dir_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        let new_path2 = tmpdir.path().join("new_path2");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");
        std::fs::rename(&new_path, &new_path2).expect("rename2");

        rx.wait_unordered([
            expected(&path).rename_any(),
            expected(&new_path).create_folder(),
            expected(&new_path).rename_any(),
            expected(&new_path2).create_folder(),
        ]);
    }

    #[test]
    fn move_out_of_watched_dir() {
        let tmpdir = testdir();
        let subdir = tmpdir.path().join("subdir");
        let (mut watcher, mut rx) = watcher();

        let path = subdir.join("entry");
        std::fs::create_dir_all(&subdir).expect("create_dir_all");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&subdir);
        let new_path = tmpdir.path().join("entry");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(path).rename_any()]);
    }

    // kqueue can also miss files created and removed before child watches are installed.
    #[test]
    #[ignore = "expects inotify-style DataChange::Content and RemoveKind::File; kqueue emits Any"]
    fn create_write_write_rename_write_remove() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let file1 = tmpdir.path().join("entry");
        let file2 = tmpdir.path().join("entry2");
        std::fs::File::create_new(&file2).expect("create file2");
        let new_path = tmpdir.path().join("renamed");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&file1, "123").expect("write 1");
        std::fs::write(&file2, "321").expect("write 2");
        std::fs::rename(&file1, &new_path).expect("rename");
        std::fs::write(&new_path, b"1").expect("write 3");
        std::fs::remove_file(&new_path).expect("remove");

        rx.wait_ordered([
            expected(&file1).create_file(),
            expected(&file1).modify_data_content(),
            expected(&file2).modify_data_content(),
            expected(&file1).rename_any(),
            expected(&new_path).rename_any(),
            expected(&new_path).modify_data_content(),
            expected(&new_path).remove_file(),
        ]);
    }

    #[test]
    #[ignore = "kqueue directory scans can miss the intermediate path between rapid renames"]
    fn rename_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path1 = tmpdir.path().join("renamed1");
        let new_path2 = tmpdir.path().join("renamed2");

        std::fs::rename(&path, &new_path1).expect("rename1");
        std::fs::rename(&new_path1, &new_path2).expect("rename2");

        rx.wait_unordered([
            expected(&path).rename_any(),
            expected(&new_path1).rename_any(),
            expected(&new_path2).create(),
        ]);
    }

    #[test]
    fn set_file_mtime() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);

        file.set_modified(
            std::time::SystemTime::now()
                .checked_sub(Duration::from_secs(60 * 60))
                .expect("time"),
        )
        .expect("set_time");

        rx.wait_unordered([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn write_file_non_recursive_watch() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);

        std::fs::write(&path, b"123").expect("write");

        rx.wait_unordered([expected(path).modify_data_any()]);
    }

    #[test]
    fn write_to_a_hardlink_pointed_to_the_watched_file_triggers_an_event() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        let hardlink = tmpdir.path().join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&file);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        rx.wait_unordered([expected(file).modify_data_any()]);
    }

    #[test]
    fn recursive_creation() {
        let tmpdir = testdir();
        let nested1 = tmpdir.path().join("1");
        let nested2 = tmpdir.path().join("1/2");
        let nested3 = tmpdir.path().join("1/2/3");
        let nested4 = tmpdir.path().join("1/2/3/4");
        let nested5 = tmpdir.path().join("1/2/3/4/5");
        let nested6 = tmpdir.path().join("1/2/3/4/5/6");
        let nested7 = tmpdir.path().join("1/2/3/4/5/6/7");
        let nested8 = tmpdir.path().join("1/2/3/4/5/6/7/8");
        let nested9 = tmpdir.path().join("1/2/3/4/5/6/7/8/9");

        let (mut watcher, mut rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::create_dir_all(&nested9).expect("create_dir_all");

        rx.wait_unordered([
            expected(&nested1).create_folder(),
            expected(&nested2).create_folder(),
            expected(&nested3).create_folder(),
            expected(&nested4).create_folder(),
            expected(&nested5).create_folder(),
            expected(&nested6).create_folder(),
            expected(&nested7).create_folder(),
            expected(&nested8).create_folder(),
            expected(&nested9).create_folder(),
        ]);
    }

    #[test]
    fn kqueue_watcher_respects_event_kind_mask() {
        use crate::Watcher;
        use notify_types::event::EventKindMask;

        let tmpdir = testdir();
        let (tx, rx) = std::sync::mpsc::channel();

        // Create watcher with CREATE-only mask (no MODIFY events)
        let config = Config::default().with_event_kinds(EventKindMask::CREATE);

        let mut watcher = KqueueWatcher::new(tx, config).expect("create watcher");
        watcher
            .watch(tmpdir.path(), crate::RecursiveMode::Recursive)
            .expect("watch");

        let path = tmpdir.path().join("test_file");

        // Create a file - should generate CREATE event
        std::fs::File::create_new(&path).expect("create");

        // Small delay to let events propagate
        std::thread::sleep(Duration::from_millis(100));

        // Modify the file - should NOT generate event (filtered by mask)
        std::fs::write(&path, "modified content").expect("write modified");

        std::thread::sleep(Duration::from_millis(100));

        // Collect all events
        let events: Vec<_> = rx.try_iter().filter_map(|r| r.ok()).collect();

        // Should have CREATE event
        assert!(
            events.iter().any(|e| e.kind.is_create()),
            "Expected CREATE event, got: {events:?}"
        );

        // Should NOT have MODIFY event (filtered out)
        assert!(
            !events.iter().any(|e| e.kind.is_modify()),
            "Should not receive MODIFY events with CREATE-only mask, got: {events:?}"
        );
    }
}
