//! Subagents as Desktop shows them: the running-work capsule above the composer
//! (`app/src/session/composer/activity-chips.tsx`), background shell tracking and output
//! followers (`shells`), and a subagent's own page status bar (`reply`).
//!
//! A subagent runs while its child session, or any session below it, runs, or while its tree
//! still runs a background job. A background call's tool part finishes at once, so the call's
//! own status only counts until it names its child.

#![forbid(unsafe_code)]

pub mod activity;
mod cache;
pub mod jobs;
pub mod marks;
pub mod reply;
pub mod shells;
mod children;
pub use children::{active_children, child_icon};

pub use cache::running_subagents;
pub use marks::SubagentFailures;

use std::collections::HashSet;

use opencode_kit::model::{SessionInfo, Transcript};
use rune::{El, KeyEvent, Tx, col, el, icon, row, text};
use rune_knobs::{Knob, Knobs};
use session_view::focus::FocusExt;
use session_view::odometer::odometer;
use session_view::palette::{Elevate as _, Pal};
use session_view::roll::SLIDE;
use session_view::style::{INSTANT, UI};

pub use session_view::knobs::CAPSULE_RADIUS;
pub use session_view::subagent_card::{elapsed, run_time};
pub use shells::follow as shell_follow;
pub use shells::tail as shell_tail;
pub use shells::view as shells_view;
pub use shells::{JobListReply, Shell, Shells, StopTarget, SubagentJob, SubagentReply, SubagentRequest, apply_reply, execute_request};

/// The subagent capsule's fill: 1 is Desktop's (the composer's surface), 0 a bare hairline.
pub const CAPSULE_FILL: Knob = Knob::new("Capsule fill", 0.0, 1.0, 1.0).about("How solid the subagent capsule fill is");
/// Its hairline: 1 is Desktop's raised ring (the composer's), 0 the faint muted border.
pub const CAPSULE_RING: Knob = Knob::new("Capsule ring", 0.0, 1.0, 1.0).about("Strength of the subagent capsule hairline");

/// A composer pill's height (`composer-lane.css:7`).
pub const CHIP_H: f32 = session_view::jump::CHIP_H;

/// One running subagent of a session, for the capsule's list.
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub session: String,
    pub agent: String,
    pub label: String,
    pub started: i64,
}

/// Display labels and provider logo for a subagent's model in `SubagentBar` and activity rows
/// (`subagent-bar.tsx:16`, `activity-chips.tsx:22`, `opencode#68460`).
#[derive(Clone, Debug)]
pub struct SubagentModel {
    pub provider: Option<String>,
    pub provider_icon: Option<&'static rune::Icon>,
    pub name: String,
    pub variant: Option<String>,
}

/// Object-safe host boundary for the subagents activity capsule, background shells, shell output
/// followers, and subagent reply bar.
pub trait SubagentsHost: opencode_kernel::AppEnv + opencode_kernel::AppFeedback {
    /// Background shells state (tracked read).
    fn shells(&self) -> &Shells;
    /// Background shells state (tracked write — callers only invoke when mutating).
    fn shells_mut(&mut self) -> &mut Shells;

    /// Whether a child opens with an editable chat composer.
    fn editable_child(&self, _session: &str) -> bool { false }

    /// Native server work supports the activity panel's stop-tree endpoint.
    fn server_child(&self, _session: &str) -> bool { true }

    fn needs_input(&self, _session: &str) -> bool { false }

