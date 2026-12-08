//! Open files use the server watch API from `packages/app/src/workspaces/files/model.tsx`.
//! A local chat releases its leases after five hidden, quiet minutes and reacquires them on
//! wake. Other holders keep shared watches live. Opening or showing a file renews its lease,
//! as does reconnecting an eligible session. The server expires leases after 24 hours and
//! caps them at 256 per directory. Older servers can reject the optional watch route.

mod dispatch;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak, mpsc};
use opencode_kit::client::Server;
use crate::{FilesHost, TreeLoadEvent, TreeRefresh, TreeRefreshEvent};

/// Physical address of a server watch. A window can have sessions on several servers.
#[derive(Clone, Hash, Eq, PartialEq)]
struct Address {
    base: String,
    directory: String,
    path: String,
}

struct Held {
    server: Server,
    holders: BTreeMap<String, Arc<Registration>>,
    managed: bool,
}

struct Registration {
    key: Address,
    sid: String,
    ready: mpsc::Sender<Weak<Self>>,
    wake: Option<rune::Waker>,
}

impl Registration {
    fn confirm(self: &Arc<Self>) {
        if self.ready.send(Arc::downgrade(self)).is_ok() && let Some(wake) = &self.wake { wake(); }
    }
}

pub struct Watches {
    held: HashMap<Address, Held>,
    confirmations: (mpsc::Sender<Weak<Registration>>, mpsc::Receiver<Weak<Registration>>),
}

impl Default for Watches {
    fn default() -> Self {
        Self { held: HashMap::new(), confirmations: mpsc::channel() }
    }
}

/// A change between the wake read and server registration has no filesystem event.
/// Refresh the live document after registration, or mark its cached contents stale.
pub(crate) fn poll_registered(host: &mut dyn FilesHost) {
    while let Ok(weak) = host.files_untracked().watches.confirmations.1.try_recv() {
        let Some(reg) = weak.upgrade() else { continue };
        let key = &reg.key;
        let sid = &reg.sid;
        let pane = host.files_untracked();
        if !pane.watches.held.get(key).and_then(|h| h.holders.get(sid)).is_some_and(|r| Arc::ptr_eq(r, &reg))
            || !pane.sessions.get(sid).is_some_and(|w| w.docs.contains_key(&key.path)) {
            continue;
        }
        let visible = host.files_watch_eligible(sid) == Some(true)
            && host.live_server().is_some_and(|server| server.base == key.base)
            && host.session_directory(sid) == Some(key.directory.as_str())
            && host.active_file_tab().is_some_and(|(id, path)| id == *sid && path.as_deref() == Some(&key.path));
        if visible {
            reload(host, sid, &key.path);
        } else {
            host.files_mut().reads.outdate(sid, &key.path);
        }
    }
}

impl Drop for Watches {
    fn drop(&mut self) {
        for (key, held) in self.held.drain() {
            dispatch::send(&held.server, key, dispatch::Event::Release, None);
        }
    }
}

fn address(server: &Server, directory: &str, path: &str) -> Address {
    Address { base: server.base.clone(), directory: directory.to_owned(), path: path.to_owned() }
}

#[derive(Clone, Copy, PartialEq)]
enum Reason { Reconcile, Show, Reconnect }

fn acquire(pane: &mut crate::FilesPane, server: &Server, key: Address, sid: &str, managed: bool, reason: Reason) {
    let watches = &mut pane.watches;
    let held = watches.held.entry(key.clone()).or_insert_with(|| Held {
        server: server.clone(), holders: BTreeMap::new(), managed,
    });
    let first = held.holders.is_empty();
    let new_owner = !held.holders.contains_key(sid);
    let registration = held.holders.entry(sid.to_owned()).or_insert_with(|| Arc::new(Registration {
        key: key.clone(), sid: sid.to_owned(), ready: watches.confirmations.0.clone(), wake: pane.waker.clone(),
    }));
    let notice = (managed && (new_owner || reason == Reason::Reconnect)).then(|| Arc::downgrade(registration));
    let event = if first { dispatch::Event::Acquire } else { dispatch::Event::Renew };
    if first || notice.is_some() || reason != Reason::Reconcile {
        dispatch::send(server, key, event, notice);
    }
}

