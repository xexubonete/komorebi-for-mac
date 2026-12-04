#![deny(clippy::unwrap_used, clippy::expect_used)]

use crate::window_manager::WindowManager;
use crate::window_manager_event::WindowManagerEvent;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[derive(Copy, Clone, Debug)]
pub struct Notification {
    pub monitor_idx: usize,
    pub workspace_idx: usize,
    pub triggered_by: WindowManagerEvent,
    /// Which user-navigation generation this was raised in. See [`USER_WORKSPACE_GENERATION`].
    pub generation: u64,
}

/// Bumped every time the user changes workspace themselves.
///
/// Reconciliation carries a fixed destination and is acted on some time after it was
/// raised. Changing workspace quickly -- 3 to 2 to 1 -- leaves a request for workspace 2
/// in flight, and by the time it runs the user is on 1 and gets pulled back. Comparing
/// generations tells a request that still describes where the user is from one that has
/// been overtaken.
pub static USER_WORKSPACE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The window komorebi focused itself, most recently.
///
/// Focusing a window makes macOS report a focus change, which arrives indistinguishable
/// from the user clicking on it. Changing workspace focuses the window waiting there, so
/// moving 3 -> 2 -> 1 quickly leaves komorebi reacting to its own focus changes for
/// workspaces the user is passing through -- and reconciling back to one of them.
///
/// This used to be a queue with the record removed on the first match, and that was the
/// bug: **one focus produces several reports**, not one. Focusing a window makes macOS
/// send AXFocusedWindowChanged, then AXApplicationActivated, then AXMainWindowChanged,
/// then NSWorkspaceDidActivateApplication. The first was recognised as komorebi's own and
/// took the record with it; the rest arrived to find nothing and were taken for the user
/// changing windows. Measured: every stray reconciliation was triggered by one of the
/// later three, never by the first.
///
/// So a record is never consumed by the report that matches it. It has to survive two
/// things at once, and getting either wrong brings the bug back:
///
/// * **The whole burst for one window.** Removing the record on the first report left the
///   other three unrecognised.
/// * **The bursts of several windows at the same time.** Navigating 1 -> 2 quickly means
///   komorebi focuses a window on each, and the reports for the first arrive around 400ms
///   later, well after it has focused the second. A single slot is overwritten by then,
///   and the late report for the first window looks like the user asking to go back to
///   where it lives. Measured: exactly this, with the reconciliation landing on the
///   workspace the user had passed through.
///
/// Hence a short history rather than one slot. But a record that is never removed is a
/// bug of its own: focusing an already-open application from a launcher, when its window
/// lives on another workspace, is exactly the same report as a late echo, and a record
/// left lying around from minutes ago swallows it. The workspace never follows.
///
/// Two things retire a record, and between them they leave nothing stale behind:
///
/// * **A report for a newer record.** macOS delivers these in the order the focuses that
///   caused them happened, so a report for a later focus proves every earlier burst has
///   already been delivered in full. Every record older than the one that just matched is
///   dropped.
///
/// * **Age**, for the newest record, which nothing newer will ever retire. A burst is
///   delivered within a few hundred milliseconds of the focus that caused it -- measured
///   at roughly 400ms for the slowest report -- so a record still waiting seconds later is
///   waiting for something that is not coming.
///
/// This is not a period during which komorebi ignores what happens; it is how long one
/// record about one window stays believable, which is bounded by how long macOS takes to
/// deliver reports it has already queued.
static FOCUS_WE_CAUSED: Mutex<Vec<OwnFocus>> = Mutex::new(Vec::new());

const FOCUS_HISTORY: usize = 8;

/// How long a record can still be waiting for its burst. Bursts measured at ~400ms; this
/// is generous enough that shortening it is never the answer to a missed echo.
const BURST_LIFETIME: Duration = Duration::from_secs(2);

struct OwnFocus {
    window_id: u32,
    /// The application the window belongs to.
    ///
    /// One report of the burst does not name the window komorebi focused.
    /// `NSWorkspaceDidActivateApplication` is about an application, and the window id it
    /// arrives with is resolved through that application's *main* window -- which is a
    /// different window of the same application whenever one is open on another
    /// workspace. Measured: komorebi focused Brave window 1299 on workspace 1, the report
    /// arrived naming Brave window 1960 on workspace 0, and the workspace followed it
    /// back. Recognising the application is what closes that gap.
    process_id: i32,
    at: Instant,
}