    /// Metadata for session `id`, if loaded.
    fn session_info(&self, id: &str) -> Option<&SessionInfo>;
    fn activity_parent<'a>(&'a self, session: &str) -> Option<&'a str> {
        self.session_info(session)?.parent.as_deref()
    }
    fn visible_child(&self, _session: &str) -> bool { true }

    /// All loaded session metadata (used by [`child_of`] to resolve unnamed subagent calls).
    fn sessions(&self) -> &[SessionInfo];
    /// Transcript for session `id`, if loaded (untracked read preferred to avoid unrelated rebuilds).
    fn transcript(&self, id: &str) -> Option<&Transcript>;
    /// Monotonic version of the host's transcripts map, used to memoize followable shell calls
    /// across polls. Returns `None` when the host does not track transcript versions.
    fn transcripts_version(&self) -> Option<u64> {
        None
    }
    /// Monotonic version of `session`'s own transcript, used to memoize followable shell calls
    /// across interleaved subagent/background streams.
    fn transcript_version(&self, _session: &str) -> Option<u64> {
        self.transcripts_version()
    }
    /// Session `session`'s first message that may have changed since version `since` of
    /// [`Self::transcripts_version`], when only a streamed reply's writes came between; `None`
    /// when anything else may have changed it.
    fn transcript_changed_from(&self, _session: &str, _since: u64) -> Option<usize> {
        None
    }
    /// Unique `(shells_cell, running_cell, sessions_cell)` identity disambiguating thread-local
    /// caches across multiple host windows sharing `ServerData`.
    fn host_cache_id(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
    /// Monotonic version of `shells()` when tracked by the host.
    fn shells_version(&self) -> Option<u64> {
        None
    }
    /// Monotonic version of `running_sessions()` when tracked by the host.
    fn running_sessions_version(&self) -> Option<u64> {
        None
    }
    /// Monotonic version of `sessions()` when tracked by the host.
    fn session_infos_version(&self) -> Option<u64> {
        None
    }
    /// Set of currently running session IDs.
    fn running_sessions(&self) -> &HashSet<String>;
    /// When `child`'s current run started (epoch ms), combining `created`, `idle`, `call`, and
    /// any live-observed start timestamp tracked by the host.
    fn run_started(&self, child: &str, call: Option<i64>) -> i64 {
        let info = self.session_info(child);
        let created = info.map_or(0, |i| i.created);
        let idle = info.and_then(|i| i.idle.get()).unwrap_or(0);
        created.max(idle).max(call.unwrap_or(0))
    }

    /// Whether background activity (subagents and background shells) is shown over the composer.
    fn background_activity_enabled(&self) -> bool {
        true
    }
    /// Whether the composer has no text, attachments, or quotes (used for Esc-to-parent on a
    /// subagent's page).
    fn composer_is_empty(&self) -> bool {
        false
    }
    /// Whether the window is at least 640 pt wide (`sm:` breakpoint), showing the `ESC` keycap
    /// on the subagent status bar.
    fn shows_esc_keycap(&self) -> bool {
        true
    }
    /// Resolved provider, model name, and optional variant for subagent `id`
    /// (`packages/app/src/session/composer/region.tsx:565-583`).
    fn subagent_model(&self, _id: &str) -> Option<SubagentModel> {
        None
    }
    /// Whether subagent `id`, or a session below it, waits on a permission or question.
    fn subagent_waiting(&self, _id: &str) -> bool {
        false
    }
    /// Whether subagent `id`'s latest live step failed or is waiting to retry over SSE.
    fn subagent_failed(&self, _id: &str) -> bool {
        false
    }
    /// Untracked read of the host's live subagent step-failure tracker, used to skip no-op
    /// mutations without dirtying [`rune::Tracked`] state.
    fn subagent_failures_untracked(&self) -> Option<&SubagentFailures> {
        None
    }
    /// Tracked mutable access to the host's live subagent step-failure tracker (invoked only
    /// after [`Self::subagent_failures_untracked`] confirms the set will change).
    fn subagent_failures_mut(&mut self) -> Option<&mut SubagentFailures> {
        None
    }
    /// Whether shell call `call`'s timeline console is currently open (and thus follows its
    /// shell's live output).
    fn is_shell_console_open(&self, call: &session_view::tools::Call<'_>) -> bool {
        let _ = call;
        false
    }

    /// Live look-and-feel knobs (capsule fill/ring/radius, popover motion).
    fn knobs(&self) -> &Knobs;

    /// Prefetches session `id` in the background (as its row shows or is hovered in the activity list).
    fn prefetch_session(&self, id: &str) {
        let _ = id;
    }
    /// Opens subagent `child` from `parent` (inserting placeholder `SessionInfo` + fetching info
    /// when not yet loaded, then navigating to `child`).
    fn open_subagent_session(&mut self, parent: &str, child: &str, title: &str, agent: &str, tx: &mut Tx);
    /// Navigates to session `id` (used when returning from a subagent to its parent).
    fn navigate_to_session(&mut self, id: &str, tx: &mut Tx);
    /// Called after the activity capsule toggles (e.g. to close sibling composer popovers such
    /// as the todo list).
    fn on_activity_toggled(&mut self, open: bool) {
        let _ = open;
    }
    /// Schedules a background shell/subagent server request (or executes inline when
    /// `sync_if_headless` is true in headless mode).
    fn spawn_shell_request(&mut self, job: SubagentJob);
    /// Reconciles active sessions and background jobs with the server after a subagent stop
    /// settles, clearing stale entries if the server already settled them or an SSE event was
    /// missed.
    fn reconcile_subagent_stop(&mut self) {}

    /// Identifies the currently active server so per-server job trackers and `Unsupported` flags
    /// stay isolated across server switches.
    fn server_scope(&self) -> &str {
        ""
    }

    /// Dedicated whole-second clock for the open activity panel's elapsed labels. Kept outside
    /// [`Shells`] so 1-second ticks dirty only the open panel, never the timeline (`ours.md` §3.2).
    fn activity_clock_sec(&self) -> i64 {
        self.now_ms().div_euclid(1000)
    }

    /// Updates the host's dedicated activity-panel clock second.
    fn set_activity_clock_sec(&mut self, _second: i64) {}
}