/// A file opened or became visible. Refresh its lease even if already held.
pub fn watch(host: &mut dyn FilesHost, sid: &str, path: &str) -> bool {
    watch_for(host, sid, path, Reason::Show)
}

fn watch_for(host: &mut dyn FilesHost, sid: &str, path: &str, reason: Reason) -> bool {
    if !host.files_watch_owns_path(sid, path) { return false; }
    let managed = host.files_watch_eligible(sid);
    if managed == Some(false) { return false; }
    let Some(dir) = directory(host, sid, path) else { return false };
    let Some(server) = host.live_server().cloned() else { return false };
    acquire(host.files_mut(), &server, address(&server, &dir, path), sid, managed.is_some(), reason);
    true
}

fn release(pane: &mut crate::FilesPane, key: &Address, sid: &str) {
    let Some(held) = pane.watches.held.get_mut(key) else { return };
    held.holders.remove(sid);
    if held.holders.is_empty() {
        let held = pane.watches.held.remove(key).unwrap();
        dispatch::send(&held.server, key.clone(), dispatch::Event::Release, None);
    }
}

pub fn unwatch(host: &mut dyn FilesHost, sid: &str, path: &str) {
    let Some(dir) = directory(host, sid, path) else { return };
    let Some(server) = host.live_server() else { return };
    let key = address(server, &dir, path);
    release(host.files_mut(), &key, sid);
}

/// Called after window-wide reclamation establishes that no server retains this session ID.
pub fn forget_session(host: &mut dyn FilesHost, sid: &str) {
    let pane = host.files_mut();
    pane.prune_dead_shared_dirs();
    pane.forget_video_auth_session(sid);
    let held: Vec<_> = pane.watches.held.iter().filter(|(_, h)| h.holders.contains_key(sid)).map(|(k, _)| k.clone()).collect();
    for key in held { release(pane, &key, sid); }
}

/// Reconcile local open-file holders, using the owning server even for a parked session.
/// Acquire first so that transferring a shared file never drops its physical watch.
pub fn reconcile_local(host: &mut dyn FilesHost, desired: Vec<(Server, String, String, String)>) {
    let shown = host.active_file_tab();
    let mut refresh = None;
    let mut wanted = HashSet::new();
    for (server, dir, sid, path) in desired {
        if path.is_empty() || dir.is_empty() || crate::data::is_outside(&path) { continue; }
        let key = address(&server, &dir, &path);
        if !host.files_untracked().watches.held.get(&key).is_some_and(|h| h.holders.contains_key(&sid)) {
            acquire(host.files_mut(), &server, key.clone(), &sid, true, Reason::Reconcile);
            if shown.as_ref().is_some_and(|(s, p)| s == &sid && p.as_ref() == Some(&path))
                && host.live_server().is_some_and(|s| s.base == server.base)
                && host.files().reads.stale(&sid, &path)
            {
                refresh = Some((sid.clone(), path));
            }
        }
        wanted.insert((key, sid));
    }
    let mut remove = Vec::new();
    for (key, held) in &host.files_untracked().watches.held {
        if held.managed {
            for sid in held.holders.keys() {
                let owner = (key.clone(), sid.clone());
                if !wanted.contains(&owner) { remove.push(owner); }
            }
        }
    }
    for (key, sid) in remove {
        let pane = host.files_mut();
        if pane.sessions.get(&sid).is_some_and(|w| w.docs.contains_key(&key.path)) {
            // A read started under the old lease may finish after a rapid wake.
            pane.reads.clear(&sid, &key.path);
            pane.reads.outdate(&sid, &key.path);
        }
        release(pane, &key, &sid);
    }
    if let Some((sid, path)) = refresh { reload(host, &sid, &path); }
}