/// Record that komorebi is about to focus this window itself.
pub fn note_focus_we_caused(window_id: u32, process_id: i32) {
    let mut ours = FOCUS_WE_CAUSED.lock();

    // Already the most recent? Then re-recording it would push out an older entry that is
    // still waiting for its reports to arrive.
    if ours.last().is_some_and(|last| last.window_id == window_id) {
        return;
    }

    ours.retain(|focus| focus.window_id != window_id);
    ours.push(OwnFocus {
        window_id,
        process_id,
        at: Instant::now(),
    });

    if ours.len() > FOCUS_HISTORY {
        ours.remove(0);
    }
}

/// Whether this focus change is one komorebi caused.
pub fn focus_was_ours(window_id: u32, process_id: i32) -> bool {
    let mut ours = FOCUS_WE_CAUSED.lock();

    if let Some(idx) = ours.iter().position(|focus| focus.window_id == window_id) {
        // Too old to still be waiting: this is the user reaching for the window, not
        // macOS catching up. Retire it, and everything older, so it cannot swallow the
        // next one.
        if ours[idx].at.elapsed() > BURST_LIFETIME {
            ours.drain(..=idx);
            return false;
        }

        // Not consumed -- the rest of this burst is still to come -- but everything
        // focused before it has demonstrably finished reporting.
        ours.drain(..idx);
        return true;
    }

    // No record names this window, so this may still be the application-level report of
    // a burst komorebi caused, naming a different window of the same application.
    //
    // Deliberately retires nothing. This is the weaker match -- an application, not a
    // window -- and the burst it belongs to may still deliver reports that do name the
    // window. Letting it drain records would throw those away.
    ours.iter()
        .rev()
        .any(|focus| focus.process_id == process_id && focus.at.elapsed() <= BURST_LIFETIME)
}

/// Whether komorebi itself focused a window of this application within the last burst.
///
/// Asked about whatever application is in front, not about the report being handled, so,
/// unlike [`focus_was_ours`], it retires nothing.
pub fn recently_focused_application(process_id: i32) -> bool {
    FOCUS_WE_CAUSED
        .lock()
        .iter()
        .any(|focus| focus.process_id == process_id && focus.at.elapsed() <= BURST_LIFETIME)
}

/// Record that the user navigated to a workspace directly.
pub fn note_user_changed_workspace() {
    USER_WORKSPACE_GENERATION.fetch_add(1, Ordering::SeqCst);
}

static RECONCILIATION_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LAST_RECONCILIATION: AtomicU64 = AtomicU64::new(0);
const COOLDOWN_MS: u64 = 1000; // 1 second cooldown

static CHANNEL: OnceLock<(Sender<Notification>, Receiver<Notification>)> = OnceLock::new();

pub fn channel() -> &'static (Sender<Notification>, Receiver<Notification>) {
    CHANNEL.get_or_init(|| crossbeam_channel::bounded(1))
}

fn event_tx() -> Sender<Notification> {
    channel().0.clone()
}

fn event_rx() -> Receiver<Notification> {
    channel().1.clone()
}

pub fn send_notification(
    monitor_idx: usize,
    workspace_idx: usize,
    triggered_by: WindowManagerEvent,
) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    if now - LAST_RECONCILIATION.load(Ordering::SeqCst) < COOLDOWN_MS {
        tracing::debug!("within cooldown period, dropping notification");
        return;
    }

    if !RECONCILIATION_IN_PROGRESS.load(Ordering::Relaxed) {
        // TRACE: reconciliation is the only thing that changes workspace without the user
        // asking, so when the workspace ends up somewhere unexpected this is the first
        // place to look. Grep marker: RECONCILE.
        tracing::warn!(
            "RECONCILE raised monitor={monitor_idx} workspace={workspace_idx} generation={} trigger={triggered_by:?}",
            USER_WORKSPACE_GENERATION.load(Ordering::SeqCst)
        );
        if event_tx()
            .try_send(Notification {
                monitor_idx,
                workspace_idx,
                triggered_by,
                generation: USER_WORKSPACE_GENERATION.load(Ordering::SeqCst),
            })
            .is_err()
        {
            tracing::warn!("channel is full; dropping notification")
        }
    }
}