/// `id` and its loaded parents, up to 32 steps.
pub fn ancestors<'a>(host: &'a dyn SubagentsHost, id: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::successors(Some(id), move |cur| host.activity_parent(cur)).take(33)
}

/// Whether `id` is `ancestor` or a session below it.
pub fn descends(host: &dyn SubagentsHost, id: &str, ancestor: &str) -> bool {
    ancestors(host, id).take(32).any(|cur| cur == ancestor)
}

/// Whether `id` or anything below it is running.
pub fn subtree_running(host: &dyn SubagentsHost, id: &str) -> bool {
    host.running_sessions().iter().any(|r| descends(host, r, id))
}

/// Subscribe the status bar's region to whole seconds, even while a tool emits no events.
/// The visible-run poll in `timeline-extras::agent_rows` owns the existing 1 Hz wake.
pub fn run_clock(host: &dyn SubagentsHost) -> i64 {
    host.now_second_ms()
}

/// The open activity panel's elapsed-time clock, backed by the host's dedicated clock slot so
/// ticking never dirties [`Shells`] or the timeline (`ours.md` §3.2).
pub(crate) fn panel_clock(host: &dyn SubagentsHost) -> i64 {
    match host.activity_clock_sec() { 0 => host.now_second_ms(), second => second * 1000 }
}

/// Closes the activity menu and opens a subagent's session from its parent's timeline.
pub fn open_child(host: &mut dyn SubagentsHost, parent: &str, child: &str, title: &str, agent: &str, tx: &mut Tx) {
    shells::set_open(host, false);
    host.open_subagent_session(parent, child, title, agent, tx);
}

/// The open session is a subagent's, with the session that started it known.
pub fn has_parent(host: &dyn SubagentsHost) -> bool {
    host.active_session_id().and_then(|id| host.session_info(id)).is_some_and(|s| s.parent.is_some())
}

/// Navigates from a subagent's session back to the session that started it.
pub fn open_parent(host: &mut dyn SubagentsHost, tx: &mut Tx) -> bool {
    let Some(id) = host.active_session_id() else { return false };
    let Some(parent) = host.session_info(id).and_then(|s| s.parent.clone()) else { return false };
    host.navigate_to_session(&parent, tx);
    true
}

/// The child session a call runs in: the one it names, or before it says, the parent's newest
/// child whose title starts with the call's description (`taskSession`).
pub fn child_of<'a>(host: &'a dyn SubagentsHost, parent: &str, named: Option<&'a str>, description: &str) -> Option<&'a str> {
    named.or_else(|| {
        host.sessions()
            .iter()
            .filter(|x| x.parent.as_deref() == Some(parent) && (description.is_empty() || x.title.starts_with(description)))
            .max_by_key(|x| x.created)
            .map(|x| x.id.as_str())
    })
}