/// Renew the reconnecting server’s eligible watches. Remote sessions retain active-only renewal.
pub fn connected(host: &mut dyn FilesHost) {
    let active = host.active_session_id().map(str::to_owned);
    let mut renew: HashSet<_> = open_tabs(host).into_iter().collect();
    if let Some(server) = host.live_server() {
        let mut retired = Vec::new();
        for (key, held) in &host.files_untracked().watches.held {
            if key.base != server.base { continue; }
            for sid in held.holders.keys() {
                if held.managed {
                    // A shared tab strip lists its root. Its routed children can own
                    // documents and leases in different directories.
                    renew.insert((sid.clone(), key.path.clone()));
                } else if active.as_ref() != Some(sid) {
                    retired.push((key.clone(), sid.clone()));
                }
            }
        }
        for (key, sid) in retired { release(host.files_mut(), &key, &sid); }
    }
    for (sid, path) in renew {
        if host.files_watch_eligible(&sid).unwrap_or(active.as_ref() == Some(&sid)) {
            watch_for(host, &sid, &path, Reason::Reconnect);
        }
    }
    let primary = host
        .files_tree_shown_session()
        .or_else(|| host.active_session_id().map(str::to_owned));
    let other_sessions: Vec<String> = host
        .files()
        .sessions
        .keys()
        .filter(|sid| primary.as_deref() != Some(sid.as_str()))
        .cloned()
        .collect();
    if let Some(sid) = primary {
        let tracked = host.files().sessions.contains_key(&sid)
            || host.files_tree_shown_session().as_deref() == Some(sid.as_str());
        if tracked {
            crate::ops::refresh_workspace_tree(host, &sid, true);
        }
    }
    if !other_sessions.is_empty() {
        let pane = host.files_mut();
        for sid in other_sessions {
            if let Some(ws) = pane.sessions.get_mut(&sid) {
                if ws.tree_load.is_ready() {
                    ws.tree_refresh.step(TreeRefreshEvent::MarkStale);
                } else {
                    ws.tree_load.step(TreeLoadEvent::ResetFailed);
                }
            }
        }
    }
}

/// Reacts to server stream events that can create, modify, rename, or remove workspace files.
pub fn on_event(host: &mut dyn FilesHost, ty: &str, data: &serde_json::Value, event_sid: &str) {
    if ty == "filesystem.changed" {
        changed(host, data);
        return;
    }
    if !host.is_live() {
        return;
    }
    let mutates = match ty {
        "session.step.ended" | "session.execution.succeeded" | "session.revert.committed" => true,
        "session.tool.success" => tool_may_mutate_files(data),
        _ => false,
    };
    if mutates {
        notify_workspace_tree(host, event_sid, data["eventLocation"]["directory"].as_str());
    }
}

/// Whether a completed `session.tool.success` event may have created, edited, moved, or
/// removed files in the workspace.
fn tool_may_mutate_files(data: &serde_json::Value) -> bool {
    if data["metadata"]["filediff"].is_object() || data["metadata"]["files"].is_array() {
        return true;
    }
    match data["name"].as_str() {
        Some(name) => !matches!(
            name.to_ascii_lowercase().as_str(),
            "read" | "glob" | "grep" | "list" | "ls" | "webfetch" | "websearch" | "todoread" | "skill" | "question"
        ),
        None => false,
    }
}

fn same_directory(a: &str, b: &str) -> bool {
    opencode_kit::path::contains(a, b) && opencode_kit::path::contains(b, a)
}

/// Refreshes (if visible) or marks stale (if hidden) every ready workspace tree matching
/// `event_sid` or `event_dir`.
fn notify_workspace_tree(host: &mut dyn FilesHost, event_sid: &str, event_dir: Option<&str>) {
    let target_dir = event_dir
        .filter(|d| !d.is_empty())
        .or_else(|| {
            (!event_sid.is_empty())
                .then(|| host.session_directory(event_sid))
                .flatten()
                .filter(|d| !d.is_empty())
        })
        .map(str::to_owned);
    let matching: Vec<String> = host
        .files()
        .sessions
        .iter()
        .filter(|(sid, ws)| {
            if !ws.tree_load.is_ready() {
                return false;
            }
            if !event_sid.is_empty() && sid.as_str() == event_sid {
                return true;
            }
            let Some(target) = target_dir.as_deref() else {
                return false;
            };
            host.session_directory(sid)
                .filter(|d| !d.is_empty())
                .is_some_and(|d| same_directory(d, target))
        })
        .map(|(sid, _)| sid.clone())
        .collect();
    if matching.is_empty() {
        return;
    }
    let shown_tree = host.files_tree_shown_session();
    for sid in matching {
        if shown_tree.as_deref() == Some(sid.as_str()) {
            crate::ops::refresh_workspace_tree(host, &sid, false);
        } else if let Some(ws) = host.files_mut().sessions.get_mut(&sid) {
            ws.tree_refresh.step(TreeRefreshEvent::MarkStale);
        }
    }
}