pub fn listen_for_notifications(wm: Arc<Mutex<WindowManager>>) {
    std::thread::spawn(move || {
        // Reconciliation ends up laying out a workspace, which the user is looking at,
        // but it is always reacting rather than answering something they just asked for.
        crate::qos::set_for_current_thread(crate::qos::QosClass::UserInitiated);

        loop {
            match handle_notifications(wm.clone()) {
                Ok(()) => {
                    tracing::warn!("restarting finished thread");
                }
                Err(error) => {
                    if cfg!(debug_assertions) {
                        tracing::error!("restarting failed thread: {:?}", error)
                    } else {
                        tracing::error!("restarting failed thread: {}", error)
                    }
                }
            }
        }
    });
}
#[tracing::instrument(skip_all)]
pub fn handle_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    tracing::info!("listening");

    let receiver = event_rx();

    for notification in &receiver {
        // Overtaken by the user: they have navigated since this was raised, so acting on
        // it would drag them back to a workspace they already left.
        let generation_now = USER_WORKSPACE_GENERATION.load(Ordering::SeqCst);

        if notification.generation != generation_now {
            tracing::warn!(
                "RECONCILE dropped (raised at generation {}, user is now at {generation_now})",
                notification.generation
            );
            continue;
        }

        RECONCILIATION_IN_PROGRESS.store(true, Ordering::Relaxed);
        tracing::info!("running reconciliation for notification {notification:?}");

        let mut wm = wm.lock();
        let focused_monitor_idx = wm.focused_monitor_idx();
        let focused_workspace_idx =
            wm.focused_workspace_idx_for_monitor_idx(focused_monitor_idx)?;

        let focused_pair = (focused_monitor_idx, focused_workspace_idx);
        let updated_pair = (notification.monitor_idx, notification.workspace_idx);

        if focused_pair != updated_pair {
            // don't switch workspaces if the current workspace is empty
            // this happens when the user just closed the last window on a workspace
            // and the last focused application, usually on another workspace, takes focus
            // and in doing so triggers the reconciliator
            if let Ok(workspace) = wm.focused_workspace()
                && workspace.containers().is_empty()
            {
                tracing::debug!(
                    "current workspace is empty (user closed last window), not reconciling to prevent unwanted workspace switch"
                );
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                LAST_RECONCILIATION.store(now, Ordering::SeqCst);
                RECONCILIATION_IN_PROGRESS.store(false, Ordering::Relaxed);
                continue;
            }

            // Is the window that raised this still one komorebi manages?
            //
            // Reconciliation is only ever asked for on behalf of a window the index said
            // lived on another workspace. So a trigger that no workspace holds is not the
            // user going somewhere else, it is a record that has outlived its window --
            // an application with tabs reporting an id its container no longer carries,
            // most often -- and there is nowhere to follow it to.
            //
            // This used to change workspace anyway and simply not take focus, which is
            // the worst of both: the desktop moves under the user, nothing there has
            // focus, and the application whose windows were just hidden gets focus back
            // from macOS -- raising the same phantom in the other direction, for as long
            // as anyone has the patience to watch. Measured on 2026-09-24: 35 unasked
            // changes in three minutes, ping-ponging between two workspaces.
            //
            // Staying put is the answer that cannot be wrong: the user is looking at the
            // workspace they chose, and the only thing lost is a jump nobody asked for.
            let triggered_by_managed_window =
                notification
                    .triggered_by
                    .window_id()
                    .is_some_and(|window_id| {
                        wm.monitors().iter().any(|monitor| {
                            monitor
                                .workspaces()
                                .iter()
                                .any(|workspace| workspace.contains_window(window_id))
                        })
                    });

            if !triggered_by_managed_window {
                // TRACE: the phantom this guard exists for. Seeing it means an id
                // outlived its window somewhere upstream; seeing a lot of them means the
                // index is drifting faster than it is rebuilt. Grep marker: RECONCILE.
                tracing::warn!(
                    "RECONCILE declined: trigger {:?} is on no workspace any more; staying on {focused_monitor_idx}/{focused_workspace_idx}",
                    notification.triggered_by.window_id()
                );

                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                LAST_RECONCILIATION.store(now, Ordering::SeqCst);
                RECONCILIATION_IN_PROGRESS.store(false, Ordering::Relaxed);
                continue;
            }

            // Not while a full-screen Space is in front: changing workspace focuses a
            // window on the main Space, and macOS switches back there to show it, out of
            // the video the user is watching. A browser with a video in full screen keeps
            // announcing a main window, often one that lives on another workspace: on
            // 2026-11-09, 1m43s after a YouTube video in Brave went full screen, Brave
            // named 22030 and komorebi followed it, `RECONCILE acting: 0/0 -> 0/4`
            // (18:43:57.7), with the video still in full screen. Asked here, at the last
            // moment, because the report was raised a while ago and the question is
            // whether the user is in full screen *now*. See
            // `WindowManager::native_fullscreen_in_front`.
            if wm.native_fullscreen_in_front() {
                // Grep marker: RECONCILE.
                tracing::warn!(
                    "RECONCILE declined: a full-screen space is in front; staying on {focused_monitor_idx}/{focused_workspace_idx}"
                );

                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                LAST_RECONCILIATION.store(now, Ordering::SeqCst);
                RECONCILIATION_IN_PROGRESS.store(false, Ordering::Relaxed);
                continue;
            }

            tracing::warn!(
                "RECONCILE acting: {focused_monitor_idx}/{focused_workspace_idx} -> {}/{}",
                notification.monitor_idx,
                notification.workspace_idx
            );
            wm.focus_monitor(notification.monitor_idx)?;
            let mouse_follows_focus = wm.mouse_follows_focus;

            if let Some(monitor) = wm.focused_monitor_mut() {
                let previous_idx = monitor.focused_workspace_idx();
                monitor.last_focused_workspace = Option::from(previous_idx);
                monitor.focus_workspace(notification.workspace_idx)?;
            }

            // the window that came to the front is the one to focus, and not whichever one the
            // workspace had focused when it was last in view
            //
            // Only hand focus over when the trigger is on the workspace we just arrived at.
            //
            // The point of focusing here is Cmd+Tab: the window being switched to lives on
            // another space, and it should end up genuinely focused rather than leaving focus
            // on whichever container was selected before. The guard above establishes that
            // komorebi manages it somewhere; this establishes that it is *here*. Without the
            // second half, focus_container_by_window finds nothing, focused_container is still
            // whatever was selected a moment ago, and we pull focus onto that instead -- the
            // window the user just reached for loses focus roughly 25ms after appearing.
            let trigger_is_here = match notification.triggered_by.window_id() {
                Some(window_id) => match wm.focused_workspace_mut() {
                    Ok(workspace) => match workspace.focus_container_by_window(window_id) {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::debug!(
                                "not focusing window {window_id} on reconciliation: {error}"
                            );
                            false
                        }
                    },
                    Err(_) => false,
                },
                None => false,
            };

            // Focused once, below, after the workspace is laid out and the others parked: the
            // load would otherwise focus the same window first, a second full round trip.
            if let Some(monitor) = wm.focused_monitor_mut() {
                if trigger_is_here {
                    monitor.load_focused_workspace_without_taking_focus(mouse_follows_focus)?;
                } else {
                    monitor.load_focused_workspace(mouse_follows_focus)?;
                }
            }

            // Selected again first: laying the workspace out prunes empty containers, which can
            // shift the selection off the trigger.
            if trigger_is_here
                && let Some(window_id) = notification.triggered_by.window_id()
                && let Ok(workspace) = wm.focused_workspace_mut()
                && workspace.focus_container_by_window(window_id).is_ok()
                && let Some(container) = workspace.focused_container()
                && let Some(window) = container.focused_window()
            {
                let _ = window.focus(mouse_follows_focus);
            }

            crate::border_manager::event_tx()
                .try_send(crate::border_manager::Notification::ForceUpdate)
                .ok();
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        LAST_RECONCILIATION.store(now, Ordering::SeqCst);
        RECONCILIATION_IN_PROGRESS.store(false, Ordering::Relaxed);
    }

    Ok(())
}