/// Toggles the activity capsule popover and notifies the host and popover motion system.
pub fn toggle_activity(host: &mut dyn SubagentsHost, tx: &mut Tx) {
    let next = !host.shells().activity.is_open();
    shells::set_open(host, next);
    let open = host.shells().activity.is_open();
    host.on_activity_toggled(open);
    session_view::popover::motion::toggled(host.knobs(), tx, open);
}

/// Whether the activity capsule currently has any running work to show for session `id`.
pub fn has_capsule(host: &dyn SubagentsHost, id: &str) -> bool {
    let (subs, scr, sh) = counts(host, id);
    subs + scr + sh > 0
}

/// The native activity capsule (packages/app/src/session/composer/activity-chips.tsx).
pub fn capsule<H: SubagentsHost + 'static>(host: &H, p: &Pal, id: &str) -> Option<El> {
    let (agents, scripts, shells) = counts(host, id);
    let count = agents + scripts + shells;
    if count == 0 {
        // The last shell can finish while its output is open. Keep the popover's anchor until dismissal.
        return host.shells().activity.shown().filter(|(sh, ..)| sh.session == id)
            .map(|_| el().key("activity-chip").w(0.0).h(CHIP_H).inert());
    }
    let label = activity::summary(count);
    let mut chip = chip(host, p, "activity-chip", label.clone(), host.shells().activity.is_open())
        .pl(8.0).gap(6.0)
        .child(session_view::style::activity_ring_sized(p, 16.0));
    let count_text = count.to_string();
    if let Some(suffix) = label.strip_prefix(&count_text).filter(|_| !host.reduced_motion()) {
        chip = chip.animate_layout().animated_changes().motion(SLIDE).child(row().key("chip-summary").center_y()
            .child(odometer(format!("chip-count-{id}"), count_text, count as f64, UI, p.text))
            .child(text(suffix.to_owned()).font(UI).color(p.text)));
    } else {
        chip = chip.child(text(label).font(UI).color(p.text));
    }
    Some(chip.on_press(|s: &mut H, tx: &mut Tx| toggle_activity(s, tx)))
}

pub fn counts(host: &dyn SubagentsHost, id: &str) -> (usize, usize, usize) {
    (active_children(host, id).len(), jobs::scripts(host, id).len(), shells::running_for(host, id).len())
}

/// The capsule every pill over the composer shares (`[data-composer-pill]`,
/// `composer-lane.css:2-56`): 32 tall, 10 in, 8 between its parts, 8 pt corners (the Capsule
/// radius knob), filled like the composer and raised (`--v2-elevation-raised`); hover and
/// press lay their overlays on it. While its list is `open` it steps onto the list's layer
/// (layer 1, layer 2 in dark) with no overlay. The Capsule fill and ring knobs thin its
/// surface and hairline.
pub fn chip(host: &dyn SubagentsHost, p: &Pal, key: &str, label: String, open: bool) -> El {
    chip_with_knobs(host.knobs(), p, key, label, open)
}

/// [`chip`] parameterized directly by `knobs`, usable without a full [`SubagentsHost`].
pub fn chip_with_knobs(knobs: &Knobs, p: &Pal, key: &str, label: String, open: bool) -> El {
    let solid = knobs.get(&CAPSULE_FILL);
    let bg = match (open, p.dark) {
        (false, _) => session_view::composer::composer_fill(p),
        (true, false) => p.layer1,
        (true, true) => p.layer2,
    };
    let [far, near, ring, edge] = p.raised;
    let thin = |sh: rune::Shadow| rune::Shadow { color: sh.color.alpha(sh.color.a * solid), ..sh };
    let ring = rune::Shadow { color: p.border_muted.mix(ring.color, knobs.get(&CAPSULE_RING)), ..ring };
    let chip = row()
        .key(key)
        .role("button")
        .label(label)
        .expanded(open)
        .focus_default(p)
        .h(session_view::jump::chip_height())
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(knobs.get(&CAPSULE_RADIUS))
        .fill(bg.alpha(bg.a * solid))
        .box_shadow(thin(edge))
        .box_shadow(ring)
        .box_shadow(thin(near))
        .box_shadow(thin(far))
        .hover_motion(INSTANT, INSTANT);
    if open { chip } else { chip.hover(p.hover).press(p.pressed) }
}