/// `filesystem.changed`: an open file changed on disk (Desktop's `invalidateFromWatcher`,
/// `packages/app/src/workspaces/files/watcher.ts`), read again at once, keeping the view, for
/// each session holding it: in the session on screen whether its tab shows or not, in one off
/// screen when that session shows (`reload`). Matched by its absolute path inside each session's
/// folder, whatever the separators (Desktop compares them as they come, so on Windows a file in
/// a folder never matches). `.git` isn't a file anyone opens. Structural changes (adds, unlinks,
/// renames, or paths not yet in the tree) refresh the workspace tree when shown or mark it stale.
pub fn changed(host: &mut dyn FilesHost, data: &serde_json::Value) {
    let Some(file) = data["file"].as_str() else {
        notify_workspace_tree(host, "", data["eventLocation"]["directory"].as_str());
        return;
    };
    let mut reads = Vec::new();
    let mut refresh_sessions = Vec::new();
    let event = data["event"].as_str().unwrap_or("");
    let files = host.files();
    for (sid, ws) in files.sessions.iter() {
        let Some(path) = host
            .session_directory(sid)
            .and_then(|dir| super::data::relative_path(file, dir))
        else {
            continue;
        };
        if path == ".git" || path.starts_with(".git/") {
            continue;
        }
        if ws.docs.contains_key(&path) || files.reads.running(sid, &path) {
            reads.push((sid.clone(), path.clone()));
        }
        let structural = event != "change"
            || (!ws.known_files.contains(&path) && !ws.known_dirs.contains(&path));
        if structural && ws.tree_load.is_ready() {
            refresh_sessions.push(sid.clone());
        }
    }
    for (sid, path) in reads {
        reload(host, &sid, &path);
    }
    let shown_tree = host.files_tree_shown_session();
    for sid in refresh_sessions {
        if shown_tree.as_deref() == Some(sid.as_str()) {
            crate::ops::refresh_workspace_tree(host, &sid, false);
        } else if let Some(ws) = host.files_mut().sessions.get_mut(&sid) {
            ws.tree_refresh.step(TreeRefreshEvent::MarkStale);
        }
    }
}

/// `sid`'s `path` may have changed: read it again, keeping what shows meanwhile. A video's
/// player opens it again (its file changed under it). A session off screen reads nothing: its
/// file is marked stale and reads when the session shows (`shown`), so an agent rewriting many
/// files costs no reads for files nobody is looking at.
pub fn reload(host: &mut dyn FilesHost, sid: &str, path: &str) {
    let is_shown = host
        .visible_file_tabs()
        .iter()
        .any(|(s, p)| s == sid && p == path)
        || host
            .files()
            .mounted_image_pins
            .iter()
            .any(|(s, p)| s == sid && p == path);
    if !is_shown
        && host
            .files()
            .sessions
            .get(sid)
            .is_some_and(|ws| ws.evicted_docs.contains(path))
        && !host.files().reads.running(sid, path)
    {
        return;
    }
    if !is_shown && crate::image::is_image(path) {
        let pane_ro = host.files();
        if let Some(ws) = pane_ro.sessions.get(sid) {
            // Skip already-evicted hidden rasters unless a reload is already in flight (in which
            // case fall through so `reads` marks `Then::Again` for the newer disk revision).
            if ws.evicted_images.contains_key(path) && !pane_ro.reads.running(sid, path) {
                return;
            }
            if ws.images.contains_key(path) {
                let pane = host.files_mut();
                let evicted = pane
                    .sessions
                    .get_mut(sid)
                    .is_some_and(|ws| ws.evict_image(path));
                if evicted {
                    pane.reads.clear(sid, path);
                    pane.maybe_drop_image_cache();
                    return;
                }
                // Decode previously failed (`has_error()`, e.g. half-written PNG): drop the failed
                // handle and fall through so the repaired file reloads cleanly.
                if let Some(ws) = pane.sessions.get_mut(sid) {
                    ws.remove_image(path);
                }
                pane.maybe_drop_image_cache();
            }
        }
    }
    if host.active_session_id() != Some(sid) {
        host.files_mut().reads.outdate(sid, path);
        return;
    }
    super::trace::changed(sid, path);
    if super::video::is_video(path) {
        let pane = host.files_mut();
        pane.reads.clear(sid, path);
        pane.forget_video_auth(sid, path);
        if let Some(ws) = pane.sessions.get_mut(sid) {
            ws.videos.remove(path);
            ws.docs.remove(path);
        }
        crate::ops::ensure_file_loaded(host, sid, path);
        return;
    }
    crate::ops::read_file(host, sid, path, true);
}