/// The capsule's list (`session-activity-panel`): a floating menu above the capsule, start
/// edges aligned, one 28pt row per running subagent with a type pictogram, a named agent's badge
/// (none for the default `general`), its task in muted text, and its run time in a shared
/// right-aligned 11pt trailing column, then one per background script or shell with its mark
/// and command. The task fills the space before the trailing column and fades out where it's
/// cut once the menu reaches [`PANEL_W`], the width a shell's panel opens at, so a list with
/// shells in it opens at that width and drilling in doesn't jump. Hovering a stoppable row
/// swaps its run time for a Stop pill that asks for confirmation (`shells_view::end`).
/// Local child rows keep their elapsed time. Past 270pt the rows scroll inside the menu, fading only where
/// rows hide under its edge, and nothing draws outside it. Its corners are concentric with the
/// rows' (`PANEL_PAD` + `ROW_RADIUS`), the lit row on `row_active` as every popover's is.
pub fn panel<H: SubagentsHost + 'static>(host: &H, p: &Pal, id: &str) -> Option<El> {
    if !host.shells().activity.is_open() {
        return None;
    }
    if host.shells().activity.shown().is_some() {
        return shells_view::panel(host, p, id);
    }
    let layout = prepare_panel_layout(host, id)?;
    let clock = panel_clock(host);
    let mut list = col().key("activity-list").w_full().padding(PANEL_PAD);
    for it in &layout.items {
        let (parent, child, title, agent) = (id.to_owned(), it.session.clone(), it.label.clone(), it.agent.clone());
        let (visible, hover, stop_key) = (child.clone(), child.clone(), child.clone());
        let name = subagent_name(it);
        let model = host.subagent_model(&it.session);
        let ms = (it.started > 0).then(|| clock - it.started);
        let server_child = host.server_child(&it.session);
        let end_el = if server_child {
            shells_view::end(host, p, &it.session, activity::Kind::Subagent, ms, layout.time_w)
        } else {
            row().key("end").w(shells_view::panel_end_w(layout.time_w)).justify_end().center_y()
                .children(ms.map(|ms| run_time(format!("time-{child}"), ms, ELAPSED, p.muted)))
        };
        let row = build_subagent_row_shell(host, p, it, name, model.as_ref(), end_el)
            .on_visible(move |s: &mut H, on, tx: &mut Tx| prefetch_on_visible(s, &visible, on, tx))
            .on_hover_change(move |s: &mut H, inside, tx: &mut Tx| prefetch_on_hover(s, &hover, inside, tx))
            .on_press(move |s: &mut H, tx: &mut Tx| open_child_instant(s, &parent, &child, &title, &agent, tx));
        list = list.child(if server_child {
            row.on_key(move |s: &mut H, ev: &KeyEvent, tx: &mut Tx| shells_view::stop_on_delete(s, &stop_key, activity::Kind::Subagent, ev, tx))
        } else { row });
    }
    if !layout.items.is_empty() && (!layout.scripts.is_empty() || !layout.shell_items.is_empty()) {
        list = list.child(el().key("activity-sep").w_full().py(4.0).child(session_view::popover::divider(p, "rule")));
    }
    for sc in &layout.scripts {
        list = list.child(shells_view::script_row(host, p, sc, layout.time_w));
    }
    for sh in &layout.shell_items {
        list = list.child(shells_view::row_of(host, p, sh, layout.time_w));
    }
    // `MenuScroll` (`activity-chips.tsx:214`). What it holds comes in with the list, not on fades
    // of its own.
    let rows = session_view::scroller::scroller(format!("activity-scroll-{id}"))
        .bar(session_view::scroller::Bar::MenuScroll)
        .build::<H>(p, col().w_full().h(layout.h).scroll_edge_fade(12.0).scroll_margin(PANEL_PAD).instant_changes(), list);
    Some(build_panel_frame(host.knobs(), p, id, layout.width, layout.label, rows).on_press(|_: &mut H| {}))
}

struct PanelLayout {
    items: Vec<Running>,
    scripts: Vec<jobs::Script>,
    shell_items: Vec<Shell>,
    time_w: f32,
    width: f32,
    h: f32,
    label: String,
}

fn prepare_panel_layout(host: &dyn SubagentsHost, id: &str) -> Option<PanelLayout> {
    let items = active_children(host, id);
    let scripts = jobs::scripts(host, id);
    let shell_items: Vec<Shell> = shells::running_for(host, id).into_iter().cloned().collect();
    if items.is_empty() && scripts.is_empty() && shell_items.is_empty() {
        return None;
    }
    let clock = panel_clock(host);
    // Parley shapes an empty string as a synthetic space for caret metrics (`full_width()` > 0),
    // so an unguarded `measure("")` would count a ghost badge and gap.
    let width = |t: &str, style| if t.is_empty() { 0.0 } else { rune::text::measure(t, &[], style, None).0 };
    // A named agent's badge and its gap, then the task: each row's own, with no shared column.
    let task_w = |it: &Running| {
        let name = subagent_name(it);
        let badge = if name.is_empty() { 0.0 } else { shells_view::badge_w(&name) + 6.0 };
        let waiting = if host.needs_input(&it.session) { width(opencode_i18n::t!("rune.activity.input"), UI) + 6.0 } else { 0.0 };
        badge + width(&it.label, UI) + waiting
    };
    let label_w = items.iter().map(task_w).fold(0.0, f32::max);
    let commands = scripts.iter().map(|sc| sc.label.as_str()).chain(shell_items.iter().map(|sh| sh.command.as_str()));
    let command_w = commands.map(|c| width(&rune::text::collapse_whitespace(c), shells_view::COMMAND)).fold(0.0, f32::max);
    let span = label_w.max(command_w);
    let starts = items.iter().map(|it| it.started).chain(scripts.iter().map(|sc| sc.started)).chain(shell_items.iter().map(|sh| sh.started));
    let time_w = starts.map(|started| shells_view::time_w((started > 0).then(|| clock - started))).fold(0.0, f32::max);
    // Panel inset 4 + hairline 0.5, row inset 4, then the mark, the task (or command) and the
    // shared trailing column, 6 after the mark and 2 (`6 + END_GAP_EXTRA`) before the column.
    let natural = 2.0 * (PANEL_PAD + 0.5 + 4.0) + 16.0 + 6.0 + span + 6.0 + shells_view::END_GAP_EXTRA + shells_view::panel_end_w(time_w);
    // A list with shells opens as wide as a shell's panel, so drilling into one doesn't jump.
    let width = if shell_items.is_empty() { natural.clamp(PANEL_MIN_W, PANEL_W).ceil() } else { PANEL_W };
    let n = items.len() + scripts.len() + shell_items.len();
    let sep_h = if !items.is_empty() && (!scripts.is_empty() || !shell_items.is_empty()) { 9.0 } else { 0.0 };
    let h = (n as f32 * panel_row() + sep_h + 2.0 * PANEL_PAD).min(PANEL_MAX_H);
    let label = activity::summary(n);
    Some(PanelLayout { items, scripts, shell_items, time_w, width, h, label })
}

/// The agent's name in its column: none for the default `general` agent (`events::agent_name`).
fn subagent_name(it: &Running) -> String {
    session_view::activity::events::agent_name(Some(&it.agent)).unwrap_or_default()
}