/// Session `sid` came on screen: re-arm any open file watches deferred while it was off screen,
/// read files that changed while it was off silently (the shown tab first), and refresh a stale
/// visible workspace tree.
pub fn shown(host: &mut dyn FilesHost, sid: &str) {
    if let Some(server) = host.live_server() {
        let paths: Vec<_> = host.all_open_file_tabs().into_iter()
            .filter(|(s, path)| s == sid && directory(host, sid, path).is_some_and(|dir|
                !host.files_untracked().watches.held.get(&address(server, &dir, path))
                    .is_some_and(|h| h.holders.contains_key(sid))))
            .collect();
        for (_, path) in paths { watch(host, sid, &path); }
    }
    if host.files_tree_shown_session().as_deref() == Some(sid)
        && host
            .files()
            .sessions
            .get(sid)
            .is_some_and(|w| w.tree_load.is_ready() && w.tree_refresh == TreeRefresh::Stale)
    {
        crate::ops::refresh_workspace_tree(host, sid, false);
    }
    let mut stale = host.files().reads.stale_in(sid);
    if stale.is_empty() {
        return;
    }
    let first = host.active_file_tab().and_then(|(_, path)| path);
    if host.files_watch_eligible(sid).is_some() {
        stale.retain(|p| Some(p) == first.as_ref());
    }
    stale.sort_by_key(|p| Some(p) != first.as_ref());
    for path in stale {
        reload(host, sid, &path);
    }
}

/// The stream came back: a change made while the server was away went unreported, so every
/// open file reads again once, the shown one first (one read at a time per file, as in a burst).
pub fn reread(host: &mut dyn FilesHost) {
    let visible = host.visible_file_tabs();
    for (sid, path) in open_tabs(host) {
        let (has_doc, evicted_vis) = host.files().sessions.get(&sid).map_or((false, false), |w| {
            let has_doc = w.docs.contains_key(&path);
            let evicted_vis = !has_doc
                && w.doc_evicted(&path)
                && visible.iter().any(|(s, p)| s == &sid && p == &path);
            (has_doc, evicted_vis)
        });
        if has_doc {
            reload(host, &sid, &path);
        } else if evicted_vis {
            crate::ops::ensure_file_loaded(host, &sid, &path);
        }
    }
}

/// Every session's open file tabs, the shown one first.
pub fn open_tabs(host: &dyn FilesHost) -> Vec<(String, String)> {
    let shown = host.active_file_tab().and_then(|(sid, path)| Some((sid, path?)));
    let mut tabs: Vec<(String, String)> = shown.iter().cloned().collect();
    for (sid, path) in host.all_open_file_tabs() {
        if shown.as_ref() != Some(&(sid.clone(), path.clone())) {
            tabs.push((sid, path));
        }
    }
    tabs
}

/// The folder `sid`'s file `path` is in, when the server can watch it.
fn directory(host: &dyn FilesHost, sid: &str, path: &str) -> Option<String> {
    if !host.is_live() || path.is_empty() || crate::data::is_outside(path) {
        return None;
    }
    host.session_directory(sid)
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
}