fn build_subagent_row_shell(host: &dyn SubagentsHost, p: &Pal, it: &Running, name: String, model: Option<&SubagentModel>, end_el: El) -> El {
    let chat = host.editable_child(&it.session);
    let kind = if chat { opencode_i18n::t!("rune.activity.chat") } else { opencode_i18n::t!("rune.activity.subagent") };
    let waiting = host.needs_input(&it.session);
    let mut r = row()
        .key(format!("sub-{}", it.session))
        .role("menuitem")
        .label(format!("{} · {kind}{}", it.label, if waiting { format!(" · {}", opencode_i18n::t!("rune.activity.input")) } else { String::new() }))
        .w_full()
        .h(panel_row())
        .px(4.0)
        .gap(6.0)
        .center_y()
        .radius(ROW_RADIUS)
        .focus_default(p)
        .hover(p.row_active)
        .hover_motion(INSTANT, INSTANT)
        .hover_group_focus()
        .child(if host.server_child(&it.session) {
            marks::subagent_lead(p, model.and_then(|m| m.provider_icon), marks::subagent_dot(host, p, &it.session))
        } else {
            icon(child_icon(chat), 16.0).color(p.icon_muted)
        })
        // A `general` row's task sits right after the leading glyph; a named agent's compact badge
        // comes before its task.
        .children((!name.is_empty()).then(|| session_view::popover::badge(p, &name).key("agent")))
        .child(text(it.label.clone()).key("label").dir(rune::Direction::Auto).font(UI).color(p.muted).truncate_fade_width(shells_view::TITLE_FADE_EM).grow(1.0).shrink().min_w(0.0))
        .children(waiting.then(|| text(opencode_i18n::t!("rune.activity.input")).font(UI).color(p.muted)))
        .child(end_el);
    if let Some(m) = model {
        let mut tip = match &m.variant {
            Some(v) => format!("{} {}", m.name, opencode_kit::model::capitalize(v)),
            None => m.name.clone(),
        };
        if let Some(provider) = m.provider.as_deref().filter(|pr| !pr.is_empty() && !m.name.starts_with(*pr)) {
            tip = format!("{tip} · {provider}");
        }
        let side = if opencode_i18n::direction() == opencode_i18n::Direction::Rtl { rune::Side::Right } else { rune::Side::Left };
        r = r.help(tip).help_side(side);
    }
    r
}

fn build_panel_frame(knobs: &Knobs, p: &Pal, id: &str, width: f32, label: String, rows: El) -> El {
    col()
        .key(format!("activity-panel-{id}"))
        .role("menu")
        .label(label)
        .above(format!("activity-chip-{id}"), 8.0)
        .w(width)
        .radius(PANEL_RADIUS)
        .fill(p.layer1)
        .elevate(p.floating)
        .clip_soft(0.0)
        .transition(session_view::popover::motion::transition(knobs, rune::Side::Top, rune::Align::Start))
        .child(rows)
}

/// A row coming on screen prefetches its session; one scrolling within the list asks nothing
/// more (`on_layout` would ask on every frame of the scroll).
fn prefetch_on_visible(host: &mut dyn SubagentsHost, id: &str, on: bool, tx: &mut Tx) {
    tx.live_only();
    if on {
        host.prefetch_session(id);
    }
}

fn prefetch_on_hover(host: &mut dyn SubagentsHost, id: &str, inside: bool, tx: &mut Tx) {
    tx.live_only();
    if inside {
        host.prefetch_session(id);
    }
}

fn open_child_instant(host: &mut dyn SubagentsHost, parent: &str, child: &str, title: &str, agent: &str, tx: &mut Tx) {
    tx.instant();
    open_child(host, parent, child, title, agent, tx);
}

pub(crate) const PANEL_PAD: f32 = 4.0;
/// A row's corners inside the list's 4 pt inset.
pub(crate) const ROW_RADIUS: f32 = 4.0;
/// The list's corners: concentric with its rows' (`popover::Look::radius`).
pub(crate) const PANEL_RADIUS: f32 = PANEL_PAD + ROW_RADIUS;
/// The list's width bounds; a shell's panel opens at the widest, so drilling in never jumps.
const PANEL_MIN_W: f32 = 240.0;
pub(crate) const PANEL_W: f32 = 420.0;
pub(crate) fn panel_row() -> f32 {
    if session_view::style::hover_none() { 44.0 } else { 28.0 }
}
/// Desktop's `max-height: min(270px, …)`.
const PANEL_MAX_H: f32 = 270.0;

/// The run time in the list: 11pt, tabular figures.
pub(crate) const ELAPSED: rune::TextStyle = rune::TextStyle::new(11.0, 440.0).lh(16.0).features("\"tnum\"");
